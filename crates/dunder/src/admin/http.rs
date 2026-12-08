use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{ALLOW, CACHE_CONTROL, COOKIE, HeaderValue, SET_COOKIE};
use hyper::{Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};

use crate::admin::auth::{
    ActingAdminError, CompleteLoginOutcome, CrossSiteError, FetchSiteDecision, LOGIN_NONCE_LEN,
    MAX_LOGIN_APPROVALS, RecordApprovalOutcome, build_clear_session_cookie_header,
    build_session_cookie_header, check_acting_admin, check_authenticated_fetch_site,
    check_same_origin, extract_session_cookie, hash_session_token, is_https_via_trusted_proxy,
    validate_action_note, validate_admin_name, validate_optional_action_note,
};
use crate::admin::box_http::{self, BoxAdminRoute, PATH_BOX_OVERVIEW, PATH_BOX_PREFIX};
use crate::channels::{
    AcknowledgeChannelCheckError, ChannelJudgement, MarkOpenedCheckError,
    SentAttemptsChannelFailure, SnapshotBaselineFailure, check_sent_attempts_against_channels,
    check_snapshot_against_attempt_baselines, deduplicate_snapshot_channels,
    is_valid_channel_point, judge_observed_channel, parse_attempt_baselines,
    validate_acknowledge_channel_on_snapshot, validate_mark_opened_on_snapshot,
};
use crate::db::{
    AcknowledgeChannelOutcome, AcknowledgedChannel, Admin, AdminAction, AdminChannelRequest,
    AdminDailyStats, AdminOverview, AdminRequestHtlc, AdminSession, AdminWriteOutcome,
    CancelSettlingOutcome, ChannelOpenAttempt, DEFAULT_DAILY_STATS_DAYS, DailyKindCounts,
    DailyStatsDay, DbError, InsertAdminOutcome, MAX_DAILY_STATS_DAYS, MarkAttemptOpenedOutcome,
    OpenAttemptCursor, OpenAttemptState, RefundRequestOutcome, RemoveAdminOutcome, RequestKind,
    RequestState, ReturnToSettledOutcome, SetChannelOpeningOutcome, acknowledge_channel_in_tx,
    cancel_settling_request_in_tx, insert_admin_in_tx, mark_attempt_opened_in_tx,
    refund_request_in_tx, remove_admin_in_tx, return_request_to_settled_in_tx,
    set_channel_opening_paused_in_tx,
};
use crate::http::{
    HttpState, error_response, internal_error_response, json_response, parse_json_object,
    read_request_body,
};
use crate::lnd::{
    ChannelInitiator, InvoiceLookup, LndInvoiceState, PendingChannelsSummary,
    PendingForceClosingChannelInfo, PendingOpenChannelInfo, WaitingCloseChannelInfo,
};
use crate::{hex, lnurl, random};

pub const ADMIN_API_PREFIX: &str = "/admin/api/";

const PATH_LOGIN_START: &str = "/admin/api/login/start";
const PATH_LOGIN: &str = "/admin/api/login";
const PATH_LOGIN_COMPLETE: &str = "/admin/api/login/complete";
const PATH_LOGOUT: &str = "/admin/api/logout";
const PATH_SESSION: &str = "/admin/api/session";
const PATH_OVERVIEW: &str = "/admin/api/overview";
const PATH_NODE: &str = "/admin/api/node";
const PATH_REQUESTS: &str = "/admin/api/requests";
const PATH_REQUESTS_PREFIX: &str = "/admin/api/requests/";
const PATH_OPEN_ATTEMPTS: &str = "/admin/api/open-attempts";
const PATH_OPEN_ATTEMPTS_PREFIX: &str = "/admin/api/open-attempts/";
const PATH_PENDING_CHANNELS: &str = "/admin/api/pending-channels";
const PATH_ADMINS: &str = "/admin/api/admins";
const PATH_ADMINS_PREFIX: &str = "/admin/api/admins/";
const PATH_ACTIONS: &str = "/admin/api/actions";
const PATH_STATS_DAILY: &str = "/admin/api/stats/daily";
const PATH_CHANNEL_OPENING: &str = "/admin/api/channel-opening";

pub const DEFAULT_PAGE_LIMIT: usize = 50;
pub const MAX_PAGE_LIMIT: usize = 100;
const MAX_REQUEST_DETAIL_HTLCS: usize = 500;
const MAX_REQUEST_DETAIL_ATTEMPTS: usize = 100;
const MAX_REQUEST_DETAIL_ACTIONS: usize = 100;
const MAX_ADMINS_LIST: usize = 1_000;

/// Short deadline for the admin `PendingChannels` RPC so a slow lnd degrades cleanly to
/// `200 OK` with `lndAvailable: false` even when `lnd.callTimeoutSecs` exceeds the HTTP
/// request timeout.
const ADMIN_PENDING_CHANNELS_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest the lnd reads for admin checks (refund, open-attempt inspection and resolution,
/// cancel-settling, Lightning Box withdrawal fail) may take. Below the HTTP request timeout,
/// so the admin gets an answer that says nothing was recorded.
pub(super) const ADMIN_LND_CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// Returns true for paths under `/admin/api/`.
pub fn is_admin_api_path(raw_path: &str) -> bool {
    raw_path.starts_with(ADMIN_API_PREFIX)
}

/// Attaches `Cache-Control: no-store` to every `/admin/api/` response.
pub fn with_no_store(mut resp: Response<Full<Bytes>>) -> Response<Full<Bytes>> {
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// Endpoints that work without a session: the login flow and logout.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PublicRoute {
    LoginStart,
    LoginCallback,
    LoginComplete,
    Logout,
}

/// Endpoints that need a logged-in admin. They are only reachable through
/// [`dispatch_authenticated`], which takes the session as an argument, so a route added
/// here cannot be served without one.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionRoute<'a> {
    Session,
    Overview,
    Node,
    RequestsList,
    RequestDetail(&'a str),
    RequestRefund(&'a str),
    RequestReturnToSettled(&'a str),
    RequestCancelSettling(&'a str),
    OpenAttemptsList,
    OpenAttemptDetail(&'a str),
    OpenAttemptAcknowledgeChannel(&'a str),
    OpenAttemptMarkOpened(&'a str),
    PendingChannels,
    ActionsList,
    StatsDaily,
    ChannelOpening,
    Admins,
    AdminDelete(&'a str),
    BoxOverview,
    Box(BoxAdminRoute<'a>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AdminRoute<'a> {
    Public(PublicRoute),
    Session(SessionRoute<'a>),
}

impl<'a> AdminRoute<'a> {
    fn match_exact(raw_path: &'a str) -> Option<Self> {
        let route = match raw_path {
            PATH_LOGIN_START => Self::Public(PublicRoute::LoginStart),
            PATH_LOGIN => Self::Public(PublicRoute::LoginCallback),
            PATH_LOGIN_COMPLETE => Self::Public(PublicRoute::LoginComplete),
            PATH_LOGOUT => Self::Public(PublicRoute::Logout),
            PATH_SESSION => Self::Session(SessionRoute::Session),
            PATH_OVERVIEW => Self::Session(SessionRoute::Overview),
            PATH_NODE => Self::Session(SessionRoute::Node),
            PATH_REQUESTS => Self::Session(SessionRoute::RequestsList),
            PATH_OPEN_ATTEMPTS => Self::Session(SessionRoute::OpenAttemptsList),
            PATH_PENDING_CHANNELS => Self::Session(SessionRoute::PendingChannels),
            PATH_ACTIONS => Self::Session(SessionRoute::ActionsList),
            PATH_STATS_DAILY => Self::Session(SessionRoute::StatsDaily),
            PATH_CHANNEL_OPENING => Self::Session(SessionRoute::ChannelOpening),
            PATH_ADMINS => Self::Session(SessionRoute::Admins),
            PATH_BOX_OVERVIEW => Self::Session(SessionRoute::BoxOverview),
            _ => {
                let one_segment =
                    |rest: &'a str| !rest.is_empty() && !rest.contains('/') && !rest.contains('%');
                if let Some(rest) = raw_path.strip_prefix(PATH_BOX_PREFIX) {
                    return BoxAdminRoute::match_suffix(rest)
                        .map(|r| Self::Session(SessionRoute::Box(r)));
                }
                if let Some(rest) = raw_path.strip_prefix(PATH_REQUESTS_PREFIX) {
                    if let Some((id, sub)) = rest.split_once('/') {
                        if !one_segment(id) {
                            return None;
                        }
                        return match sub {
                            "refund" => Some(Self::Session(SessionRoute::RequestRefund(id))),
                            "return-to-settled" => {
                                Some(Self::Session(SessionRoute::RequestReturnToSettled(id)))
                            }
                            "cancel-settling" => {
                                Some(Self::Session(SessionRoute::RequestCancelSettling(id)))
                            }
                            _ => None,
                        };
                    }
                    return one_segment(rest)
                        .then_some(Self::Session(SessionRoute::RequestDetail(rest)));
                }
                if let Some(rest) = raw_path.strip_prefix(PATH_OPEN_ATTEMPTS_PREFIX) {
                    if let Some((id, sub)) = rest.split_once('/') {
                        if !one_segment(id) {
                            return None;
                        }
                        return match sub {
                            "acknowledge-channel" => Some(Self::Session(
                                SessionRoute::OpenAttemptAcknowledgeChannel(id),
                            )),
                            "mark-opened" => {
                                Some(Self::Session(SessionRoute::OpenAttemptMarkOpened(id)))
                            }
                            _ => None,
                        };
                    }
                    return one_segment(rest)
                        .then_some(Self::Session(SessionRoute::OpenAttemptDetail(rest)));
                }
                if let Some(rest) = raw_path.strip_prefix(PATH_ADMINS_PREFIX) {
                    return one_segment(rest)
                        .then_some(Self::Session(SessionRoute::AdminDelete(rest)));
                }
                return None;
            }
        };
        Some(route)
    }

    fn allows(&self, method: &Method) -> bool {
        self.allow_header()
            .split(", ")
            .any(|allowed| allowed == method.as_str())
    }

    const fn allow_header(&self) -> &'static str {
        match self {
            Self::Public(
                PublicRoute::LoginStart | PublicRoute::LoginComplete | PublicRoute::Logout,
            )
            | Self::Session(
                SessionRoute::ChannelOpening
                | SessionRoute::RequestRefund(_)
                | SessionRoute::RequestReturnToSettled(_)
                | SessionRoute::RequestCancelSettling(_)
                | SessionRoute::OpenAttemptAcknowledgeChannel(_)
                | SessionRoute::OpenAttemptMarkOpened(_),
            ) => "POST",
            Self::Public(PublicRoute::LoginCallback)
            | Self::Session(
                SessionRoute::Session
                | SessionRoute::Overview
                | SessionRoute::Node
                | SessionRoute::RequestsList
                | SessionRoute::RequestDetail(_)
                | SessionRoute::OpenAttemptsList
                | SessionRoute::OpenAttemptDetail(_)
                | SessionRoute::PendingChannels
                | SessionRoute::ActionsList
                | SessionRoute::StatsDaily
                | SessionRoute::BoxOverview,
            ) => "GET",
            Self::Session(SessionRoute::Admins) => "GET, POST",
            Self::Session(SessionRoute::AdminDelete(_)) => "DELETE",
            Self::Session(SessionRoute::Box(r)) => r.allow_header(),
        }
    }
}

fn admin_api_disabled_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::FORBIDDEN,
        "ADMIN_API_DISABLED",
        "Admin API is disabled because publicDomain is not configured with https.",
        None,
    )
}

fn https_required_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::FORBIDDEN,
        "HTTPS_REQUIRED",
        "Admin API requires HTTPS via a trusted proxy.",
        None,
    )
}

fn check_admin_https(
    peer_ip: std::net::IpAddr,
    headers: &hyper::HeaderMap,
    trusted_proxies: &crate::client_ip::TrustedProxies,
) -> Result<(), Response<Full<Bytes>>> {
    if !is_https_via_trusted_proxy(peer_ip, headers, trusted_proxies) {
        return Err(https_required_response());
    }
    Ok(())
}

/// Authenticated admin identity plus the SHA-256 hash of the session cookie so write
/// handlers can re-verify the session inside the write's `BEGIN IMMEDIATE` transaction.
pub(super) struct AuthenticatedAdmin {
    pub(super) session: AdminSession,
    pub(super) token_hash: String,
}

/// Dispatches an `/admin/api/` request after the per-IP rate limit has already passed.
pub(crate) async fn dispatch_admin_request(
    state: &HttpState,
    peer_addr: SocketAddr,
    req: Request<Incoming>,
    raw_path: &str,
) -> Response<Full<Bytes>> {
    if !state.admin_api_enabled {
        return admin_api_disabled_response();
    }

    let Some(route) = AdminRoute::match_exact(raw_path) else {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None);
    };
    // When Lightning Box is off in config, only `/admin/api/box/overview` exists; every
    // other `/admin/api/box/` route answers 404 NOT_FOUND.
    if matches!(route, AdminRoute::Session(SessionRoute::Box(_))) && state.lightning_box.is_none() {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None);
    }

    if !route.allows(req.method()) {
        let mut resp = error_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "METHOD_NOT_ALLOWED",
            "Method not allowed.",
            None,
        );
        if let Ok(val) = HeaderValue::from_str(route.allow_header()) {
            resp.headers_mut().insert(ALLOW, val);
        }
        return resp;
    }

    if let Err(resp) = check_admin_https(peer_addr.ip(), req.headers(), &state.trusted_proxies) {
        return resp;
    }

    // Every non-GET admin endpoint must carry the exact configured Origin and JSON
    // Content-Type before anything touches pending logins, sessions, or the database.
    if *req.method() != Method::GET
        && let Err(err) = check_same_origin(req.headers(), &state.expected_origin)
    {
        return match err {
            CrossSiteError::BadOrigin => error_response(
                StatusCode::FORBIDDEN,
                "FORBIDDEN",
                "Origin not allowed.",
                None,
            ),
            CrossSiteError::BadContentType => error_response(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "UNSUPPORTED_MEDIA_TYPE",
                "Content-Type must be application/json.",
                None,
            ),
        };
    }

    match route {
        AdminRoute::Public(PublicRoute::LoginStart) => handle_login_start(state, req).await,
        AdminRoute::Public(PublicRoute::LoginCallback) => {
            handle_login_callback(state, req.uri().query()).await
        }
        AdminRoute::Public(PublicRoute::LoginComplete) => handle_login_complete(state, req).await,
        AdminRoute::Public(PublicRoute::Logout) => handle_logout(state, req).await,
        AdminRoute::Session(route) => {
            let refresh_last_seen =
                match check_authenticated_fetch_site(req.method(), req.headers()) {
                    FetchSiteDecision::AllowAndRefresh => true,
                    FetchSiteDecision::AllowWithoutRefresh => false,
                    FetchSiteDecision::Refuse => {
                        return error_response(
                            StatusCode::FORBIDDEN,
                            "FORBIDDEN",
                            "Cross-site request not allowed.",
                            None,
                        );
                    }
                };
            let auth = match require_admin_session_for_request(
                &state.db,
                req.method(),
                req.headers(),
                refresh_last_seen,
            )
            .await
            {
                Ok(a) => a,
                Err(resp) => return resp,
            };
            dispatch_authenticated(state, auth, route, req).await
        }
    }
}

/// Serves an endpoint for a logged-in admin.
async fn dispatch_authenticated(
    state: &HttpState,
    auth: AuthenticatedAdmin,
    route: SessionRoute<'_>,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let takes_query = match &route {
        SessionRoute::RequestsList
        | SessionRoute::OpenAttemptsList
        | SessionRoute::ActionsList
        | SessionRoute::StatsDaily => true,
        SessionRoute::Box(r) => r.takes_query(),
        _ => false,
    };
    if !takes_query && let Err(resp) = reject_unexpected_query(req.uri().query()) {
        return resp;
    }

    match route {
        SessionRoute::Session => handle_session(auth.session),
        SessionRoute::Overview => handle_overview(state).await,
        SessionRoute::Node => handle_node(state).await,
        SessionRoute::RequestsList => handle_list_requests(state, req.uri().query()).await,
        SessionRoute::RequestDetail(id_str) => handle_request_detail(state, id_str).await,
        SessionRoute::RequestRefund(id_str) => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_refund_request(state, &auth, id_str, &body).await
        }
        SessionRoute::RequestReturnToSettled(id_str) => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_return_to_settled(state, &auth, id_str, &body).await
        }
        SessionRoute::RequestCancelSettling(id_str) => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_cancel_settling_request(state, &auth, id_str, &body).await
        }
        SessionRoute::OpenAttemptsList => handle_list_open_attempts(state, req.uri().query()).await,
        SessionRoute::OpenAttemptDetail(id_str) => handle_open_attempt_detail(state, id_str).await,
        SessionRoute::OpenAttemptAcknowledgeChannel(id_str) => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_acknowledge_channel(state, &auth, id_str, &body).await
        }
        SessionRoute::OpenAttemptMarkOpened(id_str) => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_mark_attempt_opened(state, &auth, id_str, &body).await
        }
        SessionRoute::PendingChannels => handle_pending_channels(state).await,
        SessionRoute::ActionsList => handle_list_actions(state, req.uri().query()).await,
        SessionRoute::StatsDaily => handle_daily_stats(state, req.uri().query()).await,
        SessionRoute::ChannelOpening => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_set_channel_opening(state, &auth, &body).await
        }
        SessionRoute::Admins if *req.method() == Method::GET => handle_list_admins(state).await,
        SessionRoute::Admins => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_add_admin(state, &auth, &body).await
        }
        SessionRoute::AdminDelete(pubkey) => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            if let Err(resp) = parse_optional_empty_json(&body) {
                return resp;
            }
            handle_delete_admin(state, &auth, pubkey).await
        }
        SessionRoute::BoxOverview => box_http::handle_box_overview(state).await,
        SessionRoute::Box(box_route) => {
            let query = req.uri().query().map(str::to_string);
            let body = if *req.method() == Method::GET {
                None
            } else {
                match read_request_body(req).await {
                    Ok(b) => Some(b),
                    Err(resp) => return resp,
                }
            };
            box_http::dispatch_box_route(state, &auth, box_route, query.as_deref(), body.as_deref())
                .await
        }
    }
}

fn reject_unexpected_query(query: Option<&str>) -> Result<(), Response<Full<Bytes>>> {
    if query.is_some_and(|q| !q.is_empty()) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "This endpoint does not accept query parameters.",
            None,
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyObject {}

fn parse_optional_empty_json(body: &[u8]) -> Result<(), Response<Full<Bytes>>> {
    if body.is_empty() {
        return Ok(());
    }
    parse_json_object::<EmptyObject>(body).map_err(|()| {
        error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Request body must be an empty JSON object.",
            None,
        )
    })?;
    Ok(())
}

fn check_write_acting_admin(
    headers: &hyper::HeaderMap,
    session_pubkey: &str,
) -> Result<(), Response<Full<Bytes>>> {
    match check_acting_admin(headers, session_pubkey) {
        Ok(()) => Ok(()),
        Err(ActingAdminError::Required) => Err(error_response(
            StatusCode::BAD_REQUEST,
            "ACTING_ADMIN_REQUIRED",
            "Header Dunder-Acting-Admin must be present once with 66 lower-case hexadecimal characters.",
            None,
        )),
        Err(ActingAdminError::Mismatch) => Err(error_response(
            StatusCode::CONFLICT,
            "ACTING_ADMIN_MISMATCH",
            "Acting admin does not match the authenticated session.",
            None,
        )),
    }
}

/// Authenticates the session cookie and, for authenticated admin writes (any non-`GET`
/// session route), verifies that `Dunder-Acting-Admin` matches the session's admin before
/// refreshing `last_seen_at` or reading/acting on the request body.
///
/// The session is checked first (without refreshing on writes) so an unauthenticated client
/// still receives `401`, and a write refused with `ACTING_ADMIN_REQUIRED` or
/// `ACTING_ADMIN_MISMATCH` writes nothing to SQLite (`last_seen_at` included).
/// Comparing once against `session.pubkey` is enough because a session row's `pubkey`
/// never changes after creation (and admin deletion cascades to delete the session, which
/// `with_authenticated_admin_tx` re-verifies inside the write transaction).
async fn require_admin_session_for_request(
    db: &crate::db::Db,
    method: &Method,
    headers: &hyper::HeaderMap,
    refresh_last_seen: bool,
) -> Result<AuthenticatedAdmin, Response<Full<Bytes>>> {
    let cookie_values = headers.get_all(COOKIE).iter().map(HeaderValue::as_bytes);
    let Some(token_hex) = extract_session_cookie(cookie_values) else {
        return Err(unauthorized_response());
    };
    let token_hash = hash_session_token(token_hex);
    let is_write = *method != Method::GET;
    let initial_refresh = !is_write && refresh_last_seen;
    let mut session = match db
        .authenticate_admin_session(token_hash.clone(), initial_refresh)
        .await
    {
        Ok(Some(session)) => session,
        Ok(None) => return Err(unauthorized_response()),
        Err(err) => {
            log::error!("failed to authenticate admin session: {err}");
            return Err(internal_error_response());
        }
    };
    if is_write {
        check_write_acting_admin(headers, &session.pubkey)?;
        if refresh_last_seen {
            session = match db
                .authenticate_admin_session(token_hash.clone(), true)
                .await
            {
                Ok(Some(refreshed)) => refreshed,
                Ok(None) => return Err(unauthorized_response()),
                Err(err) => {
                    log::error!("failed to refresh admin session: {err}");
                    return Err(internal_error_response());
                }
            };
        }
    }
    Ok(AuthenticatedAdmin {
        session,
        token_hash,
    })
}

pub(super) fn unauthorized_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::UNAUTHORIZED,
        "UNAUTHORIZED",
        "Authentication required.",
        None,
    )
}

#[derive(Serialize)]
struct Lud04OkResponse {
    status: &'static str,
}

#[derive(Serialize)]
struct Lud04ErrorResponse<'a> {
    status: &'static str,
    reason: &'a str,
}

/// Single LUD-04 refusal reason returned for every client-side callback failure other than
/// a valid signature from a key that is not a configured admin.
const LUD04_REFUSAL_REASON: &str = "Invalid LNURL-auth request.";

fn lud04_error(status: StatusCode, reason: &str) -> Response<Full<Bytes>> {
    json_response(
        status,
        &Lud04ErrorResponse {
            status: "ERROR",
            reason,
        },
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LoginStartResponse {
    status: &'static str,
    lnurl: String,
    k1: String,
    token: String,
    expires_in_secs: u64,
}

async fn handle_login_start(state: &HttpState, req: Request<Incoming>) -> Response<Full<Bytes>> {
    if let Err(resp) = reject_unexpected_query(req.uri().query()) {
        return resp;
    }
    let body = match read_request_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(resp) = parse_optional_empty_json(&body) {
        return resp;
    }

    let nonce = match random::random_bytes::<LOGIN_NONCE_LEN>() {
        Ok(bytes) => bytes,
        Err(err) => {
            log::error!("failed to generate random LNURL-auth nonce: {err}");
            return internal_error_response();
        }
    };
    let challenge = match state.login_approvals.start_challenge(&nonce) {
        Ok(c) => c,
        Err(err) => {
            log::error!("failed to derive LNURL-auth challenge: {err}");
            return internal_error_response();
        }
    };
    let k1 = hex::encode(&challenge.k1);
    let token = hex::encode(&challenge.token);

    let callback_url = format!(
        "{}/admin/api/login?tag=login&k1={k1}&action=login",
        state.expected_origin
    );
    let lnurl_encoded = match lnurl::encode_lnurl(&callback_url) {
        Ok(encoded) => encoded,
        Err(err) => {
            log::error!("failed to encode LNURL-auth callback URL: {err}");
            return internal_error_response();
        }
    };

    json_response(
        StatusCode::OK,
        &LoginStartResponse {
            status: "OK",
            lnurl: lnurl_encoded,
            k1,
            token,
            expires_in_secs: state.login_approvals.ttl_secs(),
        },
    )
}

struct ParsedLnurlCallback {
    k1_bytes: [u8; 32],
    key_hex: String,
    key_bytes: [u8; 33],
    sig_der: Vec<u8>,
}

fn parse_lnurl_callback_query(query: Option<&str>) -> Option<ParsedLnurlCallback> {
    let query = query?;
    if query.is_empty() {
        return None;
    }

    let mut tag: Option<&str> = None;
    let mut action: Option<&str> = None;
    let mut k1_raw: Option<&str> = None;
    let mut sig_raw: Option<&str> = None;
    let mut key_raw: Option<&str> = None;

    for pair in query.split('&') {
        let (name, value) = pair.split_once('=')?;
        if value.is_empty()
            || !value
                .bytes()
                .all(|b| (0x21..=0x7e).contains(&b) && b != b'%')
        {
            return None;
        }
        match name {
            "tag" => {
                if tag.replace(value).is_some() {
                    return None;
                }
            }
            "action" => {
                if action.replace(value).is_some() {
                    return None;
                }
            }
            "k1" => {
                if k1_raw.replace(value).is_some() {
                    return None;
                }
            }
            "sig" => {
                if sig_raw.replace(value).is_some() {
                    return None;
                }
            }
            "key" => {
                if key_raw.replace(value).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
    }

    if tag != Some("login") {
        return None;
    }
    if action.is_some_and(|a| a != "login") {
        return None;
    }

    let k1_raw = k1_raw?;
    let key_raw = key_raw?;
    let sig_raw = sig_raw?;

    if k1_raw.len() != 64
        || key_raw.len() != 66
        || sig_raw.len() < lnurl::MIN_DER_SIG_HEX_LEN
        || sig_raw.len() > lnurl::MAX_DER_SIG_HEX_LEN
        || !sig_raw.len().is_multiple_of(2)
    {
        return None;
    }

    let k1_bytes: [u8; 32] = hex::decode(k1_raw).ok()?.try_into().ok()?;
    let key_bytes: [u8; 33] = hex::decode(key_raw).ok()?.try_into().ok()?;
    let sig_der = hex::decode(sig_raw).ok()?;

    Some(ParsedLnurlCallback {
        k1_bytes,
        key_hex: key_raw.to_ascii_lowercase(),
        key_bytes,
        sig_der,
    })
}

async fn handle_login_callback(state: &HttpState, query: Option<&str>) -> Response<Full<Bytes>> {
    let Some(parsed) = parse_lnurl_callback_query(query) else {
        return lud04_error(StatusCode::BAD_REQUEST, LUD04_REFUSAL_REASON);
    };

    // A `k1` this process did not issue, or one that has expired, is refused before the
    // signature and the database are looked at: no approval could be completed for it,
    // and the wallet must not be told the login worked.
    match state.login_approvals.is_live_challenge(&parsed.k1_bytes) {
        Ok(true) => {}
        Ok(false) => return lud04_error(StatusCode::BAD_REQUEST, LUD04_REFUSAL_REASON),
        Err(err) => {
            log::error!("failed to check LNURL-auth challenge: {err}");
            return lud04_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.");
        }
    }

    if !lnurl::verify_lnurl_auth_signature(&parsed.k1_bytes, &parsed.key_bytes, &parsed.sig_der) {
        return lud04_error(StatusCode::BAD_REQUEST, LUD04_REFUSAL_REASON);
    }

    match state.db.is_admin(parsed.key_hex.clone()).await {
        Ok(true) => {}
        Ok(false) => {
            // Deliberate exception: log and return the caller's own verified key so an
            // operator knows which key to add as the first admin.
            log::info!(
                "admin LNURL-auth rejected: pubkey {} is not a configured admin",
                parsed.key_hex
            );
            let reason = format!("Public key {} is not an admin.", parsed.key_hex);
            return lud04_error(StatusCode::BAD_REQUEST, &reason);
        }
        Err(err) => {
            log::error!("failed to check admin pubkey during LNURL-auth callback: {err}");
            return lud04_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.");
        }
    }

    match state
        .login_approvals
        .record_approval(&parsed.k1_bytes, parsed.key_hex)
    {
        Ok(RecordApprovalOutcome::Recorded) => {
            json_response(StatusCode::OK, &Lud04OkResponse { status: "OK" })
        }
        Ok(RecordApprovalOutcome::CapacityReached) => {
            log::warn!(
                "admin LNURL-auth approval map is full (cap {MAX_LOGIN_APPROVALS}); refusing new approval"
            );
            lud04_error(StatusCode::BAD_REQUEST, LUD04_REFUSAL_REASON)
        }
        Ok(
            RecordApprovalOutcome::NotIssuedOrExpired
            | RecordApprovalOutcome::AlreadyUsedOrApproved,
        ) => lud04_error(StatusCode::BAD_REQUEST, LUD04_REFUSAL_REASON),
        Err(err) => {
            log::error!("failed to check LNURL-auth challenge: {err}");
            lud04_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.")
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LoginCompleteBody {
    token: String,
    k1: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LoginCompletePendingResponse {
    status: &'static str,
    state: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LoginCompleteAuthenticatedResponse {
    status: &'static str,
    state: &'static str,
    admin: AdminIdentityDto,
    created_at: i64,
    expires_at: i64,
    idle_expires_at: i64,
}

fn invalid_login_token_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::UNAUTHORIZED,
        "INVALID_LOGIN_TOKEN",
        "Login token is invalid or expired.",
        None,
    )
}

fn decode_32_byte_lower_hex(raw: &str) -> Option<[u8; 32]> {
    if !hex::is_lower_hex(raw, 64) {
        return None;
    }
    hex::decode(raw).ok()?.try_into().ok()
}

async fn handle_login_complete(state: &HttpState, req: Request<Incoming>) -> Response<Full<Bytes>> {
    if let Err(resp) = reject_unexpected_query(req.uri().query()) {
        return resp;
    }

    let body = match read_request_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let parsed: LoginCompleteBody = match parse_json_object(&body) {
        Ok(v) => v,
        Err(()) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Request body must be a JSON object with token and k1 fields.",
                None,
            );
        }
    };

    let (Some(token_bytes), Some(k1_bytes)) = (
        decode_32_byte_lower_hex(&parsed.token),
        decode_32_byte_lower_hex(&parsed.k1),
    ) else {
        return invalid_login_token_response();
    };

    let approved_pubkey = match state.login_approvals.complete(&token_bytes, &k1_bytes) {
        Ok(CompleteLoginOutcome::Pending) => {
            return json_response(
                StatusCode::OK,
                &LoginCompletePendingResponse {
                    status: "OK",
                    state: "pending",
                },
            );
        }
        Ok(CompleteLoginOutcome::InvalidOrExpired) => {
            return invalid_login_token_response();
        }
        Ok(CompleteLoginOutcome::Approved { pubkey }) => pubkey,
        Err(err) => {
            log::error!("failed to derive LNURL-auth challenge during login/complete: {err}");
            return internal_error_response();
        }
    };

    // Always mint a fresh 32-byte random session token; any cookie the browser already
    // sent is ignored.
    let session_token = match random::random_hex::<32>() {
        Ok(tok) => tok,
        Err(err) => {
            log::error!("failed to generate admin session token: {err}");
            return internal_error_response();
        }
    };
    let token_hash = hash_session_token(&session_token);

    let session = match state
        .db
        .create_admin_session(token_hash, approved_pubkey)
        .await
    {
        Ok(Some(session)) => session,
        Ok(None) => return unauthorized_response(),
        Err(err) => {
            log::error!("failed to create admin session: {err}");
            return internal_error_response();
        }
    };

    log::info!("admin logged in pubkey={}", session.pubkey);

    let idle_expires_at = session.idle_expires_at();
    let mut resp = json_response(
        StatusCode::OK,
        &LoginCompleteAuthenticatedResponse {
            status: "OK",
            state: "authenticated",
            admin: AdminIdentityDto {
                pubkey: session.pubkey,
                name: session.name,
            },
            created_at: session.created_at,
            expires_at: session.expires_at,
            idle_expires_at,
        },
    );
    if let Ok(cookie_val) = HeaderValue::from_str(&build_session_cookie_header(&session_token)) {
        resp.headers_mut().append(SET_COOKIE, cookie_val);
    }
    resp
}

async fn handle_logout(state: &HttpState, req: Request<Incoming>) -> Response<Full<Bytes>> {
    if let Err(resp) = reject_unexpected_query(req.uri().query()) {
        return resp;
    }

    let cookie_token = {
        let cookie_values = req
            .headers()
            .get_all(COOKIE)
            .iter()
            .map(HeaderValue::as_bytes);
        extract_session_cookie(cookie_values).map(str::to_string)
    };

    let body = match read_request_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(resp) = parse_optional_empty_json(&body) {
        return resp;
    }

    if let Some(token_hex) = cookie_token {
        let token_hash = hash_session_token(&token_hex);
        if let Err(err) = state.db.delete_admin_session(token_hash).await {
            log::error!("failed to delete admin session during logout: {err}");
            return internal_error_response();
        }
    }

    let mut resp = json_response(StatusCode::OK, &Lud04OkResponse { status: "OK" });
    resp.headers_mut().append(
        SET_COOKIE,
        HeaderValue::from_static(build_clear_session_cookie_header()),
    );
    resp
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminIdentityDto {
    pubkey: String,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionResponse {
    status: &'static str,
    admin: AdminIdentityDto,
    created_at: i64,
    last_seen_at: i64,
    expires_at: i64,
    idle_expires_at: i64,
}

fn handle_session(session: AdminSession) -> Response<Full<Bytes>> {
    let idle_expires_at = session.idle_expires_at();
    json_response(
        StatusCode::OK,
        &SessionResponse {
            status: "OK",
            admin: AdminIdentityDto {
                pubkey: session.pubkey,
                name: session.name,
            },
            created_at: session.created_at,
            last_seen_at: session.last_seen_at,
            expires_at: session.expires_at,
            idle_expires_at,
        },
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestsByStateDto {
    registered: u64,
    settling: u64,
    settled: u64,
    opened: u64,
    cancelled: u64,
    review: u64,
    refunded: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OwedOverviewDto {
    count: u64,
    receive_push_sat: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OverviewResponse {
    status: &'static str,
    channel_opening_enabled: bool,
    channel_opening_config_enabled: bool,
    channel_opening_paused: bool,
    requests_by_state: RequestsByStateDto,
    owed: OwedOverviewDto,
    review_count: u64,
    unknown_open_attempt_count: u64,
}

async fn handle_overview(state: &HttpState) -> Response<Full<Bytes>> {
    let overview: AdminOverview = match state
        .admin_overview_cache
        .get_or_load((), || async {
            state.db.get_admin_overview().await.map_err(|err| {
                log::error!("failed to load admin overview: {err}");
            })
        })
        .await
    {
        Ok(o) => o,
        Err(()) => return internal_error_response(),
    };

    // Read the switch fields directly outside the 5-second counts cache so toggling
    // channel opening is visible immediately.
    let config_enabled = state.opening_switch.config_enabled();
    let paused = state.opening_switch.is_paused();
    let effective_enabled = config_enabled && !paused;

    json_response(
        StatusCode::OK,
        &OverviewResponse {
            status: "OK",
            channel_opening_enabled: effective_enabled,
            channel_opening_config_enabled: config_enabled,
            channel_opening_paused: paused,
            requests_by_state: RequestsByStateDto {
                registered: overview.registered,
                settling: overview.settling,
                settled: overview.settled,
                opened: overview.opened,
                cancelled: overview.cancelled,
                review: overview.review,
                refunded: overview.refunded,
            },
            owed: OwedOverviewDto {
                count: overview.settled,
                receive_push_sat: overview.owed_receive_push_sat,
            },
            review_count: overview.review,
            unknown_open_attempt_count: overview.unknown_open_attempt_count,
        },
    )
}

#[derive(Clone)]
pub(crate) struct AdminNodeSnapshot {
    pub(crate) identity_pubkey: String,
    pub(crate) alias: String,
    pub(crate) version: String,
    pub(crate) block_height: u32,
    pub(crate) synced_to_chain: bool,
    pub(crate) confirmed_balance_sat: u64,
    pub(crate) unconfirmed_balance_sat: u64,
    pub(crate) anchor_reserve_sat: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NodeOnChainBalanceDto {
    confirmed_sat: u64,
    unconfirmed_sat: u64,
    anchor_reserve_sat: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NodeResponse {
    status: &'static str,
    identity_pubkey: String,
    alias: String,
    version: String,
    block_height: u32,
    synced_to_chain: bool,
    on_chain_balance: NodeOnChainBalanceDto,
}

async fn handle_node(state: &HttpState) -> Response<Full<Bytes>> {
    let snapshot = match state
        .admin_node_cache
        .get_or_load((), || async {
            let work = async {
                let (info, balance) =
                    tokio::try_join!(state.lnd.get_info(), state.lnd.node_wallet_balance())?;
                Ok::<_, crate::lnd::LndError>(AdminNodeSnapshot {
                    identity_pubkey: info.identity_pubkey,
                    alias: info.alias,
                    version: info.version,
                    block_height: info.block_height,
                    synced_to_chain: info.synced_to_chain,
                    confirmed_balance_sat: balance.confirmed_balance_sat,
                    unconfirmed_balance_sat: balance.unconfirmed_balance_sat,
                    anchor_reserve_sat: balance.anchor_reserve_sat,
                })
            };
            match tokio::time::timeout(ADMIN_LND_CHECK_TIMEOUT, work).await {
                Ok(Ok(snap)) => Ok(snap),
                Ok(Err(err)) => {
                    log::warn!("GET /admin/api/node lnd query failed: {err}");
                    Err(())
                }
                Err(_) => {
                    log::warn!(
                        "GET /admin/api/node lnd query timed out after {}s",
                        ADMIN_LND_CHECK_TIMEOUT.as_secs()
                    );
                    Err(())
                }
            }
        })
        .await
    {
        Ok(s) => s,
        Err(()) => {
            return lnd_unavailable_response("Unable to query node status from lnd.");
        }
    };

    json_response(
        StatusCode::OK,
        &NodeResponse {
            status: "OK",
            identity_pubkey: snapshot.identity_pubkey,
            alias: snapshot.alias,
            version: snapshot.version,
            block_height: snapshot.block_height,
            synced_to_chain: snapshot.synced_to_chain,
            on_chain_balance: NodeOnChainBalanceDto {
                confirmed_sat: snapshot.confirmed_balance_sat,
                unconfirmed_sat: snapshot.unconfirmed_balance_sat,
                anchor_reserve_sat: snapshot.anchor_reserve_sat,
            },
        },
    )
}

/// Admin view of a `channel_request` row. Never contains `preimage`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminRequestDto {
    id: i64,
    kind: &'static str,
    pubkey: String,
    payment_hash: String,
    invoice: Option<String>,
    lnd_add_index: Option<u64>,
    invoice_amount_msat: i64,
    fee_msat: i64,
    capacity_sat: i64,
    push_sat: i64,
    state: &'static str,
    amount_paid_msat: Option<i64>,
    channel_point: Option<String>,
    note: Option<String>,
    created_at: i64,
    expires_at: i64,
    updated_at: i64,
    settled_at: Option<i64>,
    opened_at: Option<i64>,
}

impl From<AdminChannelRequest> for AdminRequestDto {
    fn from(r: AdminChannelRequest) -> Self {
        Self {
            id: r.id,
            kind: r.kind.as_str(),
            pubkey: r.pubkey,
            payment_hash: r.payment_hash,
            invoice: r.invoice,
            lnd_add_index: r.lnd_add_index,
            invoice_amount_msat: r.invoice_amount_msat,
            fee_msat: r.fee_msat,
            capacity_sat: r.capacity_sat,
            push_sat: r.push_sat,
            state: r.state.as_str(),
            amount_paid_msat: r.amount_paid_msat,
            channel_point: r.channel_point,
            note: r.note,
            created_at: r.created_at,
            expires_at: r.expires_at,
            updated_at: r.updated_at,
            settled_at: r.settled_at,
            opened_at: r.opened_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminHtlcDto {
    /// Decimal string because lnd alias SCIDs exceed JS `Number.MAX_SAFE_INTEGER`.
    chan_id: String,
    htlc_index: String,
    amount_msat: i64,
    expiry_height: u32,
    resolution: &'static str,
    offchain: Option<bool>,
}

impl From<AdminRequestHtlc> for AdminHtlcDto {
    fn from(h: AdminRequestHtlc) -> Self {
        Self {
            chan_id: h.chan_id.to_string(),
            htlc_index: h.htlc_index.to_string(),
            amount_msat: h.amount_msat,
            expiry_height: h.expiry_height,
            resolution: h.resolution.as_str(),
            offchain: h.offchain,
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum BaselinePointsDto {
    Parsed(Vec<String>),
    Raw(String),
}

impl BaselinePointsDto {
    fn from_stored(raw: String) -> Self {
        match serde_json::from_str::<Vec<String>>(&raw) {
            Ok(list) => Self::Parsed(list),
            Err(_) => Self::Raw(raw),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminOpenAttemptDto {
    id: String,
    request_id: i64,
    pubkey: String,
    state: &'static str,
    capacity_sat: i64,
    push_sat: i64,
    zero_conf: bool,
    taproot: bool,
    baseline_open_channel_points: BaselinePointsDto,
    baseline_closed_channel_points: BaselinePointsDto,
    channel_point: Option<String>,
    failure_kind: Option<&'static str>,
    error: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl From<ChannelOpenAttempt> for AdminOpenAttemptDto {
    fn from(a: ChannelOpenAttempt) -> Self {
        Self {
            id: a.id,
            request_id: a.request_id,
            pubkey: a.pubkey,
            state: a.state.as_str(),
            capacity_sat: a.capacity_sat,
            push_sat: a.push_sat,
            zero_conf: a.zero_conf,
            taproot: a.taproot,
            baseline_open_channel_points: BaselinePointsDto::from_stored(
                a.baseline_open_channel_points,
            ),
            baseline_closed_channel_points: BaselinePointsDto::from_stored(
                a.baseline_closed_channel_points,
            ),
            channel_point: a.channel_point,
            failure_kind: a.failure_kind.map(|k| k.as_str()),
            error: a.error,
            created_at: a.created_at,
            updated_at: a.updated_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminActionDto {
    id: i64,
    admin_pubkey: String,
    admin_name: String,
    action: &'static str,
    request_id: Option<i64>,
    attempt_id: Option<String>,
    channel_point: Option<String>,
    amount_msat: Option<i64>,
    note: Option<String>,
    created_at: i64,
}

impl From<AdminAction> for AdminActionDto {
    fn from(a: AdminAction) -> Self {
        Self {
            id: a.id,
            admin_pubkey: a.admin_pubkey,
            admin_name: a.admin_name,
            action: a.action.as_str(),
            request_id: a.request_id,
            attempt_id: a.attempt_id,
            channel_point: a.channel_point,
            amount_msat: a.amount_msat,
            note: a.note,
            created_at: a.created_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestsListResponse {
    status: &'static str,
    requests: Vec<AdminRequestDto>,
    next_before_id: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestDetailResponse {
    status: &'static str,
    request: AdminRequestDto,
    received_msat: i64,
    htlcs: Vec<AdminHtlcDto>,
    htlcs_truncated: bool,
    open_attempts: Vec<AdminOpenAttemptDto>,
    open_attempts_truncated: bool,
    actions: Vec<AdminActionDto>,
    actions_truncated: bool,
}

struct RequestsQuery {
    state: Option<RequestState>,
    pubkey: Option<String>,
    before_id: Option<i64>,
    limit: usize,
}

fn parse_requests_query(query: Option<&str>) -> Option<RequestsQuery> {
    let mut state: Option<RequestState> = None;
    let mut pubkey: Option<String> = None;
    let mut before_id: Option<i64> = None;
    let mut limit: Option<usize> = None;

    if let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            let (name, value) = pair.split_once('=')?;
            if value.is_empty() {
                return None;
            }
            match name {
                "state" => {
                    if state.is_some() {
                        return None;
                    }
                    state = Some(RequestState::parse(value)?);
                }
                "pubkey" => {
                    if pubkey.is_some() || !hex::is_lower_hex(value, 66) {
                        return None;
                    }
                    pubkey = Some(value.to_string());
                }
                "beforeId" => {
                    if before_id.is_some() {
                        return None;
                    }
                    let parsed = parse_positive_i64(value)?;
                    before_id = Some(parsed);
                }
                "limit" => {
                    if limit.is_some() {
                        return None;
                    }
                    let parsed = parse_page_limit(value)?;
                    limit = Some(parsed);
                }
                _ => return None,
            }
        }
    }

    Some(RequestsQuery {
        state,
        pubkey,
        before_id,
        limit: limit.unwrap_or(DEFAULT_PAGE_LIMIT),
    })
}

async fn handle_list_requests(state: &HttpState, query: Option<&str>) -> Response<Full<Bytes>> {
    let Some(parsed) = parse_requests_query(query) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Invalid query parameters for requests list.",
            None,
        );
    };

    let page = match state
        .db
        .list_admin_requests(parsed.state, parsed.pubkey, parsed.before_id, parsed.limit)
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::error!("failed to list admin requests: {err}");
            return internal_error_response();
        }
    };

    json_response(
        StatusCode::OK,
        &RequestsListResponse {
            status: "OK",
            requests: page
                .requests
                .into_iter()
                .map(AdminRequestDto::from)
                .collect(),
            next_before_id: page.next_before_id,
        },
    )
}

async fn handle_request_detail(state: &HttpState, id_str: &str) -> Response<Full<Bytes>> {
    let Some(request_id) = parse_positive_i64(id_str) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Request id must be a positive integer.",
            None,
        );
    };

    let detail = match state
        .db
        .get_admin_request_detail(
            request_id,
            MAX_REQUEST_DETAIL_HTLCS,
            MAX_REQUEST_DETAIL_ATTEMPTS,
            MAX_REQUEST_DETAIL_ACTIONS,
        )
        .await
    {
        Ok(Some(d)) => d,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "Request not found.",
                None,
            );
        }
        Err(err) => {
            log::error!("failed to load admin request detail id={request_id}: {err}");
            return internal_error_response();
        }
    };

    json_response(
        StatusCode::OK,
        &RequestDetailResponse {
            status: "OK",
            request: AdminRequestDto::from(detail.request),
            received_msat: detail.received_msat,
            htlcs: detail.htlcs.into_iter().map(AdminHtlcDto::from).collect(),
            htlcs_truncated: detail.htlcs_truncated,
            open_attempts: detail
                .open_attempts
                .into_iter()
                .map(AdminOpenAttemptDto::from)
                .collect(),
            open_attempts_truncated: detail.open_attempts_truncated,
            actions: detail
                .actions
                .into_iter()
                .map(AdminActionDto::from)
                .collect(),
            actions_truncated: detail.actions_truncated,
        },
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenAttemptsListResponse {
    status: &'static str,
    open_attempts: Vec<AdminOpenAttemptDto>,
    next_cursor: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AcknowledgedChannelDto {
    channel_point: String,
    admin_pubkey: String,
    admin_name: String,
    note: String,
    created_at: i64,
}

impl From<AcknowledgedChannel> for AcknowledgedChannelDto {
    fn from(a: AcknowledgedChannel) -> Self {
        Self {
            channel_point: a.channel_point,
            admin_pubkey: a.admin_pubkey,
            admin_name: a.admin_name,
            note: a.note,
            created_at: a.created_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ObservedChannelJudgementDto {
    channel_point: Option<String>,
    list: &'static str,
    capacity_sat: i64,
    initiator: &'static str,
    judgement: &'static str,
    other_attempt_id: Option<String>,
    recorded_request_id: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChannelListVerdictDto {
    status: &'static str,
    channel_point: Option<String>,
    reason: Option<String>,
}

impl ChannelListVerdictDto {
    fn from_check_result(result: Result<(), SnapshotBaselineFailure>) -> Self {
        match result {
            Ok(()) => Self {
                status: "clean",
                channel_point: None,
                reason: None,
            },
            Err(SnapshotBaselineFailure::MatchingMemo {
                channel_point,
                in_closing: false,
            }) => {
                let reason = match channel_point.as_deref() {
                    Some(cp) => format!("Open or pending-open channel {cp} carries this attempt's memo."),
                    None => "An open or pending-open channel without a channel point carries this attempt's memo.".to_string(),
                };
                Self {
                    status: "matchingMemo",
                    channel_point,
                    reason: Some(reason),
                }
            }
            Err(SnapshotBaselineFailure::MatchingMemo {
                channel_point,
                in_closing: true,
            }) => {
                let reason = match channel_point.as_deref() {
                    Some(cp) => format!("Closing channel {cp} carries this attempt's memo."),
                    None => {
                        "A closing channel without a channel point carries this attempt's memo."
                            .to_string()
                    }
                };
                Self {
                    status: "matchingMemoInClosingChannel",
                    channel_point,
                    reason: Some(reason),
                }
            }
            Err(SnapshotBaselineFailure::CorruptBaseline) => Self {
                status: "corruptBaseline",
                channel_point: None,
                reason: Some("Stored channel baselines could not be parsed.".to_string()),
            },
            Err(SnapshotBaselineFailure::UnidentifiedPeerChannel) => Self {
                status: "unidentifiedPeerChannel",
                channel_point: None,
                reason: Some(
                    "lnd reported a channel with this wallet without a channel point.".to_string(),
                ),
            },
            Err(SnapshotBaselineFailure::UnexpectedOpenChannel { channel_point }) => Self {
                status: "unexpectedOpenChannel",
                reason: Some(format!(
                    "Open or pending-open channel {channel_point} is not in the attempt's open baseline or acknowledged channels."
                )),
                channel_point: Some(channel_point),
            },
            Err(SnapshotBaselineFailure::UnexpectedClosedChannel { channel_point }) => Self {
                status: "unexpectedClosedChannel",
                reason: Some(format!(
                    "Closing or closed channel {channel_point} is not in the attempt's baselines or acknowledged channels."
                )),
                channel_point: Some(channel_point),
            },
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenAttemptDetailResponse {
    status: &'static str,
    open_attempt: AdminOpenAttemptDto,
    request_id: i64,
    request_state: &'static str,
    baselines_parse: bool,
    acknowledged_channels: Vec<AcknowledgedChannelDto>,
    lnd_available: bool,
    error: Option<&'static str>,
    verdict: Option<ChannelListVerdictDto>,
    channels: Vec<ObservedChannelJudgementDto>,
}

struct OpenAttemptsQuery {
    state: Option<OpenAttemptState>,
    cursor: Option<OpenAttemptCursor>,
    limit: usize,
}

fn parse_open_attempt_cursor(raw: &str) -> Option<OpenAttemptCursor> {
    let (ts_str, id_str) = raw.split_once(':')?;
    if ts_str.is_empty() || !hex::is_lower_hex(id_str, 32) {
        return None;
    }
    let bytes = ts_str.as_bytes();
    let digits_ok = if let Some(rest) = bytes.strip_prefix(b"-") {
        !rest.is_empty() && rest.iter().all(u8::is_ascii_digit)
    } else {
        bytes.iter().all(u8::is_ascii_digit)
    };
    if !digits_ok {
        return None;
    }
    let created_at: i64 = ts_str.parse().ok()?;
    Some(OpenAttemptCursor {
        created_at,
        id: id_str.to_string(),
    })
}

fn parse_open_attempts_query(query: Option<&str>) -> Option<OpenAttemptsQuery> {
    let mut state: Option<OpenAttemptState> = None;
    let mut cursor: Option<OpenAttemptCursor> = None;
    let mut limit: Option<usize> = None;

    if let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            let (name, value) = pair.split_once('=')?;
            if value.is_empty() {
                return None;
            }
            match name {
                "state" => {
                    if state.is_some() {
                        return None;
                    }
                    state = Some(OpenAttemptState::parse(value)?);
                }
                "cursor" => {
                    if cursor.is_some() {
                        return None;
                    }
                    cursor = Some(parse_open_attempt_cursor(value)?);
                }
                "limit" => {
                    if limit.is_some() {
                        return None;
                    }
                    limit = Some(parse_page_limit(value)?);
                }
                _ => return None,
            }
        }
    }

    Some(OpenAttemptsQuery {
        state,
        cursor,
        limit: limit.unwrap_or(DEFAULT_PAGE_LIMIT),
    })
}

async fn handle_list_open_attempts(
    state: &HttpState,
    query: Option<&str>,
) -> Response<Full<Bytes>> {
    let Some(parsed) = parse_open_attempts_query(query) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Invalid query parameters for open attempts list.",
            None,
        );
    };

    let page = match state
        .db
        .list_admin_open_attempts(parsed.state, parsed.cursor, parsed.limit)
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::error!("failed to list admin open attempts: {err}");
            return internal_error_response();
        }
    };

    let next_cursor = page
        .next_cursor
        .map(|cur| format!("{}:{}", cur.created_at, cur.id));

    json_response(
        StatusCode::OK,
        &OpenAttemptsListResponse {
            status: "OK",
            open_attempts: page
                .open_attempts
                .into_iter()
                .map(AdminOpenAttemptDto::from)
                .collect(),
            next_cursor,
        },
    )
}

async fn handle_open_attempt_detail(state: &HttpState, id_str: &str) -> Response<Full<Bytes>> {
    if !hex::is_lower_hex(id_str, 32) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Open attempt id must be 32 lowercase hexadecimal characters.",
            None,
        );
    }

    let ctx = match state.db.load_open_attempt_context(id_str.to_string()).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "Open attempt not found.",
                None,
            );
        }
        Err(err) => {
            log::error!("failed to load admin open attempt id={id_str}: {err}");
            return internal_error_response();
        }
    };

    let parsed_baselines = parse_attempt_baselines(
        &ctx.attempt.baseline_open_channel_points,
        &ctx.attempt.baseline_closed_channel_points,
    );
    let baselines_parse = parsed_baselines.is_some();
    let acknowledged_set: HashSet<String> = ctx
        .acknowledged_channels
        .iter()
        .map(|a| a.channel_point.clone())
        .collect();
    let acknowledged_dtos: Vec<AcknowledgedChannelDto> = ctx
        .acknowledged_channels
        .into_iter()
        .map(AcknowledgedChannelDto::from)
        .collect();

    let (lnd_available, error, verdict, channels) = match tokio::time::timeout(
        ADMIN_LND_CHECK_TIMEOUT,
        state.lnd.peer_channels_snapshot(&ctx.attempt.pubkey),
    )
    .await
    {
        Ok(Ok(snapshot)) => {
            let check = check_snapshot_against_attempt_baselines(
                &snapshot,
                &ctx.attempt.id,
                &ctx.attempt.baseline_open_channel_points,
                &ctx.attempt.baseline_closed_channel_points,
                &acknowledged_set,
            );
            let verdict = ChannelListVerdictDto::from_check_result(check);
            let deduped = deduplicate_snapshot_channels(&snapshot);
            let points: Vec<String> = deduped
                .iter()
                .filter_map(|ch| ch.channel_point.clone())
                .collect();
            let recorded_elsewhere = match state
                .db
                .find_channel_points_recorded_elsewhere(
                    ctx.attempt.id.clone(),
                    ctx.attempt.request_id,
                    points,
                )
                .await
            {
                Ok(map) => map,
                Err(err) => {
                    log::error!(
                        "failed to look up recorded channel points for attempt_id={id_str}: {err}"
                    );
                    return internal_error_response();
                }
            };
            let channel_dtos = deduped
                .into_iter()
                .map(|ch| {
                    let judgement = judge_observed_channel(
                        &ch,
                        &ctx.attempt.id,
                        parsed_baselines.as_ref(),
                        &acknowledged_set,
                        &recorded_elsewhere,
                    );
                    let judgement_str = judgement.as_str();
                    let (other_attempt_id, recorded_request_id) = match judgement {
                        ChannelJudgement::OtherAttemptMemo { attempt_id } => {
                            (Some(attempt_id), None)
                        }
                        ChannelJudgement::RecordedElsewhere { request_id } => {
                            (None, Some(request_id))
                        }
                        _ => (None, None),
                    };
                    ObservedChannelJudgementDto {
                        channel_point: ch.channel_point,
                        list: ch.list.as_str(),
                        capacity_sat: ch.capacity_sat,
                        initiator: ch.initiator.as_str(),
                        judgement: judgement_str,
                        other_attempt_id,
                        recorded_request_id,
                    }
                })
                .collect();
            (true, None, Some(verdict), channel_dtos)
        }
        Ok(Err(err)) => {
            log::warn!(
                "GET /admin/api/open-attempts/{id_str} peer_channels_snapshot failed: {err}"
            );
            (
                false,
                Some("Unable to query wallet channels from lnd."),
                None,
                Vec::new(),
            )
        }
        Err(_) => {
            log::warn!("GET /admin/api/open-attempts/{id_str} peer_channels_snapshot timed out");
            (
                false,
                Some("Unable to query wallet channels from lnd."),
                None,
                Vec::new(),
            )
        }
    };

    let request_id = ctx.attempt.request_id;
    json_response(
        StatusCode::OK,
        &OpenAttemptDetailResponse {
            status: "OK",
            open_attempt: AdminOpenAttemptDto::from(ctx.attempt),
            request_id,
            request_state: ctx.request_state.as_str(),
            baselines_parse,
            acknowledged_channels: acknowledged_dtos,
            lnd_available,
            error,
            verdict,
            channels,
        },
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingOpenChannelDto {
    remote_node_pub: String,
    channel_point: String,
    capacity_sat: i64,
    local_balance_sat: i64,
    remote_balance_sat: i64,
    private: bool,
    memo: String,
    commit_fee_sat: i64,
    confirmations_until_active: u32,
    confirmation_height: u32,
    funding_expiry_blocks: i32,
}

impl From<PendingOpenChannelInfo> for PendingOpenChannelDto {
    fn from(c: PendingOpenChannelInfo) -> Self {
        Self {
            remote_node_pub: c.remote_node_pub,
            channel_point: c.channel_point,
            capacity_sat: c.capacity_sat,
            local_balance_sat: c.local_balance_sat,
            remote_balance_sat: c.remote_balance_sat,
            private: c.private,
            memo: c.memo,
            commit_fee_sat: c.commit_fee_sat,
            confirmations_until_active: c.confirmations_until_active,
            confirmation_height: c.confirmation_height,
            funding_expiry_blocks: c.funding_expiry_blocks,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WaitingCloseChannelDto {
    remote_node_pub: String,
    channel_point: String,
    capacity_sat: i64,
    local_balance_sat: i64,
    remote_balance_sat: i64,
    private: bool,
    memo: String,
    limbo_balance_sat: i64,
    closing_txid: String,
}

impl From<WaitingCloseChannelInfo> for WaitingCloseChannelDto {
    fn from(c: WaitingCloseChannelInfo) -> Self {
        Self {
            remote_node_pub: c.remote_node_pub,
            channel_point: c.channel_point,
            capacity_sat: c.capacity_sat,
            local_balance_sat: c.local_balance_sat,
            remote_balance_sat: c.remote_balance_sat,
            private: c.private,
            memo: c.memo,
            limbo_balance_sat: c.limbo_balance_sat,
            closing_txid: c.closing_txid,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingForceClosingChannelDto {
    remote_node_pub: String,
    channel_point: String,
    capacity_sat: i64,
    local_balance_sat: i64,
    remote_balance_sat: i64,
    private: bool,
    memo: String,
    limbo_balance_sat: i64,
    closing_txid: String,
    maturity_height: u32,
    blocks_til_maturity: i32,
    recovered_balance_sat: i64,
}

impl From<PendingForceClosingChannelInfo> for PendingForceClosingChannelDto {
    fn from(c: PendingForceClosingChannelInfo) -> Self {
        Self {
            remote_node_pub: c.remote_node_pub,
            channel_point: c.channel_point,
            capacity_sat: c.capacity_sat,
            local_balance_sat: c.local_balance_sat,
            remote_balance_sat: c.remote_balance_sat,
            private: c.private,
            memo: c.memo,
            limbo_balance_sat: c.limbo_balance_sat,
            closing_txid: c.closing_txid,
            maturity_height: c.maturity_height,
            blocks_til_maturity: c.blocks_til_maturity,
            recovered_balance_sat: c.recovered_balance_sat,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingChannelsResponse {
    status: &'static str,
    lnd_available: bool,
    error: Option<&'static str>,
    total_limbo_balance_sat: Option<i64>,
    pending_open_channels: Vec<PendingOpenChannelDto>,
    waiting_close_channels: Vec<WaitingCloseChannelDto>,
    pending_force_closing_channels: Vec<PendingForceClosingChannelDto>,
}

async fn handle_pending_channels(state: &HttpState) -> Response<Full<Bytes>> {
    match state
        .lnd
        .pending_channels_summary(ADMIN_PENDING_CHANNELS_TIMEOUT)
        .await
    {
        Ok(PendingChannelsSummary {
            total_limbo_balance_sat,
            pending_open_channels,
            waiting_close_channels,
            pending_force_closing_channels,
        }) => json_response(
            StatusCode::OK,
            &PendingChannelsResponse {
                status: "OK",
                lnd_available: true,
                error: None,
                total_limbo_balance_sat: Some(total_limbo_balance_sat),
                pending_open_channels: pending_open_channels
                    .into_iter()
                    .map(PendingOpenChannelDto::from)
                    .collect(),
                waiting_close_channels: waiting_close_channels
                    .into_iter()
                    .map(WaitingCloseChannelDto::from)
                    .collect(),
                pending_force_closing_channels: pending_force_closing_channels
                    .into_iter()
                    .map(PendingForceClosingChannelDto::from)
                    .collect(),
            },
        ),
        Err(err) => {
            log::warn!("GET /admin/api/pending-channels PendingChannels failed: {err}");
            json_response(
                StatusCode::OK,
                &PendingChannelsResponse {
                    status: "OK",
                    lnd_available: false,
                    error: Some("Unable to query pending channels from lnd."),
                    total_limbo_balance_sat: None,
                    pending_open_channels: Vec::new(),
                    waiting_close_channels: Vec::new(),
                    pending_force_closing_channels: Vec::new(),
                },
            )
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminDto {
    pubkey: String,
    name: String,
    created_at: i64,
}

impl From<Admin> for AdminDto {
    fn from(a: Admin) -> Self {
        Self {
            pubkey: a.pubkey,
            name: a.name,
            created_at: a.created_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminsListResponse {
    status: &'static str,
    admins: Vec<AdminDto>,
}

async fn handle_list_admins(state: &HttpState) -> Response<Full<Bytes>> {
    let admins = match state.db.list_admins(MAX_ADMINS_LIST).await {
        Ok(list) => list,
        Err(err) => {
            log::error!("failed to list admins: {err}");
            return internal_error_response();
        }
    };
    json_response(
        StatusCode::OK,
        &AdminsListResponse {
            status: "OK",
            admins: admins.into_iter().map(AdminDto::from).collect(),
        },
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AddAdminBody {
    pubkey: String,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AddAdminResponse {
    status: &'static str,
    admin: AdminDto,
}

async fn handle_add_admin(
    state: &HttpState,
    auth: &AuthenticatedAdmin,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let parsed: AddAdminBody = match parse_json_object(body) {
        Ok(v) => v,
        Err(()) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Request body must be a JSON object with pubkey and name.",
                None,
            );
        }
    };

    if !lnurl::is_valid_compressed_pubkey_hex(&parsed.pubkey) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Public key must be 66 lower-case hexadecimal characters representing a valid compressed secp256k1 key.",
            None,
        );
    }

    let Some(trimmed_name) = validate_admin_name(&parsed.name) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Admin name must be non-empty, at most 100 bytes, and contain no control characters.",
            None,
        );
    };

    let pubkey = parsed.pubkey.clone();
    let name = trimmed_name.to_string();
    match state
        .db
        .with_authenticated_admin_tx(auth.token_hash.clone(), move |tx, _, now| {
            insert_admin_in_tx(tx, &pubkey, &name, now)
        })
        .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(InsertAdminOutcome::Inserted(admin))) => {
            log::info!(
                "admin added pubkey={} name={:?} by={}",
                admin.pubkey,
                admin.name,
                auth.session.pubkey
            );
            json_response(
                StatusCode::OK,
                &AddAdminResponse {
                    status: "OK",
                    admin: AdminDto::from(admin),
                },
            )
        }
        Ok(AdminWriteOutcome::Done(InsertAdminOutcome::AlreadyExists)) => error_response(
            StatusCode::CONFLICT,
            "ADMIN_ALREADY_EXISTS",
            "An admin with this public key already exists.",
            None,
        ),
        Err(err) => {
            log::error!("failed to add admin pubkey={}: {err}", parsed.pubkey);
            internal_error_response()
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteAdminResponse {
    status: &'static str,
    pubkey: String,
}

async fn handle_delete_admin(
    state: &HttpState,
    auth: &AuthenticatedAdmin,
    target_pubkey: &str,
) -> Response<Full<Bytes>> {
    delete_admin_response(&state.db, auth, target_pubkey).await
}

async fn delete_admin_response(
    db: &crate::db::Db,
    auth: &AuthenticatedAdmin,
    target_pubkey: &str,
) -> Response<Full<Bytes>> {
    if !hex::is_lower_hex(target_pubkey, 66) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Public key must be 66 lower-case hexadecimal characters.",
            None,
        );
    }

    let target = target_pubkey.to_string();
    match db
        .with_authenticated_admin_tx(auth.token_hash.clone(), move |tx, _, _| {
            remove_admin_in_tx(tx, &target, true)
        })
        .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(RemoveAdminOutcome::Removed)) => {
            log::info!(
                "admin removed pubkey={} by={}",
                target_pubkey,
                auth.session.pubkey
            );
            // Do not send a clearing Set-Cookie on self-removal: the cookie belongs to the
            // browser, so a late answer could sign out a newer login in another tab. Deleting
            // the admin row already cascades to delete the session immediately.
            json_response(
                StatusCode::OK,
                &DeleteAdminResponse {
                    status: "OK",
                    pubkey: target_pubkey.to_string(),
                },
            )
        }
        Ok(AdminWriteOutcome::Done(RemoveAdminOutcome::NotFound)) => {
            error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Admin not found.", None)
        }
        Ok(AdminWriteOutcome::Done(RemoveAdminOutcome::LastAdmin)) => error_response(
            StatusCode::CONFLICT,
            "LAST_ADMIN",
            "Cannot remove the last admin.",
            None,
        ),
        Err(err) => {
            log::error!("failed to remove admin pubkey={target_pubkey}: {err}");
            internal_error_response()
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ActionsListResponse {
    status: &'static str,
    actions: Vec<AdminActionDto>,
    next_before_id: Option<i64>,
}

pub(super) struct ActionsQuery {
    pub(super) before_id: Option<i64>,
    pub(super) limit: usize,
}

pub(super) fn parse_actions_query(query: Option<&str>) -> Option<ActionsQuery> {
    let mut before_id: Option<i64> = None;
    let mut limit: Option<usize> = None;

    if let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            let (name, value) = pair.split_once('=')?;
            if value.is_empty() {
                return None;
            }
            match name {
                "beforeId" => {
                    if before_id.is_some() {
                        return None;
                    }
                    before_id = Some(parse_positive_i64(value)?);
                }
                "limit" => {
                    if limit.is_some() {
                        return None;
                    }
                    limit = Some(parse_page_limit(value)?);
                }
                _ => return None,
            }
        }
    }

    Some(ActionsQuery {
        before_id,
        limit: limit.unwrap_or(DEFAULT_PAGE_LIMIT),
    })
}

async fn handle_list_actions(state: &HttpState, query: Option<&str>) -> Response<Full<Bytes>> {
    let Some(parsed) = parse_actions_query(query) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Invalid query parameters for actions list.",
            None,
        );
    };

    let page = match state
        .db
        .list_admin_actions(parsed.before_id, parsed.limit)
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::error!("failed to list admin actions: {err}");
            return internal_error_response();
        }
    };

    json_response(
        StatusCode::OK,
        &ActionsListResponse {
            status: "OK",
            actions: page.actions.into_iter().map(AdminActionDto::from).collect(),
            next_before_id: page.next_before_id,
        },
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DailyKindCountsDto {
    receive: u64,
    purchase: u64,
}

impl From<DailyKindCounts> for DailyKindCountsDto {
    fn from(c: DailyKindCounts) -> Self {
        Self {
            receive: c.receive,
            purchase: c.purchase,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DailyStatsDayDto {
    day_start_unix: i64,
    requests_created: DailyKindCountsDto,
    channels_opened: DailyKindCountsDto,
}

impl From<DailyStatsDay> for DailyStatsDayDto {
    fn from(d: DailyStatsDay) -> Self {
        Self {
            day_start_unix: d.day_start_unix,
            requests_created: DailyKindCountsDto::from(d.requests_created),
            channels_opened: DailyKindCountsDto::from(d.channels_opened),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DailyStatsResponse {
    status: &'static str,
    days: u32,
    generated_at: i64,
    daily: Vec<DailyStatsDayDto>,
}

pub(super) fn parse_daily_stats_query(query: Option<&str>) -> Option<u32> {
    let mut days: Option<u32> = None;

    if let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            let (name, value) = pair.split_once('=')?;
            if value.is_empty() {
                return None;
            }
            match name {
                "days" => {
                    if days.is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    let parsed: u32 = value.parse().ok()?;
                    if !(1..=MAX_DAILY_STATS_DAYS).contains(&parsed) {
                        return None;
                    }
                    days = Some(parsed);
                }
                _ => return None,
            }
        }
    }

    Some(days.unwrap_or(DEFAULT_DAILY_STATS_DAYS))
}

async fn load_daily_stats(state: &HttpState, days: u32) -> Result<AdminDailyStats, ()> {
    state
        .admin_daily_stats_cache
        .get_or_load(days, || async {
            state.db.get_admin_daily_stats(days).await.map_err(|err| {
                log::error!("failed to load admin daily stats days={days}: {err}");
            })
        })
        .await
}

async fn handle_daily_stats(state: &HttpState, query: Option<&str>) -> Response<Full<Bytes>> {
    let Some(days) = parse_daily_stats_query(query) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Query parameter days must be an integer between 1 and 90.",
            None,
        );
    };

    let Ok(mut stats) = load_daily_stats(state, days).await else {
        return internal_error_response();
    };
    // An answer cached before the UTC day changed has no entry for the new day, and its last
    // entry is no longer the day in progress. Drop that entry (and only it: another caller
    // may already be reading the new day) and read again.
    let today = crate::time::unix_now_secs().div_euclid(crate::db::SECS_PER_DAY);
    let is_stale =
        |s: &AdminDailyStats| s.generated_at.div_euclid(crate::db::SECS_PER_DAY) != today;
    if is_stale(&stats) {
        state.admin_daily_stats_cache.evict_if(&days, is_stale);
        let Ok(fresh) = load_daily_stats(state, days).await else {
            return internal_error_response();
        };
        stats = fresh;
    }

    json_response(
        StatusCode::OK,
        &DailyStatsResponse {
            status: "OK",
            days: stats.days,
            generated_at: stats.generated_at,
            daily: stats
                .daily
                .into_iter()
                .map(DailyStatsDayDto::from)
                .collect(),
        },
    )
}

/// Side effects applied inside the database worker task immediately after an admin action
/// commits, so dropping the HTTP request cannot leave stale caches or un-woken workers.
#[derive(Debug, Clone, Copy, Default)]
struct AdminActionEffects {
    set_opening_paused: Option<bool>,
    invalidate_service_status: bool,
    invalidate_admin_overview: bool,
    wake_channel_worker: bool,
    wake_payment_worker: bool,
}

/// Shared handles needed to apply [`AdminActionEffects`] inside a `Db::call` closure.
struct AdminActionHandles {
    opening_switch: crate::ChannelOpeningSwitch,
    service_status_cache: crate::cache::SingleFlightCache<
        (),
        crate::http::ServiceStatusResponse,
        crate::http::ServiceStatusResponse,
    >,
    admin_overview_cache: crate::cache::SingleFlightCache<(), AdminOverview, ()>,
    channel_wake: Arc<tokio::sync::Notify>,
    payment_wake: Arc<tokio::sync::Notify>,
}

impl AdminActionHandles {
    fn from_state(state: &HttpState) -> Self {
        Self {
            opening_switch: state.opening_switch.clone(),
            service_status_cache: state.service_status_cache.clone(),
            admin_overview_cache: state.admin_overview_cache.clone(),
            channel_wake: Arc::clone(&state.channel_wake),
            payment_wake: Arc::clone(&state.payment_wake),
        }
    }

    fn apply(&self, effects: AdminActionEffects) {
        if let Some(paused) = effects.set_opening_paused {
            self.opening_switch.set_paused(paused);
        }
        if effects.invalidate_service_status {
            self.service_status_cache.invalidate();
        }
        if effects.invalidate_admin_overview {
            self.admin_overview_cache.invalidate();
        }
        if effects.wake_channel_worker {
            self.channel_wake.notify_one();
        }
        if effects.wake_payment_worker {
            self.payment_wake.notify_one();
        }
    }
}

/// Runs an authenticated admin action transaction and applies any post-commit side effects
/// (switch update, cache invalidations, worker wakes) inside the same blocking DB job so
/// that dropping the HTTP connection after dispatch cannot lose them.
async fn run_admin_action_with_handles<T, F, E>(
    db: &crate::db::Db,
    handles: AdminActionHandles,
    token_hash: String,
    write: F,
    after_commit: E,
) -> Result<AdminWriteOutcome<T>, DbError>
where
    T: Send + 'static,
    F: FnOnce(&rusqlite::Transaction<'_>, &AdminSession, i64) -> Result<T, DbError>
        + Send
        + 'static,
    E: FnOnce(&T) -> Option<AdminActionEffects> + Send + 'static,
{
    db.with_authenticated_admin_tx_and_after_commit(token_hash, write, move |done| {
        if let Some(effects) = after_commit(done) {
            handles.apply(effects);
        }
    })
    .await
}

async fn run_admin_action<T, F, E>(
    state: &HttpState,
    auth: &AuthenticatedAdmin,
    write: F,
    after_commit: E,
) -> Result<AdminWriteOutcome<T>, DbError>
where
    T: Send + 'static,
    F: FnOnce(&rusqlite::Transaction<'_>, &AdminSession, i64) -> Result<T, DbError>
        + Send
        + 'static,
    E: FnOnce(&T) -> Option<AdminActionEffects> + Send + 'static,
{
    run_admin_action_with_handles(
        &state.db,
        AdminActionHandles::from_state(state),
        auth.token_hash.clone(),
        write,
        after_commit,
    )
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetChannelOpeningBody {
    paused: bool,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChannelOpeningResponse {
    status: &'static str,
    channel_opening_enabled: bool,
    channel_opening_config_enabled: bool,
    channel_opening_paused: bool,
    changed: bool,
    action: Option<AdminActionDto>,
}

/// Changes the runtime pause flag for channel opening.
///
/// The settle gate is held across the commit (see
/// [`crate::ChannelOpeningSwitch::lock_settle_gate`]): the payment worker holds it while it
/// reads a preimage and begins its settle call, so no settle is begun once a pause has
/// committed. The worker does not hold it while the gRPC client connects or lnd answers,
/// so the wait here is short, and a call begun just before can still reach lnd afterwards. The guard moves into the database job, which keeps it until the write has
/// committed or been refused even if this request goes away meanwhile.
async fn set_channel_opening(
    db: &crate::db::Db,
    handles: AdminActionHandles,
    token_hash: String,
    admin_pubkey: String,
    paused: bool,
    note: Option<String>,
) -> Result<AdminWriteOutcome<SetChannelOpeningOutcome>, DbError> {
    let config_enabled = handles.opening_switch.config_enabled();
    let settle_gate = handles.opening_switch.lock_settle_gate().await;
    run_admin_action_with_handles(
        db,
        handles,
        token_hash,
        move |tx, session, now| {
            set_channel_opening_paused_in_tx(tx, session, paused, note.as_deref(), now)
        },
        move |outcome| {
            // Runs after the commit: from here the stored flag stops a settle by itself.
            drop(settle_gate);
            if !outcome.changed {
                return None;
            }
            let effective_enabled = config_enabled && !outcome.paused;
            log::info!(
                "channel opening {} by={} (config_enabled={} effective_enabled={})",
                if outcome.paused { "paused" } else { "resumed" },
                admin_pubkey,
                config_enabled,
                effective_enabled,
            );
            Some(AdminActionEffects {
                set_opening_paused: Some(outcome.paused),
                invalidate_service_status: true,
                invalidate_admin_overview: false,
                wake_channel_worker: !outcome.paused,
                wake_payment_worker: !outcome.paused,
            })
        },
    )
    .await
}

async fn handle_set_channel_opening(
    state: &HttpState,
    auth: &AuthenticatedAdmin,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let parsed: SetChannelOpeningBody = match parse_json_object(body) {
        Ok(v) => v,
        Err(()) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Request body must be a JSON object with a boolean paused field and optional note.",
                None,
            );
        }
    };

    let note = match validate_optional_action_note(parsed.note.as_deref()) {
        Ok(trimmed) => trimmed.map(str::to_string),
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Note must be at most 500 bytes and contain no control characters.",
                None,
            );
        }
    };

    let config_enabled = state.opening_switch.config_enabled();
    match set_channel_opening(
        &state.db,
        AdminActionHandles::from_state(state),
        auth.token_hash.clone(),
        auth.session.pubkey.clone(),
        parsed.paused,
        note,
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(outcome)) => {
            let effective_enabled = config_enabled && !outcome.paused;
            json_response(
                StatusCode::OK,
                &ChannelOpeningResponse {
                    status: "OK",
                    channel_opening_enabled: effective_enabled,
                    channel_opening_config_enabled: config_enabled,
                    channel_opening_paused: outcome.paused,
                    changed: outcome.changed,
                    action: outcome.action.map(AdminActionDto::from),
                },
            )
        }
        Err(err) => {
            log::error!("failed to update channel opening pause flag: {err}");
            internal_error_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ActionNoteBody {
    note: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RefundRequestBody {
    note: String,
    amount_msat: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RefundRequestResponse {
    status: &'static str,
    request: AdminRequestDto,
    received_msat: i64,
    action: AdminActionDto,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestActionResponse {
    status: &'static str,
    request: AdminRequestDto,
    action: AdminActionDto,
}

fn parse_request_id_param(id_str: &str) -> Result<i64, Response<Full<Bytes>>> {
    parse_positive_i64(id_str).ok_or_else(|| {
        error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Request id must be a positive integer.",
            None,
        )
    })
}

pub(super) fn parse_validated_action_note(note: &str) -> Result<String, Response<Full<Bytes>>> {
    validate_action_note(note)
        .map(str::to_string)
        .ok_or_else(|| {
            error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Note must be non-empty, at most 500 bytes, and contain no control characters.",
                None,
            )
        })
}

fn parse_request_action_inputs(
    id_str: &str,
    body: &[u8],
) -> Result<(i64, String), Response<Full<Bytes>>> {
    let request_id = parse_request_id_param(id_str)?;
    let parsed: ActionNoteBody = parse_json_object(body).map_err(|()| {
        error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Request body must be a JSON object with a required note field.",
            None,
        )
    })?;
    let note = parse_validated_action_note(&parsed.note)?;
    Ok((request_id, note))
}

fn parse_refund_inputs(
    id_str: &str,
    body: &[u8],
) -> Result<(i64, String, i64), Response<Full<Bytes>>> {
    let request_id = parse_request_id_param(id_str)?;
    let parsed: RefundRequestBody = parse_json_object(body).map_err(|()| {
        error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Request body must be a JSON object with required note and integer amountMsat fields.",
            None,
        )
    })?;
    if parsed.amount_msat < 0 {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "amountMsat must be a non-negative integer.",
            None,
        ));
    }
    let note = parse_validated_action_note(&parsed.note)?;
    Ok((request_id, note, parsed.amount_msat))
}

fn request_not_refundable_response(
    state: RequestState,
    kind: RequestKind,
) -> Response<Full<Bytes>> {
    let reason = format!("Request of kind {kind} in state {state} cannot be refunded.");
    error_response(
        StatusCode::CONFLICT,
        "REQUEST_NOT_REFUNDABLE",
        &reason,
        None,
    )
}

fn pending_payment_parts_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::CONFLICT,
        "PENDING_PAYMENT_PARTS",
        "Request still has pending payment parts.",
        None,
    )
}

fn lnd_unavailable_for_refund_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "LND_UNAVAILABLE",
        "lnd could not be asked whether a channel exists for this request. Nothing was recorded; try again.",
        None,
    )
}

async fn handle_refund_request(
    state: &HttpState,
    auth: &AuthenticatedAdmin,
    id_str: &str,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let (request_id, note, amount_msat) = match parse_refund_inputs(id_str, body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // A refund must never follow a channel. Before asking lnd, every attempt of the request
    // must already be `cancelled`; then for every attempt that was actually sent
    // (`failure_kind IS NOT NULL`), lnd's channel snapshot must match the attempt's baselines
    // and carry no attempt memo (same check as `decide_reconcile` conditions 3 to 5). Inside
    // the write transaction, the attempts must still be exactly those checked (all cancelled).
    let precheck = match state.db.load_refund_precheck(request_id).await {
        Ok(Some(precheck)) => precheck,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "Request not found.",
                None,
            );
        }
        Err(err) => {
            log::error!("failed to read request_id={request_id} before a refund: {err}");
            return internal_error_response();
        }
    };
    // Answered here as well as inside the write, in the same order, so that a request that
    // cannot be refunded anyway (one already refunded, for example) is told so, not what
    // lnd shows today.
    if !precheck
        .state
        .can_transition_to(RequestState::Refunded, precheck.kind)
    {
        return request_not_refundable_response(precheck.state, precheck.kind);
    }
    if precheck.has_pending_part {
        return pending_payment_parts_response();
    }
    if precheck
        .attempts
        .iter()
        .any(|attempt| attempt.state != OpenAttemptState::Cancelled)
    {
        return error_response(
            StatusCode::CONFLICT,
            "ACTIVE_OPEN_ATTEMPT",
            "Request has an active or opened channel open attempt.",
            None,
        );
    }

    let has_sent_attempt = precheck
        .attempts
        .iter()
        .any(|attempt| attempt.failure_kind.is_some());
    if has_sent_attempt {
        let snapshot = match tokio::time::timeout(
            ADMIN_LND_CHECK_TIMEOUT,
            state.lnd.peer_channels_snapshot(&precheck.pubkey),
        )
        .await
        {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(err)) => {
                log::warn!(
                    "refund of request_id={request_id} refused: lnd channel read failed: {err}"
                );
                return lnd_unavailable_for_refund_response();
            }
            Err(_) => {
                log::warn!("refund of request_id={request_id} refused: lnd channel read timed out");
                return lnd_unavailable_for_refund_response();
            }
        };
        if let Err(failure) = check_sent_attempts_against_channels(
            &snapshot,
            &precheck.attempts,
            &precheck.acknowledged_by_attempt,
        ) {
            return match failure {
                SentAttemptsChannelFailure::MatchingMemo {
                    attempt_id,
                    channel_point,
                } => {
                    log::error!(
                        "refund of request_id={request_id} refused: channel {channel_point} carries the memo of earlier attempt {attempt_id}"
                    );
                    let reason = format!(
                        "Channel {channel_point} was opened for this request by an earlier attempt. The request was paid with that channel and cannot be refunded."
                    );
                    error_response(
                        StatusCode::CONFLICT,
                        "CHANNEL_EXISTS_FOR_REQUEST",
                        &reason,
                        None,
                    )
                }
                SentAttemptsChannelFailure::UnexpectedOpenChannel {
                    attempt_id,
                    channel_point,
                } => {
                    log::error!(
                        "refund of request_id={request_id} refused: open channel {channel_point} is not in earlier attempt {attempt_id} open baseline"
                    );
                    let reason = format!(
                        "Channel {channel_point} with this wallet appeared since earlier attempt {attempt_id} and cannot be explained. Nothing was recorded."
                    );
                    error_response(
                        StatusCode::CONFLICT,
                        "UNEXPLAINED_WALLET_CHANNEL",
                        &reason,
                        None,
                    )
                }
                SentAttemptsChannelFailure::UnexpectedClosedChannel {
                    attempt_id,
                    channel_point,
                } => {
                    log::error!(
                        "refund of request_id={request_id} refused: closed or closing channel {channel_point} is not in earlier attempt {attempt_id} baselines"
                    );
                    let reason = format!(
                        "Closed or closing channel {channel_point} with this wallet appeared since earlier attempt {attempt_id} and cannot be explained. Nothing was recorded."
                    );
                    error_response(
                        StatusCode::CONFLICT,
                        "UNEXPLAINED_WALLET_CHANNEL",
                        &reason,
                        None,
                    )
                }
                SentAttemptsChannelFailure::UnidentifiedPeerChannel { attempt_id } => {
                    log::error!(
                        "refund of request_id={request_id} refused: lnd reported a channel without a channel point while checking attempt {attempt_id}"
                    );
                    error_response(
                        StatusCode::CONFLICT,
                        "UNEXPLAINED_WALLET_CHANNEL",
                        "lnd reported a channel with this wallet without a channel point, so earlier open attempts cannot be verified. Nothing was recorded.",
                        None,
                    )
                }
                SentAttemptsChannelFailure::CorruptBaseline { attempt_id } => {
                    log::error!(
                        "refund of request_id={request_id} refused: stored baseline for earlier attempt {attempt_id} is unreadable"
                    );
                    let reason = format!(
                        "Stored channel baseline for earlier open attempt {attempt_id} could not be parsed. Nothing was recorded."
                    );
                    error_response(
                        StatusCode::CONFLICT,
                        "UNEXPLAINED_WALLET_CHANNEL",
                        &reason,
                        None,
                    )
                }
            };
        }
    }
    let checked_attempt_ids: Vec<String> = precheck.attempts.into_iter().map(|a| a.id).collect();
    let admin_pubkey = auth.session.pubkey.clone();

    match run_admin_action(
        state,
        auth,
        move |tx, session, now| {
            refund_request_in_tx(
                tx,
                session,
                request_id,
                &note,
                amount_msat,
                &checked_attempt_ids,
                now,
            )
        },
        move |outcome| {
            let RefundRequestOutcome::Refunded {
                request,
                from_state,
                received_msat,
                ..
            } = outcome
            else {
                return None;
            };
            log::info!(
                "admin recorded refund request_id={} kind={} pubkey={} from={} amount_msat={} received_msat={} by={}",
                request.id,
                request.kind,
                request.pubkey,
                from_state,
                amount_msat,
                received_msat,
                admin_pubkey,
            );
            Some(AdminActionEffects {
                set_opening_paused: None,
                invalidate_service_status: false,
                invalidate_admin_overview: true,
                wake_channel_worker: false,
                wake_payment_worker: false,
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(RefundRequestOutcome::Refunded {
            request,
            action,
            received_msat,
            ..
        })) => json_response(
            StatusCode::OK,
            &RefundRequestResponse {
                status: "OK",
                request: AdminRequestDto::from(*request),
                received_msat,
                action: AdminActionDto::from(*action),
            },
        ),
        Ok(AdminWriteOutcome::Done(RefundRequestOutcome::NotFound)) => error_response(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "Request not found.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(RefundRequestOutcome::NotRefundableState { state, kind })) => {
            request_not_refundable_response(state, kind)
        }
        Ok(AdminWriteOutcome::Done(RefundRequestOutcome::PendingPaymentParts)) => {
            pending_payment_parts_response()
        }
        Ok(AdminWriteOutcome::Done(RefundRequestOutcome::ActiveOpenAttempt)) => error_response(
            StatusCode::CONFLICT,
            "ACTIVE_OPEN_ATTEMPT",
            "Request has an active or opened channel open attempt.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(RefundRequestOutcome::AttemptsChanged)) => error_response(
            StatusCode::CONFLICT,
            "OPEN_ATTEMPTS_CHANGED",
            "The request's open attempts changed while the refund was being checked. Try again.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(RefundRequestOutcome::AmountExceedsReceived {
            amount_msat,
            received_msat,
        })) => {
            let reason = format!(
                "Refund amount ({amount_msat} msat) exceeds settled amount received ({received_msat} msat)."
            );
            error_response(
                StatusCode::CONFLICT,
                "REFUND_AMOUNT_EXCEEDS_RECEIVED",
                &reason,
                None,
            )
        }
        Err(err) => {
            log::error!("failed to record refund for request_id={request_id}: {err}");
            internal_error_response()
        }
    }
}

async fn handle_return_to_settled(
    state: &HttpState,
    auth: &AuthenticatedAdmin,
    id_str: &str,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let (request_id, note) = match parse_request_action_inputs(id_str, body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let admin_pubkey = auth.session.pubkey.clone();
    match run_admin_action(
        state,
        auth,
        move |tx, session, now| {
            return_request_to_settled_in_tx(tx, session, request_id, &note, now)
        },
        move |outcome| {
            let ReturnToSettledOutcome::Returned { request, .. } = outcome else {
                return None;
            };
            log::info!(
                "admin returned request to settled request_id={} kind={} pubkey={} by={}",
                request.id,
                request.kind,
                request.pubkey,
                admin_pubkey,
            );
            Some(AdminActionEffects {
                set_opening_paused: None,
                invalidate_service_status: false,
                invalidate_admin_overview: true,
                wake_channel_worker: true,
                wake_payment_worker: false,
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(ReturnToSettledOutcome::Returned { request, action })) => {
            json_response(
                StatusCode::OK,
                &RequestActionResponse {
                    status: "OK",
                    request: AdminRequestDto::from(*request),
                    action: AdminActionDto::from(*action),
                },
            )
        }
        Ok(AdminWriteOutcome::Done(ReturnToSettledOutcome::NotFound)) => error_response(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "Request not found.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(ReturnToSettledOutcome::NotInReview { state })) => {
            let reason = format!(
                "Request is in state {state}; only requests in review can be returned to settled."
            );
            error_response(StatusCode::CONFLICT, "REQUEST_NOT_IN_REVIEW", &reason, None)
        }
        Ok(AdminWriteOutcome::Done(ReturnToSettledOutcome::PendingPaymentParts)) => error_response(
            StatusCode::CONFLICT,
            "PENDING_PAYMENT_PARTS",
            "Request still has pending payment parts.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(ReturnToSettledOutcome::InsufficientSettledAmount {
            settled_msat,
            invoice_amount_msat,
        })) => {
            let reason = format!(
                "Settled payment parts sum to {settled_msat} msat, which is less than invoiceAmountMsat ({invoice_amount_msat} msat)."
            );
            error_response(
                StatusCode::CONFLICT,
                "INSUFFICIENT_SETTLED_AMOUNT",
                &reason,
                None,
            )
        }
        Ok(AdminWriteOutcome::Done(ReturnToSettledOutcome::ActiveOpenAttempt)) => error_response(
            StatusCode::CONFLICT,
            "ACTIVE_OPEN_ATTEMPT",
            "Request has an active or opened channel open attempt.",
            None,
        ),
        Err(err) => {
            log::error!("failed to return request_id={request_id} to settled: {err}");
            internal_error_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChannelPointActionBody {
    channel_point: String,
    note: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AcknowledgeChannelResponse {
    status: &'static str,
    attempt_id: String,
    channel_point: String,
    changed: bool,
    action: Option<AdminActionDto>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MarkAttemptOpenedResponse {
    status: &'static str,
    open_attempt: AdminOpenAttemptDto,
    request: AdminRequestDto,
    action: AdminActionDto,
}

fn parse_open_attempt_channel_inputs(
    id_str: &str,
    body: &[u8],
) -> Result<(String, String, String), Response<Full<Bytes>>> {
    if !hex::is_lower_hex(id_str, 32) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Open attempt id must be 32 lowercase hexadecimal characters.",
            None,
        ));
    }
    let parsed: ChannelPointActionBody = parse_json_object(body).map_err(|()| {
        error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Request body must be a JSON object with required channelPoint and note fields.",
            None,
        )
    })?;
    if !is_valid_channel_point(&parsed.channel_point) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "channelPoint must be 64 lowercase hexadecimal characters, a colon, and a u32 output index.",
            None,
        ));
    }
    let note = parse_validated_action_note(&parsed.note)?;
    Ok((id_str.to_string(), parsed.channel_point, note))
}

fn attempt_state_not_allowed_response(
    state: OpenAttemptState,
    was_sent: bool,
) -> Response<Full<Bytes>> {
    let reason = if state == OpenAttemptState::Cancelled && !was_sent {
        "Attempt was cancelled before being sent to lnd and cannot be resolved with this action."
            .to_string()
    } else {
        format!(
            "Open attempt is in state {state}; only unknown attempts or sent cancelled attempts can use this action."
        )
    };
    error_response(
        StatusCode::CONFLICT,
        "ATTEMPT_STATE_NOT_ALLOWED",
        &reason,
        None,
    )
}

fn request_already_final_response(request_id: i64, state: RequestState) -> Response<Full<Bytes>> {
    let reason = format!(
        "Request {request_id} is already in final state {state}; channels cannot be acknowledged for it."
    );
    error_response(StatusCode::CONFLICT, "REQUEST_ALREADY_FINAL", &reason, None)
}

fn request_not_settled_response(request_id: i64, state: RequestState) -> Response<Full<Bytes>> {
    let reason = if state == RequestState::Review {
        format!(
            "Request {request_id} is in review; return it to settled before marking an attempt opened."
        )
    } else {
        format!(
            "Request {request_id} is in state {state}; only settled requests can be marked opened."
        )
    };
    error_response(StatusCode::CONFLICT, "REQUEST_NOT_SETTLED", &reason, None)
}

fn corrupt_baseline_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::CONFLICT,
        "CORRUPT_BASELINE",
        "Stored channel baselines for this attempt could not be parsed. Nothing was written.",
        None,
    )
}

fn channel_in_baseline_response(channel_point: &str) -> Response<Full<Bytes>> {
    let reason = format!("Channel {channel_point} is already in this attempt's baseline.");
    error_response(StatusCode::CONFLICT, "CHANNEL_IN_BASELINE", &reason, None)
}

fn channel_already_recorded_response(
    channel_point: &str,
    request_id: i64,
) -> Response<Full<Bytes>> {
    let reason = format!(
        "Channel {channel_point} is already stored as the opened channel of request {request_id}."
    );
    error_response(
        StatusCode::CONFLICT,
        "CHANNEL_POINT_ALREADY_RECORDED",
        &reason,
        None,
    )
}

fn channel_matches_attempt_response(
    channel_point: &str,
    initiator: Option<ChannelInitiator>,
    capacity_sat: Option<i64>,
) -> Response<Full<Bytes>> {
    let reason = match (initiator, capacity_sat) {
        (Some(ChannelInitiator::Local), Some(cap)) => format!(
            "Channel {channel_point} looks like this attempt's own channel: lnd reports Dunder opened it, its capacity ({cap} sat) matches the attempt, and it is not recorded on another attempt."
        ),
        (Some(ChannelInitiator::Unknown), Some(cap)) => format!(
            "Channel {channel_point} looks like this attempt's own channel: lnd cannot confirm who opened it, its capacity ({cap} sat) matches the attempt, and it is not recorded on another attempt."
        ),
        _ => format!(
            "Channel {channel_point} looks like this attempt's own channel and is not recorded on another attempt."
        ),
    };
    error_response(
        StatusCode::CONFLICT,
        "CHANNEL_MATCHES_ATTEMPT",
        &reason,
        None,
    )
}

pub(super) fn lnd_unavailable_response(detail: &'static str) -> Response<Full<Bytes>> {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "LND_UNAVAILABLE",
        detail,
        None,
    )
}

async fn handle_acknowledge_channel(
    state: &HttpState,
    auth: &AuthenticatedAdmin,
    id_str: &str,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let (attempt_id, channel_point, note) = match parse_open_attempt_channel_inputs(id_str, body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let ctx = match state.db.load_open_attempt_context(attempt_id.clone()).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "Open attempt not found.",
                None,
            );
        }
        Err(err) => {
            log::error!("failed to load open attempt {attempt_id} before acknowledge: {err}");
            return internal_error_response();
        }
    };

    let attempt_allowed = ctx.attempt.state == OpenAttemptState::Unknown
        || (ctx.attempt.state == OpenAttemptState::Cancelled && ctx.attempt.failure_kind.is_some());
    if !attempt_allowed {
        return attempt_state_not_allowed_response(
            ctx.attempt.state,
            ctx.attempt.failure_kind.is_some(),
        );
    }
    if !matches!(
        ctx.request_state,
        RequestState::Settled | RequestState::Review
    ) {
        return request_already_final_response(ctx.attempt.request_id, ctx.request_state);
    }

    let already_ack = ctx
        .acknowledged_channels
        .iter()
        .any(|a| a.channel_point == channel_point);

    let (observed_list, matches_lnd_attrs) = if already_ack {
        (None, false)
    } else {
        if parse_attempt_baselines(
            &ctx.attempt.baseline_open_channel_points,
            &ctx.attempt.baseline_closed_channel_points,
        )
        .is_none()
        {
            return corrupt_baseline_response();
        }

        let snapshot = match tokio::time::timeout(
            ADMIN_LND_CHECK_TIMEOUT,
            state.lnd.peer_channels_snapshot(&ctx.attempt.pubkey),
        )
        .await
        {
            Ok(Ok(snap)) => snap,
            Ok(Err(err)) => {
                log::warn!(
                    "acknowledge-channel for attempt_id={attempt_id} refused: lnd channel read failed: {err}"
                );
                return lnd_unavailable_response(
                    "lnd could not be asked about this wallet's channels. Nothing was recorded; try again.",
                );
            }
            Err(_) => {
                log::warn!(
                    "acknowledge-channel for attempt_id={attempt_id} refused: lnd channel read timed out"
                );
                return lnd_unavailable_response(
                    "lnd could not be asked about this wallet's channels. Nothing was recorded; try again.",
                );
            }
        };

        let is_stored_on_other_attempt = match state
            .db
            .is_channel_point_stored_on_other_attempt(attempt_id.clone(), channel_point.clone())
            .await
        {
            Ok(v) => v,
            Err(err) => {
                log::error!(
                    "failed to check other attempts for channel_point={channel_point}: {err}"
                );
                return internal_error_response();
            }
        };

        match validate_acknowledge_channel_on_snapshot(
            &ctx.attempt,
            &snapshot,
            &channel_point,
            is_stored_on_other_attempt,
        ) {
            Ok(validated) => (Some(validated.observed_list), validated.matches_lnd_attrs),
            Err(AcknowledgeChannelCheckError::CorruptBaseline) => {
                return corrupt_baseline_response();
            }
            Err(AcknowledgeChannelCheckError::ChannelNotFoundOnLnd) => {
                let reason = format!(
                    "Channel {channel_point} was not found in lnd's channel lists for this wallet."
                );
                return error_response(
                    StatusCode::CONFLICT,
                    "CHANNEL_NOT_FOUND_ON_LND",
                    &reason,
                    None,
                );
            }
            Err(AcknowledgeChannelCheckError::ChannelInBaseline) => {
                return channel_in_baseline_response(&channel_point);
            }
            Err(AcknowledgeChannelCheckError::ChannelCarriesAttemptMemo) => {
                let reason = format!(
                    "Channel {channel_point} carries this attempt's memo. Use mark-opened instead of acknowledging it."
                );
                return error_response(
                    StatusCode::CONFLICT,
                    "CHANNEL_CARRIES_ATTEMPT_MEMO",
                    &reason,
                    None,
                );
            }
            Err(AcknowledgeChannelCheckError::LooksLikeAttemptChannel {
                initiator,
                capacity_sat,
            }) => {
                return channel_matches_attempt_response(
                    &channel_point,
                    Some(initiator),
                    Some(capacity_sat),
                );
            }
        }
    };

    let admin_pubkey = auth.session.pubkey.clone();
    let cp_for_tx = channel_point.clone();
    let id_for_tx = attempt_id.clone();

    match run_admin_action(
        state,
        auth,
        move |tx, session, now| {
            acknowledge_channel_in_tx(
                tx,
                session,
                &id_for_tx,
                &cp_for_tx,
                &note,
                observed_list,
                matches_lnd_attrs,
                now,
            )
        },
        move |outcome| {
            let AcknowledgeChannelOutcome::Acknowledged {
                attempt_id,
                request_id,
                channel_point,
                ..
            } = outcome
            else {
                return None;
            };
            log::info!(
                "admin acknowledged channel attempt_id={} request_id={} channel_point={} by={}",
                attempt_id,
                request_id,
                channel_point,
                admin_pubkey,
            );
            Some(AdminActionEffects {
                set_opening_paused: None,
                invalidate_service_status: false,
                invalidate_admin_overview: true,
                wake_channel_worker: true,
                wake_payment_worker: false,
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(AcknowledgeChannelOutcome::Acknowledged {
            attempt_id,
            channel_point,
            action,
            ..
        })) => json_response(
            StatusCode::OK,
            &AcknowledgeChannelResponse {
                status: "OK",
                attempt_id,
                channel_point,
                changed: true,
                action: Some(AdminActionDto::from(*action)),
            },
        ),
        Ok(AdminWriteOutcome::Done(AcknowledgeChannelOutcome::AlreadyAcknowledged {
            attempt_id,
            channel_point,
        })) => json_response(
            StatusCode::OK,
            &AcknowledgeChannelResponse {
                status: "OK",
                attempt_id,
                channel_point,
                changed: false,
                action: None,
            },
        ),
        Ok(AdminWriteOutcome::Done(AcknowledgeChannelOutcome::NotFound)) => error_response(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "Open attempt not found.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(AcknowledgeChannelOutcome::InvalidAttemptState {
            state,
            was_sent,
        })) => attempt_state_not_allowed_response(state, was_sent),
        Ok(AdminWriteOutcome::Done(AcknowledgeChannelOutcome::RequestAlreadyFinal {
            request_id,
            state,
        })) => request_already_final_response(request_id, state),
        Ok(AdminWriteOutcome::Done(AcknowledgeChannelOutcome::CorruptBaseline)) => {
            corrupt_baseline_response()
        }
        Ok(AdminWriteOutcome::Done(AcknowledgeChannelOutcome::ChannelInBaseline)) => {
            channel_in_baseline_response(&channel_point)
        }
        Ok(AdminWriteOutcome::Done(AcknowledgeChannelOutcome::MatchesAttempt)) => {
            channel_matches_attempt_response(&channel_point, None, None)
        }
        Err(err) => {
            log::error!(
                "failed to acknowledge channel {channel_point} for attempt_id={attempt_id}: {err}"
            );
            internal_error_response()
        }
    }
}

async fn handle_mark_attempt_opened(
    state: &HttpState,
    auth: &AuthenticatedAdmin,
    id_str: &str,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let (attempt_id, channel_point, note) = match parse_open_attempt_channel_inputs(id_str, body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let ctx = match state.db.load_open_attempt_context(attempt_id.clone()).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "Open attempt not found.",
                None,
            );
        }
        Err(err) => {
            log::error!("failed to load open attempt {attempt_id} before mark-opened: {err}");
            return internal_error_response();
        }
    };

    let attempt_allowed = ctx.attempt.state == OpenAttemptState::Unknown
        || (ctx.attempt.state == OpenAttemptState::Cancelled && ctx.attempt.failure_kind.is_some());
    if !attempt_allowed {
        return attempt_state_not_allowed_response(
            ctx.attempt.state,
            ctx.attempt.failure_kind.is_some(),
        );
    }
    if ctx.request_state != RequestState::Settled {
        return request_not_settled_response(ctx.attempt.request_id, ctx.request_state);
    }
    if ctx.has_other_active_or_opened_attempt {
        return error_response(
            StatusCode::CONFLICT,
            "ACTIVE_OPEN_ATTEMPT",
            "Request already has another active or opened channel open attempt.",
            None,
        );
    }
    let Some((open_baseline, closed_baseline)) = parse_attempt_baselines(
        &ctx.attempt.baseline_open_channel_points,
        &ctx.attempt.baseline_closed_channel_points,
    ) else {
        return corrupt_baseline_response();
    };
    if open_baseline.contains(&channel_point) || closed_baseline.contains(&channel_point) {
        return channel_in_baseline_response(&channel_point);
    }
    if ctx
        .acknowledged_channels
        .iter()
        .any(|a| a.channel_point == channel_point)
    {
        let reason = format!(
            "Channel {channel_point} was already acknowledged as not belonging to this attempt."
        );
        return error_response(
            StatusCode::CONFLICT,
            "CHANNEL_ALREADY_ACKNOWLEDGED",
            &reason,
            None,
        );
    }
    match state
        .db
        .find_channel_point_recorded_elsewhere(
            ctx.attempt.id.clone(),
            ctx.attempt.request_id,
            channel_point.clone(),
        )
        .await
    {
        Ok(Some(other_req_id)) => {
            return channel_already_recorded_response(&channel_point, other_req_id);
        }
        Ok(None) => {}
        Err(err) => {
            log::error!(
                "failed to check stored channel points for channel_point={channel_point}: {err}"
            );
            return internal_error_response();
        }
    }

    let snapshot = match tokio::time::timeout(
        ADMIN_LND_CHECK_TIMEOUT,
        state.lnd.peer_channels_snapshot(&ctx.attempt.pubkey),
    )
    .await
    {
        Ok(Ok(snap)) => snap,
        Ok(Err(err)) => {
            log::warn!(
                "mark-opened for attempt_id={attempt_id} refused: lnd channel read failed: {err}"
            );
            return lnd_unavailable_response(
                "lnd could not be asked about this wallet's channels. Nothing was recorded; try again.",
            );
        }
        Err(_) => {
            log::warn!(
                "mark-opened for attempt_id={attempt_id} refused: lnd channel read timed out"
            );
            return lnd_unavailable_response(
                "lnd could not be asked about this wallet's channels. Nothing was recorded; try again.",
            );
        }
    };

    if let Err(err) = validate_mark_opened_on_snapshot(&ctx.attempt, &snapshot, &channel_point) {
        return match err {
            MarkOpenedCheckError::CorruptBaseline => corrupt_baseline_response(),
            MarkOpenedCheckError::ChannelInBaseline => channel_in_baseline_response(&channel_point),
            MarkOpenedCheckError::ChannelNotFoundOnLnd => {
                let reason = format!(
                    "Channel {channel_point} was not found in lnd's channel lists for this wallet."
                );
                error_response(
                    StatusCode::CONFLICT,
                    "CHANNEL_NOT_FOUND_ON_LND",
                    &reason,
                    None,
                )
            }
            MarkOpenedCheckError::CapacityMismatch {
                channel_capacity_sat,
                attempt_capacity_sat,
            } => {
                let reason = format!(
                    "Channel {channel_point} has capacity {channel_capacity_sat} sat, which does not equal this attempt's capacity ({attempt_capacity_sat} sat)."
                );
                error_response(
                    StatusCode::CONFLICT,
                    "CHANNEL_CAPACITY_MISMATCH",
                    &reason,
                    None,
                )
            }
            MarkOpenedCheckError::OpenedByWallet => {
                let reason = format!(
                    "lnd reports that the wallet, not Dunder, opened channel {channel_point}."
                );
                error_response(
                    StatusCode::CONFLICT,
                    "CHANNEL_OPENED_BY_WALLET",
                    &reason,
                    None,
                )
            }
            MarkOpenedCheckError::AttemptMemoOnDifferentChannel {
                other_channel_point,
            } => {
                let reason = match other_channel_point {
                    Some(cp) => format!(
                        "Channel {cp} carries this attempt's memo; only that channel may be marked opened for this attempt."
                    ),
                    None => "Another channel with this wallet carries this attempt's memo; cannot mark a different channel opened.".to_string(),
                };
                error_response(
                    StatusCode::CONFLICT,
                    "ATTEMPT_MEMO_ON_DIFFERENT_CHANNEL",
                    &reason,
                    None,
                )
            }
            MarkOpenedCheckError::ChannelLacksAttemptMemo => {
                let reason = format!(
                    "Channel {channel_point} is open or pending and does not carry this attempt's memo, so this attempt did not open it."
                );
                error_response(
                    StatusCode::CONFLICT,
                    "CHANNEL_LACKS_ATTEMPT_MEMO",
                    &reason,
                    None,
                )
            }
            MarkOpenedCheckError::ChannelCarriesOtherAttemptMemo { other_attempt_id } => {
                let reason = format!(
                    "Channel {channel_point} carries the memo of a different open attempt ({other_attempt_id})."
                );
                error_response(
                    StatusCode::CONFLICT,
                    "CHANNEL_CARRIES_OTHER_ATTEMPT_MEMO",
                    &reason,
                    None,
                )
            }
        };
    }

    let admin_pubkey = auth.session.pubkey.clone();
    let id_for_tx = attempt_id.clone();
    let cp_for_tx = channel_point.clone();

    match run_admin_action(
        state,
        auth,
        move |tx, session, now| {
            mark_attempt_opened_in_tx(tx, session, &id_for_tx, &cp_for_tx, &note, now)
        },
        move |outcome| {
            let MarkAttemptOpenedOutcome::Opened {
                attempt, request, ..
            } = outcome
            else {
                return None;
            };
            log::info!(
                "admin marked open attempt opened attempt_id={} request_id={} pubkey={} channel_point={:?} by={}",
                attempt.id,
                request.id,
                request.pubkey,
                attempt.channel_point,
                admin_pubkey,
            );
            Some(AdminActionEffects {
                set_opening_paused: None,
                invalidate_service_status: false,
                invalidate_admin_overview: true,
                wake_channel_worker: false,
                wake_payment_worker: false,
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::Opened {
            attempt,
            request,
            action,
        })) => json_response(
            StatusCode::OK,
            &MarkAttemptOpenedResponse {
                status: "OK",
                open_attempt: AdminOpenAttemptDto::from(*attempt),
                request: AdminRequestDto::from(*request),
                action: AdminActionDto::from(*action),
            },
        ),
        Ok(AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::NotFound)) => error_response(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "Open attempt not found.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::InvalidAttemptState {
            state,
            was_sent,
        })) => attempt_state_not_allowed_response(state, was_sent),
        Ok(AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::RequestNotSettled {
            request_id,
            state,
        })) => request_not_settled_response(request_id, state),
        Ok(AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::OtherActiveOrOpenedAttempt)) => {
            error_response(
                StatusCode::CONFLICT,
                "ACTIVE_OPEN_ATTEMPT",
                "Request already has another active or opened channel open attempt.",
                None,
            )
        }
        Ok(AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::CorruptBaseline)) => {
            corrupt_baseline_response()
        }
        Ok(AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::ChannelInBaseline)) => {
            channel_in_baseline_response(&channel_point)
        }
        Ok(AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::AlreadyAcknowledged)) => {
            let reason = format!(
                "Channel {channel_point} was already acknowledged as not belonging to this attempt."
            );
            error_response(
                StatusCode::CONFLICT,
                "CHANNEL_ALREADY_ACKNOWLEDGED",
                &reason,
                None,
            )
        }
        Ok(AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::ChannelPointAlreadyRecorded {
            request_id,
        })) => channel_already_recorded_response(&channel_point, request_id),
        Err(err) => {
            log::error!(
                "failed to mark attempt_id={attempt_id} opened with {channel_point}: {err}"
            );
            internal_error_response()
        }
    }
}

fn lnd_invoice_state_label(state: LndInvoiceState) -> &'static str {
    match state {
        LndInvoiceState::Open => "open",
        LndInvoiceState::Accepted => "accepted",
        LndInvoiceState::Settled => "settled",
        LndInvoiceState::Cancelled => "cancelled",
    }
}

async fn handle_cancel_settling_request(
    state: &HttpState,
    auth: &AuthenticatedAdmin,
    id_str: &str,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let (request_id, note) = match parse_request_action_inputs(id_str, body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let req = match state.db.get_admin_request(request_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "Request not found.",
                None,
            );
        }
        Err(err) => {
            log::error!("failed to load request_id={request_id} before cancel-settling: {err}");
            return internal_error_response();
        }
    };

    if req.state != RequestState::Settling {
        let reason = format!(
            "Request is in state {}; only requests in settling can be cancelled with this action.",
            req.state
        );
        return error_response(StatusCode::CONFLICT, "REQUEST_NOT_SETTLING", &reason, None);
    }

    let payment_hash: [u8; 32] = match hex::decode(&req.payment_hash)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
    {
        Some(hash) => hash,
        None => {
            log::error!("corrupt payment_hash on request_id={request_id}");
            return internal_error_response();
        }
    };

    match tokio::time::timeout(
        ADMIN_LND_CHECK_TIMEOUT,
        state.lnd.lookup_invoice(&payment_hash),
    )
    .await
    {
        Ok(Ok(InvoiceLookup::NotFound)) => {}
        Ok(Ok(InvoiceLookup::Found(inv))) => {
            let lnd_state = lnd_invoice_state_label(inv.state);
            let reason = format!(
                "lnd still has this request's invoice (state: {lnd_state}); the payment worker handles it. Nothing was written."
            );
            return error_response(StatusCode::CONFLICT, "INVOICE_EXISTS_ON_LND", &reason, None);
        }
        Ok(Ok(InvoiceLookup::TooLarge)) => {
            return error_response(
                StatusCode::CONFLICT,
                "INVOICE_TOO_LARGE",
                "lnd has this request's invoice, but it is too large for Dunder to read. Cancelling could discard a settled payment; nothing was written.",
                None,
            );
        }
        Ok(Err(err)) => {
            log::warn!(
                "cancel-settling for request_id={request_id} refused: lnd LookupInvoice failed: {err}"
            );
            return lnd_unavailable_response(
                "lnd could not be asked about this request's invoice. Nothing was recorded; try again.",
            );
        }
        Err(_) => {
            log::warn!(
                "cancel-settling for request_id={request_id} refused: lnd LookupInvoice timed out"
            );
            return lnd_unavailable_response(
                "lnd could not be asked about this request's invoice. Nothing was recorded; try again.",
            );
        }
    }

    let admin_pubkey = auth.session.pubkey.clone();
    match run_admin_action(
        state,
        auth,
        move |tx, session, now| cancel_settling_request_in_tx(tx, session, request_id, &note, now),
        move |outcome| {
            let CancelSettlingOutcome::Cancelled { request, .. } = outcome else {
                return None;
            };
            log::info!(
                "admin cancelled settling request whose invoice lnd no longer has request_id={} pubkey={} by={}",
                request.id,
                request.pubkey,
                admin_pubkey,
            );
            Some(AdminActionEffects {
                set_opening_paused: None,
                invalidate_service_status: false,
                invalidate_admin_overview: true,
                wake_channel_worker: false,
                wake_payment_worker: true,
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(CancelSettlingOutcome::Cancelled { request, action })) => {
            json_response(
                StatusCode::OK,
                &RequestActionResponse {
                    status: "OK",
                    request: AdminRequestDto::from(*request),
                    action: AdminActionDto::from(*action),
                },
            )
        }
        Ok(AdminWriteOutcome::Done(CancelSettlingOutcome::NotFound)) => error_response(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "Request not found.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(CancelSettlingOutcome::NotSettling { state })) => {
            let reason = format!(
                "Request is in state {state}; only requests in settling can be cancelled with this action."
            );
            error_response(StatusCode::CONFLICT, "REQUEST_NOT_SETTLING", &reason, None)
        }
        Err(err) => {
            log::error!("failed to cancel settling request_id={request_id}: {err}");
            internal_error_response()
        }
    }
}

pub(super) fn parse_positive_i64(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: i64 = raw.parse().ok()?;
    (val >= 1).then_some(val)
}

pub(super) fn parse_page_limit(raw: &str) -> Option<usize> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: usize = raw.parse().ok()?;
    (1..=MAX_PAGE_LIMIT).contains(&val).then_some(val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{FailureKind, HtlcResolution, RequestKind};

    fn assert_no_preimage_key(val: &serde_json::Value) {
        match val {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    assert!(
                        !k.to_ascii_lowercase().contains("preimage"),
                        "serialized admin response must never contain a preimage key, found {k:?}"
                    );
                    assert_no_preimage_key(v);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    assert_no_preimage_key(item);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn no_serialized_admin_response_contains_preimage() {
        let secret_preimage = "deadbeef".repeat(8);
        let req = AdminChannelRequest {
            id: 7,
            kind: RequestKind::Receive,
            pubkey: format!("02{}", "a".repeat(64)),
            payment_hash: "11".repeat(32),
            invoice: Some("lnbc1...".to_string()),
            lnd_add_index: Some(42),
            invoice_amount_msat: 100_000_000,
            fee_msat: 1_200_000,
            capacity_sat: 1_010_000,
            push_sat: 98_800,
            state: RequestState::Opened,
            amount_paid_msat: Some(100_000_000),
            channel_point: Some(format!("{}:0", "22".repeat(32))),
            note: None,
            created_at: 1_731_628_800,
            expires_at: 1_731_629_400,
            updated_at: 1_731_628_810,
            settled_at: Some(1_731_628_805),
            opened_at: Some(1_731_628_810),
        };
        let htlc = AdminRequestHtlc {
            chan_id: u64::MAX - 1,
            htlc_index: 3,
            amount_msat: 100_000_000,
            expiry_height: 850_144,
            resolution: HtlcResolution::Settled,
            offchain: Some(true),
        };
        let attempt = ChannelOpenAttempt {
            id: "33".repeat(16),
            request_id: 7,
            pubkey: format!("02{}", "a".repeat(64)),
            state: OpenAttemptState::Unknown,
            capacity_sat: 1_010_000,
            push_sat: 98_800,
            zero_conf: true,
            taproot: true,
            baseline_open_channel_points: "[]".to_string(),
            baseline_closed_channel_points: "[]".to_string(),
            channel_point: None,
            failure_kind: Some(FailureKind::Ambiguous),
            error: Some("timed out".to_string()),
            created_at: 1_731_628_806,
            updated_at: 1_731_628_926,
        };

        let payloads = [
            serde_json::to_value(&RequestsListResponse {
                status: "OK",
                requests: vec![AdminRequestDto::from(req.clone())],
                next_before_id: None,
            })
            .unwrap(),
            serde_json::to_value(&RequestDetailResponse {
                status: "OK",
                request: AdminRequestDto::from(req.clone()),
                received_msat: 100_000_000,
                htlcs: vec![AdminHtlcDto::from(htlc)],
                htlcs_truncated: false,
                open_attempts: vec![AdminOpenAttemptDto::from(attempt.clone())],
                open_attempts_truncated: false,
                actions: vec![AdminActionDto::from(AdminAction {
                    id: 1,
                    admin_pubkey: format!("02{}", "b".repeat(64)),
                    admin_name: "Alice".to_string(),
                    action: crate::db::AdminActionKind::ReturnToSettled,
                    request_id: Some(7),
                    attempt_id: None,
                    channel_point: None,
                    amount_msat: None,
                    note: Some("verified on-chain claim".to_string()),
                    created_at: 1_731_628_950,
                })],
                actions_truncated: false,
            })
            .unwrap(),
            serde_json::to_value(&ActionsListResponse {
                status: "OK",
                actions: vec![AdminActionDto::from(AdminAction {
                    id: 1,
                    admin_pubkey: format!("02{}", "b".repeat(64)),
                    admin_name: "Alice".to_string(),
                    action: crate::db::AdminActionKind::PauseChannelOpening,
                    request_id: None,
                    attempt_id: None,
                    channel_point: None,
                    amount_msat: None,
                    note: Some("incident".to_string()),
                    created_at: 1_731_628_950,
                })],
                next_before_id: None,
            })
            .unwrap(),
            serde_json::to_value(&ChannelOpeningResponse {
                status: "OK",
                channel_opening_enabled: false,
                channel_opening_config_enabled: true,
                channel_opening_paused: true,
                changed: true,
                action: None,
            })
            .unwrap(),
            serde_json::to_value(&NodeResponse {
                status: "OK",
                identity_pubkey: format!("02{}", "c".repeat(64)),
                alias: "dunder".to_string(),
                version: "0.21.8-beta".to_string(),
                block_height: 850_000,
                synced_to_chain: true,
                on_chain_balance: NodeOnChainBalanceDto {
                    confirmed_sat: 500_000,
                    unconfirmed_sat: 10_000,
                    anchor_reserve_sat: 20_000,
                },
            })
            .unwrap(),
            serde_json::to_value(&RefundRequestResponse {
                status: "OK",
                request: AdminRequestDto::from(req.clone()),
                received_msat: 100_000_000,
                action: AdminActionDto::from(AdminAction {
                    id: 2,
                    admin_pubkey: format!("02{}", "b".repeat(64)),
                    admin_name: "Alice".to_string(),
                    action: crate::db::AdminActionKind::RefundRequest,
                    request_id: Some(7),
                    attempt_id: None,
                    channel_point: None,
                    amount_msat: Some(100_000_000),
                    note: Some("refunded by hand".to_string()),
                    created_at: 1_731_628_960,
                }),
            })
            .unwrap(),
            serde_json::to_value(&RequestActionResponse {
                status: "OK",
                request: AdminRequestDto::from(req.clone()),
                action: AdminActionDto::from(AdminAction {
                    id: 3,
                    admin_pubkey: format!("02{}", "b".repeat(64)),
                    admin_name: "Alice".to_string(),
                    action: crate::db::AdminActionKind::ReturnToSettled,
                    request_id: Some(7),
                    attempt_id: None,
                    channel_point: None,
                    amount_msat: None,
                    note: Some("returned to settled".to_string()),
                    created_at: 1_731_628_970,
                }),
            })
            .unwrap(),
            serde_json::to_value(&OpenAttemptsListResponse {
                status: "OK",
                open_attempts: vec![AdminOpenAttemptDto::from(attempt.clone())],
                next_cursor: None,
            })
            .unwrap(),
            serde_json::to_value(&OpenAttemptDetailResponse {
                status: "OK",
                open_attempt: AdminOpenAttemptDto::from(attempt.clone()),
                request_id: 7,
                request_state: "settled",
                baselines_parse: true,
                acknowledged_channels: vec![AcknowledgedChannelDto {
                    channel_point: format!("{}:0", "c".repeat(64)),
                    admin_pubkey: format!("02{}", "b".repeat(64)),
                    admin_name: "Alice".to_string(),
                    note: "wallet opened".to_string(),
                    created_at: 1_731_628_975,
                }],
                lnd_available: true,
                error: None,
                verdict: Some(ChannelListVerdictDto {
                    status: "clean",
                    channel_point: None,
                    reason: None,
                }),
                channels: vec![ObservedChannelJudgementDto {
                    channel_point: Some(format!("{}:0", "c".repeat(64))),
                    list: "open",
                    capacity_sat: 50_000,
                    initiator: "wallet",
                    judgement: "acknowledged",
                    other_attempt_id: None,
                    recorded_request_id: None,
                }],
            })
            .unwrap(),
            serde_json::to_value(&AcknowledgeChannelResponse {
                status: "OK",
                attempt_id: attempt.id.clone(),
                channel_point: format!("{}:0", "c".repeat(64)),
                changed: true,
                action: Some(AdminActionDto::from(AdminAction {
                    id: 4,
                    admin_pubkey: format!("02{}", "b".repeat(64)),
                    admin_name: "Alice".to_string(),
                    action: crate::db::AdminActionKind::AcknowledgeChannel,
                    request_id: Some(7),
                    attempt_id: Some(attempt.id.clone()),
                    channel_point: Some(format!("{}:0", "c".repeat(64))),
                    amount_msat: None,
                    note: Some("wallet opened".to_string()),
                    created_at: 1_731_628_980,
                })),
            })
            .unwrap(),
            serde_json::to_value(&MarkAttemptOpenedResponse {
                status: "OK",
                open_attempt: AdminOpenAttemptDto::from(attempt.clone()),
                request: AdminRequestDto::from(req),
                action: AdminActionDto::from(AdminAction {
                    id: 5,
                    admin_pubkey: format!("02{}", "b".repeat(64)),
                    admin_name: "Alice".to_string(),
                    action: crate::db::AdminActionKind::MarkAttemptOpened,
                    request_id: Some(7),
                    attempt_id: Some(attempt.id),
                    channel_point: Some(format!("{}:0", "d".repeat(64))),
                    amount_msat: None,
                    note: Some("marked opened".to_string()),
                    created_at: 1_731_628_990,
                }),
            })
            .unwrap(),
            serde_json::to_value(&OverviewResponse {
                status: "OK",
                channel_opening_enabled: true,
                channel_opening_config_enabled: true,
                channel_opening_paused: false,
                requests_by_state: RequestsByStateDto {
                    registered: 1,
                    settling: 0,
                    settled: 1,
                    opened: 2,
                    cancelled: 0,
                    review: 1,
                    refunded: 0,
                },
                owed: OwedOverviewDto {
                    count: 1,
                    receive_push_sat: 98_800,
                },
                review_count: 1,
                unknown_open_attempt_count: 1,
            })
            .unwrap(),
            serde_json::to_value(&SessionResponse {
                status: "OK",
                admin: AdminIdentityDto {
                    pubkey: format!("02{}", "b".repeat(64)),
                    name: "Alice".to_string(),
                },
                created_at: 100,
                last_seen_at: 100,
                expires_at: 43_300,
                idle_expires_at: 1_900,
            })
            .unwrap(),
            serde_json::to_value(&PendingChannelsResponse {
                status: "OK",
                lnd_available: true,
                error: None,
                total_limbo_balance_sat: Some(0),
                pending_open_channels: vec![],
                waiting_close_channels: vec![],
                pending_force_closing_channels: vec![],
            })
            .unwrap(),
            serde_json::to_value(&AdminsListResponse {
                status: "OK",
                admins: vec![AdminDto {
                    pubkey: format!("02{}", "b".repeat(64)),
                    name: "Alice".to_string(),
                    created_at: 100,
                }],
            })
            .unwrap(),
            serde_json::to_value(&DailyStatsResponse {
                status: "OK",
                days: 1,
                generated_at: 1_731_628_800,
                daily: vec![DailyStatsDayDto {
                    day_start_unix: 1_731_628_800,
                    requests_created: DailyKindCountsDto {
                        receive: 2,
                        purchase: 1,
                    },
                    channels_opened: DailyKindCountsDto {
                        receive: 1,
                        purchase: 1,
                    },
                }],
            })
            .unwrap(),
        ];

        for payload in payloads {
            assert_no_preimage_key(&payload);
            assert!(!payload.to_string().contains(&secret_preimage));
        }
    }

    #[test]
    fn admin_routes_match_exact_paths_and_reject_traversal() {
        assert_eq!(
            AdminRoute::match_exact("/admin/api/login/start"),
            Some(AdminRoute::Public(PublicRoute::LoginStart))
        );
        assert_eq!(
            AdminRoute::match_exact("/admin/api/login"),
            Some(AdminRoute::Public(PublicRoute::LoginCallback))
        );
        assert_eq!(
            AdminRoute::match_exact("/admin/api/login/complete"),
            Some(AdminRoute::Public(PublicRoute::LoginComplete))
        );
        assert_eq!(
            AdminRoute::match_exact("/admin/api/node"),
            Some(AdminRoute::Session(SessionRoute::Node))
        );
        assert_eq!(AdminRoute::match_exact("/admin/api/node/"), None);
        assert!(AdminRoute::Session(SessionRoute::Node).allows(&Method::GET));
        assert!(!AdminRoute::Session(SessionRoute::Node).allows(&Method::POST));
        assert_eq!(
            AdminRoute::match_exact("/admin/api/stats/daily"),
            Some(AdminRoute::Session(SessionRoute::StatsDaily))
        );
        assert_eq!(AdminRoute::match_exact("/admin/api/stats/daily/"), None);
        assert!(AdminRoute::Session(SessionRoute::StatsDaily).allows(&Method::GET));
        assert!(!AdminRoute::Session(SessionRoute::StatsDaily).allows(&Method::POST));
        assert!(!AdminRoute::Session(SessionRoute::StatsDaily).allows(&Method::DELETE));
        assert!(!AdminRoute::Session(SessionRoute::StatsDaily).allows(&Method::HEAD));
        assert_eq!(
            AdminRoute::match_exact("/admin/api/requests/42"),
            Some(AdminRoute::Session(SessionRoute::RequestDetail("42")))
        );
        assert_eq!(
            AdminRoute::match_exact("/admin/api/requests/42/refund"),
            Some(AdminRoute::Session(SessionRoute::RequestRefund("42")))
        );
        assert_eq!(
            AdminRoute::match_exact("/admin/api/requests/42/return-to-settled"),
            Some(AdminRoute::Session(SessionRoute::RequestReturnToSettled(
                "42"
            )))
        );
        assert_eq!(
            AdminRoute::match_exact("/admin/api/requests/42/cancel-settling"),
            Some(AdminRoute::Session(SessionRoute::RequestCancelSettling(
                "42"
            )))
        );
        assert_eq!(
            AdminRoute::match_exact(
                "/admin/api/open-attempts/00000000000000000000000000000000/acknowledge-channel"
            ),
            Some(AdminRoute::Session(
                SessionRoute::OpenAttemptAcknowledgeChannel("00000000000000000000000000000000")
            ))
        );
        assert_eq!(
            AdminRoute::match_exact(
                "/admin/api/open-attempts/00000000000000000000000000000000/mark-opened"
            ),
            Some(AdminRoute::Session(SessionRoute::OpenAttemptMarkOpened(
                "00000000000000000000000000000000"
            )))
        );
        assert_eq!(AdminRoute::match_exact("/admin/api/requests/"), None);
        assert_eq!(
            AdminRoute::match_exact("/admin/api/requests/42/refund/"),
            None
        );
        assert_eq!(
            AdminRoute::match_exact("/admin/api/requests/42/cancel-settling/"),
            None
        );
        assert_eq!(
            AdminRoute::match_exact("/admin/api/requests/42/extra"),
            None
        );
        assert_eq!(AdminRoute::match_exact("/admin/api/requests/4%32"), None);
        assert_eq!(
            AdminRoute::match_exact("/admin/api/requests/4%32/refund"),
            None
        );
        assert_eq!(AdminRoute::match_exact("/admin/api/requests//refund"), None);
        assert_eq!(
            AdminRoute::match_exact("/admin/api/open-attempts/00%30"),
            None
        );
        assert_eq!(
            AdminRoute::match_exact(
                "/admin/api/open-attempts/00000000000000000000000000000000/acknowledge-channel/"
            ),
            None
        );
        assert_eq!(
            AdminRoute::match_exact(
                "/admin/api/open-attempts/00000000000000000000000000000000/cancel"
            ),
            None
        );
        assert_eq!(AdminRoute::match_exact("/admin/api/admins/"), None);
        assert_eq!(AdminRoute::match_exact("/admin/api/admins/a/b"), None);
        assert_eq!(AdminRoute::match_exact("/admin/api/admins/02%61a"), None);

        // Only the login flow and logout are reachable without a session.
        for path in [
            "/admin/api/session",
            "/admin/api/overview",
            "/admin/api/requests",
            "/admin/api/requests/42",
            "/admin/api/requests/42/refund",
            "/admin/api/requests/42/return-to-settled",
            "/admin/api/requests/42/cancel-settling",
            "/admin/api/open-attempts",
            "/admin/api/open-attempts/00000000000000000000000000000000",
            "/admin/api/open-attempts/00000000000000000000000000000000/acknowledge-channel",
            "/admin/api/open-attempts/00000000000000000000000000000000/mark-opened",
            "/admin/api/pending-channels",
            "/admin/api/actions",
            "/admin/api/stats/daily",
            "/admin/api/channel-opening",
            "/admin/api/admins",
            "/admin/api/admins/02aa",
            "/admin/api/box/overview",
            "/admin/api/box/users",
            "/admin/api/box/users/7",
            "/admin/api/box/users/7/block",
            "/admin/api/box/users/7/unblock",
            "/admin/api/box/users/7/remove",
            "/admin/api/box/payments",
            "/admin/api/box/payments/12/credit",
            "/admin/api/box/withdrawals",
            "/admin/api/box/withdrawals/9/fail",
            "/admin/api/box/actions",
            "/admin/api/box/stats/daily",
            "/admin/api/box/paused",
            "/admin/api/box/withdrawals-paused",
        ] {
            assert!(
                matches!(AdminRoute::match_exact(path), Some(AdminRoute::Session(_))),
                "{path} must need a session"
            );
        }

        // Trailing slashes, percent-encoding, and unknown Lightning Box subpaths are rejected.
        for bad in [
            "/admin/api/box",
            "/admin/api/box/",
            "/admin/api/box/overview/",
            "/admin/api/box/users/",
            "/admin/api/box/users/7/",
            "/admin/api/box/users/7/block/",
            "/admin/api/box/users/7%30/block",
            "/admin/api/box/users//block",
            "/admin/api/box/payments/12",
            "/admin/api/box/payments/12/credit/",
            "/admin/api/box/payments/1%32/credit",
            "/admin/api/box/withdrawals/9",
            "/admin/api/box/withdrawals/9/fail/",
            "/admin/api/box/withdrawals/9%30/fail",
            "/admin/api/box/stats/daily/",
            "/admin/api/box/paused/",
            "/admin/api/box/withdrawals-paused/",
        ] {
            assert_eq!(AdminRoute::match_exact(bad), None, "{bad} must not match");
        }
    }

    #[test]
    fn check_admin_https_refuses_untrusted_missing_http_and_duplicate_headers() {
        use std::net::IpAddr;

        use http_body_util::BodyExt;
        use hyper::HeaderMap;
        use hyper::header::HeaderName;

        let proxies =
            crate::client_ip::TrustedProxies::from_config(&["127.0.0.1".to_string()]).unwrap();
        let trusted: IpAddr = "127.0.0.1".parse().unwrap();
        let untrusted: IpAddr = "198.51.100.10".parse().unwrap();
        let xfp = HeaderName::from_static("x-forwarded-proto");

        let mut valid_h = HeaderMap::new();
        valid_h.insert(xfp.clone(), HeaderValue::from_static("https"));
        assert!(check_admin_https(trusted, &valid_h, &proxies).is_ok());

        let assert_refused = |resp: Response<Full<Bytes>>| {
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            let bytes = futures_util_body_bytes(resp);
            let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(val["status"], "ERROR");
            assert_eq!(val["code"], "HTTPS_REQUIRED");
        };

        // Untrusted peer with X-Forwarded-Proto: https.
        assert_refused(check_admin_https(untrusted, &valid_h, &proxies).unwrap_err());

        // Trusted peer without header.
        assert_refused(check_admin_https(trusted, &HeaderMap::new(), &proxies).unwrap_err());

        // Trusted peer with http.
        let mut http_h = HeaderMap::new();
        http_h.insert(xfp.clone(), HeaderValue::from_static("http"));
        assert_refused(check_admin_https(trusted, &http_h, &proxies).unwrap_err());

        // Trusted peer with header twice.
        let mut dup_h = valid_h.clone();
        dup_h.append(xfp, HeaderValue::from_static("https"));
        assert_refused(check_admin_https(trusted, &dup_h, &proxies).unwrap_err());

        // Disabled admin API (http publicDomain) produces a clear 403 refusal.
        let disabled = admin_api_disabled_response();
        assert_eq!(disabled.status(), StatusCode::FORBIDDEN);
        let disabled_val: serde_json::Value =
            serde_json::from_slice(&futures_util_body_bytes(disabled)).unwrap();
        assert_eq!(disabled_val["status"], "ERROR");
        assert_eq!(disabled_val["code"], "ADMIN_API_DISABLED");

        fn futures_util_body_bytes(resp: Response<Full<Bytes>>) -> Vec<u8> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            rt.block_on(async {
                resp.into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .to_vec()
            })
        }
    }

    #[tokio::test]
    async fn aborted_admin_action_still_invalidates_cache_and_wakes_workers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::ChannelOpeningSwitch;
        use crate::cache::SingleFlightCache;
        use crate::db::{Db, create_admin_session, insert_admin};

        let db = Db::open_in_memory().unwrap();
        let admin_pk = format!("02{}", "a".repeat(64));
        let token_hash = "1".repeat(64);
        let now = crate::time::unix_now_secs();

        // Seed admin, active session, and start paused so resuming commits a real change.
        let admin_pk_seed = admin_pk.clone();
        let token_hash_seed = token_hash.clone();
        db.call(move |conn| {
            insert_admin(conn, &admin_pk_seed, "Alice", now)?;
            assert!(create_admin_session(conn, &token_hash_seed, &admin_pk_seed, &|| now)?.is_some());
            conn.execute(
                "UPDATE runtime_setting SET channel_opening_paused = 1, updated_at = ?1 WHERE id = 1",
                rusqlite::params![now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let opening_switch = ChannelOpeningSwitch::new(true, true);
        let service_status_cache =
            SingleFlightCache::new(Duration::from_secs(30), Duration::from_secs(3));
        let admin_overview_cache = SingleFlightCache::new(Duration::from_secs(5), Duration::ZERO);
        let channel_wake = Arc::new(tokio::sync::Notify::new());
        let payment_wake = Arc::new(tokio::sync::Notify::new());

        // Populate both caches before starting the action.
        let overview_loads = Arc::new(AtomicUsize::new(0));
        let first_overview = admin_overview_cache
            .get_or_load((), || {
                let loads = Arc::clone(&overview_loads);
                async move {
                    loads.fetch_add(1, Ordering::SeqCst);
                    Ok(AdminOverview::default())
                }
            })
            .await
            .unwrap();
        assert_eq!(first_overview, AdminOverview::default());
        assert_eq!(overview_loads.load(Ordering::SeqCst), 1);

        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let handles = AdminActionHandles {
            opening_switch: opening_switch.clone(),
            service_status_cache: service_status_cache.clone(),
            admin_overview_cache: admin_overview_cache.clone(),
            channel_wake: Arc::clone(&channel_wake),
            payment_wake: Arc::clone(&payment_wake),
        };
        let action_db = db.clone();
        let action_token = token_hash.clone();
        let caller = tokio::spawn(async move {
            run_admin_action_with_handles(
                &action_db,
                handles,
                action_token,
                move |tx, session, ts| {
                    started_tx.send(()).ok();
                    release_rx.recv().ok();
                    set_channel_opening_paused_in_tx(tx, session, false, Some("resume"), ts)
                },
                |outcome| {
                    outcome.changed.then_some(AdminActionEffects {
                        set_opening_paused: Some(outcome.paused),
                        invalidate_service_status: true,
                        invalidate_admin_overview: true,
                        wake_channel_worker: !outcome.paused,
                        wake_payment_worker: !outcome.paused,
                    })
                },
            )
            .await
        });

        // Wait until the blocking database job has started, then drop/abort the HTTP caller.
        tokio::task::spawn_blocking(move || started_rx.recv())
            .await
            .unwrap()
            .unwrap();
        caller.abort();
        let _ = caller.await;

        // Before the write finishes, the cache is still warm and the switch is still paused.
        let still_cached = admin_overview_cache
            .get_or_load((), || {
                let loads = Arc::clone(&overview_loads);
                async move {
                    loads.fetch_add(1, Ordering::SeqCst);
                    Ok(AdminOverview::default())
                }
            })
            .await
            .unwrap();
        assert_eq!(still_cached, AdminOverview::default());
        assert_eq!(overview_loads.load(Ordering::SeqCst), 1);
        assert!(opening_switch.is_paused());

        // Let the database job commit and finish; `db.close()` waits for the closure and its
        // post-commit side effects to complete.
        release_tx.send(()).unwrap();
        db.close().await;

        // Switch updated, cache invalidated, and both worker wakes arrived despite abort.
        assert!(!opening_switch.is_paused());
        assert!(opening_switch.is_enabled());

        let reloaded = admin_overview_cache
            .get_or_load((), || {
                let loads = Arc::clone(&overview_loads);
                async move {
                    loads.fetch_add(1, Ordering::SeqCst);
                    Ok(AdminOverview::default())
                }
            })
            .await
            .unwrap();
        assert_eq!(reloaded, AdminOverview::default());
        assert_eq!(
            overview_loads.load(Ordering::SeqCst),
            2,
            "cache must have been invalidated after commit even though caller was aborted"
        );

        assert!(
            tokio::time::timeout(Duration::from_millis(100), channel_wake.notified())
                .await
                .is_ok(),
            "channel worker wake must arrive even though caller was aborted"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), payment_wake.notified())
                .await
                .is_ok(),
            "payment worker wake must arrive even though caller was aborted"
        );
    }

    /// A pause and the beginning of a settle exclude each other: no settle is begun once a
    /// pause has committed, whichever of the two comes first, and a pause does not wait
    /// for lnd to answer a call that was begun before it.
    #[tokio::test]
    async fn no_settle_is_begun_after_a_pause_and_a_pause_never_waits_for_lnd() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::ChannelOpeningSwitch;
        use crate::cache::SingleFlightCache;
        use crate::db::{
            Db, NewChannelRequest, TransitionDetails, create_admin_session, insert_admin,
            insert_channel_request, transition_request_state,
        };
        use crate::payments::settle_unless_paused;
        use crate::preimage::Preimage;

        let db = Db::open_in_memory().unwrap();
        let admin_pk = format!("02{}", "a".repeat(64));
        let token_hash = "2".repeat(64);
        let now = crate::time::unix_now_secs();

        // An admin with a session, and one request whose decision to settle is stored.
        let admin_pk_seed = admin_pk.clone();
        let token_hash_seed = token_hash.clone();
        let request_id = db
            .call(move |conn| {
                insert_admin(conn, &admin_pk_seed, "Alice", now)?;
                assert!(
                    create_admin_session(conn, &token_hash_seed, &admin_pk_seed, &|| now)?
                        .is_some()
                );
                let preimage = Preimage::from_bytes([0x5a; 32]);
                let id = insert_channel_request(
                    conn,
                    &NewChannelRequest {
                        kind: crate::db::RequestKind::Purchase,
                        pubkey: format!("03{}", "b".repeat(64)),
                        payment_hash: preimage.payment_hash_hex(),
                        preimage,
                        invoice: Some("lnbc1gate".to_string()),
                        lnd_add_index: Some(7),
                        invoice_amount_msat: 5_000_000,
                        fee_msat: 5_000_000,
                        capacity_sat: 200_000,
                        push_sat: 0,
                        created_at: now,
                        expires_at: now + 600,
                    },
                )?;
                assert!(transition_request_state(
                    conn,
                    id,
                    RequestState::Registered,
                    RequestState::Settling,
                    &TransitionDetails {
                        now,
                        ..Default::default()
                    },
                )?);
                Ok(id)
            })
            .await
            .unwrap();

        let opening_switch = ChannelOpeningSwitch::new(true, false);
        let service_status_cache =
            SingleFlightCache::new(Duration::from_secs(30), Duration::from_secs(3));
        let admin_overview_cache = SingleFlightCache::new(Duration::from_secs(5), Duration::ZERO);
        let handles = || AdminActionHandles {
            opening_switch: opening_switch.clone(),
            service_status_cache: service_status_cache.clone(),
            admin_overview_cache: admin_overview_cache.clone(),
            channel_wake: Arc::new(tokio::sync::Notify::new()),
            payment_wake: Arc::new(tokio::sync::Notify::new()),
        };
        let set_opening = |paused: bool| {
            let db = db.clone();
            let handles = handles();
            let token_hash = token_hash.clone();
            let admin_pk = admin_pk.clone();
            tokio::spawn(async move {
                set_channel_opening(&db, handles, token_hash, admin_pk, paused, None).await
            })
        };
        let sent = Arc::new(AtomicUsize::new(0));
        let short = Duration::from_millis(100);

        // 1. Both sides wait for the gate. While the test holds it, a pause does not commit
        // and the payment worker neither reads the preimage nor starts a call.
        let held = opening_switch.lock_settle_gate().await;
        let mut pause = set_opening(true);
        assert!(tokio::time::timeout(short, &mut pause).await.is_err());
        assert!(!db.is_channel_opening_paused().await.unwrap());
        let mut settle = {
            let db = db.clone();
            let opening_switch = opening_switch.clone();
            let sent = Arc::clone(&sent);
            tokio::spawn(async move {
                settle_unless_paused(&db, &opening_switch, request_id, |_preimage| async move {
                    sent.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .await
            })
        };
        assert!(tokio::time::timeout(short, &mut settle).await.is_err());
        assert_eq!(sent.load(Ordering::SeqCst), 0);

        // The pause was first in line: it commits, and the settle that follows it reads no
        // preimage and starts no call.
        drop(held);
        assert!(matches!(
            pause.await.unwrap().unwrap(),
            AdminWriteOutcome::Done(ref done) if done.changed && done.paused
        ));
        assert!(settle.await.unwrap().is_ok());
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        assert!(opening_switch.is_paused());

        // 2. Opening is resumed. A settle call is started under the gate, and the gate is
        // free again while lnd has not answered.
        assert!(matches!(
            set_opening(false).await.unwrap().unwrap(),
            AdminWriteOutcome::Done(ref done) if done.changed && !done.paused
        ));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<bool>();
        let (answer_tx, answer_rx) = tokio::sync::oneshot::channel::<()>();
        let settle = {
            let db = db.clone();
            let opening_switch = opening_switch.clone();
            let sent = Arc::clone(&sent);
            tokio::spawn(async move {
                let gate = opening_switch.clone();
                settle_unless_paused(&db, &opening_switch, request_id, |_preimage| async move {
                    sent.fetch_add(1, Ordering::SeqCst);
                    started_tx.send(gate.settle_gate_is_held()).ok();
                    answer_rx.await.ok();
                    Ok(())
                })
                .await
            })
        };
        assert!(
            started_rx.await.unwrap(),
            "the settle call must be started while the gate is held"
        );
        assert!(!opening_switch.settle_gate_is_held());

        // A pause now commits at once; it does not wait for lnd's answer to that call.
        let outcome = tokio::time::timeout(Duration::from_secs(5), set_opening(true))
            .await
            .expect("a pause must not wait for a settle call that is under way")
            .unwrap()
            .unwrap();
        assert!(matches!(
            outcome,
            AdminWriteOutcome::Done(ref done) if done.changed && done.paused
        ));
        assert!(db.is_channel_opening_paused().await.unwrap());
        answer_tx.send(()).unwrap();
        assert!(settle.await.unwrap().is_ok());
        assert_eq!(sent.load(Ordering::SeqCst), 1);

        // 3. After the pause no settle call is started, and that does not depend on the
        // in-memory copy of the flag: the read of the preimage itself returns nothing.
        for in_memory_paused in [true, false] {
            opening_switch.set_paused(in_memory_paused);
            let sent_later = Arc::clone(&sent);
            settle_unless_paused(&db, &opening_switch, request_id, |_preimage| async move {
                sent_later.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .await
            .unwrap();
        }
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn daily_stats_query_parsing_is_strict() {
        assert_eq!(parse_daily_stats_query(None), Some(30));
        assert_eq!(parse_daily_stats_query(Some("")), Some(30));
        assert_eq!(parse_daily_stats_query(Some("days=1")), Some(1));
        assert_eq!(parse_daily_stats_query(Some("days=7")), Some(7));
        assert_eq!(parse_daily_stats_query(Some("days=30")), Some(30));
        assert_eq!(parse_daily_stats_query(Some("days=90")), Some(90));

        for bad in [
            "days=0",
            "days=91",
            "days=abc",
            "days=-1",
            "days=+7",
            "days=7.0",
            "days=",
            "days=7&days=30",
            "days=7&extra=1",
            "extra=1",
            "days=%37",
            "days",
        ] {
            assert_eq!(
                parse_daily_stats_query(Some(bad)),
                None,
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn acting_admin_header_enforced_on_authenticated_writes_without_side_effects() {
        use http_body_util::BodyExt;
        use hyper::HeaderMap;
        use hyper::header::HeaderName;

        use crate::ChannelOpeningSwitch;
        use crate::admin::auth::{ACTING_ADMIN_HEADER, SESSION_COOKIE_NAME};
        use crate::cache::SingleFlightCache;
        use crate::db::{Db, SESSION_TOUCH_INTERVAL_SECS, create_admin_session, insert_admin};

        let db = Db::open_in_memory().unwrap();
        let alice_pk = format!("02{}", "a".repeat(64));
        let bob_pk = format!("03{}", "b".repeat(64));
        let alice_token = "1".repeat(64);
        let alice_token_hash = hash_session_token(&alice_token);
        let now = crate::time::unix_now_secs();
        // Start the session far enough in the past that a `last_seen_at` refresh is due now,
        // while still well inside the 30-minute idle timeout.
        let initial_last_seen = now - SESSION_TOUCH_INTERVAL_SECS - 10;

        db.call({
            let alice_pk = alice_pk.clone();
            let bob_pk = bob_pk.clone();
            let alice_token_hash = alice_token_hash.clone();
            move |conn| {
                insert_admin(conn, &alice_pk, "Alice", initial_last_seen)?;
                insert_admin(conn, &bob_pk, "Bob", initial_last_seen)?;
                assert!(
                    create_admin_session(conn, &alice_token_hash, &alice_pk, &|| {
                        initial_last_seen
                    },)?
                    .is_some()
                );
                Ok(())
            }
        })
        .await
        .unwrap();

        let read_last_seen = || {
            let db = db.clone();
            let token_hash = alice_token_hash.clone();
            async move {
                db.call(move |conn| {
                    let ts: i64 = conn.query_row(
                        "SELECT last_seen_at FROM admin_session WHERE token_hash = ?1",
                        rusqlite::params![token_hash],
                        |row| row.get(0),
                    )?;
                    Ok(ts)
                })
                .await
                .unwrap()
            }
        };

        let opening_switch = ChannelOpeningSwitch::new(true, false);
        let handles = || AdminActionHandles {
            opening_switch: opening_switch.clone(),
            service_status_cache: SingleFlightCache::new(
                Duration::from_secs(30),
                Duration::from_secs(3),
            ),
            admin_overview_cache: SingleFlightCache::new(Duration::from_secs(5), Duration::ZERO),
            channel_wake: Arc::new(tokio::sync::Notify::new()),
            payment_wake: Arc::new(tokio::sync::Notify::new()),
        };

        let cookie_val = format!("{SESSION_COOKIE_NAME}={alice_token}");
        let acting_hdr = HeaderName::from_static(ACTING_ADMIN_HEADER);

        async fn response_json(resp: Response<Full<Bytes>>) -> (StatusCode, serde_json::Value) {
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (status, serde_json::from_slice(&bytes).unwrap())
        }

        // Helper mimicking the write path: gate first, only pause if the gate succeeds.
        let try_pause = |headers: HeaderMap| {
            let db = db.clone();
            let handles = handles();
            async move {
                let auth =
                    match require_admin_session_for_request(&db, &Method::POST, &headers, true)
                        .await
                    {
                        Ok(a) => a,
                        Err(resp) => return Err(resp),
                    };
                let outcome = set_channel_opening(
                    &db,
                    handles,
                    auth.token_hash,
                    auth.session.pubkey,
                    true,
                    Some("test pause".to_string()),
                )
                .await
                .unwrap();
                Ok(outcome)
            }
        };

        // 1. Unauthenticated POST without Dunder-Acting-Admin still returns 401 UNAUTHORIZED.
        let (st, val) = response_json(try_pause(HeaderMap::new()).await.unwrap_err()).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(val["code"], "UNAUTHORIZED");

        // 2. Authenticated POST with missing Dunder-Acting-Admin returns 400 ACTING_ADMIN_REQUIRED
        //    and leaves the pause switch, admin_action table, and last_seen_at untouched.
        let mut missing_h = HeaderMap::new();
        missing_h.insert(COOKIE, HeaderValue::from_str(&cookie_val).unwrap());
        let (st, val) = response_json(try_pause(missing_h).await.unwrap_err()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(val["code"], "ACTING_ADMIN_REQUIRED");
        assert!(!opening_switch.is_paused());
        assert!(!db.is_channel_opening_paused().await.unwrap());
        assert_eq!(
            db.list_admin_actions(None, 10).await.unwrap().actions.len(),
            0
        );
        assert_eq!(read_last_seen().await, initial_last_seen);

        // 3. Authenticated POST naming another existing admin (Bob) returns 409 ACTING_ADMIN_MISMATCH
        //    and leaves the pause switch, admin_action table, and last_seen_at untouched.
        let mut mismatch_h = HeaderMap::new();
        mismatch_h.insert(COOKIE, HeaderValue::from_str(&cookie_val).unwrap());
        mismatch_h.insert(acting_hdr.clone(), HeaderValue::from_str(&bob_pk).unwrap());
        let (st, val) = response_json(try_pause(mismatch_h).await.unwrap_err()).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(val["code"], "ACTING_ADMIN_MISMATCH");
        assert!(!opening_switch.is_paused());
        assert!(!db.is_channel_opening_paused().await.unwrap());
        assert_eq!(
            db.list_admin_actions(None, 10).await.unwrap().actions.len(),
            0
        );
        assert_eq!(read_last_seen().await, initial_last_seen);

        // 4. Authenticated GET does not require Dunder-Acting-Admin.
        let mut get_h = HeaderMap::new();
        get_h.insert(COOKIE, HeaderValue::from_str(&cookie_val).unwrap());
        assert!(
            require_admin_session_for_request(&db, &Method::GET, &get_h, false)
                .await
                .is_ok()
        );
        assert_eq!(read_last_seen().await, initial_last_seen);

        // 5. Authenticated POST with Alice's pubkey succeeds, refreshes last_seen_at, and
        //    records the pause under Alice.
        let mut ok_h = HeaderMap::new();
        ok_h.insert(COOKIE, HeaderValue::from_str(&cookie_val).unwrap());
        ok_h.insert(acting_hdr, HeaderValue::from_str(&alice_pk).unwrap());
        let done = try_pause(ok_h).await.unwrap();
        assert!(matches!(
            done,
            AdminWriteOutcome::Done(ref out) if out.changed && out.paused
        ));
        assert!(opening_switch.is_paused());
        assert!(db.is_channel_opening_paused().await.unwrap());
        assert!(read_last_seen().await >= now);
        let actions = db.list_admin_actions(None, 10).await.unwrap().actions;
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].admin_pubkey, alice_pk);
    }

    #[tokio::test]
    async fn self_removal_omits_clear_cookie_header_and_revokes_session() {
        use http_body_util::BodyExt;
        use hyper::HeaderMap;

        use crate::admin::auth::SESSION_COOKIE_NAME;
        use crate::db::{Db, create_admin_session, insert_admin};

        let db = Db::open_in_memory().unwrap();
        let alice_pk = format!("02{}", "a".repeat(64));
        let bob_pk = format!("03{}", "b".repeat(64));
        let alice_token = "1".repeat(64);
        let alice_token_hash = hash_session_token(&alice_token);
        let now = crate::time::unix_now_secs();

        let session = db
            .call({
                let alice_pk = alice_pk.clone();
                let bob_pk = bob_pk.clone();
                let alice_token_hash = alice_token_hash.clone();
                move |conn| {
                    insert_admin(conn, &alice_pk, "Alice", now)?;
                    insert_admin(conn, &bob_pk, "Bob", now)?;
                    Ok(create_admin_session(conn, &alice_token_hash, &alice_pk, &|| now)?.unwrap())
                }
            })
            .await
            .unwrap();

        let auth = AuthenticatedAdmin {
            session,
            token_hash: alice_token_hash.clone(),
        };

        let resp = delete_admin_response(&db, &auth, &alice_pk).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers().get(SET_COOKIE).is_none(),
            "self-removal must not send a clearing Set-Cookie header"
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let val: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(val["status"], "OK");
        assert_eq!(val["pubkey"], alice_pk);

        // The session row was deleted by ON DELETE CASCADE, so further requests get 401.
        let mut h = HeaderMap::new();
        h.insert(
            COOKIE,
            HeaderValue::from_str(&format!("{SESSION_COOKIE_NAME}={alice_token}")).unwrap(),
        );
        let err = require_admin_session_for_request(&db, &Method::GET, &h, false)
            .await
            .err()
            .expect("session must be revoked after self-removal");
        assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
    }
}
