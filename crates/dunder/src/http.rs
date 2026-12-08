use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    self, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, ALLOW, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, RETRY_AFTER,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, oneshot, watch};
use tokio::task::JoinSet;

use crate::ChannelOpeningSwitch;
use crate::admin::http::AdminNodeSnapshot;
use crate::admin::{self, LOGIN_TTL_SECS, LoginApprovalStore, MAX_LOGIN_APPROVALS};
use crate::cache::SingleFlightCache;
use crate::channels::{self, ChannelTimings};
use crate::client_ip::{self, ClientKey, TrustedProxies};
use crate::config::Config;
use crate::dashboard::{self, DashboardAssets};
use crate::db::{
    AdminDailyStats, AdminOverview, Db, InsertRequestOutcome, NewChannelRequest, OpenAttemptState,
    RequestKind, RequestState, WalletRequestSummary,
};
use crate::eligibility::{self, EligibilityError};
use crate::fees::{self, ChannelTerms, FeeError, FeeEstimate};
use crate::hex;
use crate::lightning_box::{
    self, LightningBoxRuntime, PATH_BOX_CONNECT, PATH_BOX_PAY_PREFIX, PATH_BOX_REGISTER,
    PATH_BOX_STATUS, PATH_WELL_KNOWN_LNURLP_PREFIX, PayMode,
};
use crate::lnd::{HoldInvoiceParams, Lnd, LndError, NodeInfo};
use crate::preimage::Preimage;
use crate::rate_limit::{
    FixedWindowLimiter, MAX_RATE_LIMIT_ENTRIES, MAX_REPLAY_ENTRIES, RATE_LIMIT_WINDOW,
    REPLAY_RETRY_AFTER_SECS, ReplayCache,
};
use crate::signed_request::{self, SignedRequestError, VerifiedSignedRequest};
use crate::time;

/// Maximum accepted HTTP request body size (16 KiB).
/// Bounds per-request memory allocation on the public API; larger payloads are
/// rejected with 413 without reading the remainder of the stream.
pub const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024;

/// Maximum time allowed to receive HTTP request headers on a connection.
/// Protects against slowloris clients holding sockets open while trickling headers.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum time allowed to read a request body after headers have been parsed.
/// Prevents slow-POST clients from tying up worker tasks.
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Overall wall-clock timeout for handling a single HTTP request.
/// Set above the default 30 s lnd RPC timeout so normal lnd timeouts return 503
/// while still bounding stalled multi-step requests.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);

/// Maximum number of concurrent TCP connections served at once.
/// Prevents socket and task exhaustion under connection floods.
pub const MAX_CONCURRENT_CONNECTIONS: usize = 256;

/// Maximum number of concurrent TCP connections accepted from a single non-proxy peer
/// (keyed by [`ClientKey`], so IPv6 is bucketed by `/64`). Prevents one host from holding
/// all [`MAX_CONCURRENT_CONNECTIONS`] slots with half-sent requests before headers arrive.
pub const MAX_CONCURRENT_CONNECTIONS_PER_PEER: usize = 16;

/// Maximum time to wait for active HTTP connections to drain on shutdown.
pub const SHUTDOWN_GRACE_TIMEOUT: Duration = Duration::from_secs(10);

/// Cache TTL for successful public unauthenticated GET responses so each triggers
/// at most one lnd call every 30 seconds.
pub const PUBLIC_CACHE_TTL: Duration = Duration::from_secs(30);

/// Shorter cache TTL for public GET responses caused by an lnd error so a brief
/// failure recovers quickly while still preventing public traffic from calling a
/// failing lnd more than once every 3 seconds per endpoint.
pub const PUBLIC_ERROR_CACHE_TTL: Duration = Duration::from_secs(3);

/// Cache TTL for `GET /admin/api/overview` counts so repeated dashboard loads do not
/// repeatedly scan `channel_request` on the SQLite connection shared with the payment worker.
pub const ADMIN_OVERVIEW_CACHE_TTL: Duration = Duration::from_secs(5);

/// Cache TTL for successful `GET /admin/api/node` responses so a refreshing dashboard
/// cannot hammer lnd.
pub const ADMIN_NODE_CACHE_TTL: Duration = Duration::from_secs(10);

/// Shorter cache TTL for failed `GET /admin/api/node` responses so a failing lnd is not
/// hammered while still recovering quickly.
pub const ADMIN_NODE_ERROR_CACHE_TTL: Duration = Duration::from_secs(3);

/// Cache TTL for successful `GET /admin/api/stats/daily` responses (keyed by `days`, 1..=90)
/// so repeated dashboard loads do not re-aggregate over the SQLite connection shared with the
/// payment worker.
pub const ADMIN_DAILY_STATS_CACHE_TTL: Duration = Duration::from_secs(60);

/// Shorter cache TTL for failed `GET /admin/api/stats/daily` responses so errors recover
/// quickly without letting rapid retries pile up on SQLite.
pub const ADMIN_DAILY_STATS_ERROR_CACHE_TTL: Duration = Duration::from_secs(3);

/// Maximum UTF-8 byte length of the optional `description` field on `/api/v1/register`.
pub const MAX_DESCRIPTION_BYTES: usize = 200;

/// Reference output size used by `GET /api/v1/estimate-fee`.
pub const ESTIMATE_FEE_REFERENCE_SAT: u64 = 100_000;

/// Maximum number of requests returned by `POST /api/v1/check-status`.
pub const CHECK_STATUS_LIMIT: usize = 20;

/// Extra margin (in seconds) added on top of `lnd.callTimeoutSecs` when counting
/// `registered` rows toward the unpaid-request cap past `expires_at`.
const UNPAID_CAP_EXPIRY_MARGIN_SECS: u64 = 5;

const WALLET_API_PREFIX: &str = "/api/v1/";
const PATH_INFO: &str = "/api/v1/info";
const PATH_SERVICE_STATUS: &str = "/api/v1/service-status";
const PATH_ESTIMATE_FEE: &str = "/api/v1/estimate-fee";
const PATH_REGISTER: &str = "/api/v1/register";
const PATH_PURCHASE: &str = "/api/v1/purchase";
const PATH_CHECK_STATUS: &str = "/api/v1/check-status";
const PATH_CLAIM: &str = "/api/v1/claim";

// gRPC status codes (tonic::Code) returned by lnd VerifyMessage on malformed signatures.
const GRPC_CODE_UNKNOWN: i32 = 2;
const GRPC_CODE_INVALID_ARGUMENT: i32 = 3;

const FALLBACK_INTERNAL_ERROR_JSON: &[u8] =
    br#"{"status":"ERROR","code":"INTERNAL_ERROR","reason":"Internal server error."}"#;

#[derive(Clone)]
struct CachedError;

/// Longest the lnd work behind one public `GET` may take. It is below `REQUEST_TIMEOUT`,
/// so a load always ends with something to cache (a failure is cached briefly) before the
/// request that started it is cancelled. Without it, a stalled lnd would have every
/// request start the load again. One load can be several lnd calls, each with its own
/// timeout (the first fee estimate also fetches an address), so the lnd call timeout
/// alone does not bound it.
const PUBLIC_LOAD_TIMEOUT: Duration = Duration::from_secs(35);

/// Runs the lnd work for a cache load under `PUBLIC_LOAD_TIMEOUT` and logs a failure.
async fn load_from_lnd<T>(
    what: &'static str,
    work: impl Future<Output = Result<T, LndError>>,
) -> Result<T, CachedError> {
    match tokio::time::timeout(PUBLIC_LOAD_TIMEOUT, work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => {
            log::warn!("{what} failed: {err}");
            Err(CachedError)
        }
        Err(_) => {
            log::warn!(
                "{what} did not finish within {}s",
                PUBLIC_LOAD_TIMEOUT.as_secs()
            );
            Err(CachedError)
        }
    }
}

pub(crate) struct HttpState {
    pub(crate) config: Config,
    pub(crate) expected_domain: String,
    pub(crate) expected_origin: String,
    pub(crate) admin_api_enabled: bool,
    /// When this process started serving, on the monotonic clock.
    started: Instant,
    node_info: NodeInfo,
    pub(crate) db: Db,
    pub(crate) lnd: Lnd,
    pub(crate) opening_switch: ChannelOpeningSwitch,
    channel_timings: ChannelTimings,
    pub(crate) channel_wake: Arc<Notify>,
    pub(crate) payment_wake: Arc<Notify>,
    pub(crate) trusted_proxies: TrustedProxies,
    pub(crate) login_approvals: LoginApprovalStore,
    ip_limiter: FixedWindowLimiter<ClientKey>,
    pubkey_limiter: FixedWindowLimiter<String>,
    replay_cache: ReplayCache,
    info_cache: SingleFlightCache<(), InfoResponse, CachedError>,
    // `Ok` = all lnd calls succeeded (30 s TTL); `Err` = degraded by an lnd error (3 s TTL).
    pub(crate) service_status_cache:
        SingleFlightCache<(), ServiceStatusResponse, ServiceStatusResponse>,
    estimate_fee_cache: SingleFlightCache<u32, FeeEstimate, CachedError>,
    pub(crate) admin_overview_cache: SingleFlightCache<(), AdminOverview, ()>,
    pub(crate) admin_node_cache: SingleFlightCache<(), AdminNodeSnapshot, ()>,
    pub(crate) admin_daily_stats_cache: SingleFlightCache<u32, AdminDailyStats, ()>,
    dashboard: Option<Arc<DashboardAssets>>,
    pub(crate) lightning_box: Option<LightningBoxRuntime>,
}

type PeerCounts = Arc<Mutex<HashMap<ClientKey, usize>>>;

struct PeerConnectionLimiter {
    max_per_peer: usize,
    counts: PeerCounts,
}

impl PeerConnectionLimiter {
    fn new(max_per_peer: usize) -> Self {
        Self {
            max_per_peer,
            counts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Acquires a per-peer connection slot, or returns `None` if the peer is at its cap.
    /// Peers in `trusted_proxies` are exempt because all proxied client traffic arrives from them.
    fn try_acquire(
        &self,
        peer_ip: IpAddr,
        trusted_proxies: &TrustedProxies,
    ) -> Option<PeerConnectionGuard> {
        if trusted_proxies.contains(peer_ip) {
            return Some(PeerConnectionGuard { inner: None });
        }

        let key = ClientKey::from_ip(peer_ip);
        let mut counts = self.counts.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned peer-connection mutex");
            poisoned.into_inner()
        });

        let current = counts.get(&key).copied().unwrap_or(0);
        if current >= self.max_per_peer {
            return None;
        }
        counts.insert(key, current + 1);
        Some(PeerConnectionGuard {
            inner: Some((key, Arc::clone(&self.counts))),
        })
    }
}

struct PeerConnectionGuard {
    inner: Option<(ClientKey, PeerCounts)>,
}

impl Drop for PeerConnectionGuard {
    fn drop(&mut self) {
        let Some((key, counts)) = self.inner.take() else {
            return;
        };
        let mut map = counts.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned peer-connection mutex");
            poisoned.into_inner()
        });
        if let Some(count) = map.get_mut(&key) {
            if *count <= 1 {
                map.remove(&key);
            } else {
                *count -= 1;
            }
        }
    }
}

impl HttpState {
    /// The Unix time this process started serving. Signed messages dated before it are
    /// refused, because the replay table does not survive a restart.
    ///
    /// It is worked out from the uptime on the monotonic clock and the wall clock now,
    /// not read once at startup: if the wall clock is stepped back after start, a fixed
    /// reading would refuse every wallet until the clock caught up with it again.
    fn process_started_at_secs(&self) -> i64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        // Subtracted at full resolution and rounded once: rounding the two readings
        // separately could put the result a second before the real start.
        let started = now.saturating_sub(self.started.elapsed());
        i64::try_from(started.as_secs()).unwrap_or(i64::MAX)
    }
}

/// Shared dependencies passed into [`serve`].
pub struct ServeConfig {
    pub config: Config,
    pub node_info: NodeInfo,
    pub db: Db,
    pub lnd: Lnd,
    pub opening_switch: ChannelOpeningSwitch,
    pub channel_timings: ChannelTimings,
    pub channel_wake: Arc<Notify>,
    pub payment_wake: Arc<Notify>,
    pub started: Instant,
    pub login_secret: [u8; 32],
    pub dashboard: Option<Arc<DashboardAssets>>,
    pub lightning_box: Option<LightningBoxRuntime>,
}

/// Starts the HTTP server on `listener` and runs until `shutdown_rx` fires,
/// then drains active connections gracefully and aborts/joins any stragglers.
pub async fn serve(
    listener: TcpListener,
    serve_cfg: ServeConfig,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let ServeConfig {
        config,
        node_info,
        db,
        lnd,
        opening_switch,
        channel_timings,
        channel_wake,
        payment_wake,
        started,
        login_secret,
        dashboard,
        lightning_box,
    } = serve_cfg;
    let expected_domain = config.public_domain_host().unwrap_or_default();
    let expected_origin = config.public_origin().unwrap_or_default();
    let admin_api_enabled = config.is_https_public_origin();
    if !admin_api_enabled {
        log::warn!(
            "admin API is disabled because publicDomain ({}) does not use https",
            config.public_domain
        );
    }
    let trusted_proxies = TrustedProxies::from_config(&config.limits.trusted_proxies)
        .unwrap_or_else(|err| {
            log::error!("failed to parse validated trustedProxies ({err}); trusting no proxies");
            TrustedProxies::default()
        });

    let state = Arc::new(HttpState {
        ip_limiter: FixedWindowLimiter::new(
            config.limits.requests_per_ip_per_minute,
            RATE_LIMIT_WINDOW,
            MAX_RATE_LIMIT_ENTRIES,
        ),
        pubkey_limiter: FixedWindowLimiter::new(
            config.limits.signed_requests_per_pubkey_per_minute,
            RATE_LIMIT_WINDOW,
            MAX_RATE_LIMIT_ENTRIES,
        ),
        replay_cache: ReplayCache::new(MAX_REPLAY_ENTRIES),
        info_cache: SingleFlightCache::new(PUBLIC_CACHE_TTL, PUBLIC_ERROR_CACHE_TTL),
        service_status_cache: SingleFlightCache::new(PUBLIC_CACHE_TTL, PUBLIC_ERROR_CACHE_TTL),
        estimate_fee_cache: SingleFlightCache::new(PUBLIC_CACHE_TTL, PUBLIC_ERROR_CACHE_TTL),
        admin_overview_cache: SingleFlightCache::new(ADMIN_OVERVIEW_CACHE_TTL, Duration::ZERO),
        admin_node_cache: SingleFlightCache::new(ADMIN_NODE_CACHE_TTL, ADMIN_NODE_ERROR_CACHE_TTL),
        admin_daily_stats_cache: SingleFlightCache::new(
            ADMIN_DAILY_STATS_CACHE_TTL,
            ADMIN_DAILY_STATS_ERROR_CACHE_TTL,
        ),
        dashboard,
        lightning_box,
        login_approvals: LoginApprovalStore::new(login_secret, MAX_LOGIN_APPROVALS, LOGIN_TTL_SECS),
        config,
        expected_domain,
        expected_origin,
        admin_api_enabled,
        started,
        node_info,
        db,
        lnd,
        opening_switch,
        channel_timings,
        channel_wake,
        payment_wake,
        trusted_proxies,
    });

    let conn_semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let peer_conn_limiter = PeerConnectionLimiter::new(MAX_CONCURRENT_CONNECTIONS_PER_PEER);
    let (graceful_tx, _) = watch::channel(());
    let mut conn_tasks: JoinSet<()> = JoinSet::new();

    loop {
        let permit = loop {
            tokio::select! {
                _ = &mut shutdown_rx => break None,
                Some(_) = conn_tasks.join_next(), if !conn_tasks.is_empty() => {}
                permit = Arc::clone(&conn_semaphore).acquire_owned() => match permit {
                    Ok(p) => break Some(p),
                    Err(_) => break None,
                }
            }
        };
        let Some(permit) = permit else {
            break;
        };

        let accepted = loop {
            tokio::select! {
                _ = &mut shutdown_rx => break None,
                Some(_) = conn_tasks.join_next(), if !conn_tasks.is_empty() => {}
                res = listener.accept() => break Some(res),
            }
        };
        let Some(accepted) = accepted else {
            drop(permit);
            break;
        };

        let (stream, peer_addr) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                log::warn!("failed to accept TCP connection: {err}");
                drop(permit);
                continue;
            }
        };

        let Some(peer_guard) =
            peer_conn_limiter.try_acquire(peer_addr.ip(), &state.trusted_proxies)
        else {
            log::debug!("closing connection from {peer_addr}: per-peer connection cap reached");
            drop(stream);
            drop(permit);
            continue;
        };

        let state = Arc::clone(&state);
        let mut graceful_rx = graceful_tx.subscribe();

        conn_tasks.spawn(async move {
            let _permit = permit;
            let _peer_guard = peer_guard;
            let io = TokioIo::new(stream);
            let service = service_fn(move |req| {
                let state = Arc::clone(&state);
                async move { Ok::<_, Infallible>(handle_request(state, peer_addr, req).await) }
            });

            // `with_upgrades()` resolves immediately once a `101 Switching Protocols` response
            // is flushed and the underlying TCP stream is handed off to `hyper::upgrade::on`,
            // so this task exits and returns `_permit` and `_peer_guard` right away.
            let conn = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .serve_connection(io, service)
                .with_upgrades();
            tokio::pin!(conn);

            let res = tokio::select! {
                res = &mut conn => res,
                _ = graceful_rx.changed() => {
                    conn.as_mut().graceful_shutdown();
                    conn.await
                }
            };

            if let Err(err) = res {
                log::debug!("HTTP connection from {peer_addr} ended with error: {err}");
            }
        });
    }

    let _ = graceful_tx.send(());
    if let Some(lb) = &state.lightning_box {
        lb.hub.close_all_for_shutdown();
    }

    let ws_tasks = state.lightning_box.as_ref().map(|lb| lb.ws_tasks.clone());
    let drain = async {
        let http_drain = async { while conn_tasks.join_next().await.is_some() {} };
        let ws_drain = async {
            if let Some(tasks) = &ws_tasks {
                tasks.wait_all().await;
            }
        };
        tokio::join!(http_drain, ws_drain);
    };
    if tokio::time::timeout(SHUTDOWN_GRACE_TIMEOUT, drain)
        .await
        .is_err()
    {
        let ws_remaining = ws_tasks.as_ref().map_or(0, |t| t.len());
        log::warn!(
            "timed out waiting {}s for {} active HTTP connection(s) and {} WebSocket connection(s) to close; aborting remaining tasks",
            SHUTDOWN_GRACE_TIMEOUT.as_secs(),
            conn_tasks.len(),
            ws_remaining,
        );
        conn_tasks.abort_all();
        while conn_tasks.join_next().await.is_some() {}
        if let Some(tasks) = &ws_tasks {
            tasks.abort_all();
            tasks.wait_all().await;
        }
    }
    log::info!("http server stopped cleanly");
}

/// CORS is enabled ONLY for paths that literally start with `/api/v1/`.
/// Admin endpoints (under `/admin/`) and any non-`/api/v1/` path never receive CORS headers.
fn is_wallet_api_path(raw_path: &str) -> bool {
    raw_path.starts_with(WALLET_API_PREFIX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route<'a> {
    Info,
    ServiceStatus,
    EstimateFee,
    Register,
    Purchase,
    CheckStatus,
    Claim,
    BoxStatus,
    BoxRegister,
    BoxConnect,
    LnurlPayTerms { name: &'a str },
    LnurlPayCallback { pay_id: &'a str, mode: PayMode },
}

impl<'a> Route<'a> {
    /// Matches the exact raw path without percent-decoding or trailing-slash tolerance.
    fn match_exact(raw_path: &'a str, lightning_box_enabled: bool) -> Option<Self> {
        match raw_path {
            PATH_INFO => return Some(Self::Info),
            PATH_SERVICE_STATUS => return Some(Self::ServiceStatus),
            PATH_ESTIMATE_FEE => return Some(Self::EstimateFee),
            PATH_REGISTER => return Some(Self::Register),
            PATH_PURCHASE => return Some(Self::Purchase),
            PATH_CHECK_STATUS => return Some(Self::CheckStatus),
            PATH_CLAIM => return Some(Self::Claim),
            PATH_BOX_STATUS if lightning_box_enabled => return Some(Self::BoxStatus),
            PATH_BOX_REGISTER if lightning_box_enabled => return Some(Self::BoxRegister),
            PATH_BOX_CONNECT if lightning_box_enabled => return Some(Self::BoxConnect),
            _ => {}
        }

        if !lightning_box_enabled {
            return None;
        }

        if let Some(name) = raw_path.strip_prefix(PATH_WELL_KNOWN_LNURLP_PREFIX)
            && !name.is_empty()
            && !name.contains('/')
        {
            return Some(Self::LnurlPayTerms { name });
        }

        if let Some(rest) = raw_path.strip_prefix(PATH_BOX_PAY_PREFIX)
            && let Some((pay_id, mode_str)) = rest.split_once('/')
            && !mode_str.contains('/')
            && hex::is_lower_hex(pay_id, 32)
        {
            let mode = match mode_str {
                "wallet" => PayMode::Wallet,
                "custodial" => PayMode::Custodial,
                _ => return None,
            };
            return Some(Self::LnurlPayCallback { pay_id, mode });
        }

        None
    }

    const fn method(self) -> Method {
        match self {
            Self::Info
            | Self::ServiceStatus
            | Self::EstimateFee
            | Self::BoxConnect
            | Self::LnurlPayTerms { .. }
            | Self::LnurlPayCallback { .. } => Method::GET,
            Self::Register
            | Self::Purchase
            | Self::CheckStatus
            | Self::Claim
            | Self::BoxStatus
            | Self::BoxRegister => Method::POST,
        }
    }

    const fn allow_header(self) -> &'static str {
        match self {
            Self::Info
            | Self::ServiceStatus
            | Self::EstimateFee
            | Self::BoxConnect
            | Self::LnurlPayTerms { .. }
            | Self::LnurlPayCallback { .. } => "GET, OPTIONS",
            Self::Register
            | Self::Purchase
            | Self::CheckStatus
            | Self::Claim
            | Self::BoxStatus
            | Self::BoxRegister => "POST, OPTIONS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestArea {
    WalletApi,
    AdminApi,
    Dashboard,
    Other,
}

fn classify_request_area(
    raw_path: &str,
    has_dashboard: bool,
    lightning_box_enabled: bool,
) -> RequestArea {
    if is_wallet_api_path(raw_path)
        || (lightning_box_enabled && raw_path.starts_with(PATH_WELL_KNOWN_LNURLP_PREFIX))
    {
        RequestArea::WalletApi
    } else if admin::http::is_admin_api_path(raw_path) {
        RequestArea::AdminApi
    } else if has_dashboard && dashboard::is_dashboard_path(raw_path) {
        RequestArea::Dashboard
    } else {
        RequestArea::Other
    }
}

async fn handle_request(
    state: Arc<HttpState>,
    peer_addr: SocketAddr,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let raw_path = req.uri().path().to_string();
    let area = classify_request_area(
        &raw_path,
        state.dashboard.is_some(),
        state.lightning_box.is_some(),
    );

    // Boxed, so the handler's state lives on the heap and not in the frames of the
    // connection task that polls it.
    let dispatch = Box::pin(dispatch_request(state, peer_addr, req, &raw_path, area));
    let response = match tokio::time::timeout(REQUEST_TIMEOUT, dispatch).await {
        Ok(resp) => resp,
        Err(_) => {
            log::warn!("HTTP request timed out on {raw_path}");
            error_response(
                StatusCode::GATEWAY_TIMEOUT,
                "REQUEST_TIMEOUT",
                "The request timed out.",
                None,
            )
        }
    };

    // A `HEAD` answer is built exactly like the `GET` answer: hyper leaves the body out on
    // the wire and reports its length, so `HEAD` and `GET` cannot drift apart.
    match area {
        RequestArea::WalletApi if response.status() != StatusCode::SWITCHING_PROTOCOLS => {
            with_wallet_cors(response)
        }
        RequestArea::WalletApi => response,
        RequestArea::AdminApi => admin::http::with_no_store(response),
        RequestArea::Dashboard => dashboard::with_security_headers(response),
        RequestArea::Other => response,
    }
}

async fn dispatch_request(
    state: Arc<HttpState>,
    peer_addr: SocketAddr,
    req: Request<Incoming>,
    raw_path: &str,
    area: RequestArea,
) -> Response<Full<Bytes>> {
    // Per-IP rate limit applies to every `/api/v1/`, `/.well-known/lnurlp/` (when Lightning
    // Box is on), `/admin/api/`, and dashboard request before reading the body, verifying
    // any signature, or calling lnd.
    let client_key = if matches!(
        area,
        RequestArea::WalletApi | RequestArea::AdminApi | RequestArea::Dashboard
    ) {
        let xff_values: Vec<&[u8]> = req
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .map(HeaderValue::as_bytes)
            .collect();
        let client_ip =
            client_ip::resolve_client_ip(peer_addr.ip(), xff_values, &state.trusted_proxies);
        let key = ClientKey::from_ip(client_ip);
        if let Err(exceeded) = state.ip_limiter.check(key) {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                "Too many requests. Try again later.",
                Some(exceeded.retry_after_secs),
            );
        }
        Some(key)
    } else {
        None
    };

    if area == RequestArea::AdminApi {
        return Box::pin(admin::http::dispatch_admin_request(
            &state, peer_addr, req, raw_path,
        ))
        .await;
    }

    if area == RequestArea::Dashboard
        && let Some(dashboard) = state.dashboard.as_deref()
    {
        return dashboard::serve_request(dashboard, req.method(), raw_path);
    }

    let Some(route) = Route::match_exact(raw_path, state.lightning_box.is_some()) else {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None);
    };

    if req.method() == Method::OPTIONS && area == RequestArea::WalletApi {
        return cors_preflight_response(route);
    }

    if *req.method() != route.method() {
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

    match route {
        Route::Info => handle_info(&state).await,
        Route::ServiceStatus => handle_service_status(&state).await,
        Route::EstimateFee => handle_estimate_fee(&state, req.uri().query()).await,
        Route::Register => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_register(&state, &body).await
        }
        Route::Purchase => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_purchase(&state, &body).await
        }
        Route::CheckStatus => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_check_status(&state, &body).await
        }
        Route::Claim => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            handle_claim(&state, &body).await
        }
        Route::BoxStatus => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            lightning_box::handle_status(&state, &body).await
        }
        Route::BoxRegister => {
            let body = match read_request_body(req).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            lightning_box::handle_register(&state, &body).await
        }
        Route::BoxConnect => {
            let key = client_key.unwrap_or_else(|| ClientKey::from_ip(peer_addr.ip()));
            lightning_box::handle_connect(state, peer_addr, key, req)
        }
        Route::LnurlPayTerms { name } => lightning_box::handle_lnurl_pay_terms(&state, name).await,
        Route::LnurlPayCallback { pay_id, mode } => {
            lightning_box::handle_lnurl_pay_callback(&state, pay_id, mode, req.uri().query()).await
        }
    }
}

fn with_wallet_cors(mut resp: Response<Full<Bytes>>) -> Response<Full<Bytes>> {
    resp.headers_mut()
        .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    resp
}

fn cors_preflight_response(route: Route<'_>) -> Response<Full<Bytes>> {
    let mut resp = json_response(StatusCode::OK, &OkResponse { status: "OK" });
    let headers = resp.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    if let Ok(methods) = HeaderValue::from_str(route.allow_header()) {
        headers.insert(ACCESS_CONTROL_ALLOW_METHODS, methods);
    }
    headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type"),
    );
    headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
    resp
}

enum BodyReadError {
    TooLarge,
    Hyper(hyper::Error),
}

pub(crate) async fn read_request_body(
    req: Request<Incoming>,
) -> Result<Vec<u8>, Response<Full<Bytes>>> {
    if let Some(cl) = req.headers().get(CONTENT_LENGTH)
        && let Ok(cl_str) = cl.to_str()
        && let Ok(cl_len) = cl_str.trim().parse::<usize>()
        && cl_len > MAX_REQUEST_BODY_BYTES
    {
        return Err(error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "PAYLOAD_TOO_LARGE",
            "Request body exceeds the 16 KiB limit.",
            None,
        ));
    }

    match tokio::time::timeout(
        BODY_READ_TIMEOUT,
        read_body_limited(req.into_body(), MAX_REQUEST_BODY_BYTES),
    )
    .await
    {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(BodyReadError::TooLarge)) => Err(error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "PAYLOAD_TOO_LARGE",
            "Request body exceeds the 16 KiB limit.",
            None,
        )),
        Ok(Err(BodyReadError::Hyper(err))) => {
            log::debug!("failed to read HTTP request body: {err}");
            Err(error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Failed to read request body.",
                None,
            ))
        }
        Err(_) => Err(error_response(
            StatusCode::REQUEST_TIMEOUT,
            "REQUEST_TIMEOUT",
            "Timed out while reading request body.",
            None,
        )),
    }
}

async fn read_body_limited(mut body: Incoming, max_bytes: usize) -> Result<Vec<u8>, BodyReadError> {
    let mut buf = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(BodyReadError::Hyper)?;
        if let Ok(data) = frame.into_data() {
            if buf.len().saturating_add(data.len()) > max_bytes {
                return Err(BodyReadError::TooLarge);
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(buf)
}

#[derive(Serialize)]
struct OkResponse {
    status: &'static str,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    status: &'static str,
    code: &'a str,
    reason: &'a str,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct InfoResponse {
    status: &'static str,
    identity_pubkey: String,
    alias: String,
    uri: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReceiveStatus {
    available: bool,
    fee_sat: Option<u64>,
    min_payment_sat: Option<u64>,
    max_payment_sat: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PurchaseStatus {
    available: bool,
    min_channel_capacity_sat: u64,
    max_channel_capacity_sat: u64,
    base_fee_sat: u64,
    fee_rate_ppm: u64,
    on_chain_fee_sat: Option<u64>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceStatusResponse {
    status: &'static str,
    uri: String,
    receive: ReceiveStatus,
    purchase: PurchaseStatus,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EstimateFeeResponse {
    status: &'static str,
    fee_sat: u64,
    fee_rate_sat_per_vbyte: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RegisterData {
    amount_sat: u64,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PurchaseData {
    capacity_sat: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckStatusData {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimData {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaimResponse {
    status: &'static str,
    owed: Option<ClaimOwedItem>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaimOwedItem {
    request_id: i64,
    payment_hash: String,
    kind: &'static str,
    channel_capacity_sat: i64,
    push_sat: i64,
    status: &'static str,
    retry_at_unix: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChannelRequestResponse {
    status: &'static str,
    payment_request: String,
    payment_hash: String,
    invoice_amount_msat: i64,
    fee_sat: u64,
    capacity_sat: i64,
    push_sat: i64,
    expires_at: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckStatusResponse {
    status: &'static str,
    requests: Vec<WalletRequestItem>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WalletRequestItem {
    payment_hash: String,
    kind: &'static str,
    state: &'static str,
    invoice_amount_msat: i64,
    fee_msat: i64,
    capacity_sat: i64,
    push_sat: i64,
    channel_point: Option<String>,
    created_at: i64,
    expires_at: i64,
    payment_request: Option<String>,
}

impl From<WalletRequestSummary> for WalletRequestItem {
    fn from(row: WalletRequestSummary) -> Self {
        Self {
            payment_hash: row.payment_hash,
            kind: row.kind.as_str(),
            state: row.state.as_str(),
            invoice_amount_msat: row.invoice_amount_msat,
            fee_msat: row.fee_msat,
            capacity_sat: row.capacity_sat,
            push_sat: row.push_sat,
            channel_point: row.channel_point,
            created_at: row.created_at,
            expires_at: row.expires_at,
            payment_request: row.payment_request,
        }
    }
}

async fn handle_info(state: &HttpState) -> Response<Full<Bytes>> {
    let result = state
        .info_cache
        .get_or_load((), || async {
            let info = load_from_lnd("GET /api/v1/info GetInfo", state.lnd.get_info()).await?;
            let uri = format!(
                "{}@{}",
                info.identity_pubkey, state.config.lnd.public_node_address
            );
            Ok(InfoResponse {
                status: "OK",
                identity_pubkey: info.identity_pubkey,
                alias: info.alias,
                uri,
            })
        })
        .await;

    match result {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(CachedError) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "Lightning node information is temporarily unavailable.",
            None,
        ),
    }
}

async fn handle_service_status(state: &HttpState) -> Response<Full<Bytes>> {
    let result = state
        .service_status_cache
        .get_or_load((), || async {
            let uri = format!(
                "{}@{}",
                state.node_info.identity_pubkey, state.config.lnd.public_node_address
            );

            let opening_enabled = state.opening_switch.is_enabled();
            let receive_enabled = opening_enabled && state.config.receive.enabled;
            let purchase_enabled = opening_enabled && state.config.purchase.enabled;
            let receive_cap = fees::receive_channel_capacity_sat(&state.config.receive).ok();
            let purchase_min_cap = state.config.purchase.min_channel_capacity_sat;
            // The two estimates run at the same time and each is bounded by
            // `PUBLIC_LOAD_TIMEOUT`, so the load ends before the request timeout does.
            let receive_request = receive_enabled.then_some(receive_cap).flatten();
            let shared = receive_request == Some(purchase_min_cap);
            let purchase_request = (purchase_enabled && !shared).then_some(purchase_min_cap);
            let estimate = |what: &'static str, capacity_sat: Option<u64>| async move {
                let capacity_sat = capacity_sat?;
                Some(
                    load_from_lnd(what, state.lnd.estimate_open_fee(capacity_sat))
                        .await
                        .ok(),
                )
            };
            let (receive_result, purchase_result) = tokio::join!(
                estimate(
                    "GET /api/v1/service-status receive EstimateFee",
                    receive_request
                ),
                estimate(
                    "GET /api/v1/service-status purchase EstimateFee",
                    purchase_request
                )
            );
            // `Some(None)` is an estimate that was asked for and failed.
            let had_lnd_error = receive_result == Some(None) || purchase_result == Some(None);
            let receive_estimate = receive_result.flatten();
            let purchase_estimate = if !purchase_enabled {
                None
            } else if shared {
                receive_estimate
            } else {
                purchase_result.flatten()
            };

            let receive = match receive_estimate {
                Some(est) => {
                    let fee_ok = !fees::is_fee_too_high(est, &state.config.on_chain_fee);
                    let charged = fees::charged_on_chain_fee_sat(
                        est.fee_sat,
                        state.config.on_chain_fee.user_fee_percent,
                    )
                    .ok();
                    let min_pay = charged
                        .and_then(|c| fees::receive_min_payment_sat(c, &state.config.receive).ok());
                    let available = receive_enabled
                        && fee_ok
                        && min_pay.is_some_and(|min| min <= state.config.receive.max_payment_sat);
                    ReceiveStatus {
                        available,
                        fee_sat: charged,
                        min_payment_sat: min_pay,
                        max_payment_sat: state.config.receive.max_payment_sat,
                    }
                }
                None => ReceiveStatus {
                    available: false,
                    fee_sat: None,
                    min_payment_sat: None,
                    max_payment_sat: state.config.receive.max_payment_sat,
                },
            };

            let purchase = match purchase_estimate {
                Some(est) => {
                    let charged = fees::charged_on_chain_fee_sat(
                        est.fee_sat,
                        state.config.on_chain_fee.user_fee_percent,
                    )
                    .ok();
                    let terms_ok = fees::compute_purchase_terms(
                        purchase_min_cap,
                        est,
                        &state.config.on_chain_fee,
                        &state.config.purchase,
                    )
                    .is_ok();
                    PurchaseStatus {
                        available: purchase_enabled && terms_ok,
                        min_channel_capacity_sat: state.config.purchase.min_channel_capacity_sat,
                        max_channel_capacity_sat: state.config.purchase.max_channel_capacity_sat,
                        base_fee_sat: state.config.purchase.base_fee_sat,
                        fee_rate_ppm: state.config.purchase.fee_rate_ppm,
                        on_chain_fee_sat: charged,
                    }
                }
                None => PurchaseStatus {
                    available: false,
                    min_channel_capacity_sat: state.config.purchase.min_channel_capacity_sat,
                    max_channel_capacity_sat: state.config.purchase.max_channel_capacity_sat,
                    base_fee_sat: state.config.purchase.base_fee_sat,
                    fee_rate_ppm: state.config.purchase.fee_rate_ppm,
                    on_chain_fee_sat: None,
                },
            };

            let resp = ServiceStatusResponse {
                status: "OK",
                uri,
                receive,
                purchase,
            };
            if had_lnd_error { Err(resp) } else { Ok(resp) }
        })
        .await;

    match result {
        Ok(resp) | Err(resp) => json_response(StatusCode::OK, &resp),
    }
}

/// Parses the optional `targetConf` query parameter (1..=1008, default 1).
fn parse_target_conf_query(query: Option<&str>) -> Option<u32> {
    let Some(q) = query else {
        return Some(1);
    };
    if q.is_empty() {
        return Some(1);
    }
    let val_str = q.strip_prefix("targetConf=")?;
    if val_str.is_empty() || !val_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parsed: u32 = val_str.parse().ok()?;
    if (1..=1008).contains(&parsed) {
        Some(parsed)
    } else {
        None
    }
}

async fn handle_estimate_fee(state: &HttpState, query: Option<&str>) -> Response<Full<Bytes>> {
    let Some(target_conf) = parse_target_conf_query(query) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "targetConf must be an integer between 1 and 1008.",
            None,
        );
    };

    let result = state
        .estimate_fee_cache
        .get_or_load(target_conf, || {
            load_from_lnd(
                "GET /api/v1/estimate-fee EstimateFee",
                state
                    .lnd
                    .estimate_fee(ESTIMATE_FEE_REFERENCE_SAT, target_conf),
            )
        })
        .await;

    match result {
        Ok(est) => json_response(
            StatusCode::OK,
            &EstimateFeeResponse {
                status: "OK",
                fee_sat: est.fee_sat,
                fee_rate_sat_per_vbyte: est.fee_rate_sat_per_vbyte,
            },
        ),
        Err(CachedError) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "Fee estimation is temporarily unavailable.",
            None,
        ),
    }
}

#[derive(Debug)]
pub(crate) enum VerifyWalletRequestError<E> {
    SignedRequest(SignedRequestError),
    InvalidData(E),
    InvalidSignature,
    LndUnavailable,
}

pub(crate) async fn verify_wallet_request<T, E, V>(
    state: &HttpState,
    body: &[u8],
    endpoint: &'static str,
    validate_data: V,
) -> Result<VerifiedSignedRequest<T>, VerifyWalletRequestError<E>>
where
    T: DeserializeOwned,
    V: FnOnce(&T) -> Result<(), E>,
{
    let parsed = signed_request::parse_signed_request::<T>(
        body,
        endpoint,
        &state.expected_domain,
        time::unix_now_secs(),
        state.process_started_at_secs(),
    )
    .map_err(VerifyWalletRequestError::SignedRequest)?;

    // Validate endpoint-specific data constraints before making any lnd RPC.
    validate_data(&parsed.data).map_err(VerifyWalletRequestError::InvalidData)?;

    let verified = match state
        .lnd
        .verify_message(parsed.message.as_bytes(), &parsed.signature)
        .await
    {
        Ok(v) => v,
        Err(LndError::Rpc {
            code: GRPC_CODE_UNKNOWN | GRPC_CODE_INVALID_ARGUMENT,
            from_lnd: true,
            message,
            ..
        }) => {
            log::debug!("VerifyMessage rejected signature on {endpoint}: {message}");
            return Err(VerifyWalletRequestError::InvalidSignature);
        }
        Err(err) => {
            log::error!("VerifyMessage RPC failed on {endpoint}: {err}");
            return Err(VerifyWalletRequestError::LndUnavailable);
        }
    };

    // lnd's `valid` flag is intentionally ignored; the recovered pubkey is the proof.
    signed_request::complete_verification(
        parsed,
        &verified.pubkey,
        &state.replay_cache,
        &state.pubkey_limiter,
        state.process_started_at_secs(),
    )
    .map_err(VerifyWalletRequestError::SignedRequest)
}

pub(crate) async fn verify_wallet_post<T, V>(
    state: &HttpState,
    body: &[u8],
    endpoint: &'static str,
    validate_data: V,
) -> Result<VerifiedSignedRequest<T>, Response<Full<Bytes>>>
where
    T: DeserializeOwned,
    V: FnOnce(&T) -> Result<(), Response<Full<Bytes>>>,
{
    verify_wallet_request(state, body, endpoint, validate_data)
        .await
        .map_err(|err| match err {
            VerifyWalletRequestError::SignedRequest(e) => signed_request_error_response(e),
            VerifyWalletRequestError::InvalidData(resp) => resp,
            VerifyWalletRequestError::InvalidSignature => error_response(
                StatusCode::UNAUTHORIZED,
                "INVALID_SIGNATURE",
                "Signature verification failed.",
                None,
            ),
            VerifyWalletRequestError::LndUnavailable => error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "Unable to verify request signature right now.",
                None,
            ),
        })
}

async fn handle_register(state: &HttpState, body: &[u8]) -> Response<Full<Bytes>> {
    let verified = match verify_wallet_post::<RegisterData, _>(state, body, PATH_REGISTER, |data| {
        if let Some(desc) = &data.description
            && desc.len() > MAX_DESCRIPTION_BYTES
        {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Description must be at most 200 bytes.",
                None,
            ));
        }
        Ok(())
    })
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let memo = verified.data.description.unwrap_or_default();
    handle_channel_request(
        state,
        RequestKind::Receive,
        verified.pubkey,
        ChannelRequestInput::Receive {
            amount_sat: verified.data.amount_sat,
        },
        memo,
    )
    .await
}

async fn handle_purchase(state: &HttpState, body: &[u8]) -> Response<Full<Bytes>> {
    let verified =
        match verify_wallet_post::<PurchaseData, _>(state, body, PATH_PURCHASE, |_| Ok(())).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let memo = format!(
        "Dunder channel purchase ({} sat)",
        verified.data.capacity_sat
    );
    handle_channel_request(
        state,
        RequestKind::Purchase,
        verified.pubkey,
        ChannelRequestInput::Purchase {
            capacity_sat: verified.data.capacity_sat,
        },
        memo,
    )
    .await
}

enum ChannelRequestInput {
    Receive { amount_sat: u64 },
    Purchase { capacity_sat: u64 },
}

/// Shared execution path for `POST /api/v1/register` (A) and `POST /api/v1/purchase` (B).
async fn handle_channel_request(
    state: &HttpState,
    kind: RequestKind,
    pubkey: String,
    input: ChannelRequestInput,
    memo: String,
) -> Response<Full<Bytes>> {
    // Check product switch and static bounds before estimating fees.
    let target_capacity_sat = match (&input, kind) {
        (ChannelRequestInput::Receive { amount_sat }, RequestKind::Receive) => {
            if !state.opening_switch.is_enabled() || !state.config.receive.enabled {
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "PRODUCT_DISABLED",
                    "Receive-on-demand channels are currently unavailable.",
                    None,
                );
            }
            if *amount_sat == 0 || *amount_sat > state.config.receive.max_payment_sat {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "AMOUNT_OUT_OF_RANGE",
                    "Requested amount is outside the allowed limits.",
                    None,
                );
            }
            match fees::receive_channel_capacity_sat(&state.config.receive) {
                Ok(cap) => cap,
                Err(err) => {
                    log::error!("invalid receive channel capacity configuration: {err}");
                    return internal_error_response();
                }
            }
        }
        (ChannelRequestInput::Purchase { capacity_sat }, RequestKind::Purchase) => {
            if !state.opening_switch.is_enabled() || !state.config.purchase.enabled {
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "PRODUCT_DISABLED",
                    "Channel purchases are currently unavailable.",
                    None,
                );
            }
            if *capacity_sat < state.config.purchase.min_channel_capacity_sat
                || *capacity_sat > state.config.purchase.max_channel_capacity_sat
            {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "CAPACITY_OUT_OF_RANGE",
                    "Requested channel capacity is outside the allowed limits.",
                    None,
                );
            }
            *capacity_sat
        }
        _ => return internal_error_response(),
    };

    let estimate = match eligibility::check_request_eligibility(
        &state.config,
        &state.opening_switch,
        &state.db,
        &state.lnd,
        kind,
        &pubkey,
        target_capacity_sat,
        None,
    )
    .await
    {
        Ok(est) => est,
        Err(err) => return eligibility_error_response(err),
    };

    let terms = match compute_terms(&state.config, &input, estimate) {
        Ok(t) => t,
        Err(err) => return fee_error_response(err),
    };

    // Generate the 32-byte preimage and its SHA-256 payment hash.
    let preimage = match Preimage::generate() {
        Ok(p) => p,
        Err(err) => {
            log::error!("failed to generate random preimage: {err}");
            return internal_error_response();
        }
    };
    let payment_hash_bytes = preimage.payment_hash();
    let payment_hash_hex = hex::encode(&payment_hash_bytes);

    let Ok(expiry_secs_i64) = i64::try_from(state.config.invoice.expiry_secs) else {
        log::error!("invoice.expirySecs overflows i64");
        return internal_error_response();
    };

    // Store first (invoice and lnd_add_index NULL) inside a single BEGIN IMMEDIATE transaction enforcing caps.
    let new_req = NewChannelRequest {
        kind,
        pubkey,
        payment_hash: payment_hash_hex.clone(),
        preimage,
        invoice: None,
        lnd_add_index: None,
        invoice_amount_msat: terms.invoice_amount_msat,
        fee_msat: terms.fee_msat,
        capacity_sat: terms.capacity_sat,
        push_sat: terms.push_sat,
        // Both are set by the insert, once it holds the write transaction.
        created_at: 0,
        expires_at: 0,
    };

    let unpaid_expiry_grace_secs = state
        .config
        .lnd
        .call_timeout_secs
        .saturating_add(UNPAID_CAP_EXPIRY_MARGIN_SECS);
    let (request_id, expires_at) = match state
        .db
        .insert_channel_request_with_cap(
            new_req,
            expiry_secs_i64,
            state.config.limits.max_unpaid_requests_per_pubkey,
            unpaid_expiry_grace_secs,
        )
        .await
    {
        Ok(InsertRequestOutcome::Inserted { id, expires_at }) => (id, expires_at),
        Ok(InsertRequestOutcome::TooManyUnpaidRequests) => {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "TOO_MANY_UNPAID_REQUESTS",
                "Too many unpaid requests. Pay or wait for an earlier invoice to expire first.",
                None,
            );
        }
        Ok(InsertRequestOutcome::IncompletePaidRequest) => {
            return error_response(
                StatusCode::CONFLICT,
                "INCOMPLETE_PAID_REQUEST",
                "A previous paid request is still being completed.",
                None,
            );
        }
        Err(err) => {
            log::error!("failed to insert channel_request: {err}");
            return internal_error_response();
        }
    };

    // Tell the payment worker now, not only once the invoice exists: if this handler is
    // dropped below (the wallet closed the connection), the invoice may still be created
    // and paid, and the worker must already be watching the request.
    state.payment_wake.notify_one();

    // Only after the row is committed, create the hold invoice on lnd.
    // On failure or timeout, leave the row intact so M3 can reconcile its state with lnd.
    let hold_invoice = match state
        .lnd
        .add_hold_invoice(HoldInvoiceParams {
            payment_hash: payment_hash_bytes,
            value_msat: terms.invoice_amount_msat,
            expiry_secs: expiry_secs_i64,
            cltv_expiry: u64::from(state.config.invoice.final_cltv_delta),
            memo,
        })
        .await
    {
        Ok(inv) => inv,
        Err(err) => {
            log::error!(
                "AddHoldInvoice failed for request_id={request_id} payment_hash={payment_hash_hex}: {err}"
            );
            state.payment_wake.notify_one();
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "Could not create Lightning invoice right now. Please try again.",
                None,
            );
        }
    };

    match state
        .db
        .set_request_invoice(
            request_id,
            hold_invoice.payment_request.clone(),
            hold_invoice.add_index,
            time::unix_now_secs(),
        )
        .await
    {
        Ok(true) => {
            state.payment_wake.notify_one();
        }
        Ok(false) => {
            log::error!(
                "set_request_invoice did not update request_id={request_id} payment_hash={payment_hash_hex}"
            );
            state.payment_wake.notify_one();
            return internal_error_response();
        }
        Err(err) => {
            log::error!(
                "failed to persist invoice for request_id={request_id} payment_hash={payment_hash_hex}: {err}"
            );
            state.payment_wake.notify_one();
            return internal_error_response();
        }
    }

    json_response(
        StatusCode::OK,
        &ChannelRequestResponse {
            status: "OK",
            payment_request: hold_invoice.payment_request,
            payment_hash: payment_hash_hex,
            invoice_amount_msat: terms.invoice_amount_msat,
            fee_sat: terms.fee_sat,
            capacity_sat: terms.capacity_sat,
            push_sat: terms.push_sat,
            expires_at,
        },
    )
}

fn compute_terms(
    config: &Config,
    input: &ChannelRequestInput,
    estimate: FeeEstimate,
) -> Result<ChannelTerms, FeeError> {
    match input {
        ChannelRequestInput::Receive { amount_sat } => fees::compute_receive_terms(
            *amount_sat,
            estimate,
            &config.on_chain_fee,
            &config.receive,
        ),
        ChannelRequestInput::Purchase { capacity_sat } => fees::compute_purchase_terms(
            *capacity_sat,
            estimate,
            &config.on_chain_fee,
            &config.purchase,
        ),
    }
}

async fn handle_check_status(state: &HttpState, body: &[u8]) -> Response<Full<Bytes>> {
    let verified =
        match verify_wallet_post::<CheckStatusData, _>(state, body, PATH_CHECK_STATUS, |_| Ok(()))
            .await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let rows = match state
        .db
        .list_wallet_requests(verified.pubkey, CHECK_STATUS_LIMIT)
        .await
    {
        Ok(rows) => rows,
        Err(err) => {
            log::error!("failed to list wallet requests: {err}");
            return internal_error_response();
        }
    };

    let requests: Vec<WalletRequestItem> = rows.into_iter().map(WalletRequestItem::from).collect();
    json_response(
        StatusCode::OK,
        &CheckStatusResponse {
            status: "OK",
            requests,
        },
    )
}

async fn handle_claim(state: &HttpState, body: &[u8]) -> Response<Full<Bytes>> {
    let verified =
        match verify_wallet_post::<ClaimData, _>(state, body, PATH_CLAIM, |_| Ok(())).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let now_secs = time::unix_now_secs();
    let failed_since = channels::backoff_lookback_cutoff(now_secs, state.channel_timings);
    let owed_state = match state
        .db
        .get_wallet_owed_state(verified.pubkey, failed_since)
        .await
    {
        Ok(s) => s,
        Err(err) => {
            log::error!("failed to look up owed channel state for /claim: {err}");
            return internal_error_response();
        }
    };

    let Some(owed_state) = owed_state else {
        return json_response(
            StatusCode::OK,
            &ClaimResponse {
                status: "OK",
                owed: None,
            },
        );
    };

    let (owed_status, retry_at_unix, should_wake) =
        if owed_state.request.state == RequestState::Review {
            ("underReview", None, false)
        } else if !owed_state.has_parts || owed_state.has_pending_parts {
            ("waitingForFinalPayment", None, false)
        } else if owed_state.active_attempt_state == Some(OpenAttemptState::Unknown) {
            ("checking", None, true)
        } else if owed_state.active_attempt_state.is_some() {
            ("opening", None, true)
        } else if !state.opening_switch.is_enabled() {
            ("paused", None, false)
        } else if let Some(retry_at) = channels::compute_backoff_retry_at(
            owed_state.recent_failed,
            now_secs,
            state.channel_timings,
        ) {
            ("retryAfter", Some(retry_at), false)
        } else {
            ("opening", None, true)
        };

    if should_wake {
        state.channel_wake.notify_one();
    }

    json_response(
        StatusCode::OK,
        &ClaimResponse {
            status: "OK",
            owed: Some(ClaimOwedItem {
                request_id: owed_state.request.id,
                payment_hash: owed_state.request.payment_hash,
                kind: owed_state.request.kind.as_str(),
                channel_capacity_sat: owed_state.request.capacity_sat,
                push_sat: owed_state.request.push_sat,
                status: owed_status,
                retry_at_unix,
            }),
        },
    )
}

fn signed_request_error_response(err: SignedRequestError) -> Response<Full<Bytes>> {
    match err {
        SignedRequestError::MalformedBody => error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Request body must be a valid signed request JSON object.",
            None,
        ),
        SignedRequestError::MessageSize => error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Signed message must be non-empty and at most 4 KiB.",
            None,
        ),
        SignedRequestError::SignatureFormat => error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Signature format is invalid.",
            None,
        ),
        SignedRequestError::InvalidPubkey => error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Public key must be 66 lower-case hexadecimal characters.",
            None,
        ),
        SignedRequestError::MalformedMessage => error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Signed message must be a valid JSON object.",
            None,
        ),
        SignedRequestError::InvalidEndpoint => error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_ENDPOINT",
            "Signed message is for a different endpoint.",
            None,
        ),
        SignedRequestError::InvalidDomain => error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_DOMAIN",
            "Signed message is for a different domain.",
            None,
        ),
        SignedRequestError::TimestampOutOfRange => error_response(
            StatusCode::BAD_REQUEST,
            "TIMESTAMP_OUT_OF_RANGE",
            "Signed message timestamp is too old or too far in the future. Check the device clock and try again.",
            None,
        ),
        SignedRequestError::InvalidNonce => error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Signed message nonce must be 16 to 128 printable ASCII characters.",
            None,
        ),
        SignedRequestError::InvalidData => error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Signed request data is invalid for this endpoint.",
            None,
        ),
        SignedRequestError::SignatureMismatch => error_response(
            StatusCode::UNAUTHORIZED,
            "INVALID_SIGNATURE",
            "Signature does not match the provided public key.",
            None,
        ),
        SignedRequestError::Replayed => error_response(
            StatusCode::CONFLICT,
            "REPLAYED_REQUEST",
            "This signed message has already been used.",
            None,
        ),
        SignedRequestError::ReplayCacheFull => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "Server is temporarily busy. Please try again shortly.",
            Some(REPLAY_RETRY_AFTER_SECS),
        ),
        SignedRequestError::PubkeyRateLimited(exceeded) => error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            "Too many requests for this wallet. Try again later.",
            Some(exceeded.retry_after_secs),
        ),
    }
}

fn fee_error_response(err: FeeError) -> Response<Full<Bytes>> {
    match err {
        FeeError::FeeTooHigh => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "FEE_TOO_HIGH",
            "Bitcoin on-chain fees are currently too high.",
            None,
        ),
        FeeError::AmountBelowMinimum { min_payment_sat } => error_response(
            StatusCode::BAD_REQUEST,
            "AMOUNT_OUT_OF_RANGE",
            &format!("Requested amount is below the minimum of {min_payment_sat} sat."),
            None,
        ),
        FeeError::AmountAboveMaximum { max_payment_sat } => error_response(
            StatusCode::BAD_REQUEST,
            "AMOUNT_OUT_OF_RANGE",
            &format!("Requested amount exceeds the maximum of {max_payment_sat} sat."),
            None,
        ),
        FeeError::NonPositivePush => error_response(
            StatusCode::BAD_REQUEST,
            "AMOUNT_OUT_OF_RANGE",
            "Requested amount must exceed the on-chain fee.",
            None,
        ),
        FeeError::CapacityBelowMinimum { min_capacity_sat } => error_response(
            StatusCode::BAD_REQUEST,
            "CAPACITY_OUT_OF_RANGE",
            &format!("Requested capacity is below the minimum of {min_capacity_sat} sat."),
            None,
        ),
        FeeError::CapacityAboveMaximum { max_capacity_sat } => error_response(
            StatusCode::BAD_REQUEST,
            "CAPACITY_OUT_OF_RANGE",
            &format!("Requested capacity exceeds the maximum of {max_capacity_sat} sat."),
            None,
        ),
        FeeError::ZeroInvoiceAmount => {
            log::warn!("refused channel request whose computed invoice amount was 0 msat");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "Product is temporarily unavailable.",
                None,
            )
        }
        FeeError::InvalidConfig(msg) => {
            log::error!("invalid fee configuration encountered: {msg}");
            internal_error_response()
        }
        FeeError::Overflow => {
            log::error!("integer overflow computing channel terms");
            internal_error_response()
        }
    }
}

fn eligibility_error_response(err: EligibilityError) -> Response<Full<Bytes>> {
    match err {
        EligibilityError::ProductDisabled(_) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "PRODUCT_DISABLED",
            "This product is currently unavailable.",
            None,
        ),
        EligibilityError::IncompletePaidRequest => error_response(
            StatusCode::CONFLICT,
            "INCOMPLETE_PAID_REQUEST",
            "A previous paid request is still being completed.",
            None,
        ),
        EligibilityError::PeerNotConnected => error_response(
            StatusCode::BAD_REQUEST,
            "PEER_NOT_CONNECTED",
            "Wallet is not connected to Dunder's Lightning node.",
            None,
        ),
        EligibilityError::FeeEstimateUnavailable(lnd_err) => {
            log::warn!("eligibility fee estimate unavailable: {lnd_err}");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "Product is temporarily unavailable.",
                None,
            )
        }
        EligibilityError::FeeTooHigh => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "FEE_TOO_HIGH",
            "Bitcoin on-chain fees are currently too high.",
            None,
        ),
        EligibilityError::InsufficientBalance => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "INSUFFICIENT_BALANCE",
            "Dunder does not currently have enough on-chain liquidity for this channel.",
            None,
        ),
        EligibilityError::Lnd(lnd_err) => {
            log::error!("eligibility lnd check failed: {lnd_err}");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "Lightning node is temporarily unavailable.",
                None,
            )
        }
        EligibilityError::Db(db_err) => {
            log::error!("eligibility database check failed: {db_err}");
            internal_error_response()
        }
    }
}

pub(crate) fn internal_error_response() -> Response<Full<Bytes>> {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
        "Internal server error.",
        None,
    )
}

pub(crate) fn error_response(
    status: StatusCode,
    code: &str,
    reason: &str,
    retry_after_secs: Option<u64>,
) -> Response<Full<Bytes>> {
    let mut resp = json_response(
        status,
        &ErrorBody {
            status: "ERROR",
            code,
            reason,
        },
    );
    if let Some(secs) = retry_after_secs
        && let Ok(val) = HeaderValue::from_str(&secs.max(1).to_string())
    {
        resp.headers_mut().insert(RETRY_AFTER, val);
    }
    resp
}

/// Parses `body` as a top-level JSON object and deserializes it into `T`.
///
/// Rejects non-object top-level JSON values (such as arrays, which `serde_json` would
/// otherwise map onto struct fields by position) while preserving `serde_json`'s direct
/// struct deserialization (including duplicate-field rejection and `deny_unknown_fields`).
pub(crate) fn parse_json_object<T: DeserializeOwned>(body: &[u8]) -> Result<T, ()> {
    // RFC 8259 Section 2 JSON whitespace: space, tab, LF, CR.
    let first = body
        .iter()
        .copied()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    if first != Some(b'{') {
        return Err(());
    }
    serde_json::from_slice(body).map_err(|_| ())
}

pub(crate) fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
    let (status, bytes) = match serde_json::to_vec(body) {
        Ok(b) => (status, Bytes::from(b)),
        Err(err) => {
            log::error!("failed to serialize HTTP JSON response: {err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Bytes::from_static(FALLBACK_INTERNAL_ERROR_JSON),
            )
        }
    };

    let mut resp = Response::new(Full::new(bytes));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cors_and_routing_match_exact_raw_paths() {
        // CORS only applies to literal /api/v1/ prefix.
        assert!(is_wallet_api_path("/api/v1/info"));
        assert!(is_wallet_api_path("/api/v1/unknown"));
        assert!(!is_wallet_api_path("/api/v1"));
        assert!(!is_wallet_api_path("/%61pi/v1/info"));
        assert!(!is_wallet_api_path("/admin/login"));
        assert!(!is_wallet_api_path("/admin/api/requests"));
        assert!(!is_wallet_api_path("/"));

        // Exact routing: no trailing-slash tolerance, no percent-decoding.
        assert_eq!(Route::match_exact("/api/v1/info", false), Some(Route::Info));
        assert_eq!(Route::match_exact("/api/v1/info/", false), None);
        assert_eq!(Route::match_exact("/api/v1/%69nfo", false), None);
        assert_eq!(
            Route::match_exact("/api/v1/service-status", false),
            Some(Route::ServiceStatus)
        );
        assert_eq!(
            Route::match_exact("/api/v1/estimate-fee", false),
            Some(Route::EstimateFee)
        );
        assert_eq!(
            Route::match_exact("/api/v1/register", false),
            Some(Route::Register)
        );
        assert_eq!(
            Route::match_exact("/api/v1/purchase", false),
            Some(Route::Purchase)
        );
        assert_eq!(
            Route::match_exact("/api/v1/check-status", false),
            Some(Route::CheckStatus)
        );
        assert_eq!(
            Route::match_exact("/api/v1/claim", false),
            Some(Route::Claim)
        );
        assert_eq!(Route::match_exact("/api/v1/claim/", false), None);
        assert_eq!(Route::match_exact("/api/v1/box/status", false), None);
        assert_eq!(Route::match_exact("/api/v1/box/register", false), None);
        assert_eq!(Route::match_exact("/api/v1/box/connect", false), None);
        assert_eq!(Route::match_exact("/.well-known/lnurlp/alice", false), None);
        let sample_pay_id = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            Route::match_exact(&format!("/api/v1/box/pay/{sample_pay_id}/wallet"), false),
            None
        );
        assert_eq!(
            Route::match_exact("/api/v1/box/status", true),
            Some(Route::BoxStatus)
        );
        assert_eq!(
            Route::match_exact("/api/v1/box/register", true),
            Some(Route::BoxRegister)
        );
        assert_eq!(
            Route::match_exact("/api/v1/box/connect", true),
            Some(Route::BoxConnect)
        );
        assert_eq!(
            Route::match_exact("/.well-known/lnurlp/alice", true),
            Some(Route::LnurlPayTerms { name: "alice" })
        );
        assert_eq!(Route::match_exact("/.well-known/lnurlp/", true), None);
        assert_eq!(Route::match_exact("/.well-known/lnurlp/alice/", true), None);
        assert_eq!(
            Route::match_exact("/.well-known/lnurlp/alice/extra", true),
            None
        );
        assert_eq!(
            Route::match_exact(&format!("/api/v1/box/pay/{sample_pay_id}/wallet"), true),
            Some(Route::LnurlPayCallback {
                pay_id: sample_pay_id,
                mode: PayMode::Wallet,
            })
        );
        assert_eq!(
            Route::match_exact(&format!("/api/v1/box/pay/{sample_pay_id}/custodial"), true),
            Some(Route::LnurlPayCallback {
                pay_id: sample_pay_id,
                mode: PayMode::Custodial,
            })
        );
        assert_eq!(
            Route::match_exact(&format!("/api/v1/box/pay/{sample_pay_id}/other"), true),
            None
        );
        assert_eq!(
            Route::match_exact(&format!("/api/v1/box/pay/{sample_pay_id}/wallet/"), true),
            None
        );
        assert_eq!(
            Route::match_exact("/api/v1/box/pay/short/wallet", true),
            None
        );
        assert_eq!(
            Route::match_exact(
                &format!(
                    "/api/v1/box/pay/{}/wallet",
                    sample_pay_id.to_ascii_uppercase()
                ),
                true
            ),
            None
        );
        assert_eq!(Route::match_exact("/api/v1/box/status/", true), None);
        assert_eq!(Route::match_exact("/api/v1/box/%73tatus", true), None);

        // Request area classification: /admin/api/ always wins over dashboard, /.well-known/lnurlp/
        // is WalletApi only when Lightning Box is enabled, and with no dashboard configured
        // /admin paths fall through to Other (404).
        assert_eq!(
            classify_request_area("/.well-known/lnurlp/alice", false, false),
            RequestArea::Other
        );
        assert_eq!(
            classify_request_area("/.well-known/lnurlp/alice", false, true),
            RequestArea::WalletApi
        );
        assert_eq!(
            classify_request_area("/admin/api/node", true, false),
            RequestArea::AdminApi
        );
        assert_eq!(
            classify_request_area("/admin/api/overview", true, false),
            RequestArea::AdminApi
        );
        assert_eq!(
            classify_request_area("/admin", true, false),
            RequestArea::Dashboard
        );
        assert_eq!(
            classify_request_area("/admin/", true, false),
            RequestArea::Dashboard
        );
        assert_eq!(
            classify_request_area("/admin/assets/app.js", true, false),
            RequestArea::Dashboard
        );
        assert_eq!(
            classify_request_area("/admin", false, false),
            RequestArea::Other
        );
        assert_eq!(
            classify_request_area("/admin/", false, false),
            RequestArea::Other
        );
        assert_eq!(
            classify_request_area("/admin/assets/app.js", false, false),
            RequestArea::Other
        );
        assert_eq!(
            classify_request_area("/admin/api/node", false, false),
            RequestArea::AdminApi
        );
    }

    #[test]
    fn target_conf_query_parsing_is_strict() {
        assert_eq!(parse_target_conf_query(None), Some(1));
        assert_eq!(parse_target_conf_query(Some("")), Some(1));
        assert_eq!(parse_target_conf_query(Some("targetConf=1")), Some(1));
        assert_eq!(parse_target_conf_query(Some("targetConf=6")), Some(6));
        assert_eq!(parse_target_conf_query(Some("targetConf=1008")), Some(1008));

        for bad in [
            "targetConf=0",
            "targetConf=1009",
            "targetConf=-1",
            "targetConf=+1",
            "targetConf=1.5",
            "targetConf=abc",
            "targetConf=",
            "targetConf=1&extra=2",
            "targetConf=1&targetConf=2",
            "other=1",
            "targetConf=%31",
        ] {
            assert_eq!(
                parse_target_conf_query(Some(bad)),
                None,
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn peer_connection_limiter_caps_releases_and_exempts_trusted_proxies() {
        let proxies =
            TrustedProxies::from_config(&["127.0.0.1".to_string(), "10.0.0.0/8".to_string()])
                .unwrap();
        let limiter = PeerConnectionLimiter::new(2);

        let peer_a: IpAddr = "198.51.100.10".parse().unwrap();
        let peer_b: IpAddr = "198.51.100.11".parse().unwrap();
        let v6_a: IpAddr = "2001:db8:abcd:0012::1".parse().unwrap();
        let v6_same_64: IpAddr = "2001:db8:abcd:0012::9999".parse().unwrap();
        let proxy: IpAddr = "127.0.0.1".parse().unwrap();

        // Non-proxy peer can hold up to max_per_peer concurrent connections; further ones are refused.
        let g1 = limiter.try_acquire(peer_a, &proxies).unwrap();
        let g2 = limiter.try_acquire(peer_a, &proxies).unwrap();
        assert!(limiter.try_acquire(peer_a, &proxies).is_none());

        // Another peer has its own independent cap.
        let gb = limiter.try_acquire(peer_b, &proxies).unwrap();

        // IPv6 peers in the same /64 share one bucket.
        let gv6_1 = limiter.try_acquire(v6_a, &proxies).unwrap();
        let gv6_2 = limiter.try_acquire(v6_same_64, &proxies).unwrap();
        assert!(limiter.try_acquire(v6_same_64, &proxies).is_none());

        // Dropping a guard releases the slot immediately.
        drop(g1);
        let g3 = limiter.try_acquire(peer_a, &proxies).unwrap();
        assert!(limiter.try_acquire(peer_a, &proxies).is_none());

        // Dropping all guards cleans up map entries.
        drop(g2);
        drop(g3);
        drop(gb);
        drop(gv6_1);
        drop(gv6_2);
        assert!(limiter.counts.lock().unwrap().is_empty());

        // Trusted proxies are exempt from the per-peer cap.
        let proxy_guards: Vec<_> = (0..10)
            .map(|_| limiter.try_acquire(proxy, &proxies).unwrap())
            .collect();
        assert!(limiter.counts.lock().unwrap().is_empty());
        drop(proxy_guards);
    }

    #[test]
    fn parse_json_object_requires_object_and_rejects_arrays_primitives_and_unknown_fields() {
        #[derive(Debug, Deserialize, PartialEq, Eq)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct SampleBody {
            paused: bool,
            #[serde(default)]
            note: Option<String>,
        }

        // JSON array (which serde_json would otherwise map onto struct fields by position).
        assert!(parse_json_object::<SampleBody>(br#"[true, null]"#).is_err());
        assert!(parse_json_object::<SampleBody>(br#"  [true, "note"]"#).is_err());
        assert!(parse_json_object::<SampleBody>(br#"[]"#).is_err());

        // Non-object JSON primitives.
        assert!(parse_json_object::<SampleBody>(br#""hello""#).is_err());
        assert!(parse_json_object::<SampleBody>(br#"42"#).is_err());
        assert!(parse_json_object::<SampleBody>(br#"true"#).is_err());
        assert!(parse_json_object::<SampleBody>(br#"null"#).is_err());
        assert!(parse_json_object::<SampleBody>(b"").is_err());

        // Object with unknown field or duplicate field.
        assert!(parse_json_object::<SampleBody>(br#"{"paused": true, "extra": 1}"#).is_err());
        assert!(parse_json_object::<SampleBody>(br#"{"paused": true, "paused": false}"#).is_err());

        // Valid JSON object (with and without leading whitespace).
        assert_eq!(
            parse_json_object::<SampleBody>(br#"{"paused": true}"#),
            Ok(SampleBody {
                paused: true,
                note: None,
            })
        );
        assert_eq!(
            parse_json_object::<SampleBody>(b" \n\t {\"paused\": false, \"note\": \"ok\"} \r\n"),
            Ok(SampleBody {
                paused: false,
                note: Some("ok".to_string()),
            })
        );
    }

    #[test]
    fn http_connection_and_peer_permits_are_released_upon_upgrade() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => panic!("build runtime: {err}"),
        };

        rt.block_on(async {
            let listener = match TcpListener::bind("127.0.0.1:0").await {
                Ok(l) => l,
                Err(err) => panic!("bind listener: {err}"),
            };
            let addr = match listener.local_addr() {
                Ok(a) => a,
                Err(err) => panic!("local_addr: {err}"),
            };

            let conn_semaphore = Arc::new(Semaphore::new(1));
            let peer_limiter = PeerConnectionLimiter::new(1);
            let proxies = TrustedProxies::default();
            let (upgraded_ready_tx, upgraded_ready_rx) = oneshot::channel::<()>();
            let (release_ws_tx, release_ws_rx) = oneshot::channel::<()>();
            let upgraded_ready_tx = Arc::new(Mutex::new(Some(upgraded_ready_tx)));
            let release_ws_rx = Arc::new(Mutex::new(Some(release_ws_rx)));

            let permit = match Arc::clone(&conn_semaphore).acquire_owned().await {
                Ok(p) => p,
                Err(err) => panic!("acquire permit: {err}"),
            };

            let client_task = tokio::spawn(async move {
                let mut stream = match TcpStream::connect(addr).await {
                    Ok(s) => s,
                    Err(err) => panic!("connect: {err}"),
                };
                let req = "GET /api/v1/box/connect HTTP/1.1\r\n\
                           Host: localhost\r\n\
                           Upgrade: websocket\r\n\
                           Connection: Upgrade\r\n\
                           Sec-WebSocket-Version: 13\r\n\
                           Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
                if let Err(err) = stream.write_all(req.as_bytes()).await {
                    panic!("write upgrade request: {err}");
                }
                let mut buf = [0u8; 512];
                let n = match stream.read(&mut buf).await {
                    Ok(n) => n,
                    Err(err) => panic!("read 101 response: {err}"),
                };
                let resp_str = String::from_utf8_lossy(&buf[..n]);
                assert!(resp_str.starts_with("HTTP/1.1 101"), "got: {resp_str}");
                // Keep socket alive until test verifies HTTP permits were already returned.
                let mut end = [0u8; 8];
                let _ = stream.read(&mut end).await;
            });

            let (stream, peer_addr) = match listener.accept().await {
                Ok(pair) => pair,
                Err(err) => panic!("accept: {err}"),
            };
            let peer_guard = match peer_limiter.try_acquire(peer_addr.ip(), &proxies) {
                Some(g) => g,
                None => panic!("acquire peer guard"),
            };
            assert_eq!(conn_semaphore.available_permits(), 0);
            assert!(peer_limiter.try_acquire(peer_addr.ip(), &proxies).is_none());

            let http_task = tokio::spawn(async move {
                let _permit = permit;
                let _peer_guard = peer_guard;
                let io = TokioIo::new(stream);
                let service = service_fn(move |req: Request<Incoming>| {
                    let ready_tx = Arc::clone(&upgraded_ready_tx);
                    let release_rx = Arc::clone(&release_ws_rx);
                    async move {
                        let on_upgrade = hyper::upgrade::on(req);
                        tokio::spawn(async move {
                            if let Ok(_upgraded) = on_upgrade.await {
                                if let Some(tx) = ready_tx
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take()
                                {
                                    let _ = tx.send(());
                                }
                                let rx = release_rx
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take();
                                if let Some(rx) = rx {
                                    let _ = rx.await;
                                }
                            }
                        });
                        let mut resp = Response::new(Full::new(Bytes::new()));
                        *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                        resp.headers_mut()
                            .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
                        resp.headers_mut()
                            .insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
                        Ok::<_, Infallible>(resp)
                    }
                });
                let conn = http1::Builder::new()
                    .serve_connection(io, service)
                    .with_upgrades();
                let _ = conn.await;
            });

            // Wait until the upgraded WebSocket task has received the upgraded stream,
            // AND the HTTP connection task has finished — while the WebSocket is still open!
            assert!(upgraded_ready_rx.await.is_ok());
            assert!(http_task.await.is_ok());

            // Both the global HTTP semaphore permit and the per-peer guard are already back.
            assert_eq!(conn_semaphore.available_permits(), 1);
            assert!(peer_limiter.try_acquire(peer_addr.ip(), &proxies).is_some());

            let _ = release_ws_tx.send(());
            assert!(client_task.await.is_ok());
        });
    }
}
