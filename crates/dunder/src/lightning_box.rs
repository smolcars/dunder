use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Response, StatusCode};
use serde::{Deserialize, Serialize};

use ::lightning_box::{Alias, AliasError, BoxUser, InsertUserOutcome, store};

use crate::http::{
    HttpState, error_response, internal_error_response, json_response, verify_wallet_post,
};
use crate::time;

pub const PATH_BOX_STATUS: &str = "/api/v1/box/status";
pub const PATH_BOX_REGISTER: &str = "/api/v1/box/register";

/// Runtime pause switch for Lightning Box, loaded from `box_setting.paused` at startup.
/// The admin API that changes it comes with a later milestone.
#[derive(Debug, Clone)]
pub struct LightningBoxSwitch {
    paused: Arc<AtomicBool>,
}

impl LightningBoxSwitch {
    pub fn new(paused: bool) -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(paused)),
        }
    }

    /// Runtime pause flag persisted in `box_setting.paused`.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }
}

/// Live Lightning Box configuration and runtime switch held by the HTTP server while
/// `lightningBox.enabled` is true.
#[derive(Debug, Clone)]
pub struct LightningBoxRuntime {
    pub domain: String,
    pub reserved_aliases: Vec<Alias>,
    pub switch: LightningBoxSwitch,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoxStatusData {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BoxRegisterData {
    alias: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxUserView {
    alias: String,
    address: String,
    pubkey: String,
    blocked: bool,
}

impl BoxUserView {
    fn from_user(user: BoxUser, domain: &str) -> Self {
        let address = format!("{}@{domain}", user.alias);
        Self {
            alias: user.alias,
            address,
            pubkey: user.pubkey,
            blocked: user.blocked,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxStatusRegisteredResponse {
    status: &'static str,
    paused: bool,
    registered: bool,
    user: BoxUserView,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxStatusUnregisteredResponse {
    status: &'static str,
    paused: bool,
    registered: bool,
    has_channel: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxRegisterResponse {
    status: &'static str,
    user: BoxUserView,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AlreadyRegisteredErrorBody<'a> {
    status: &'static str,
    code: &'static str,
    reason: &'a str,
    user: BoxUserView,
}

fn already_registered_response(user: BoxUser, domain: &str) -> Response<Full<Bytes>> {
    json_response(
        StatusCode::CONFLICT,
        &AlreadyRegisteredErrorBody {
            status: "ERROR",
            code: "ALREADY_REGISTERED",
            reason: "This wallet already has a registered alias.",
            user: BoxUserView::from_user(user, domain),
        },
    )
}

fn alias_taken_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::CONFLICT,
        "ALIAS_TAKEN",
        "This alias is already taken.",
        None,
    )
}

fn box_paused_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "BOX_PAUSED",
        "Lightning Box is currently paused.",
        None,
    )
}

pub(crate) async fn handle_status(state: &HttpState, body: &[u8]) -> Response<Full<Bytes>> {
    let Some(lb) = &state.lightning_box else {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None);
    };

    let verified = match verify_wallet_post::<BoxStatusData, _>(
        state,
        body,
        PATH_BOX_STATUS,
        |_| Ok(()),
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let pubkey = verified.pubkey.clone();
    let user = match state
        .db
        .call(move |conn| Ok(store::get_user_by_pubkey(conn, &pubkey)?))
        .await
    {
        Ok(user) => user,
        Err(err) => {
            log::error!("failed to look up box_user for /api/v1/box/status: {err}");
            return internal_error_response();
        }
    };

    let paused = lb.switch.is_paused();
    if let Some(user) = user {
        return json_response(
            StatusCode::OK,
            &BoxStatusRegisteredResponse {
                status: "OK",
                paused,
                registered: true,
                user: BoxUserView::from_user(user, &lb.domain),
            },
        );
    }

    let has_channel = match state.lnd.has_channel_with(&verified.pubkey).await {
        Ok(has) => has,
        Err(err) => {
            log::error!("ListChannels failed during /api/v1/box/status: {err}");
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "Lightning node is temporarily unavailable.",
                None,
            );
        }
    };

    json_response(
        StatusCode::OK,
        &BoxStatusUnregisteredResponse {
            status: "OK",
            paused,
            registered: false,
            has_channel,
        },
    )
}

enum RegisterPrecheck {
    Clear,
    AlreadyRegistered(BoxUser),
    AliasTaken,
}

enum RegisterInsert {
    Paused,
    Outcome(InsertUserOutcome),
}

pub(crate) async fn handle_register(state: &HttpState, body: &[u8]) -> Response<Full<Bytes>> {
    let Some(lb) = &state.lightning_box else {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None);
    };

    let verified =
        match verify_wallet_post::<BoxRegisterData, _>(state, body, PATH_BOX_REGISTER, |data| {
            match Alias::parse_with_reserved(&data.alias, &lb.reserved_aliases) {
                Ok(_) => Ok(()),
                Err(AliasError::Reserved) => Err(error_response(
                    StatusCode::BAD_REQUEST,
                    "ALIAS_RESERVED",
                    "This alias is reserved.",
                    None,
                )),
                Err(AliasError::InvalidLength | AliasError::InvalidCharacter) => {
                    Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "INVALID_ALIAS",
                        "Alias must be 4 to 16 lower-case ASCII letters or digits.",
                        None,
                    ))
                }
            }
        })
        .await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let Ok(alias) = Alias::parse_with_reserved(&verified.data.alias, &lb.reserved_aliases) else {
        return internal_error_response();
    };

    if lb.switch.is_paused() {
        return box_paused_response();
    }

    let precheck_pubkey = verified.pubkey.clone();
    let precheck_alias = alias.clone();
    match state
        .db
        .call(move |conn| {
            if let Some(existing) = store::get_user_by_pubkey(conn, &precheck_pubkey)? {
                return Ok(RegisterPrecheck::AlreadyRegistered(existing));
            }
            if store::get_user_by_alias(conn, &precheck_alias)?.is_some() {
                return Ok(RegisterPrecheck::AliasTaken);
            }
            Ok(RegisterPrecheck::Clear)
        })
        .await
    {
        Ok(RegisterPrecheck::Clear) => {}
        Ok(RegisterPrecheck::AlreadyRegistered(existing)) => {
            return already_registered_response(existing, &lb.domain);
        }
        Ok(RegisterPrecheck::AliasTaken) => return alias_taken_response(),
        Err(err) => {
            log::error!("failed to check existing box_user during /api/v1/box/register: {err}");
            return internal_error_response();
        }
    }

    match state.lnd.has_channel_with(&verified.pubkey).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::FORBIDDEN,
                "NO_CHANNEL",
                "A channel with Dunder's Lightning node is required to register an alias.",
                None,
            );
        }
        Err(err) => {
            log::error!("ListChannels failed during /api/v1/box/register: {err}");
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "Lightning node is temporarily unavailable.",
                None,
            );
        }
    }

    let pay_id = match crate::random::random_hex::<16>() {
        Ok(id) => id,
        Err(err) => {
            log::error!("failed to generate pay_id during /api/v1/box/register: {err}");
            return internal_error_response();
        }
    };

    let switch = lb.switch.clone();
    let pubkey = verified.pubkey;
    match state
        .db
        .call(move |conn| {
            if switch.is_paused() {
                return Ok(RegisterInsert::Paused);
            }
            let outcome =
                store::insert_user(conn, &alias, &pubkey, &pay_id, time::unix_now_secs())?;
            Ok(RegisterInsert::Outcome(outcome))
        })
        .await
    {
        Ok(RegisterInsert::Paused) => box_paused_response(),
        Ok(RegisterInsert::Outcome(InsertUserOutcome::Inserted(user))) => json_response(
            StatusCode::OK,
            &BoxRegisterResponse {
                status: "OK",
                user: BoxUserView::from_user(user, &lb.domain),
            },
        ),
        Ok(RegisterInsert::Outcome(InsertUserOutcome::AlreadyRegistered(existing))) => {
            already_registered_response(existing, &lb.domain)
        }
        Ok(RegisterInsert::Outcome(InsertUserOutcome::AliasTaken)) => alias_taken_response(),
        Err(err) => {
            log::error!("failed to insert box_user during /api/v1/box/register: {err}");
            internal_error_response()
        }
    }
}
