use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ::lightning_box::hub::Hub;
use ::lightning_box::{
    BoxWithdrawal, BoxWithdrawalState, LndPaymentFailureReason, LndWithdrawalReport,
    MIN_WITHDRAWAL_SEND_EXPIRY_SECS, MarkSentOutcome, WithdrawalOutcome, decide_withdrawal_outcome,
    store,
};
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::JoinSet;

use crate::client_ip::ClientKey;
use crate::db::{Db, DbError};
use crate::hex;
use crate::lnd::Lnd;
use crate::time;

/// Default interval for resolving `sent` (with no call in flight) and `unknown` withdrawals
/// via `TrackPaymentV2` (10 seconds).
pub const DEFAULT_WITHDRAWAL_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// At most this many payment calls wait for lnd's answer at once.
const MAX_IN_FLIGHT_PAYOUTS: usize = 4;

/// How long the dispatcher waits before it reads the `reserved` rows again after the
/// database failed to list them.
const DISPATCH_RETRY_DELAY: Duration = Duration::from_secs(1);

/// How long a payment call that is waiting for lnd's answer goes on waiting after a shutdown
/// request: long enough for lnd to have recorded the payment, and for most payouts to end.
const SHUTDOWN_SEND_GRACE: Duration = Duration::from_secs(3);

/// Maximum time shutdown waits for active payout tasks to stop waiting on `SendPaymentV2`
/// and finish any in-progress SQLite write before aborting stragglers.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// The ids of the withdrawals whose payout task is running.
type InFlight = Arc<Mutex<HashSet<i64>>>;

/// Keeps a withdrawal id marked as in flight for the lifetime of its payout task, however
/// the task ends (return, cancellation, panic), and then wakes the dispatcher, which has a
/// free place, and the tracker, which may have a row to follow.
struct InFlightGuard {
    id: i64,
    in_flight: InFlight,
    dispatch_wake: Arc<Notify>,
    track_wake: Arc<Notify>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
        self.dispatch_wake.notify_one();
        self.track_wake.notify_one();
    }
}

fn is_in_flight(in_flight: &InFlight, id: i64) -> bool {
    in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&id)
}

/// Runs the Lightning Box custodial withdrawal payout worker: two loops side by side, so
/// that following old payments never keeps a new withdrawal waiting.
///
/// - The dispatcher (only when `withdrawals_config_enabled`) takes `reserved` rows oldest
///   first, at most 4 payment calls waiting for an answer at once, moves each to `sent`
///   before calling `SendPaymentV2` at most once, and records what
///   [`decide_withdrawal_outcome`] decides.
/// - The tracker calls `TrackPaymentV2` once for each `unknown` row and each `sent` row with
///   no call in flight in this process, at start-up and then every `poll_interval` (default
///   10 seconds) while there is such a row.
/// - On shutdown, no new row is taken and a `sent` payout is left for the next start to
///   resolve by tracking.
pub async fn run_worker(
    withdrawals_config_enabled: bool,
    poll_interval: Duration,
    db: Db,
    lnd: Lnd,
    hub: Hub<ClientKey>,
    wake: Arc<Notify>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let in_flight: InFlight = Arc::new(Mutex::new(HashSet::new()));
    let track_wake = Arc::new(Notify::new());
    let (task_shutdown_tx, task_shutdown_rx) = watch::channel(false);
    let mut payout_tasks: JoinSet<()> = JoinSet::new();

    {
        let dispatcher = async {
            if withdrawals_config_enabled {
                dispatch_loop(
                    &db,
                    &lnd,
                    &hub,
                    &in_flight,
                    &wake,
                    &track_wake,
                    &mut payout_tasks,
                    &task_shutdown_rx,
                )
                .await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let tracker = track_loop(poll_interval, &db, &lnd, &hub, &in_flight, &track_wake);
        // Either loop returns only when the database is closed.
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => {}
            () = Box::pin(dispatcher) => {}
            () = Box::pin(tracker) => {}
        }
    }

    // Tell any in-flight `SendPaymentV2` call to stop waiting so shutdown finishes promptly
    // and leaves already-`sent` rows for the next start.
    let _ = task_shutdown_tx.send(true);
    if !payout_tasks.is_empty() {
        let drain = async { while payout_tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, drain)
            .await
            .is_err()
        {
            log::warn!(
                "timed out waiting for {} withdrawal payout task(s) on shutdown; aborting",
                payout_tasks.len()
            );
            payout_tasks.abort_all();
            while payout_tasks.join_next().await.is_some() {}
        }
    }
    log::info!("lightning box withdrawal worker stopped cleanly");
}

/// Starts a payout task for each `reserved` row, oldest first, while there is a free place.
/// It runs again when a task ends or a new row is stored. Marking a row as in flight and
/// starting its task happen without an await between them, so dropping this future cannot
/// separate the two.
#[allow(clippy::too_many_arguments)]
async fn dispatch_loop(
    db: &Db,
    lnd: &Lnd,
    hub: &Hub<ClientKey>,
    in_flight: &InFlight,
    wake: &Arc<Notify>,
    track_wake: &Arc<Notify>,
    payout_tasks: &mut JoinSet<()>,
    task_shutdown: &watch::Receiver<bool>,
) {
    loop {
        while payout_tasks.try_join_next().is_some() {}

        let reserved = match db
            .call(|conn| Ok(store::list_reserved_withdrawals(conn)?))
            .await
        {
            Ok(rows) => rows,
            Err(DbError::Closed) => return,
            Err(err) => {
                log::warn!("lightning box withdrawal worker failed to list reserved rows: {err}");
                tokio::time::sleep(DISPATCH_RETRY_DELAY).await;
                continue;
            }
        };

        for row in reserved {
            {
                let mut set = in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if set.len() >= MAX_IN_FLIGHT_PAYOUTS {
                    break;
                }
                // A row whose task is running is still `reserved` until that task has
                // marked it `sent`.
                if !set.insert(row.id) {
                    continue;
                }
            }
            let guard = InFlightGuard {
                id: row.id,
                in_flight: Arc::clone(in_flight),
                dispatch_wake: Arc::clone(wake),
                track_wake: Arc::clone(track_wake),
            };
            payout_tasks.spawn(run_single_payout(
                row,
                db.clone(),
                lnd.clone(),
                hub.clone(),
                guard,
                task_shutdown.clone(),
            ));
        }

        tokio::select! {
            Some(_) = payout_tasks.join_next(), if !payout_tasks.is_empty() => {}
            () = wake.notified() => {}
        }
    }
}

/// Follows `unknown` rows, and `sent` rows that no payout task of this process owns (left by
/// a restart), with `TrackPaymentV2`. With no such row it waits until a payout task ends.
async fn track_loop(
    poll_interval: Duration,
    db: &Db,
    lnd: &Lnd,
    hub: &Hub<ClientKey>,
    in_flight: &InFlight,
    track_wake: &Notify,
) {
    loop {
        let unresolved = match db
            .call(|conn| Ok(store::list_unresolved_withdrawals(conn)?))
            .await
        {
            Ok(rows) => rows,
            Err(DbError::Closed) => return,
            Err(err) => {
                log::warn!("lightning box withdrawal worker failed to list unresolved rows: {err}");
                tokio::time::sleep(poll_interval).await;
                continue;
            }
        };
        if unresolved.is_empty() {
            track_wake.notified().await;
            continue;
        }

        for row in &unresolved {
            // A `sent` row whose payment call is still running belongs to that call.
            if row.state == BoxWithdrawalState::Sent && is_in_flight(in_flight, row.id) {
                continue;
            }
            if track_withdrawal(db, lnd, hub, row).await {
                return;
            }
        }
        tokio::time::sleep(poll_interval).await;
    }
}

/// Asks lnd once what became of `row`'s payment and records the answer. Returns `true` if
/// the database handle is closed.
async fn track_withdrawal(db: &Db, lnd: &Lnd, hub: &Hub<ClientKey>, row: &BoxWithdrawal) -> bool {
    let Some(hash_bytes) = hex::decode(&row.payment_hash)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
    else {
        log::error!(
            "box_withdrawal_id={} has corrupt payment_hash {:?}",
            row.id,
            row.payment_hash
        );
        return false;
    };

    let report = lnd.track_payment_once(&hash_bytes).await;
    let now_secs = time::unix_now_secs();
    match decide_withdrawal_outcome(row, &report) {
        WithdrawalOutcome::Paid => record_paid(db, hub, row, now_secs).await,
        WithdrawalOutcome::Failed(reason) => {
            record_lnd_failed(db, hub, row, reason, now_secs).await
        }
        WithdrawalOutcome::Wait => false,
        WithdrawalOutcome::Unknown { mismatch } => {
            if mismatch {
                log_payment_mismatch(row, &report);
            }
            if row.state == BoxWithdrawalState::Sent {
                record_unknown(db, row, now_secs).await
            } else {
                false
            }
        }
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

async fn run_single_payout(
    row: BoxWithdrawal,
    db: Db,
    lnd: Lnd,
    hub: Hub<ClientKey>,
    _guard: InFlightGuard,
    mut shutdown: watch::Receiver<bool>,
) {
    if *shutdown.borrow() {
        return;
    }

    let now_secs = time::unix_now_secs();
    let too_close_to_expiry = now_secs
        .checked_add(MIN_WITHDRAWAL_SEND_EXPIRY_SECS)
        .is_none_or(|min_expiry| row.expires_at < min_expiry);
    if too_close_to_expiry {
        record_failed_not_sent(
            &db,
            &hub,
            &row,
            now_secs,
            "invoice expires in less than 60 seconds",
        )
        .await;
        return;
    }

    let withdrawal_id = row.id;
    match db
        .call(move |conn| Ok(store::mark_sent(conn, withdrawal_id, now_secs)?))
        .await
    {
        Ok(MarkSentOutcome::MarkedSent) => {
            log::info!(
                "box_withdrawal_id={} payment_hash={} amount_msat={} state reserved -> sent",
                row.id,
                row.payment_hash,
                row.amount_msat
            );
        }
        Ok(MarkSentOutcome::Paused) => {
            record_failed_not_sent(
                &db,
                &hub,
                &row,
                time::unix_now_secs(),
                "withdrawals are paused",
            )
            .await;
            return;
        }
        Ok(MarkSentOutcome::NotReserved) => return,
        Err(DbError::Closed) => return,
        Err(err) => {
            log::error!(
                "box_withdrawal_id={} payment_hash={} failed to move reserved -> sent (not calling lnd): {err}",
                row.id,
                row.payment_hash
            );
            // Back off briefly before releasing the in-flight mark so a persistent DB error
            // cannot spin in a tight loop.
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => {}
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            return;
        }
    }

    // `SendPaymentV2` is called at most once per withdrawal, only after `mark_sent` committed.
    // A shutdown does not cut the call off at once: a call dropped before lnd has recorded
    // the payment leaves a row that only an admin can close.
    let report = tokio::select! {
        biased;
        report = lnd.send_payment(&row.payment_request) => report,
        () = async {
            wait_for_shutdown(&mut shutdown).await;
            tokio::time::sleep(SHUTDOWN_SEND_GRACE).await;
        } => {
            log::info!(
                "box_withdrawal_id={} payment_hash={} leaving sent withdrawal for next start on shutdown",
                row.id,
                row.payment_hash
            );
            return;
        }
    };

    let mut sent_row = row;
    sent_row.state = BoxWithdrawalState::Sent;
    let outcome = decide_withdrawal_outcome(&sent_row, &report);
    let now_secs = time::unix_now_secs();
    match outcome {
        WithdrawalOutcome::Paid => {
            record_paid(&db, &hub, &sent_row, now_secs).await;
        }
        WithdrawalOutcome::Failed(reason) => {
            record_lnd_failed(&db, &hub, &sent_row, reason, now_secs).await;
        }
        WithdrawalOutcome::Unknown { mismatch } => {
            if mismatch {
                log_payment_mismatch(&sent_row, &report);
            }
            record_unknown(&db, &sent_row, now_secs).await;
        }
        WithdrawalOutcome::Wait => {
            // `SendPaymentV2` ended without a final status; mark `unknown` so the 10-second
            // tracker follows it to completion.
            record_unknown(&db, &sent_row, now_secs).await;
        }
    }
}

fn log_payment_mismatch(row: &BoxWithdrawal, report: &LndWithdrawalReport) {
    if let LndWithdrawalReport::Payment(p) = report {
        log::warn!(
            "box_withdrawal_id={} lnd payment does not match stored withdrawal \
             (stored hash={} amount_msat={} pr_len={}; lnd status={:?} hash={} amount_msat={} pr_matches={}); \
             leaving withdrawal unknown",
            row.id,
            row.payment_hash,
            row.amount_msat,
            row.payment_request.len(),
            p.status,
            p.payment_hash,
            p.value_msat,
            p.payment_request == row.payment_request,
        );
    }
}

fn notify_wallet_balance(
    hub: &Hub<ClientKey>,
    withdrawal_id: i64,
    user_id: i64,
    notify: Option<(String, i64)>,
) {
    if let Some((pubkey, balance_msat)) = notify {
        if let Ok(balance_u64) = u64::try_from(balance_msat) {
            hub.send_balance(&pubkey, balance_u64);
        } else {
            log::error!(
                "box_withdrawal_id={withdrawal_id} negative balance_msat={balance_msat} for user_id={user_id}"
            );
        }
    }
}

/// Returns `true` if the database handle is closed.
async fn record_paid(db: &Db, hub: &Hub<ClientKey>, row: &BoxWithdrawal, now_secs: i64) -> bool {
    let id = row.id;
    let user_id = row.user_id;
    match db
        .call(move |conn| {
            let moved = store::mark_paid(conn, id, now_secs)?;
            let notify = if moved {
                let user = store::get_user_by_id(conn, user_id)?;
                let balance_msat = store::get_user_balance_msat(conn, user_id)?;
                user.map(|u| (u.pubkey, balance_msat))
            } else {
                None
            };
            Ok((moved, notify))
        })
        .await
    {
        Ok((true, notify)) => {
            log::info!(
                "box_withdrawal_id={} payment_hash={} amount_msat={} state {} -> paid",
                row.id,
                row.payment_hash,
                row.amount_msat,
                row.state
            );
            notify_wallet_balance(hub, row.id, row.user_id, notify);
            false
        }
        Ok((false, _)) => false,
        Err(DbError::Closed) => true,
        Err(err) => {
            log::error!(
                "box_withdrawal_id={} payment_hash={} failed to mark paid: {err}",
                row.id,
                row.payment_hash
            );
            false
        }
    }
}

/// Returns `true` if the database handle is closed.
async fn record_lnd_failed(
    db: &Db,
    hub: &Hub<ClientKey>,
    row: &BoxWithdrawal,
    reason: LndPaymentFailureReason,
    now_secs: i64,
) -> bool {
    let id = row.id;
    let user_id = row.user_id;
    match db
        .call(move |conn| {
            let moved = store::mark_lnd_failed(conn, id, reason, now_secs)?;
            let notify = if moved {
                let user = store::get_user_by_id(conn, user_id)?;
                let balance_msat = store::get_user_balance_msat(conn, user_id)?;
                user.map(|u| (u.pubkey, balance_msat))
            } else {
                None
            };
            Ok((moved, notify))
        })
        .await
    {
        Ok((true, notify)) => {
            log::info!(
                "box_withdrawal_id={} payment_hash={} amount_msat={} state {} -> failed (lnd_failed: {reason})",
                row.id,
                row.payment_hash,
                row.amount_msat,
                row.state
            );
            notify_wallet_balance(hub, row.id, row.user_id, notify);
            false
        }
        Ok((false, _)) => false,
        Err(DbError::Closed) => true,
        Err(err) => {
            log::error!(
                "box_withdrawal_id={} payment_hash={} failed to mark lnd_failed ({reason}): {err}",
                row.id,
                row.payment_hash
            );
            false
        }
    }
}

async fn record_failed_not_sent(
    db: &Db,
    hub: &Hub<ClientKey>,
    row: &BoxWithdrawal,
    now_secs: i64,
    note: &str,
) {
    let id = row.id;
    let user_id = row.user_id;
    match db
        .call(move |conn| {
            let moved = store::mark_failed_not_sent(conn, id, now_secs)?;
            let notify = if moved {
                let user = store::get_user_by_id(conn, user_id)?;
                let balance_msat = store::get_user_balance_msat(conn, user_id)?;
                user.map(|u| (u.pubkey, balance_msat))
            } else {
                None
            };
            Ok((moved, notify))
        })
        .await
    {
        Ok((true, notify)) => {
            log::info!(
                "box_withdrawal_id={} payment_hash={} state reserved -> failed (not_sent: {note})",
                row.id,
                row.payment_hash
            );
            notify_wallet_balance(hub, row.id, row.user_id, notify);
        }
        Ok((false, _)) | Err(DbError::Closed) => {}
        Err(err) => {
            log::error!(
                "box_withdrawal_id={} payment_hash={} failed to mark not_sent: {err}",
                row.id,
                row.payment_hash
            );
        }
    }
}

/// Returns `true` if the database handle is closed.
async fn record_unknown(db: &Db, row: &BoxWithdrawal, now_secs: i64) -> bool {
    let id = row.id;
    match db
        .call(move |conn| Ok(store::mark_unknown(conn, id, now_secs)?))
        .await
    {
        Ok(true) => {
            log::warn!(
                "box_withdrawal_id={} payment_hash={} amount_msat={} state sent -> unknown (amount remains reserved)",
                row.id,
                row.payment_hash,
                row.amount_msat
            );
            false
        }
        Ok(false) => false,
        Err(DbError::Closed) => true,
        Err(err) => {
            log::error!(
                "box_withdrawal_id={} payment_hash={} failed to mark unknown: {err}",
                row.id,
                row.payment_hash
            );
            false
        }
    }
}
