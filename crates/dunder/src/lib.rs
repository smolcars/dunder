pub mod admin;
pub mod box_audit;
pub mod box_payments;
pub mod box_withdrawals;
pub mod cache;
pub mod channels;
pub mod client_ip;
pub mod config;
pub mod dashboard;
pub mod db;
pub mod eligibility;
pub mod fees;
pub mod hex;
pub mod http;
pub mod lightning_box;
pub mod lnd;
pub mod lnurl;
pub mod logging;
pub mod node_policy;
pub mod payments;
pub mod preimage;
pub mod random;
pub mod rate_limit;
pub mod signed_request;
pub mod time;

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;

use crate::channels::ChannelTimings;
use crate::config::{Config, ConfigError};
use crate::dashboard::{DashboardAssets, DashboardError};
use crate::db::{Db, DbError};
use crate::lightning_box::{
    CustodialRuntime, LightningBoxRuntime, LightningBoxSwitch, LightningBoxTimings, WsTaskRegistry,
};
use crate::lnd::{Lnd, LndError, NodeInfo};
use crate::payments::PaymentWorkerTimings;
use crate::rate_limit::{FixedWindowLimiter, MAX_RATE_LIMIT_ENTRIES, RATE_LIMIT_WINDOW};

#[derive(Debug)]
pub enum AppError {
    Config(ConfigError),
    Dashboard(DashboardError),
    Db(DbError),
    Lnd(LndError),
    Http {
        listen_addr: String,
        source: std::io::Error,
    },
    Random(std::io::Error),
    Shutdown(tokio::task::JoinError),
    LightningBoxDisabledWithCustodialState {
        total_balance_msat: i64,
        unfinished_payments: u64,
        unfinished_withdrawals: u64,
    },
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(err) => write!(f, "{err}"),
            Self::Dashboard(err) => write!(f, "dashboard initialization failed: {err}"),
            Self::Db(err) => write!(f, "database initialization failed: {err}"),
            Self::Lnd(err) => write!(f, "lnd initialization failed: {err}"),
            Self::Http {
                listen_addr,
                source,
            } => write!(f, "failed to bind HTTP server on {listen_addr}: {source}"),
            Self::Random(err) => write!(f, "failed to read OS randomness: {err}"),
            Self::Shutdown(err) => write!(f, "shutdown task failed: {err}"),
            Self::LightningBoxDisabledWithCustodialState {
                total_balance_msat,
                unfinished_payments,
                unfinished_withdrawals,
            } => write!(
                f,
                "cannot start with lightningBox.enabled off (or lightningBox omitted): \
                 database still holds {total_balance_msat} msat in custodial balances, \
                 {unfinished_payments} unfinished custodial payment(s) (unpaid, settled, or review), \
                 and {unfinished_withdrawals} unfinished custodial withdrawal(s) (reserved, sent, or unknown); \
                 keep lightningBox.enabled true (and set lightningBox.custodial.enabled to false to stop new custodial payments)"
            ),
        }
    }
}

impl std::error::Error for AppError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(err) => Some(err),
            Self::Dashboard(err) => Some(err),
            Self::Db(err) => Some(err),
            Self::Lnd(err) => Some(err),
            Self::Http { source, .. } => Some(source),
            Self::Random(err) => Some(err),
            Self::Shutdown(err) => Some(err),
            Self::LightningBoxDisabledWithCustodialState { .. } => None,
        }
    }
}

impl From<ConfigError> for AppError {
    fn from(err: ConfigError) -> Self {
        Self::Config(err)
    }
}

impl From<DashboardError> for AppError {
    fn from(err: DashboardError) -> Self {
        Self::Dashboard(err)
    }
}

impl From<DbError> for AppError {
    fn from(err: DbError) -> Self {
        Self::Db(err)
    }
}

impl From<LndError> for AppError {
    fn from(err: LndError) -> Self {
        Self::Lnd(err)
    }
}

/// Combined config + runtime switch controlling whether Dunder accepts new requests,
/// settles held payments, and opens new channels.
///
/// Channel opening is on only when both `config_enabled` (`channel.openingEnabled`) is
/// `true` and the runtime `paused` flag (`runtime_setting.channel_opening_paused`) is
/// `false`. The runtime flag is loaded from SQLite at startup and updated in memory only
/// after the database transaction that changes it has committed.
#[derive(Debug, Clone)]
pub struct ChannelOpeningSwitch {
    config_enabled: bool,
    paused: Arc<AtomicBool>,
    settle_gate: Arc<tokio::sync::Mutex<()>>,
}

impl ChannelOpeningSwitch {
    pub fn new(config_enabled: bool, paused: bool) -> Self {
        Self {
            config_enabled,
            paused: Arc::new(AtomicBool::new(paused)),
            settle_gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Takes the gate that keeps a settle and a change of the pause flag apart.
    ///
    /// The payment worker holds it from before it reads a preimage until it has begun
    /// its settle call to lnd; it does not hold it while the gRPC client connects or
    /// while lnd answers. A change of the pause flag holds it across its commit. So a
    /// pause either commits before the preimage is read, and that read then returns
    /// nothing, or it commits after the call was begun: no settle is begun once a pause
    /// has committed, and a pause never waits for lnd. A call begun just before a pause
    /// can still reach lnd after the pause has answered. The guard is owned so that the
    /// database job can keep it when the request that started the job goes away.
    pub async fn lock_settle_gate(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.settle_gate).lock_owned().await
    }

    #[cfg(test)]
    pub(crate) fn settle_gate_is_held(&self) -> bool {
        self.settle_gate.try_lock().is_err()
    }

    /// Config file value (`channel.openingEnabled`).
    pub const fn config_enabled(&self) -> bool {
        self.config_enabled
    }

    /// Runtime pause flag persisted in `runtime_setting.channel_opening_paused`.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Effective switch: true only when config enables opening and runtime is not paused.
    pub fn is_enabled(&self) -> bool {
        self.config_enabled && !self.is_paused()
    }

    /// Updates the in-memory paused flag. Callers must only call this after the
    /// corresponding database transaction has committed.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }
}

/// Entry point for running Dunder in-process (used by both the binary and e2e tests).
pub struct App;

pub struct AppHandle {
    db: Db,
    lnd: Lnd,
    node_info: NodeInfo,
    listen_addr: SocketAddr,
    http_shutdown_tx: Option<oneshot::Sender<()>>,
    payment_shutdown_tx: Option<oneshot::Sender<()>>,
    channel_shutdown_tx: Option<oneshot::Sender<()>>,
    policy_shutdown_tx: Option<oneshot::Sender<()>>,
    box_payment_shutdown_tx: Option<oneshot::Sender<()>>,
    box_withdrawal_shutdown_tx: Option<oneshot::Sender<()>>,
    http_task: JoinHandle<()>,
    payment_task: JoinHandle<()>,
    channel_task: JoinHandle<()>,
    policy_task: Option<JoinHandle<()>>,
    box_payment_task: Option<JoinHandle<()>>,
    box_withdrawal_task: Option<JoinHandle<()>>,
    box_payment_passes: Option<Arc<AtomicU64>>,
}

impl fmt::Debug for AppHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppHandle")
            .field("node_info", &self.node_info)
            .field("listen_addr", &self.listen_addr)
            .finish_non_exhaustive()
    }
}

impl App {
    /// Validates config, initializes logging, opens and migrates SQLite, connects to lnd,
    /// verifies required lnd settings, and starts the daemon lifecycle handle.
    pub async fn start(config: Config) -> Result<AppHandle, AppError> {
        Self::start_with_timings(
            config,
            ChannelTimings::default(),
            PaymentWorkerTimings::default(),
        )
        .await
    }

    /// Starts Dunder with custom channel-opening and payment-worker timings.
    ///
    /// Test-only helper for end-to-end tests that need custom poll intervals, release
    /// delays, or backoff intervals; production callers should use [`App::start`].
    pub async fn start_with_timings(
        config: Config,
        channel_timings: ChannelTimings,
        payment_timings: PaymentWorkerTimings,
    ) -> Result<AppHandle, AppError> {
        Self::start_inner(
            config,
            channel_timings,
            payment_timings,
            LightningBoxTimings::default(),
        )
        .await
    }

    /// Starts Dunder with custom Lightning Box WebSocket/forwarding timings.
    ///
    /// Test-only helper for end-to-end tests that need shorter authentication or
    /// forwarding timeouts; production callers should use [`App::start`].
    pub async fn start_with_box_timings(
        config: Config,
        box_timings: LightningBoxTimings,
    ) -> Result<AppHandle, AppError> {
        Self::start_inner(
            config,
            ChannelTimings::default(),
            PaymentWorkerTimings::default(),
            box_timings,
        )
        .await
    }

    async fn start_inner(
        config: Config,
        channel_timings: ChannelTimings,
        payment_timings: PaymentWorkerTimings,
        box_timings: LightningBoxTimings,
    ) -> Result<AppHandle, AppError> {
        config.validate()?;
        logging::init(config.parsed_log_level());

        let dashboard = match &config.dashboard {
            Some(dash_cfg) => {
                let dir = dash_cfg.dir.clone();
                let assets = tokio::task::spawn_blocking(move || DashboardAssets::load(&dir))
                    .await
                    .map_err(AppError::Shutdown)??;
                log::info!(
                    "loaded admin dashboard from {} ({} files, {} bytes)",
                    dash_cfg.dir,
                    assets.file_count(),
                    assets.total_bytes()
                );
                Some(Arc::new(assets))
            }
            None => None,
        };

        log::info!("opening database at {}", config.database_path);
        let db = Db::open(&config.database_path).await?;
        let opening_paused = db.is_channel_opening_paused().await?;
        let opening_switch =
            ChannelOpeningSwitch::new(config.channel.opening_enabled, opening_paused);

        // `lightning_box_domain` is `Some` exactly when Lightning Box is enabled: validation
        // refuses an enabled config without a usable domain.
        let lightning_box = if let Some(domain) = config.lightning_box_domain() {
            let (box_paused, withdrawals_paused) = db
                .call(|conn| {
                    Ok((
                        ::lightning_box::store::is_paused(conn)?,
                        ::lightning_box::store::is_withdrawals_paused(conn)?,
                    ))
                })
                .await?;
            let withdrawals_config_enabled = config
                .lightning_box
                .as_ref()
                .and_then(|lb| lb.custodial.as_ref())
                .is_none_or(|c| c.withdrawals_enabled);
            let switch =
                LightningBoxSwitch::new(box_paused, withdrawals_config_enabled, withdrawals_paused);
            let reserved_aliases = config
                .lightning_box
                .as_ref()
                .map(|lb| {
                    lb.reserved_aliases
                        .iter()
                        .filter_map(|raw| ::lightning_box::Alias::parse(raw).ok())
                        .collect()
                })
                .unwrap_or_default();
            let max_connections = config
                .lightning_box
                .as_ref()
                .map_or(crate::config::DEFAULT_LIGHTNING_BOX_MAX_CONNECTIONS, |lb| {
                    lb.max_connections
                });
            let custodial = config
                .lightning_box
                .as_ref()
                .and_then(|lb| lb.custodial.as_ref())
                .filter(|c| c.enabled)
                .and_then(|c| {
                    Some(CustodialRuntime {
                        max_payment_msat: c.max_payment_msat()?,
                        limits: ::lightning_box::CustodialLimits {
                            max_unpaid_invoices_per_user: c.max_unpaid_invoices_per_user,
                            max_balance_msat: c.max_balance_msat()?,
                            max_total_balance_msat: c.max_total_balance_msat()?,
                        },
                        invoice_expiry_secs: c.invoice_expiry_secs,
                        invoice_limiter: Arc::new(FixedWindowLimiter::new(
                            c.invoices_per_ip_per_minute,
                            RATE_LIMIT_WINDOW,
                            MAX_RATE_LIMIT_ENTRIES,
                        )),
                    })
                });
            log::info!(
                "lightning box enabled (domain={domain} max_connections={max_connections} custodial_enabled={} withdrawals_enabled={} runtime_paused={} withdrawals_paused={})",
                custodial.is_some(),
                switch.withdrawals_config_enabled(),
                switch.is_paused(),
                switch.is_withdrawals_paused(),
            );
            Some(LightningBoxRuntime {
                domain,
                reserved_aliases,
                switch,
                hub: ::lightning_box::hub::Hub::new(max_connections),
                timings: box_timings,
                ws_tasks: WsTaskRegistry::new(),
                custodial,
                custodial_wake: Arc::new(Notify::new()),
                withdrawal_wake: Arc::new(Notify::new()),
            })
        } else {
            let custodial_state = db
                .call(|conn| Ok(::lightning_box::store::custodial_state_summary(conn)?))
                .await?;
            if custodial_state.has_funds_or_unfinished() {
                db.close().await;
                return Err(AppError::LightningBoxDisabledWithCustodialState {
                    total_balance_msat: custodial_state.total_balance_msat,
                    unfinished_payments: custodial_state.unfinished_payments,
                    unfinished_withdrawals: custodial_state.unfinished_withdrawals,
                });
            }
            None
        };

        log::info!("connecting to lnd at {}", config.lnd.grpc_address);
        let lnd = Lnd::connect(&config.lnd).await?;
        let node_info = lnd.get_info().await?;
        log::info!(
            "connected to lnd pubkey={} alias={:?} version={} synced_to_chain={} synced_to_graph={} block_height={}",
            node_info.identity_pubkey,
            node_info.alias,
            node_info.version,
            node_info.synced_to_chain,
            node_info.synced_to_graph,
            node_info.block_height
        );

        if !node_info.store_final_htlc_resolutions {
            return Err(LndError::StoreFinalHtlcResolutionsDisabled {
                details: "GetInfo reported store_final_htlc_resolutions=false".to_string(),
            }
            .into());
        }
        log::info!("verified lnd store-final-htlc-resolutions=true");

        lnd::verify_channel_features(&node_info, &config.channel)?;
        log::info!(
            "verified lnd channel features (zero_conf={} taproot={} opening_enabled={} config_opening_enabled={} runtime_paused={})",
            config.channel.zero_conf,
            config.channel.taproot,
            opening_switch.is_enabled(),
            opening_switch.config_enabled(),
            opening_switch.is_paused(),
        );

        if lightning_box.is_some() {
            let now_secs = time::unix_now_secs();
            let failed_reserved = db
                .call(move |conn| {
                    Ok(::lightning_box::store::fail_reserved_at_startup(
                        conn, now_secs,
                    )?)
                })
                .await?;
            if failed_reserved > 0 {
                log::info!(
                    "failed {failed_reserved} reserved lightning box withdrawal(s) at startup (not_sent)"
                );
            }
        }

        let listener = TcpListener::bind(&config.listen_addr)
            .await
            .map_err(|source| AppError::Http {
                listen_addr: config.listen_addr.clone(),
                source,
            })?;
        let listen_addr = listener.local_addr().map_err(|source| AppError::Http {
            listen_addr: config.listen_addr.clone(),
            source,
        })?;
        log::info!("HTTP server listening on {listen_addr}");

        let login_secret = random::random_bytes::<32>().map_err(AppError::Random)?;
        let (http_shutdown_tx, http_shutdown_rx) = oneshot::channel();
        let (payment_shutdown_tx, payment_shutdown_rx) = oneshot::channel();
        let (channel_shutdown_tx, channel_shutdown_rx) = oneshot::channel();
        let channel_worker_wake = Arc::new(Notify::new());
        let payment_worker_wake = Arc::new(Notify::new());
        let started = Instant::now();

        let channel_config = config.clone();
        let channel_db = db.clone();
        let channel_lnd = lnd.clone();
        let channel_opening_switch = opening_switch.clone();
        let channel_wake_for_channel_worker = Arc::clone(&channel_worker_wake);
        let channel_task = tokio::spawn(async move {
            channels::run_worker(
                channel_config,
                channel_db,
                channel_lnd,
                channel_opening_switch,
                channel_timings,
                channel_wake_for_channel_worker,
                channel_shutdown_rx,
            )
            .await;
        });

        let payment_config = config.clone();
        let payment_db = db.clone();
        let payment_lnd = lnd.clone();
        let payment_opening_switch = opening_switch.clone();
        let payment_wake_for_payment_worker = Arc::clone(&payment_worker_wake);
        let channel_wake_for_payment_worker = Arc::clone(&channel_worker_wake);
        let payment_task = tokio::spawn(async move {
            payments::run_worker(
                payment_config,
                payment_db,
                payment_lnd,
                payment_opening_switch,
                payment_timings,
                payment_wake_for_payment_worker,
                channel_wake_for_payment_worker,
                payment_shutdown_rx,
            )
            .await;
        });

        let (policy_shutdown_tx, policy_task) =
            if config.node_policy.reject_public_to_public_forwards {
                log::info!(
                    "starting node policy HTLC interceptor (rejecting public-to-public forwards)"
                );
                let (tx, rx) = oneshot::channel();
                let policy_lnd = lnd.clone();
                let task = tokio::spawn(async move {
                    node_policy::run_worker(policy_lnd, rx).await;
                });
                (Some(tx), Some(task))
            } else {
                (None, None)
            };

        let (box_payment_shutdown_tx, box_payment_task, box_payment_passes) =
            if let Some(ref lb) = lightning_box {
                let (tx, rx) = oneshot::channel();
                let bp_db = db.clone();
                let bp_lnd = lnd.clone();
                let bp_hub = lb.hub.clone();
                let bp_wake = Arc::clone(&lb.custodial_wake);
                let bp_passes = Arc::new(AtomicU64::new(0));
                let bp_passes_task = Arc::clone(&bp_passes);
                let lnd_timeout = config.lnd.call_timeout_secs;
                let poll_interval = lb.timings.custodial_poll_interval;
                let task = tokio::spawn(async move {
                    box_payments::run_worker(
                        lnd_timeout,
                        poll_interval,
                        bp_db,
                        bp_lnd,
                        bp_hub,
                        bp_wake,
                        bp_passes_task,
                        rx,
                    )
                    .await;
                });
                (Some(tx), Some(task), Some(bp_passes))
            } else {
                (None, None, None)
            };

        let (box_withdrawal_shutdown_tx, box_withdrawal_task) = if let Some(ref lb) = lightning_box
        {
            let (tx, rx) = oneshot::channel();
            let bw_db = db.clone();
            let bw_lnd = lnd.clone();
            let bw_hub = lb.hub.clone();
            let bw_wake = Arc::clone(&lb.withdrawal_wake);
            let withdrawals_config_enabled = lb.switch.withdrawals_config_enabled();
            let poll_interval = lb.timings.withdrawal_poll_interval;
            let task = tokio::spawn(async move {
                box_withdrawals::run_worker(
                    withdrawals_config_enabled,
                    poll_interval,
                    bw_db,
                    bw_lnd,
                    bw_hub,
                    bw_wake,
                    rx,
                )
                .await;
            });
            (Some(tx), Some(task))
        } else {
            (None, None)
        };

        let server_db = db.clone();
        let server_lnd = lnd.clone();
        let server_node_info = node_info.clone();
        let http_task = tokio::spawn(async move {
            http::serve(
                listener,
                http::ServeConfig {
                    config,
                    node_info: server_node_info,
                    db: server_db,
                    lnd: server_lnd,
                    opening_switch,
                    channel_timings,
                    channel_wake: channel_worker_wake,
                    payment_wake: payment_worker_wake,
                    started,
                    login_secret,
                    dashboard,
                    lightning_box,
                },
                http_shutdown_rx,
            )
            .await;
            log::info!("dunder stopped cleanly");
        });

        Ok(AppHandle {
            db,
            lnd,
            node_info,
            listen_addr,
            http_shutdown_tx: Some(http_shutdown_tx),
            payment_shutdown_tx: Some(payment_shutdown_tx),
            channel_shutdown_tx: Some(channel_shutdown_tx),
            policy_shutdown_tx,
            box_payment_shutdown_tx,
            box_withdrawal_shutdown_tx,
            http_task,
            payment_task,
            channel_task,
            policy_task,
            box_payment_task,
            box_withdrawal_task,
            box_payment_passes,
        })
    }
}

impl AppHandle {
    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn node_info(&self) -> &NodeInfo {
        &self.node_info
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    pub fn lnd(&self) -> &Lnd {
        &self.lnd
    }

    /// Number of completed custodial incoming-payment worker passes since start-up.
    pub fn box_payment_passes(&self) -> u64 {
        self.box_payment_passes
            .as_ref()
            .map_or(0, |counter| counter.load(Ordering::Acquire))
    }

    pub async fn shutdown(mut self) -> Result<(), AppError> {
        if let Some(tx) = self.http_shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.payment_shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.channel_shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.policy_shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.box_payment_shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.box_withdrawal_shutdown_tx.take() {
            let _ = tx.send(());
        }
        let policy_fut = async {
            match self.policy_task.take() {
                Some(task) => task.await,
                None => Ok(()),
            }
        };
        let box_payment_fut = async {
            match self.box_payment_task.take() {
                Some(task) => task.await,
                None => Ok(()),
            }
        };
        let box_withdrawal_fut = async {
            match self.box_withdrawal_task.take() {
                Some(task) => task.await,
                None => Ok(()),
            }
        };
        let (http_res, payment_res, channel_res, policy_res, box_payment_res, box_withdrawal_res) = tokio::join!(
            self.http_task,
            self.payment_task,
            self.channel_task,
            policy_fut,
            box_payment_fut,
            box_withdrawal_fut
        );
        let stopped = http_res
            .and(payment_res)
            .and(channel_res)
            .and(policy_res)
            .and(box_payment_res)
            .and(box_withdrawal_res)
            .map_err(AppError::Shutdown);
        // The HTTP, payment, and channel tasks are gone, but a database write one of them
        // submitted may still be queued or running. Wait for it, so nothing is written
        // after this returns.
        self.db.close().await;
        stopped
    }
}

#[cfg(test)]
mod tests {
    use super::ChannelOpeningSwitch;

    #[test]
    fn channel_opening_switch_requires_both_config_and_unpaused() {
        let sw = ChannelOpeningSwitch::new(true, false);
        assert!(sw.config_enabled());
        assert!(!sw.is_paused());
        assert!(sw.is_enabled());

        sw.set_paused(true);
        assert!(sw.is_paused());
        assert!(!sw.is_enabled());

        sw.set_paused(false);
        assert!(!sw.is_paused());
        assert!(sw.is_enabled());

        // When config disables opening, unpausing cannot turn it on.
        let disabled = ChannelOpeningSwitch::new(false, true);
        assert!(!disabled.config_enabled());
        assert!(disabled.is_paused());
        assert!(!disabled.is_enabled());

        disabled.set_paused(false);
        assert!(!disabled.is_paused());
        assert!(!disabled.is_enabled());
    }
}
