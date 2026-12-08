use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    CACHE_CONTROL, CONNECTION, HeaderValue, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY,
    SEC_WEBSOCKET_VERSION, UPGRADE,
};
use hyper::upgrade::OnUpgrade;
use hyper::{Request, Response, StatusCode, Version};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::time::{Instant, MissedTickBehavior};

use ::lightning_box::hub::{
    AcquireUnauthError, AuthenticateError, CloseReason, DeliverOutcome, ForwardError, Hub,
    UnauthSlot,
};
use ::lightning_box::protocol::{MAX_SAFE_INT, PayerDataSpec, ServerMessage, parse_wallet_message};
use ::lightning_box::ws::{
    self, CLOSE_GOING_AWAY, CLOSE_NORMAL, CLOSE_POLICY_VIOLATION, ClientFrame, FrameDecoder,
    WS_ACCEPT_GUID,
};
use ::lightning_box::{
    Alias, AliasError, BoxUser, BoxWithdrawal, CustodialLimits, InsertPaymentOutcome,
    InsertUserOutcome, InsertWithdrawalOutcome, LndWithdrawalReport, MAX_CUSTODIAL_COMMENT_CHARS,
    MIN_CUSTODIAL_SENDABLE_MSAT, NewBoxPayment, NewBoxWithdrawal, WithdrawalInvoiceError,
    custodial_metadata, is_valid_withdrawal_payment_request_text, store,
    validate_withdrawal_invoice,
};

use crate::box_payments::DEFAULT_CUSTODIAL_POLL_INTERVAL;
use crate::box_withdrawals::DEFAULT_WITHDRAWAL_POLL_INTERVAL;
use crate::client_ip::ClientKey;
use crate::hex;
use crate::http::{
    HttpState, error_response, internal_error_response, json_response, verify_wallet_post,
    verify_wallet_request,
};
use crate::lnd::{AddInvoiceParams, LndError};
use crate::preimage::Preimage;
use crate::random;
use crate::rate_limit::FixedWindowLimiter;
use crate::time;

pub const PATH_BOX_STATUS: &str = "/api/v1/box/status";
pub const PATH_BOX_REGISTER: &str = "/api/v1/box/register";
pub const PATH_BOX_WITHDRAW: &str = "/api/v1/box/withdraw";
pub const PATH_BOX_CONNECT: &str = "/api/v1/box/connect";
pub const PATH_WELL_KNOWN_LNURLP_PREFIX: &str = "/.well-known/lnurlp/";
pub const PATH_BOX_PAY_PREFIX: &str = "/api/v1/box/pay/";

/// Default authentication deadline after WebSocket upgrade (10 seconds).
pub const DEFAULT_AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// Default server WebSocket ping interval (30 seconds).
pub const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(30);
/// Default idle close timeout when nothing arrives from the wallet (70 seconds).
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(70);
/// Default write timeout for every WebSocket frame written to a wallet (10 seconds).
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default timeout waiting for a connected wallet to answer an LNURL-pay question (20 seconds).
pub const DEFAULT_FORWARD_TIMEOUT: Duration = Duration::from_secs(20);

/// Maximum character count of the LNURL-pay `comment` query parameter (after percent-decoding).
pub const MAX_PAY_COMMENT_CHARS: usize = 1_000;
/// Maximum byte length of the LNURL-pay `payerdata` query parameter (after percent-decoding).
pub const MAX_PAY_PAYERDATA_BYTES: usize = 2 * 1024;
/// Maximum size of the per-connection TCP read buffer (4 KiB).
const WS_READ_BUF_BYTES: usize = 4 * 1024;
/// Upper bound on sending a best-effort close frame when tearing down a connection.
const CLOSE_FRAME_WRITE_CAP: Duration = Duration::from_secs(2);

/// Mode component of `GET /api/v1/box/pay/<pay id>/<mode>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayMode {
    Wallet,
    Custodial,
}

/// Injectable timings for Lightning Box connections, forwarding, and the custodial workers
/// (overridden in tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LightningBoxTimings {
    pub auth_timeout: Duration,
    pub ping_interval: Duration,
    pub idle_timeout: Duration,
    pub write_timeout: Duration,
    pub forward_timeout: Duration,
    pub custodial_poll_interval: Duration,
    pub withdrawal_poll_interval: Duration,
}

impl Default for LightningBoxTimings {
    fn default() -> Self {
        Self {
            auth_timeout: DEFAULT_AUTH_TIMEOUT,
            ping_interval: DEFAULT_PING_INTERVAL,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            forward_timeout: DEFAULT_FORWARD_TIMEOUT,
            custodial_poll_interval: DEFAULT_CUSTODIAL_POLL_INTERVAL,
            withdrawal_poll_interval: DEFAULT_WITHDRAWAL_POLL_INTERVAL,
        }
    }
}

/// Tracks active WebSocket connection tasks without leaking handles over process uptime,
/// so graceful shutdown can wait for every connection task to exit or abort stragglers.
#[derive(Clone, Default)]
pub struct WsTaskRegistry {
    inner: Arc<WsTaskRegistryInner>,
}

#[derive(Default)]
struct WsTaskRegistryInner {
    tasks: Mutex<WsTaskState>,
    empty: Notify,
}

#[derive(Default)]
struct WsTaskState {
    next_id: u64,
    handles: HashMap<u64, AbortHandle>,
}

struct WsTaskGuard {
    inner: Arc<WsTaskRegistryInner>,
    id: u64,
}

impl Drop for WsTaskGuard {
    fn drop(&mut self) {
        let now_empty = {
            let mut state = self
                .inner
                .tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.handles.remove(&self.id);
            state.handles.is_empty()
        };
        if now_empty {
            self.inner.empty.notify_waiters();
        }
    }
}

impl std::fmt::Debug for WsTaskRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsTaskRegistry")
            .field("active", &self.len())
            .finish()
    }
}

impl WsTaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut state = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        let guard = WsTaskGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        let handle = tokio::spawn(async move {
            let _guard = guard;
            fut.await;
        });
        state.handles.insert(id, handle.abort_handle());
    }

    pub fn len(&self) -> usize {
        self.inner
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handles
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub async fn wait_all(&self) {
        loop {
            let notified = self.inner.empty.notified();
            if self.is_empty() {
                return;
            }
            notified.await;
        }
    }

    pub fn abort_all(&self) {
        let handles: Vec<AbortHandle> = {
            let state = self
                .inner
                .tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.handles.values().cloned().collect()
        };
        for handle in handles {
            handle.abort();
        }
    }
}

/// Runtime pause switches for Lightning Box, loaded from `box_setting` at startup alongside
/// the config file's `withdrawalsEnabled` flag. The runtime flags are updated in memory only
/// after the corresponding database transaction has committed.
#[derive(Debug, Clone)]
pub struct LightningBoxSwitch {
    paused: Arc<AtomicBool>,
    withdrawals_config_enabled: bool,
    withdrawals_paused: Arc<AtomicBool>,
}

impl LightningBoxSwitch {
    pub fn new(paused: bool, withdrawals_config_enabled: bool, withdrawals_paused: bool) -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(paused)),
            withdrawals_config_enabled,
            withdrawals_paused: Arc::new(AtomicBool::new(withdrawals_paused)),
        }
    }

    /// Runtime pause flag persisted in `box_setting.paused`.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Updates the in-memory `paused` flag. Callers must only call this after the
    /// corresponding database transaction has committed.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    /// Config file value (`lightningBox.custodial.withdrawalsEnabled`, default `true`).
    pub const fn withdrawals_config_enabled(&self) -> bool {
        self.withdrawals_config_enabled
    }

    /// Runtime pause flag persisted in `box_setting.withdrawals_paused`.
    pub fn is_withdrawals_paused(&self) -> bool {
        self.withdrawals_paused.load(Ordering::Acquire)
    }

    /// Updates the in-memory `withdrawals_paused` flag. Callers must only call this after
    /// the corresponding database transaction has committed.
    pub fn set_withdrawals_paused(&self, paused: bool) {
        self.withdrawals_paused.store(paused, Ordering::Release);
    }
}

/// Live custodial inbox configuration and per-IP invoice rate limiter, present while
/// `lightningBox.custodial.enabled` is true.
#[derive(Clone)]
pub struct CustodialRuntime {
    pub max_payment_msat: i64,
    pub limits: CustodialLimits,
    pub invoice_expiry_secs: u64,
    pub invoice_limiter: Arc<FixedWindowLimiter<ClientKey>>,
}

impl std::fmt::Debug for CustodialRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustodialRuntime")
            .field("max_payment_msat", &self.max_payment_msat)
            .field("limits", &self.limits)
            .field("invoice_expiry_secs", &self.invoice_expiry_secs)
            .finish_non_exhaustive()
    }
}

/// Live Lightning Box configuration, hub, timings, and task tracker held by the HTTP server
/// while `lightningBox.enabled` is true.
#[derive(Debug, Clone)]
pub struct LightningBoxRuntime {
    pub domain: String,
    pub reserved_aliases: Vec<Alias>,
    pub switch: LightningBoxSwitch,
    pub hub: Hub<ClientKey>,
    pub timings: LightningBoxTimings,
    pub ws_tasks: WsTaskRegistry,
    pub custodial: Option<CustodialRuntime>,
    pub custodial_wake: Arc<Notify>,
    pub withdrawal_wake: Arc<Notify>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoxStatusData {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BoxRegisterData {
    alias: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BoxWithdrawData {
    payment_request: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoxConnectData {
    challenge: String,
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
struct BoxLatestWithdrawalView {
    id: i64,
    amount_msat: i64,
    state: &'static str,
    failure: Option<&'static str>,
    created_at: i64,
    updated_at: i64,
}

impl BoxLatestWithdrawalView {
    fn from_withdrawal(w: BoxWithdrawal) -> Self {
        Self {
            id: w.id,
            amount_msat: w.amount_msat,
            state: w.state.as_str(),
            failure: w.failure.map(|f| f.as_str()),
            created_at: w.created_at,
            updated_at: w.updated_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxWithdrawalCreatedView {
    id: i64,
    amount_msat: i64,
    state: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxWithdrawResponse {
    status: &'static str,
    withdrawal: BoxWithdrawalCreatedView,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxStatusRegisteredResponse {
    status: &'static str,
    paused: bool,
    registered: bool,
    user: BoxUserView,
    balance_msat: u64,
    latest_withdrawal: Option<BoxLatestWithdrawalView>,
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

#[derive(Serialize)]
struct LnurlErrorBody<'a> {
    status: &'static str,
    reason: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LnurlPayTermsResponse<'a> {
    tag: &'static str,
    callback: String,
    min_sendable: u64,
    max_sendable: u64,
    metadata: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    comment_allowed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payer_data: Option<PayerDataSpec>,
}

#[derive(Serialize)]
struct LnurlMessageSuccessAction<'a> {
    tag: &'static str,
    message: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LnurlPayInvoiceResponse<'a> {
    pr: &'a str,
    routes: &'static [(); 0],
    #[serde(skip_serializing_if = "Option::is_none")]
    success_action: Option<LnurlMessageSuccessAction<'a>>,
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

/// Every LNURL-pay answer, also an error, is for one payer at one moment: a cache that
/// kept it could hand a second payer an invoice that is already paid.
fn lnurl_response<T: Serialize>(body: &T) -> Response<Full<Bytes>> {
    let mut resp = json_response(StatusCode::OK, body);
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn lnurl_error_response(reason: &str) -> Response<Full<Bytes>> {
    lnurl_response(&LnurlErrorBody {
        status: "ERROR",
        reason,
    })
}

/// Sends a user's current balance to their connected wallet, if one is connected.
///
/// Call it inside the database job that changed the balance, after the change is committed.
/// Every balance change is a job on the one database connection, so reading and sending
/// inside the job puts the `balance` messages in the order of the changes. Sent after the
/// job, a message could overtake the one for a later change and leave the wallet showing an
/// old balance.
///
/// A failure is logged and not returned: the change it follows is already committed, and
/// the wallet reads its balance again when it next connects or asks for its status.
pub(crate) fn push_balance(conn: &rusqlite::Connection, hub: &Hub<ClientKey>, user_id: i64) {
    let read = || -> Result<Option<(String, i64)>, store::StoreError> {
        let Some(user) = store::get_user_by_id(conn, user_id)? else {
            return Ok(None);
        };
        Ok(Some((
            user.pubkey,
            store::get_user_balance_msat(conn, user_id)?,
        )))
    };
    match read() {
        Ok(Some((pubkey, balance_msat))) => match u64::try_from(balance_msat) {
            Ok(balance_msat) => {
                hub.send_balance(&pubkey, balance_msat);
            }
            Err(_) => log::error!("negative balance_msat={balance_msat} for user_id={user_id}"),
        },
        Ok(None) => {}
        Err(err) => log::error!("failed to read the balance to push for user_id={user_id}: {err}"),
    }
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
    let user_and_balance = match state
        .db
        .call(move |conn| {
            let Some(user) = store::get_user_by_pubkey(conn, &pubkey)? else {
                return Ok(None);
            };
            let balance_msat = store::get_user_balance_msat(conn, user.id)?;
            let latest_withdrawal = store::get_latest_withdrawal_for_user(conn, user.id)?;
            Ok(Some((user, balance_msat, latest_withdrawal)))
        })
        .await
    {
        Ok(val) => val,
        Err(err) => {
            log::error!("failed to look up box_user for /api/v1/box/status: {err}");
            return internal_error_response();
        }
    };

    let paused = lb.switch.is_paused();
    if let Some((user, balance_msat, latest_withdrawal)) = user_and_balance {
        let Ok(balance_msat) = u64::try_from(balance_msat) else {
            log::error!(
                "negative balance_msat={balance_msat} for user_id={}",
                user.id
            );
            return internal_error_response();
        };
        return json_response(
            StatusCode::OK,
            &BoxStatusRegisteredResponse {
                status: "OK",
                paused,
                registered: true,
                user: BoxUserView::from_user(user, &lb.domain),
                balance_msat,
                latest_withdrawal: latest_withdrawal.map(BoxLatestWithdrawalView::from_withdrawal),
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

    let pay_id = match random::random_hex::<16>() {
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

fn withdrawals_disabled_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "WITHDRAWALS_DISABLED",
        "Custodial withdrawals are currently disabled.",
        None,
    )
}

fn withdrawals_paused_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "WITHDRAWALS_PAUSED",
        "Custodial withdrawals are currently paused.",
        None,
    )
}

fn withdrawal_invoice_error_response(err: WithdrawalInvoiceError) -> Response<Full<Bytes>> {
    match err {
        WithdrawalInvoiceError::WrongDestination => error_response(
            StatusCode::BAD_REQUEST,
            "WRONG_DESTINATION",
            "Invoice destination does not match this wallet's public key.",
            None,
        ),
        WithdrawalInvoiceError::InvalidPaymentHash => error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_INVOICE",
            "Invoice has an invalid payment hash.",
            None,
        ),
        WithdrawalInvoiceError::MissingPaymentAddress => error_response(
            StatusCode::BAD_REQUEST,
            "MISSING_PAYMENT_ADDRESS",
            "Invoice must include a payment address.",
            None,
        ),
        WithdrawalInvoiceError::BlindedPathNotSupported => error_response(
            StatusCode::BAD_REQUEST,
            "BLINDED_PATH_NOT_SUPPORTED",
            "Invoices with blinded paths are not supported.",
            None,
        ),
        WithdrawalInvoiceError::AmpNotSupported => error_response(
            StatusCode::BAD_REQUEST,
            "AMP_NOT_SUPPORTED",
            "AMP invoices are not supported.",
            None,
        ),
        WithdrawalInvoiceError::UnknownRequiredFeature => error_response(
            StatusCode::BAD_REQUEST,
            "UNSUPPORTED_FEATURE",
            "Invoice requires a feature that lnd does not recognise.",
            None,
        ),
        WithdrawalInvoiceError::MissingAmount => error_response(
            StatusCode::BAD_REQUEST,
            "MISSING_AMOUNT",
            "Invoice must specify an amount greater than zero.",
            None,
        ),
        WithdrawalInvoiceError::ExceedsBalance => error_response(
            StatusCode::BAD_REQUEST,
            "EXCEEDS_BALANCE",
            "Invoice amount exceeds your custodial balance.",
            None,
        ),
        WithdrawalInvoiceError::ExpiryOutOfRange => error_response(
            StatusCode::BAD_REQUEST,
            "EXPIRY_OUT_OF_RANGE",
            "Invoice must expire between 2 minutes and 24 hours from now.",
            None,
        ),
        WithdrawalInvoiceError::CltvDeltaOutOfRange => error_response(
            StatusCode::BAD_REQUEST,
            "CLTV_DELTA_TOO_HIGH",
            "Invoice final CLTV delta must be between 1 and 300 blocks.",
            None,
        ),
    }
}

/// Handles `POST /api/v1/box/withdraw`. Validates the wallet's BOLT 11 invoice, stores a
/// `reserved` `box_withdrawal` row atomically, and wakes the payout worker. Never calls
/// `SendPaymentV2`.
pub(crate) async fn handle_withdraw(state: &HttpState, body: &[u8]) -> Response<Full<Bytes>> {
    let Some(lb) = &state.lightning_box else {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None);
    };

    // 1. Shared signed-request checks; public key must belong to a registered user.
    let verified =
        match verify_wallet_post::<BoxWithdrawData, _>(state, body, PATH_BOX_WITHDRAW, |_| Ok(()))
            .await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let lookup_pubkey = verified.pubkey.clone();
    let user = match state
        .db
        .call(move |conn| Ok(store::get_user_by_pubkey(conn, &lookup_pubkey)?))
        .await
    {
        Ok(Some(user)) => user,
        Ok(None) => {
            return error_response(
                StatusCode::FORBIDDEN,
                "NOT_REGISTERED",
                "This wallet does not have a registered Lightning Box account.",
                None,
            );
        }
        Err(err) => {
            log::error!("failed to look up box_user for /api/v1/box/withdraw: {err}");
            return internal_error_response();
        }
    };

    // 2. Withdrawals must be enabled in config and not paused at runtime.
    if !lb.switch.withdrawals_config_enabled() {
        return withdrawals_disabled_response();
    }
    if lb.switch.is_withdrawals_paused() {
        return withdrawals_paused_response();
    }

    // 3. A wallet with no balance has nothing to withdraw, and is answered without a call
    //    to lnd.
    let user_id = user.id;
    let balance_msat = match state
        .db
        .call(move |conn| Ok(store::get_user_balance_msat(conn, user_id)?))
        .await
    {
        Ok(bal) => bal,
        Err(err) => {
            log::error!("failed to read balance for user_id={user_id} during withdraw: {err}");
            return internal_error_response();
        }
    };
    if balance_msat <= 0 {
        return withdrawal_invoice_error_response(WithdrawalInvoiceError::ExceedsBalance);
    }

    // 4. Validate raw payment request text before passing it to lnd's `DecodePayReq`.
    let payment_request = verified.data.payment_request;
    if !is_valid_withdrawal_payment_request_text(&payment_request) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_INVOICE",
            "paymentRequest must be 1 to 2,048 lower-case ASCII letters and digits.",
            None,
        );
    }

    let decoded = match state.lnd.decode_pay_req(&payment_request).await {
        Ok(d) => d,
        Err(LndError::Rpc {
            from_lnd: true,
            code: 2 | 3,
            message,
            ..
        }) => {
            log::debug!("DecodePayReq refused withdrawal invoice: {message}");
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_INVOICE",
                "Could not decode BOLT 11 invoice.",
                None,
            );
        }
        Err(err) => {
            log::error!("DecodePayReq failed during /api/v1/box/withdraw: {err}");
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "Lightning node is temporarily unavailable.",
                None,
            );
        }
    };

    // 5. Validate all invoice fields against the design's rules and the balance read above.
    //    The balance is checked again when the row is stored.
    let validated = match validate_withdrawal_invoice(
        &decoded,
        &user.pubkey,
        balance_msat,
        time::unix_now_secs(),
    ) {
        Ok(v) => v,
        Err(err) => return withdrawal_invoice_error_response(err),
    };

    // 6. No withdrawal exists with this payment hash, and lnd knows no payment for it.
    let hash_for_db = validated.payment_hash.clone();
    match state
        .db
        .call(move |conn| Ok(store::get_withdrawal_by_hash(conn, &hash_for_db)?))
        .await
    {
        Ok(Some(_)) => {
            return error_response(
                StatusCode::CONFLICT,
                "DUPLICATE_PAYMENT_HASH",
                "An invoice with this payment hash has already been used for a withdrawal.",
                None,
            );
        }
        Ok(None) => {}
        Err(err) => {
            log::error!("failed to check withdrawal payment_hash during withdraw: {err}");
            return internal_error_response();
        }
    }

    let Ok(hash_vec) = hex::decode(&validated.payment_hash) else {
        return internal_error_response();
    };
    let Ok(hash_bytes): Result<[u8; 32], _> = hash_vec.try_into() else {
        return internal_error_response();
    };

    match state.lnd.track_payment_once(&hash_bytes).await {
        LndWithdrawalReport::NotFound => {}
        LndWithdrawalReport::Payment(_) => {
            return error_response(
                StatusCode::CONFLICT,
                "PAYMENT_HASH_ALREADY_USED",
                "Dunder's Lightning node already has a payment for this payment hash.",
                None,
            );
        }
        LndWithdrawalReport::NoAnswer => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "Unable to verify payment hash with Lightning node right now.",
                None,
            );
        }
    }

    // 7. Atomically re-check pause, one-in-progress, hash uniqueness, and balance, then insert.
    //    The worker is woken inside the database job, which runs to its end even when this
    //    request is dropped: a stored row that nobody woke the worker for would wait.
    let new_withdrawal = NewBoxWithdrawal {
        user_id: user.id,
        payment_hash: validated.payment_hash,
        payment_request,
        amount_msat: validated.amount_msat,
        expires_at: validated.expires_at,
        created_at: time::unix_now_secs(),
    };
    let wake = Arc::clone(&lb.withdrawal_wake);
    match state
        .db
        .call(move |conn| {
            let outcome = store::insert_withdrawal(conn, &new_withdrawal)?;
            if matches!(outcome, InsertWithdrawalOutcome::Inserted(_)) {
                wake.notify_one();
            }
            Ok(outcome)
        })
        .await
    {
        Ok(InsertWithdrawalOutcome::Inserted(w)) => json_response(
            StatusCode::OK,
            &BoxWithdrawResponse {
                status: "OK",
                withdrawal: BoxWithdrawalCreatedView {
                    id: w.id,
                    amount_msat: w.amount_msat,
                    state: w.state.as_str(),
                },
            },
        ),
        Ok(InsertWithdrawalOutcome::Paused) => withdrawals_paused_response(),
        Ok(InsertWithdrawalOutcome::WithdrawalInProgress) => error_response(
            StatusCode::CONFLICT,
            "WITHDRAWAL_IN_PROGRESS",
            "Another withdrawal is already in progress for this account.",
            None,
        ),
        Ok(InsertWithdrawalOutcome::DuplicatePaymentHash) => error_response(
            StatusCode::CONFLICT,
            "DUPLICATE_PAYMENT_HASH",
            "An invoice with this payment hash has already been used for a withdrawal.",
            None,
        ),
        Ok(InsertWithdrawalOutcome::InsufficientBalance) => error_response(
            StatusCode::BAD_REQUEST,
            "EXCEEDS_BALANCE",
            "Invoice amount exceeds your custodial balance.",
            None,
        ),
        Err(err) => {
            log::error!(
                "failed to insert box_withdrawal for user_id={}: {err}",
                user.id
            );
            internal_error_response()
        }
    }
}

/// Computes `Sec-WebSocket-Accept` per RFC 6455 section 1.3 using OpenSSL's SHA-1.
pub(crate) fn compute_websocket_accept(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_ACCEPT_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(WS_ACCEPT_GUID.as_bytes());
    let digest = openssl::sha::sha1(&input);
    ws::accept_key_from_sha1(&digest)
}

fn header_contains_token(
    headers: &hyper::HeaderMap,
    name: &hyper::header::HeaderName,
    token: &str,
) -> bool {
    headers.get_all(name).iter().any(|val| {
        val.to_str().is_ok_and(|s| {
            s.split(',')
                .any(|part| part.trim_ascii().eq_ignore_ascii_case(token))
        })
    })
}

fn single_header_str<'a>(
    headers: &'a hyper::HeaderMap,
    name: &hyper::header::HeaderName,
) -> Option<&'a str> {
    let mut iter = headers.get_all(name).iter();
    let first = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    first.to_str().ok().map(str::trim_ascii)
}

/// Handles `GET /api/v1/box/connect`, validating the RFC 6455 handshake, reserving a
/// not-yet-authenticated place in the hub, spawning the WebSocket task, and returning `101`.
pub(crate) fn handle_connect(
    state: Arc<HttpState>,
    peer_addr: SocketAddr,
    client_key: ClientKey,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let Some(lb) = state.lightning_box.clone() else {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None);
    };

    if req.version() != Version::HTTP_11 {
        return error_response(
            StatusCode::UPGRADE_REQUIRED,
            "INVALID_REQUEST",
            "WebSocket upgrade requires HTTP/1.1.",
            None,
        );
    }

    if !header_contains_token(req.headers(), &UPGRADE, "websocket")
        || !header_contains_token(req.headers(), &CONNECTION, "upgrade")
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Missing WebSocket upgrade headers.",
            None,
        );
    }

    match single_header_str(req.headers(), &SEC_WEBSOCKET_VERSION) {
        Some("13") => {}
        Some(_) => {
            let mut resp = error_response(
                StatusCode::UPGRADE_REQUIRED,
                "INVALID_REQUEST",
                "Unsupported WebSocket version; version 13 is required.",
                None,
            );
            resp.headers_mut()
                .insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
            return resp;
        }
        None => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Missing or duplicate Sec-WebSocket-Version header.",
                None,
            );
        }
    }

    let Some(ws_key) = single_header_str(req.headers(), &SEC_WEBSOCKET_KEY) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Missing or duplicate Sec-WebSocket-Key header.",
            None,
        );
    };
    if !ws::is_valid_websocket_key(ws_key) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Invalid Sec-WebSocket-Key header.",
            None,
        );
    }

    if lb.switch.is_paused() {
        return box_paused_response();
    }

    let slot = match lb.hub.acquire_unauthenticated(client_key) {
        Ok(slot) => slot,
        Err(AcquireUnauthError::PerClientLimit) => {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                "Too many pending WebSocket connections from this address.",
                None,
            );
        }
        Err(AcquireUnauthError::TotalLimit | AcquireUnauthError::ShuttingDown) => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "Unable to accept new WebSocket connections right now.",
                None,
            );
        }
    };

    let accept = compute_websocket_accept(ws_key);
    let Ok(accept_val) = HeaderValue::from_str(&accept) else {
        return internal_error_response();
    };

    let on_upgrade = hyper::upgrade::on(req);
    let ws_tasks = lb.ws_tasks.clone();
    ws_tasks.spawn(async move {
        run_ws_connection(state, lb, on_upgrade, slot, peer_addr).await;
    });

    let mut resp = Response::new(Full::new(Bytes::new()));
    *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = resp.headers_mut();
    headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(SEC_WEBSOCKET_ACCEPT, accept_val);
    resp
}

async fn write_frame<W>(io: &mut W, frame: &[u8], timeout: Duration) -> Result<(), ()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    match tokio::time::timeout(timeout, async {
        io.write_all(frame).await?;
        io.flush().await
    })
    .await
    {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

async fn send_server_message<W>(
    io: &mut W,
    msg: &ServerMessage,
    timeout: Duration,
) -> Result<(), ()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let Ok(json) = serde_json::to_string(msg) else {
        log::error!("failed to serialize Lightning Box server message");
        return Err(());
    };
    let frame = ws::encode_text(&json);
    write_frame(io, &frame, timeout).await
}

async fn send_close_best_effort<W>(io: &mut W, code: u16, reason: &str, write_timeout: Duration)
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let frame = ws::encode_close(code, reason);
    let cap = write_timeout.min(CLOSE_FRAME_WRITE_CAP);
    let _ = write_frame(io, &frame, cap).await;
}

async fn run_ws_connection(
    state: Arc<HttpState>,
    lb: LightningBoxRuntime,
    on_upgrade: OnUpgrade,
    mut slot: UnauthSlot<ClientKey>,
    peer_addr: SocketAddr,
) {
    let timings = lb.timings;

    let upgraded = tokio::select! {
        biased;
        _ = slot.close_rx_mut() => return,
        res = tokio::time::timeout(timings.write_timeout, on_upgrade) => match res {
            Ok(Ok(upgraded)) => upgraded,
            Ok(Err(err)) => {
                log::debug!("WebSocket upgrade failed for {peer_addr}: {err}");
                return;
            }
            Err(_) => {
                log::debug!("WebSocket upgrade timed out for {peer_addr}");
                return;
            }
        }
    };

    let mut io = TokioIo::new(upgraded);
    let challenge = match random::random_hex::<32>() {
        Ok(c) => c,
        Err(err) => {
            log::error!("failed to generate WebSocket challenge: {err}");
            send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
            return;
        }
    };

    if send_server_message(
        &mut io,
        &ServerMessage::Challenge {
            challenge: challenge.clone(),
        },
        timings.write_timeout,
    )
    .await
    .is_err()
    {
        return;
    }

    let mut decoder = FrameDecoder::new();
    let mut read_buf = [0u8; WS_READ_BUF_BYTES];
    let mut leftover_start = 0usize;
    let mut leftover_end = 0usize;

    // Wait at most `auth_timeout` for one signed-request text message.
    let auth_deadline = tokio::time::sleep(timings.auth_timeout);
    tokio::pin!(auth_deadline);

    let auth_text = loop {
        let mut got_auth_text = None;
        // One read can hold many pings. Only the latest is answered (RFC 6455 section
        // 5.5.3), after the frames of that read are handled.
        let mut pong_due: Option<Vec<u8>> = None;
        while leftover_start < leftover_end {
            match decoder.feed(&read_buf[leftover_start..leftover_end]) {
                Ok((consumed, Some(ClientFrame::Text(text)))) => {
                    leftover_start += consumed;
                    got_auth_text = Some(text);
                    break;
                }
                Ok((consumed, Some(ClientFrame::Ping(payload)))) => {
                    leftover_start += consumed;
                    pong_due = Some(payload);
                }
                Ok((consumed, Some(ClientFrame::Pong(_)))) => {
                    leftover_start += consumed;
                }
                Ok((_, Some(ClientFrame::Close(_)))) => {
                    send_close_best_effort(&mut io, CLOSE_NORMAL, "", timings.write_timeout).await;
                    return;
                }
                Ok((consumed, None)) => {
                    leftover_start += consumed;
                }
                Err(err) => {
                    log::debug!("WebSocket protocol error before auth from {peer_addr}: {err}");
                    send_close_best_effort(&mut io, err.close_code(), "", timings.write_timeout)
                        .await;
                    return;
                }
            }
        }
        // The pong is written before the signed text is checked, and gives way to the close
        // signal and the authentication deadline. A write that was cut off may have sent
        // part of a frame, so the connection is then dropped without a closing frame.
        if let Some(payload) = pong_due {
            let pong = ws::encode_pong(&payload);
            let written = tokio::select! {
                biased;
                res = write_frame(&mut io, &pong, timings.write_timeout) => res.is_ok(),
                _ = slot.close_rx_mut() => false,
                _ = &mut auth_deadline => false,
            };
            if !written {
                return;
            }
        }
        if let Some(text) = got_auth_text {
            break text;
        }

        tokio::select! {
            biased;
            _ = slot.close_rx_mut() => {
                send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
                return;
            }
            _ = &mut auth_deadline => {
                log::debug!("WebSocket auth timed out for {peer_addr}");
                send_close_best_effort(&mut io, CLOSE_POLICY_VIOLATION, "", timings.write_timeout).await;
                return;
            }
            read_res = io.read(&mut read_buf) => match read_res {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    leftover_start = 0;
                    leftover_end = n;
                }
            }
        }
    };

    // Verify signed challenge answer using the shared signed-request path.
    let verified = tokio::select! {
        biased;
        _ = slot.close_rx_mut() => {
            send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
            return;
        }
        res = verify_wallet_request::<BoxConnectData, _, _>(
            &state,
            auth_text.as_bytes(),
            PATH_BOX_CONNECT,
            |data| {
                if data.challenge == challenge {
                    Ok(())
                } else {
                    Err(())
                }
            },
        ) => match res {
            Ok(v) => v,
            Err(err) => {
                log::debug!("WebSocket auth rejected for {peer_addr}: {err:?}");
                send_close_best_effort(&mut io, CLOSE_POLICY_VIOLATION, "", timings.write_timeout).await;
                return;
            }
        }
    };

    // Check registered, unblocked user and unpaused service before authenticating in the hub.
    let lookup_pubkey = verified.pubkey.clone();
    let user = match state
        .db
        .call(move |conn| Ok(store::get_user_by_pubkey(conn, &lookup_pubkey)?))
        .await
    {
        Ok(Some(user)) if !user.blocked => user,
        Ok(Some(_)) => {
            log::debug!(
                "WebSocket auth rejected for blocked pubkey {}",
                verified.pubkey
            );
            send_close_best_effort(&mut io, CLOSE_POLICY_VIOLATION, "", timings.write_timeout)
                .await;
            return;
        }
        Ok(None) => {
            log::debug!(
                "WebSocket auth rejected for unregistered pubkey {}",
                verified.pubkey
            );
            send_close_best_effort(&mut io, CLOSE_POLICY_VIOLATION, "", timings.write_timeout)
                .await;
            return;
        }
        Err(err) => {
            log::error!("failed to look up box_user during WebSocket auth: {err}");
            send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
            return;
        }
    };

    if lb.switch.is_paused() {
        send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
        return;
    }

    let mut auth_conn = match lb.hub.authenticate(slot, user.pubkey.clone()) {
        Ok(conn) => conn,
        Err(AuthenticateError::MaxConnectionsReached | AuthenticateError::ShuttingDown) => {
            send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
            return;
        }
    };

    // Re-check pause after registration: the admin pause writes the switch first and calls
    // `hub.close_all` second, while this task registers in the hub first and reads the switch
    // second. Both orders on the hub mutex are therefore covered.
    if lb.switch.is_paused() {
        drop(auth_conn);
        send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
        return;
    }

    // Re-read the user together with their balance after registering in the hub.
    //
    // Why both orders with a concurrent admin block or removal are covered:
    // - An admin block/remove commits the `box_user` change in SQLite first and calls
    //   `hub.close_user` second (in the after-commit step).
    // - This task calls `hub.authenticate` first and reads `box_user` from SQLite second.
    // The two hub operations serialize on the hub's mutex:
    // 1. If `hub.authenticate` ran before `hub.close_user`, then `hub.close_user` finds this
    //    connection in the hub, removes it, and signals `close_rx` so the loop closes it.
    // 2. If `hub.close_user` ran before `hub.authenticate`, then by transitivity the SQLite
    //    commit strictly preceded this read, so this read sees the user gone or blocked and
    //    closes the connection immediately without sending `ready`.
    //
    // The read is by public key, not by the row id found before registration: the wallet
    // proved it holds this key, and the hub knows a connection by its key. If the account
    // was removed and registered again in between, this connection has already replaced the
    // new account's connection in the hub, so it must serve the new account (its alias and
    // balance) and not close.
    //
    // Reading the balance in the same post-registration call also ensures any payment credited
    // concurrently either appears in `ready` or is delivered right afterwards via `balance`.
    let recheck_pubkey = user.pubkey;
    let (user, balance_msat) = match state
        .db
        .call(move |conn| {
            let Some(current_user) = store::get_user_by_pubkey(conn, &recheck_pubkey)? else {
                return Ok(None);
            };
            if current_user.blocked {
                return Ok(None);
            }
            let bal = store::get_user_balance_msat(conn, current_user.id)?;
            Ok(Some((current_user, bal)))
        })
        .await
    {
        Ok(Some((current_user, bal))) => match u64::try_from(bal) {
            Ok(val) => (current_user, val),
            Err(_) => {
                log::error!(
                    "negative balance_msat={bal} for user_id={}",
                    current_user.id
                );
                drop(auth_conn);
                send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
                return;
            }
        },
        Ok(None) => {
            log::debug!(
                "closing Lightning Box connection for {}: user was blocked or removed during setup",
                auth_conn.pubkey()
            );
            drop(auth_conn);
            send_close_best_effort(&mut io, CLOSE_POLICY_VIOLATION, "", timings.write_timeout)
                .await;
            return;
        }
        Err(err) => {
            log::error!(
                "failed to re-check user and balance for WebSocket ready (pubkey={}): {err}",
                auth_conn.pubkey()
            );
            drop(auth_conn);
            send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
            return;
        }
    };

    let address = format!("{}@{}", user.alias, lb.domain);
    if send_server_message(
        &mut io,
        &ServerMessage::Ready {
            alias: user.alias,
            address,
            balance_msat,
        },
        timings.write_timeout,
    )
    .await
    .is_err()
    {
        return;
    }

    let mut ping_interval = tokio::time::interval_at(
        Instant::now() + timings.ping_interval,
        timings.ping_interval,
    );
    ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let idle_deadline = tokio::time::sleep(timings.idle_timeout);
    tokio::pin!(idle_deadline);

    // Authenticated read/write loop.
    loop {
        // As before authentication: one pong for the latest ping of a read, so at most one
        // write stands between two looks at the close signal.
        let mut pong_due: Option<Vec<u8>> = None;
        while leftover_start < leftover_end {
            match decoder.feed(&read_buf[leftover_start..leftover_end]) {
                Ok((consumed, Some(frame))) => {
                    leftover_start += consumed;
                    idle_deadline
                        .as_mut()
                        .reset(Instant::now() + timings.idle_timeout);
                    match frame {
                        ClientFrame::Text(text) => match parse_wallet_message(&text) {
                            Ok(wallet_msg) => match auth_conn.deliver_answer(wallet_msg) {
                                DeliverOutcome::Delivered => {}
                                DeliverOutcome::UnknownId { id } => {
                                    log::debug!(
                                        "dropping Lightning Box answer for unknown id {id} from {}",
                                        auth_conn.pubkey()
                                    );
                                }
                                DeliverOutcome::WrongKind { id } => {
                                    log::debug!(
                                        "dropping Lightning Box answer of wrong kind for id {id} from {}",
                                        auth_conn.pubkey()
                                    );
                                }
                                DeliverOutcome::DroppedStaleConnection => {
                                    send_close_best_effort(
                                        &mut io,
                                        CLOSE_GOING_AWAY,
                                        "",
                                        timings.write_timeout,
                                    )
                                    .await;
                                    return;
                                }
                            },
                            Err(err) => {
                                log::debug!(
                                    "closing Lightning Box connection for {}: invalid message: {err}",
                                    auth_conn.pubkey()
                                );
                                drop(auth_conn);
                                send_close_best_effort(
                                    &mut io,
                                    CLOSE_POLICY_VIOLATION,
                                    "",
                                    timings.write_timeout,
                                )
                                .await;
                                return;
                            }
                        },
                        ClientFrame::Ping(payload) => pong_due = Some(payload),
                        ClientFrame::Pong(_) => {}
                        ClientFrame::Close(_) => {
                            drop(auth_conn);
                            send_close_best_effort(
                                &mut io,
                                CLOSE_NORMAL,
                                "",
                                timings.write_timeout,
                            )
                            .await;
                            return;
                        }
                    }
                }
                Ok((consumed, None)) => {
                    leftover_start += consumed;
                }
                Err(err) => {
                    log::debug!(
                        "closing Lightning Box connection for {}: WebSocket error: {err}",
                        auth_conn.pubkey()
                    );
                    drop(auth_conn);
                    send_close_best_effort(&mut io, err.close_code(), "", timings.write_timeout)
                        .await;
                    return;
                }
            }
        }
        leftover_start = 0;
        leftover_end = 0;
        if let Some(payload) = pong_due
            && write_frame(&mut io, &ws::encode_pong(&payload), timings.write_timeout)
                .await
                .is_err()
        {
            return;
        }

        let (outbound_rx, close_rx) = auth_conn.channels_mut();
        enum LoopEvent {
            Closed(Result<CloseReason, tokio::sync::oneshot::error::RecvError>),
            Outbound(Option<ServerMessage>),
            PingTick,
            IdleTimeout,
            Read(std::io::Result<usize>),
        }

        let event = tokio::select! {
            biased;
            reason = close_rx => LoopEvent::Closed(reason),
            outbound = outbound_rx.recv() => LoopEvent::Outbound(outbound),
            _ = ping_interval.tick() => LoopEvent::PingTick,
            // Before the idle deadline: data that has arrived counts, also when the
            // deadline passed while a write was in progress.
            read_res = io.read(&mut read_buf) => LoopEvent::Read(read_res),
            _ = &mut idle_deadline => LoopEvent::IdleTimeout,
        };

        match event {
            LoopEvent::Closed(reason) => {
                let code = match reason {
                    Ok(CloseReason::Blocked | CloseReason::Removed) => CLOSE_POLICY_VIOLATION,
                    _ => CLOSE_GOING_AWAY,
                };
                drop(auth_conn);
                send_close_best_effort(&mut io, code, "", timings.write_timeout).await;
                return;
            }
            LoopEvent::Outbound(Some(msg)) => {
                if send_server_message(&mut io, &msg, timings.write_timeout)
                    .await
                    .is_err()
                {
                    return;
                }
            }
            LoopEvent::Outbound(None) => {
                drop(auth_conn);
                send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
                return;
            }
            LoopEvent::PingTick => {
                let ping = ws::encode_ping(&[]);
                if write_frame(&mut io, &ping, timings.write_timeout)
                    .await
                    .is_err()
                {
                    return;
                }
            }
            LoopEvent::IdleTimeout => {
                log::debug!(
                    "closing idle Lightning Box connection for {}",
                    auth_conn.pubkey()
                );
                drop(auth_conn);
                send_close_best_effort(&mut io, CLOSE_GOING_AWAY, "", timings.write_timeout).await;
                return;
            }
            LoopEvent::Read(Ok(0) | Err(_)) => return,
            LoopEvent::Read(Ok(n)) => {
                leftover_start = 0;
                leftover_end = n;
            }
        }
    }
}

/// Parsed query parameters for `GET /api/v1/box/pay/<pay id>/<mode>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PayQueryParams {
    pub(crate) amount_msat: u64,
    pub(crate) comment: Option<String>,
    pub(crate) payer_data: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayQueryError {
    MissingAmount,
    InvalidAmount,
    DuplicateKey,
    InvalidComment,
    InvalidPayerData,
}

impl PayQueryError {
    const fn reason(self) -> &'static str {
        match self {
            Self::MissingAmount | Self::InvalidAmount => "Invalid amount.",
            Self::DuplicateKey => "Duplicate query parameter.",
            Self::InvalidComment => "Invalid comment.",
            Self::InvalidPayerData => "Invalid payerdata.",
        }
    }
}

/// Strictly parses LNURL-pay callback query parameters:
/// - `amount`: required, ASCII digits only, no sign, no leading zero, `1..=2^53-1`.
/// - `comment`: optional, percent-decoded (`+` as space), valid UTF-8, at most 1,000 characters.
/// - `payerdata`: optional, percent-decoded (`+` as space), valid UTF-8, at most 2 KiB,
///   must parse as a JSON object.
/// - Unknown query keys are ignored; a repeated known key is an error.
pub(crate) fn parse_pay_query(query: Option<&str>) -> Result<PayQueryParams, PayQueryError> {
    let query = query.ok_or(PayQueryError::MissingAmount)?;
    if query.is_empty() {
        return Err(PayQueryError::MissingAmount);
    }

    let mut amount_msat: Option<u64> = None;
    let mut comment: Option<String> = None;
    let mut payer_data: Option<serde_json::Value> = None;

    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, raw_val) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        match key {
            "amount" => {
                if amount_msat.is_some() {
                    return Err(PayQueryError::DuplicateKey);
                }
                amount_msat = Some(parse_amount_msat(raw_val)?);
            }
            "comment" => {
                if comment.is_some() {
                    return Err(PayQueryError::DuplicateKey);
                }
                // 1,000 Unicode scalar values can occupy at most 4,000 UTF-8 bytes.
                let decoded = percent_decode_limited(raw_val, MAX_PAY_COMMENT_CHARS * 4)
                    .map_err(|()| PayQueryError::InvalidComment)?;
                if decoded.chars().count() > MAX_PAY_COMMENT_CHARS {
                    return Err(PayQueryError::InvalidComment);
                }
                comment = Some(decoded);
            }
            "payerdata" => {
                if payer_data.is_some() {
                    return Err(PayQueryError::DuplicateKey);
                }
                let decoded = percent_decode_limited(raw_val, MAX_PAY_PAYERDATA_BYTES)
                    .map_err(|()| PayQueryError::InvalidPayerData)?;
                let first = decoded
                    .bytes()
                    .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
                if first != Some(b'{') {
                    return Err(PayQueryError::InvalidPayerData);
                }
                let value: serde_json::Value =
                    serde_json::from_str(&decoded).map_err(|_| PayQueryError::InvalidPayerData)?;
                if !value.is_object() {
                    return Err(PayQueryError::InvalidPayerData);
                }
                payer_data = Some(value);
            }
            _ => {}
        }
    }

    let amount_msat = amount_msat.ok_or(PayQueryError::MissingAmount)?;
    Ok(PayQueryParams {
        amount_msat,
        comment,
        payer_data,
    })
}

fn parse_amount_msat(raw: &str) -> Result<u64, PayQueryError> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PayQueryError::InvalidAmount);
    }
    let val: u64 = raw.parse().map_err(|_| PayQueryError::InvalidAmount)?;
    if val == 0 || val > MAX_SAFE_INT {
        return Err(PayQueryError::InvalidAmount);
    }
    Ok(val)
}

fn percent_decode_limited(raw: &str, max_decoded_bytes: usize) -> Result<String, ()> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len().min(max_decoded_bytes));
    let mut i = 0;
    while i < bytes.len() {
        if out.len() >= max_decoded_bytes {
            return Err(());
        }
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(());
                }
                let hi = hex_nibble(bytes[i + 1]).ok_or(())?;
                let lo = hex_nibble(bytes[i + 2]).ok_or(())?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn forward_error_response(err: ForwardError) -> Response<Full<Bytes>> {
    match err {
        ForwardError::WalletOffline => lnurl_error_response("Wallet is offline."),
        ForwardError::TooManyPendingQuestions => {
            lnurl_error_response("Wallet is busy. Please try again shortly.")
        }
        ForwardError::WalletRefused(reason) => lnurl_error_response(&reason),
        ForwardError::Disconnected => lnurl_error_response("Wallet disconnected before answering."),
    }
}

/// Handles `GET /.well-known/lnurlp/<name>` (LNURL-pay step 1). Makes no lnd calls.
pub(crate) async fn handle_lnurl_pay_terms(state: &HttpState, name: &str) -> Response<Full<Bytes>> {
    let Some(lb) = &state.lightning_box else {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None);
    };

    if lb.switch.is_paused() {
        return lnurl_error_response("Lightning Box is currently paused.");
    }

    let lookup = if let Ok(alias) = Alias::parse(name) {
        UserLookup::Alias(alias)
    } else if hex::is_lower_hex(name, 66) {
        UserLookup::Pubkey(name.to_string())
    } else {
        return lnurl_error_response("This address is not available.");
    };

    let user = match state
        .db
        .call(move |conn| match lookup {
            UserLookup::Alias(alias) => Ok(store::get_user_by_alias(conn, &alias)?),
            UserLookup::Pubkey(pubkey) => Ok(store::get_user_by_pubkey(conn, &pubkey)?),
        })
        .await
    {
        Ok(Some(user)) if !user.blocked => user,
        Ok(_) => return lnurl_error_response("This address is not available."),
        Err(err) => {
            log::error!("failed to look up box_user for /.well-known/lnurlp: {err}");
            return lnurl_error_response("Service temporarily unavailable.");
        }
    };

    let address = format!("{}@{}", user.alias, lb.domain);
    let mut pending = match lb.hub.ask_pay_terms(&user.pubkey, address.clone()) {
        Ok(pending) => pending,
        Err(ForwardError::WalletOffline) => {
            if let Some(custodial) = &lb.custodial {
                return handle_custodial_pay_terms(state, custodial, &user, &address).await;
            }
            return forward_error_response(ForwardError::WalletOffline);
        }
        Err(err) => return forward_error_response(err),
    };

    let resp = match tokio::time::timeout(lb.timings.forward_timeout, pending.recv()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => return forward_error_response(err),
        Err(_) => {
            pending.cancel_on_timeout();
            return lnurl_error_response("Wallet did not respond in time.");
        }
    };

    let callback = format!(
        "{}/api/v1/box/pay/{}/wallet",
        state.expected_origin, user.pay_id
    );
    let comment_allowed = (resp.comment_allowed() > 0).then_some(resp.comment_allowed());

    lnurl_response(&LnurlPayTermsResponse {
        tag: "payRequest",
        callback,
        min_sendable: resp.min_sendable_msat(),
        max_sendable: resp.max_sendable_msat(),
        metadata: resp.metadata(),
        comment_allowed,
        payer_data: resp.payer_data(),
    })
}

async fn handle_custodial_pay_terms(
    state: &HttpState,
    custodial: &CustodialRuntime,
    user: &BoxUser,
    address: &str,
) -> Response<Full<Bytes>> {
    let user_id = user.id;
    let max_balance_msat = custodial.limits.max_balance_msat;
    let room_msat = match state
        .db
        .call(move |conn| {
            Ok(store::user_balance_room_msat(
                conn,
                user_id,
                max_balance_msat,
            )?)
        })
        .await
    {
        Ok(room) => room,
        Err(err) => {
            log::error!("failed to compute custodial balance room for user_id={user_id}: {err}");
            return lnurl_error_response("Service temporarily unavailable.");
        }
    };

    let max_sendable_msat = room_msat.min(custodial.max_payment_msat);
    if max_sendable_msat < MIN_CUSTODIAL_SENDABLE_MSAT {
        return lnurl_error_response("This address cannot receive custodial payments right now.");
    }
    let Ok(max_sendable_u64) = u64::try_from(max_sendable_msat) else {
        log::error!("invalid custodial max_sendable_msat={max_sendable_msat}");
        return lnurl_error_response("Service temporarily unavailable.");
    };
    let Ok(min_sendable_u64) = u64::try_from(MIN_CUSTODIAL_SENDABLE_MSAT) else {
        return lnurl_error_response("Service temporarily unavailable.");
    };

    let metadata = match custodial_metadata(address) {
        Ok(m) => m,
        Err(err) => {
            log::error!("failed to serialize custodial metadata: {err}");
            return lnurl_error_response("Service temporarily unavailable.");
        }
    };

    let callback = format!(
        "{}/api/v1/box/pay/{}/custodial",
        state.expected_origin, user.pay_id
    );

    lnurl_response(&LnurlPayTermsResponse {
        tag: "payRequest",
        callback,
        min_sendable: min_sendable_u64,
        max_sendable: max_sendable_u64,
        metadata: &metadata,
        comment_allowed: Some(MAX_CUSTODIAL_COMMENT_CHARS as u64),
        payer_data: None,
    })
}

enum UserLookup {
    Alias(Alias),
    Pubkey(String),
}

enum CustodialInsertResult {
    Paused,
    Unavailable,
    WalletOnline,
    Outcome(InsertPaymentOutcome),
}

/// What the last step of the custodial pay callback found after storing the invoice.
enum StoreInvoiceResult {
    Stored,
    NotUnpaid,
    Paused,
    Unavailable,
}

/// Handles `GET /api/v1/box/pay/<pay id>/<mode>` (LNURL-pay step 2).
pub(crate) async fn handle_lnurl_pay_callback(
    state: &HttpState,
    client_key: ClientKey,
    pay_id: &str,
    mode: PayMode,
    query: Option<&str>,
) -> Response<Full<Bytes>> {
    let Some(lb) = &state.lightning_box else {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None);
    };

    if lb.switch.is_paused() {
        return lnurl_error_response("Lightning Box is currently paused.");
    }

    if mode == PayMode::Custodial {
        return handle_custodial_pay_callback(state, lb, client_key, pay_id, query).await;
    }

    let params = match parse_pay_query(query) {
        Ok(p) => p,
        Err(err) => return lnurl_error_response(err.reason()),
    };

    let pay_id_owned = pay_id.to_string();
    let user = match state
        .db
        .call(move |conn| Ok(store::get_user_by_pay_id(conn, &pay_id_owned)?))
        .await
    {
        Ok(Some(user)) if !user.blocked => user,
        Ok(_) => return lnurl_error_response("This address is not available."),
        Err(err) => {
            log::error!("failed to look up box_user by pay_id: {err}");
            return lnurl_error_response("Service temporarily unavailable.");
        }
    };

    let address = format!("{}@{}", user.alias, lb.domain);
    let mut pending = match lb.hub.ask_invoice(
        &user.pubkey,
        address,
        params.amount_msat,
        params.comment,
        params.payer_data,
    ) {
        Ok(pending) => pending,
        Err(err) => return forward_error_response(err),
    };

    let resp = match tokio::time::timeout(lb.timings.forward_timeout, pending.recv()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => return forward_error_response(err),
        Err(_) => {
            pending.cancel_on_timeout();
            return lnurl_error_response("Wallet did not respond in time.");
        }
    };

    let success_action = resp.success_message().map(|msg| LnurlMessageSuccessAction {
        tag: "message",
        message: msg,
    });

    lnurl_response(&LnurlPayInvoiceResponse {
        pr: resp.payment_request(),
        routes: &[],
        success_action,
    })
}

async fn handle_custodial_pay_callback(
    state: &HttpState,
    lb: &LightningBoxRuntime,
    client_key: ClientKey,
    pay_id: &str,
    query: Option<&str>,
) -> Response<Full<Bytes>> {
    let Some(custodial) = &lb.custodial else {
        return lnurl_error_response("Custodial payments are not enabled.");
    };

    // Step 1a: dedicated per-IP custodial invoice rate limit.
    if let Err(exceeded) = custodial.invoice_limiter.check(client_key) {
        let mut resp = error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            "Too many custodial invoice requests. Try again later.",
            Some(exceeded.retry_after_secs),
        );
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return resp;
    }

    // Step 1b: validate query parameters (amount within bounds, comment <= 144 chars,
    // payerdata ignored).
    let params = match parse_pay_query(query) {
        Ok(p) => p,
        Err(err) => return lnurl_error_response(err.reason()),
    };
    // The custodial terms allow a shorter comment than the forwarding parser accepts, and
    // ask for no payer data: any that is sent is not used.
    if params.comment.as_ref().is_some_and(|comment| {
        comment.chars().count() > MAX_CUSTODIAL_COMMENT_CHARS || comment.contains('\0')
    }) {
        return lnurl_error_response(PayQueryError::InvalidComment.reason());
    }
    let Ok(amount_msat) = i64::try_from(params.amount_msat) else {
        return lnurl_error_response("Invalid amount.");
    };
    if amount_msat < MIN_CUSTODIAL_SENDABLE_MSAT || amount_msat > custodial.max_payment_msat {
        return lnurl_error_response("Amount is outside allowed limits.");
    }

    let pay_id_owned = pay_id.to_string();
    let user = match state
        .db
        .call(move |conn| Ok(store::get_user_by_pay_id(conn, &pay_id_owned)?))
        .await
    {
        Ok(Some(user)) if !user.blocked => user,
        Ok(_) => return lnurl_error_response("This address is not available."),
        Err(err) => {
            log::error!("failed to look up box_user by pay_id for custodial pay: {err}");
            return lnurl_error_response("Service temporarily unavailable.");
        }
    };

    if lb.hub.is_connected(&user.pubkey) {
        return lnurl_error_response("Wallet is now online. Please start the payment again.");
    }

    // Step 2: make preimage and hash; insert unpaid row with all three limits checked in
    // one IMMEDIATE transaction before calling lnd.
    let preimage = match Preimage::generate() {
        Ok(p) => p,
        Err(err) => {
            log::error!("failed to generate custodial payment preimage: {err}");
            return lnurl_error_response("Service temporarily unavailable.");
        }
    };
    let payment_hash = preimage.payment_hash_hex();
    let Ok(expiry_i64) = i64::try_from(custodial.invoice_expiry_secs) else {
        return lnurl_error_response("Service temporarily unavailable.");
    };
    let user_id = user.id;
    let comment = params.comment;
    let limits = custodial.limits;
    let switch = lb.switch.clone();
    let hub = lb.hub.clone();
    let wake = Arc::clone(&lb.custodial_wake);
    let pubkey_check = user.pubkey.clone();
    let payment = match state
        .db
        .call(move |conn| {
            if switch.is_paused() {
                return Ok(CustodialInsertResult::Paused);
            }
            if hub.is_connected(&pubkey_check) {
                return Ok(CustodialInsertResult::WalletOnline);
            }
            if store::get_user_by_id(conn, user_id)?.is_none_or(|u| u.blocked) {
                return Ok(CustodialInsertResult::Unavailable);
            }
            // The clock is read here and not before this job was queued, so that the
            // expiry counts from the moment the row exists.
            let created_at = time::unix_now_secs();
            let new_payment = NewBoxPayment {
                user_id,
                payment_hash,
                amount_msat,
                comment,
                expires_at: created_at.saturating_add(expiry_i64),
                created_at,
            };
            let outcome = store::insert_payment(conn, &new_payment, limits)?;
            // Woken here, where the row was stored, and not by the handler: this job runs
            // to its end even if the payer has gone and the handler is dropped, and a row
            // nobody watches would keep its place under the user's limit.
            if matches!(outcome, InsertPaymentOutcome::Inserted(_)) {
                wake.notify_one();
            }
            Ok(CustodialInsertResult::Outcome(outcome))
        })
        .await
    {
        Ok(CustodialInsertResult::Paused) => {
            return lnurl_error_response("Lightning Box is currently paused.");
        }
        Ok(CustodialInsertResult::Unavailable) => {
            return lnurl_error_response("This address is not available.");
        }
        Ok(CustodialInsertResult::WalletOnline) => {
            return lnurl_error_response("Wallet is now online. Please start the payment again.");
        }
        Ok(CustodialInsertResult::Outcome(InsertPaymentOutcome::TooManyUnpaid)) => {
            return lnurl_error_response(
                "Too many unpaid invoices for this address. Try again later.",
            );
        }
        Ok(CustodialInsertResult::Outcome(InsertPaymentOutcome::UserBalanceLimitExceeded)) => {
            return lnurl_error_response("Amount exceeds this address's balance limit.");
        }
        Ok(CustodialInsertResult::Outcome(InsertPaymentOutcome::TotalBalanceLimitExceeded)) => {
            return lnurl_error_response("Custodial balance limit reached. Try again later.");
        }
        Ok(CustodialInsertResult::Outcome(InsertPaymentOutcome::Inserted(payment))) => payment,
        Err(err) => {
            log::error!(
                "failed to insert custodial box_payment for user_id={}: {err}",
                user.id
            );
            return lnurl_error_response("Service temporarily unavailable.");
        }
    };

    // Step 3: call lnd `AddInvoice` with the preimage, amount, metadata description hash,
    // expiry, and memo naming the user's public key.
    let address = format!("{}@{}", user.alias, lb.domain);
    let metadata = match custodial_metadata(&address) {
        Ok(m) => m,
        Err(err) => {
            log::error!(
                "box_payment_id={} payment_hash={} failed to serialize metadata: {err}",
                payment.id,
                payment.payment_hash
            );
            return lnurl_error_response("Service temporarily unavailable.");
        }
    };
    let description_hash = openssl::sha::sha256(metadata.as_bytes());
    let memo = format!("lightning-box {}", user.pubkey);

    let added = match state
        .lnd
        .add_invoice(AddInvoiceParams {
            preimage,
            value_msat: amount_msat,
            description_hash,
            expiry_secs: expiry_i64,
            memo,
        })
        .await
    {
        Ok(added) => added,
        Err(err) => {
            log::warn!(
                "box_payment_id={} payment_hash={} AddInvoice failed: {err}",
                payment.id,
                payment.payment_hash
            );
            return lnurl_error_response("Unable to create invoice right now.");
        }
    };

    // Step 4: store payment_request and lnd_add_index on the row and return the invoice.
    // The worker meets the row at its next pass, within its poll interval; nobody can pay
    // the invoice before this function has returned it.
    //
    // The invoice is stored whatever else is found, so that the worker watches the row and
    // deletes it once it has expired. But `AddInvoice` took time: if Lightning Box was
    // paused or the user was blocked meanwhile, the invoice is not handed out. This job and
    // an admin's pause or block run one after the other on the database connection, so an
    // invoice is only ever returned if it was stored before the pause or block took effect.
    let payment_id = payment.id;
    let pr_to_store = added.payment_request.clone();
    let add_index = added.add_index;
    let switch = lb.switch.clone();
    let stored = match state
        .db
        .call(move |conn| {
            let stored = store::set_payment_invoice(
                conn,
                payment_id,
                &pr_to_store,
                add_index,
                time::unix_now_secs(),
            )?;
            if !stored {
                return Ok(StoreInvoiceResult::NotUnpaid);
            }
            if switch.is_paused() {
                return Ok(StoreInvoiceResult::Paused);
            }
            if store::get_user_by_id(conn, user_id)?.is_none_or(|u| u.blocked) {
                return Ok(StoreInvoiceResult::Unavailable);
            }
            Ok(StoreInvoiceResult::Stored)
        })
        .await
    {
        Ok(stored) => stored,
        Err(err) => {
            log::error!(
                "box_payment_id={} payment_hash={} failed to store payment_request: {err}",
                payment.id,
                payment.payment_hash
            );
            return lnurl_error_response("Unable to create invoice right now.");
        }
    };

    match stored {
        StoreInvoiceResult::Stored => {}
        StoreInvoiceResult::NotUnpaid => {
            log::warn!(
                "box_payment_id={} payment_hash={} row was no longer unpaid when storing invoice",
                payment.id,
                payment.payment_hash
            );
            return lnurl_error_response("Unable to create invoice right now.");
        }
        StoreInvoiceResult::Paused => {
            log::info!(
                "box_payment_id={} payment_hash={} invoice not handed out: Lightning Box was paused while it was made",
                payment.id,
                payment.payment_hash
            );
            return lnurl_error_response("Lightning Box is currently paused.");
        }
        StoreInvoiceResult::Unavailable => {
            log::info!(
                "box_payment_id={} payment_hash={} invoice not handed out: the user was blocked while it was made",
                payment.id,
                payment.payment_hash
            );
            return lnurl_error_response("This address is not available.");
        }
    }

    lnurl_response(&LnurlPayInvoiceResponse {
        pr: &added.payment_request,
        routes: &[],
        success_action: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_websocket_accept_key_matches_known_answer() {
        assert_eq!(
            compute_websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn pay_query_parser_rules() {
        // Basic amount + comment + payerdata + ignored unknown keys.
        let parsed = match parse_pay_query(Some(
            "amount=50000&comment=hello+world%21&payerdata=%7B%22name%22%3A%22Alice%22%7D&foo=1&foo=2",
        )) {
            Ok(p) => p,
            Err(err) => panic!("expected valid query, got {err:?}"),
        };
        assert_eq!(parsed.amount_msat, 50_000);
        assert_eq!(parsed.comment.as_deref(), Some("hello world!"));
        assert_eq!(
            parsed.payer_data,
            Some(serde_json::json!({ "name": "Alice" }))
        );

        // Max safe amount and 1,000 multi-byte UTF-8 comment chars succeed.
        let max_safe = MAX_SAFE_INT;
        let unicode_comment = "%C3%A9".repeat(MAX_PAY_COMMENT_CHARS); // 1000 x 'é' (2000 bytes)
        let ok_max = parse_pay_query(Some(&format!(
            "amount={max_safe}&comment={unicode_comment}"
        )));
        assert!(ok_max.is_ok());

        // Exact 2 KiB payerdata JSON object succeeds; 2 KiB + 1 byte fails.
        let overhead = r#"{"a":""}"#.len();
        let exact_pd = format!(
            "%7B%22a%22%3A%22{}%22%7D",
            "x".repeat(MAX_PAY_PAYERDATA_BYTES - overhead)
        );
        assert!(parse_pay_query(Some(&format!("amount=1&payerdata={exact_pd}"))).is_ok());
        let over_pd = format!(
            "%7B%22a%22%3A%22{}%22%7D",
            "x".repeat(MAX_PAY_PAYERDATA_BYTES - overhead + 1)
        );
        assert_eq!(
            parse_pay_query(Some(&format!("amount=1&payerdata={over_pd}"))),
            Err(PayQueryError::InvalidPayerData)
        );

        // Refused cases.
        let over_safe = MAX_SAFE_INT + 1;
        let over_comment = "a".repeat(MAX_PAY_COMMENT_CHARS + 1);
        let refused: &[(&str, Option<&str>, PayQueryError)] = &[
            ("missing query", None, PayQueryError::MissingAmount),
            ("empty query", Some(""), PayQueryError::MissingAmount),
            (
                "missing amount",
                Some("comment=hi"),
                PayQueryError::MissingAmount,
            ),
            (
                "zero amount",
                Some("amount=0"),
                PayQueryError::InvalidAmount,
            ),
            (
                "leading zero",
                Some("amount=01000"),
                PayQueryError::InvalidAmount,
            ),
            (
                "plus sign",
                Some("amount=+1000"),
                PayQueryError::InvalidAmount,
            ),
            (
                "minus sign",
                Some("amount=-1000"),
                PayQueryError::InvalidAmount,
            ),
            (
                "fractional amount",
                Some("amount=10.5"),
                PayQueryError::InvalidAmount,
            ),
            (
                "hex/alpha amount",
                Some("amount=10a"),
                PayQueryError::InvalidAmount,
            ),
            (
                "repeated amount",
                Some("amount=1&amount=2"),
                PayQueryError::DuplicateKey,
            ),
            (
                "repeated comment",
                Some("amount=1&comment=a&comment=b"),
                PayQueryError::DuplicateKey,
            ),
            (
                "repeated payerdata",
                Some("amount=1&payerdata=%7B%7D&payerdata=%7B%7D"),
                PayQueryError::DuplicateKey,
            ),
            (
                "truncated percent escape",
                Some("amount=1&comment=hi%2"),
                PayQueryError::InvalidComment,
            ),
            (
                "invalid hex in percent escape",
                Some("amount=1&comment=hi%ZZ"),
                PayQueryError::InvalidComment,
            ),
            (
                "invalid UTF-8 in comment",
                Some("amount=1&comment=%FF%FE"),
                PayQueryError::InvalidComment,
            ),
            (
                "payerdata is JSON array",
                Some("amount=1&payerdata=%5B1%2C2%5D"),
                PayQueryError::InvalidPayerData,
            ),
            (
                "payerdata is JSON string",
                Some("amount=1&payerdata=%22hello%22"),
                PayQueryError::InvalidPayerData,
            ),
            (
                "payerdata is malformed JSON",
                Some("amount=1&payerdata=%7Bbad"),
                PayQueryError::InvalidPayerData,
            ),
        ];
        for &(label, input, expected) in refused {
            assert_eq!(parse_pay_query(input), Err(expected), "case {label:?}");
        }
        assert_eq!(
            parse_pay_query(Some(&format!("amount={over_safe}"))),
            Err(PayQueryError::InvalidAmount)
        );
        assert_eq!(
            parse_pay_query(Some(&format!("amount=1&comment={over_comment}"))),
            Err(PayQueryError::InvalidComment)
        );
    }
}
