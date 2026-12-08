use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ::lightning_box::hub::Hub;
use ::lightning_box::{
    BoxWithdrawal, BoxWithdrawalState, LndPaymentFailureReason, LndWithdrawalReport,
    MIN_WITHDRAWAL_SEND_EXPIRY_SECS, MarkSentOutcome, WithdrawalOutcome, decide_withdrawal_outcome,
    store,
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::client_ip::ClientKey;
use crate::db::{Db, DbError};
use crate::hex;
use crate::lnd::Lnd;
use crate::time;

/// Default interval for resolving `sent` (with no call in flight) and `unknown` withdrawals
/// via `TrackPaymentV2` (10 seconds).
pub const DEFAULT_WITHDRAWAL_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Maximum number of withdrawal payouts in flight concurrently.
const MAX_IN_FLIGHT_PAYOUTS: usize = 4;

/// Maximum time shutdown waits for active payout tasks to stop waiting on `SendPaymentV2`
/// and finish any in-progress SQLite write before aborting stragglers.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// RAII guard keeping a withdrawal id marked as in-flight for the lifetime of its payout task.
///
/// Released automatically on normal return, cancellation, drop, or panic, and drops the
/// semaphore permit before waking the worker so a waiting `reserved` row or a `sent` row
/// left behind by a panicked task is picked up immediately.
struct InFlightGuard {
    id: i64,
    in_flight: Arc<Mutex<HashSet<i64>>>,
    wake: Arc<Notify>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        {
            let mut set = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            set.remove(&self.id);
        }
        // Release the concurrency slot before waking the worker loop.
        drop(self.permit.take());
        self.wake.notify_one();
    }
}

fn is_in_flight(in_flight: &Mutex<HashSet<i64>>, id: i64) -> bool {
    in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&id)
}

fn in_flight_is_empty(in_flight: &Mutex<HashSet<i64>>) -> bool {
    in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_empty()
}

/// Runs the Lightning Box custodial withdrawal payout worker.
///
/// - When `withdrawals_config_enabled` is true, picks up `reserved` rows oldest first (at
///   most 4 payouts in flight at once), moves each to `sent` before calling `SendPaymentV2`
///   at most once, and records what [`decide_withdrawal_outcome`] decides.
/// - When `withdrawals_config_enabled` is false, sends nothing, and still resolves any
///   existing `sent` or `unknown` rows.
/// - Every `poll_interval` (default 10 seconds) while any row is `sent` or `unknown`, calls
///   `TrackPaymentV2` once for each `unknown` row and each `sent` row with no call in flight
///   in this process.
/// - On shutdown, stops taking new rows and leaves any `sent` payout for the next start to
///   resolve by tracking.
#[allow(clippy::too_many_arguments)]
pub async fn run_worker(
    withdrawals_config_enabled: bool,
    poll_interval: Duration,
    db: Db,
    lnd: Lnd,
    hub: Hub<ClientKey>,
    wake: Arc<Notify>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let semaphore = Arc::new(Semaphore::new(MAX_IN_FLIGHT_PAYOUTS));
    let in_flight: Arc<Mutex<HashSet<i64>>> = Arc::new(Mutex::new(HashSet::new()));
    let (task_shutdown_tx, task_shutdown_rx) = watch::channel(false);
    let mut payout_tasks: JoinSet<()> = JoinSet::new();
    let mut last_resolve: Option<Instant> = None;

    loop {
        while payout_tasks.try_join_next().is_some() {}

        if shutdown_rx.try_recv().is_ok() {
            break;
        }

        // 1. Dispatch `reserved` rows oldest first when withdrawals are enabled in config.
        if withdrawals_config_enabled {
            let reserved = tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                res = db.call(|conn| Ok(store::list_reserved_withdrawals(conn)?)) => match res {
                    Ok(rows) => rows,
                    Err(DbError::Closed) => break,
                    Err(err) => {
                        log::warn!("lightning box withdrawal worker failed to list reserved rows: {err}");
                        Vec::new()
                    }
                }
            };

            for row in reserved {
                if is_in_flight(&in_flight, row.id) {
                    continue;
                }
                let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                    break;
                };
                {
                    let mut set = in_flight
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    set.insert(row.id);
                }
                let guard = InFlightGuard {
                    id: row.id,
                    in_flight: Arc::clone(&in_flight),
                    wake: Arc::clone(&wake),
                    permit: Some(permit),
                };
                payout_tasks.spawn(run_single_payout(
                    row,
                    db.clone(),
                    lnd.clone(),
                    hub.clone(),
                    guard,
                    task_shutdown_rx.clone(),
                ));
            }
        }

        // 2. Check for `sent` and `unknown` rows that need tracking.
        let unresolved = tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            res = db.call(|conn| Ok(store::list_unresolved_withdrawals(conn)?)) => match res {
                Ok(rows) => rows,
                Err(DbError::Closed) => break,
                Err(err) => {
                    log::warn!("lightning box withdrawal worker failed to list unresolved rows: {err}");
                    // Retry after the poll interval.
                    tokio::select! {
                        biased;
                        _ = &mut shutdown_rx => break,
                        Some(_) = payout_tasks.join_next(), if !payout_tasks.is_empty() => {}
                        () = wake.notified() => {}
                        () = tokio::time::sleep(poll_interval) => {}
                    }
                    continue;
                }
            }
        };

        let actionable: Vec<BoxWithdrawal> = unresolved
            .iter()
            .filter(|row| {
                row.state == BoxWithdrawalState::Unknown || !is_in_flight(&in_flight, row.id)
            })
            .cloned()
            .collect();

        let should_resolve = !actionable.is_empty()
            && last_resolve.is_none_or(|last| last.elapsed() >= poll_interval);

        let has_unresolved = if should_resolve {
            let resolve_res = tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                res = Box::pin(resolve_unresolved(&db, &lnd, &hub, &actionable)) => res,
            };
            if matches!(resolve_res, ResolvePassOutcome::DbClosed) {
                break;
            }
            last_resolve = Some(Instant::now());
            // Re-check whether any unresolved row remains after this pass.
            match db
                .call(|conn| Ok(store::list_unresolved_withdrawals(conn)?))
                .await
            {
                Ok(rows) => !rows.is_empty(),
                Err(DbError::Closed) => break,
                Err(_) => true,
            }
        } else {
            !unresolved.is_empty()
        };

        if !has_unresolved && in_flight_is_empty(&in_flight) {
            last_resolve = None;
            tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                Some(_) = payout_tasks.join_next(), if !payout_tasks.is_empty() => {}
                () = wake.notified() => {}
            }
            continue;
        }

        if has_unresolved {
            let wait_dur = match last_resolve {
                Some(last) => poll_interval.saturating_sub(last.elapsed()),
                None => poll_interval,
            };
            tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                Some(_) = payout_tasks.join_next(), if !payout_tasks.is_empty() => {}
                () = wake.notified() => {}
                () = tokio::time::sleep(wait_dur) => {}
            }
        } else {
            // Only `reserved` rows are transitioning in-flight; wait for a task or wake.
            tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                Some(_) = payout_tasks.join_next(), if !payout_tasks.is_empty() => {}
                () = wake.notified() => {}
            }
        }
    }

    // Stop taking new rows; tell any in-flight `SendPaymentV2` call to stop waiting so
    // shutdown finishes promptly and leaves already-`sent` rows for the next start.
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

enum ResolvePassOutcome {
    Completed,
    DbClosed,
}

async fn resolve_unresolved(
    db: &Db,
    lnd: &Lnd,
    hub: &Hub<ClientKey>,
    rows: &[BoxWithdrawal],
) -> ResolvePassOutcome {
    for row in rows {
        let Ok(hash_vec) = hex::decode(&row.payment_hash) else {
            log::error!(
                "box_withdrawal_id={} has corrupt payment_hash {:?}",
                row.id,
                row.payment_hash
            );
            continue;
        };
        let Ok(hash_bytes): Result<[u8; 32], _> = hash_vec.try_into() else {
            log::error!(
                "box_withdrawal_id={} has non-32-byte payment_hash {:?}",
                row.id,
                row.payment_hash
            );
            continue;
        };

        let report = lnd.track_payment_once(&hash_bytes).await;
        let outcome = decide_withdrawal_outcome(row, &report);
        let now_secs = time::unix_now_secs();
        let closed = match outcome {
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
        };
        if closed {
            return ResolvePassOutcome::DbClosed;
        }
    }
    ResolvePassOutcome::Completed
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
    let report = tokio::select! {
        biased;
        _ = wait_for_shutdown(&mut shutdown) => {
            log::info!(
                "box_withdrawal_id={} payment_hash={} leaving sent withdrawal for next start on shutdown",
                row.id,
                row.payment_hash
            );
            return;
        }
        report = lnd.send_payment(&row.payment_request) => report,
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
