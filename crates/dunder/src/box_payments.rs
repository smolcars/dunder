use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ::lightning_box::hub::Hub;
use ::lightning_box::{
    BoxHtlcResolution, BoxHtlcResolutionUpdate, BoxPayment, BoxPaymentState, CustodialPaymentStep,
    EXPIRED_PAYMENT_RETENTION_SECS, LndPaymentView, ObservedHtlc, ObservedHtlcState,
    decide_payment_step, store,
};
use tokio::sync::{Notify, oneshot};

use crate::client_ip::ClientKey;
use crate::db::{Db, DbError};
use crate::hex;
use crate::lnd::{InvoiceLookup, Lnd, LndError, LndHtlcState, LndInvoice, LndInvoiceState};
use crate::time;

/// Default poll interval while any custodial payment needs attention (5 seconds).
pub const DEFAULT_CUSTODIAL_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// The sweep of old `expired` rows: how many rows one pass reads, how long a pass may go on
/// starting on another row, how long one of its calls to lnd may take (a row costs one or
/// two), and how long after going through all rows the worker starts again. An idle worker
/// wakes for that.
const EXPIRED_SWEEP_BATCH: u32 = 100;
const EXPIRED_SWEEP_BUDGET: Duration = Duration::from_secs(1);
const EXPIRED_SWEEP_CALL_TIMEOUT: Duration = Duration::from_secs(1);
const EXPIRED_SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Extra seconds added to `lnd.callTimeoutSecs` before expiring an `unpaid` custodial
/// payment that lnd has no invoice for.
const NOT_FOUND_EXPIRY_MARGIN_SECS: u64 = 5;

#[derive(Debug)]
enum AdvanceError {
    Db(DbError),
    Lnd(LndError),
    CorruptPaymentHash { payment_id: i64 },
}

impl fmt::Display for AdvanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "database error: {err}"),
            Self::Lnd(err) => write!(f, "lnd error: {err}"),
            Self::CorruptPaymentHash { payment_id } => {
                write!(f, "corrupt payment_hash on box_payment_id={payment_id}")
            }
        }
    }
}

impl From<DbError> for AdvanceError {
    fn from(err: DbError) -> Self {
        Self::Db(err)
    }
}

impl From<LndError> for AdvanceError {
    fn from(err: LndError) -> Self {
        Self::Lnd(err)
    }
}

enum PassOutcome {
    Completed { has_work: bool },
    DbClosed,
}

fn lnd_invoice_to_view(inv: &LndInvoice) -> LndPaymentView {
    match inv.state {
        LndInvoiceState::Open => LndPaymentView::Open,
        LndInvoiceState::Accepted => LndPaymentView::Accepted,
        LndInvoiceState::Cancelled => LndPaymentView::Cancelled,
        LndInvoiceState::Settled => LndPaymentView::Settled {
            payment_hash: inv.payment_hash.clone(),
            htlcs: inv
                .htlcs
                .iter()
                .map(|h| ObservedHtlc {
                    chan_id: h.chan_id,
                    htlc_index: h.htlc_index,
                    amount_msat: h.amount_msat,
                    state: match h.state {
                        LndHtlcState::Accepted => ObservedHtlcState::Accepted,
                        LndHtlcState::Settled => ObservedHtlcState::Settled,
                        LndHtlcState::Cancelled => ObservedHtlcState::Cancelled,
                    },
                })
                .collect(),
        },
    }
}

fn decode_payment_hash(row: &BoxPayment) -> Result<[u8; 32], AdvanceError> {
    let bytes = hex::decode(&row.payment_hash)
        .map_err(|_| AdvanceError::CorruptPaymentHash { payment_id: row.id })?;
    bytes
        .try_into()
        .map_err(|_| AdvanceError::CorruptPaymentHash { payment_id: row.id })
}

/// Runs the Lightning Box custodial incoming-payment worker.
///
/// Runs a pass at startup and then every `poll_interval` (default 5 seconds) while the store
/// lists any row to examine (`unpaid`, `settled`, or `review` with a `pending` part) or old
/// `expired` rows are still being deleted. With nothing to do it waits for a wake (a new custodial invoice row was stored) and
/// otherwise runs when the next sweep of old `expired` rows is due, an hour after the last.
/// A wake does not shorten the wait while there is work: the
/// invoice request is public, and it must not decide how often lnd is asked.
#[allow(clippy::too_many_arguments)]
pub async fn run_worker(
    lnd_call_timeout_secs: u64,
    poll_interval: Duration,
    db: Db,
    lnd: Lnd,
    hub: Hub<ClientKey>,
    wake: Arc<Notify>,
    completed_passes: Arc<AtomicU64>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let not_found_grace_secs = lnd_call_timeout_secs.saturating_add(NOT_FOUND_EXPIRY_MARGIN_SECS);

    let mut expired_sweep = ExpiredSweep::new();

    loop {
        let pass = tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            pass = Box::pin(run_pass(&db, &lnd, &hub, not_found_grace_secs, &mut expired_sweep)) => pass,
        };

        let has_work = match pass {
            PassOutcome::Completed { has_work } => {
                completed_passes.fetch_add(1, Ordering::Release);
                has_work
            }
            PassOutcome::DbClosed => break,
        };

        if has_work {
            tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                () = tokio::time::sleep(poll_interval) => {}
            }
        } else {
            tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                () = wake.notified() => {}
                () = tokio::time::sleep_until(expired_sweep.next_round_at.into()) => {}
            }
        }
    }

    log::info!("lightning box payment worker stopped cleanly");
}

async fn run_pass(
    db: &Db,
    lnd: &Lnd,
    hub: &Hub<ClientKey>,
    not_found_grace_secs: u64,
    expired_sweep: &mut ExpiredSweep,
) -> PassOutcome {
    let active = match db.call(|conn| Ok(store::list_active_payments(conn)?)).await {
        Ok(rows) => rows,
        Err(DbError::Closed) => return PassOutcome::DbClosed,
        Err(err) => {
            log::warn!("lightning box payment pass failed to list active payments: {err}");
            return PassOutcome::Completed { has_work: true };
        }
    };

    let mut had_error = false;
    if !active.is_empty() {
        let mut min_add_index: Option<u64> = None;
        let mut wanted_hashes = HashSet::new();
        for row in &active {
            if row.state == BoxPaymentState::Unpaid
                && let Some(idx) = row.lnd_add_index
            {
                wanted_hashes.insert(row.payment_hash.clone());
                min_add_index = Some(match min_add_index {
                    Some(cur) => cur.min(idx),
                    None => idx,
                });
            }
        }

        let pending_invoices: HashMap<String, LndInvoice> = match min_add_index {
            Some(min_idx) => match lnd.list_pending_invoices(min_idx, &wanted_hashes).await {
                Ok(map) => map,
                Err(err) => {
                    log::warn!(
                        "lightning box payment pass ListInvoices failed, looking up each invoice instead: {err}"
                    );
                    had_error = true;
                    HashMap::new()
                }
            },
            None => HashMap::new(),
        };

        for row in &active {
            let prefetched = if row.lnd_add_index.is_some() {
                pending_invoices.get(&row.payment_hash)
            } else {
                None
            };
            match advance_payment(db, lnd, hub, row.id, prefetched, not_found_grace_secs).await {
                Ok(()) => {}
                Err(AdvanceError::Db(DbError::Closed)) => return PassOutcome::DbClosed,
                Err(err) => {
                    had_error = true;
                    log::warn!(
                        "failed to advance box_payment_id={} payment_hash={}: {err}",
                        row.id,
                        row.payment_hash
                    );
                }
            }
        }
    }

    let sweep_unfinished = match delete_old_expired_payments(db, lnd, expired_sweep).await {
        Ok(unfinished) => unfinished,
        Err(_) => return PassOutcome::DbClosed,
    };

    PassOutcome::Completed {
        has_work: !active.is_empty() || had_error || sweep_unfinished,
    }
}

/// Where the sweep of old `expired` rows stands. One round goes through all of them once, at
/// most `EXPIRED_SWEEP_BUDGET` of work per pass, and the next round starts
/// `EXPIRED_SWEEP_INTERVAL` after the last one ended. So rows that cannot be deleted yet do
/// not keep the sweep from the rows behind them, and cost lnd one look-up each per round.
struct ExpiredSweep {
    /// `(updated_at, id)` of the last row this round has dealt with; `None` before its first.
    after: Option<(i64, i64)>,
    /// lnd did not delete a cancelled invoice in this round (a macaroon without the
    /// permission, for one). The rest of the round only deletes rows whose invoice is gone.
    deletion_failed: bool,
    next_round_at: Instant,
}

impl ExpiredSweep {
    fn new() -> Self {
        Self {
            after: None,
            deletion_failed: false,
            next_round_at: Instant::now(),
        }
    }

    fn end_round(&mut self) {
        self.after = None;
        self.deletion_failed = false;
        self.next_round_at = Instant::now() + EXPIRED_SWEEP_INTERVAL;
    }
}

/// One of the sweep's calls to lnd, given up on after `EXPIRED_SWEEP_CALL_TIMEOUT`. Giving up
/// is safe for a deletion too: the row stays, and the next round asks lnd again.
async fn sweep_call<T>(call: impl Future<Output = Result<T, LndError>>) -> Result<T, String> {
    match tokio::time::timeout(EXPIRED_SWEEP_CALL_TIMEOUT, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!(
            "no answer within {} ms",
            EXPIRED_SWEEP_CALL_TIMEOUT.as_millis()
        )),
    }
}

/// Deletes `expired` rows that are older than 24 hours. A row goes only once lnd has no
/// invoice for it: the worker deletes a cancelled invoice when it expires the row, but that
/// call can fail or be cut off by a shutdown, and the row is the only record that the invoice
/// is still to be removed. So it is tried again here, and a row whose invoice is still in lnd
/// stays.
///
/// Returns whether the round has more rows to go through, so that the worker comes back
/// after its poll interval.
async fn delete_old_expired_payments(
    db: &Db,
    lnd: &Lnd,
    sweep: &mut ExpiredSweep,
) -> Result<bool, DbError> {
    if sweep.after.is_none() && Instant::now() < sweep.next_round_at {
        return Ok(false);
    }
    let cutoff = time::unix_now_secs().saturating_sub(EXPIRED_PAYMENT_RETENTION_SECS);
    let after = sweep.after;
    let due = match db
        .call(move |conn| {
            Ok(store::list_expired_payments_before(
                conn,
                cutoff,
                after,
                EXPIRED_SWEEP_BATCH,
            )?)
        })
        .await
    {
        Ok(rows) => rows,
        Err(DbError::Closed) => return Err(DbError::Closed),
        Err(err) => {
            log::warn!("failed to list old expired lightning box payments: {err}");
            sweep.end_round();
            return Ok(false);
        }
    };
    let last_page = due.len() < EXPIRED_SWEEP_BATCH as usize;
    // Counted from here, so that a slow listing cannot leave a pass without any row done.
    let started = Instant::now();

    for row in due {
        if started.elapsed() >= EXPIRED_SWEEP_BUDGET {
            return Ok(true);
        }
        let payment_id = row.id;
        let Some(hash_bytes) = hex::decode(&row.payment_hash)
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        else {
            log::error!("corrupt payment_hash on expired box_payment_id={payment_id}");
            sweep.after = Some((row.updated_at, payment_id));
            continue;
        };
        let invoice_gone = match sweep_call(lnd.lookup_invoice(&hash_bytes)).await {
            Ok(InvoiceLookup::NotFound) => true,
            Ok(InvoiceLookup::Found(inv)) => match inv.state {
                LndInvoiceState::Cancelled if sweep.deletion_failed => false,
                LndInvoiceState::Cancelled => {
                    match sweep_call(lnd.delete_canceled_invoice(&row.payment_hash)).await {
                        Ok(()) => true,
                        Err(err) => {
                            log::warn!(
                                "cannot delete cancelled custodial invoices from lnd, so their expired rows are kept (box_payment_id={payment_id}): {err}"
                            );
                            sweep.deletion_failed = true;
                            false
                        }
                    }
                }
                // lnd made the invoice after Dunder gave up on it, and nobody was handed
                // it. lnd cancels it when it expires.
                LndInvoiceState::Open => false,
                LndInvoiceState::Accepted | LndInvoiceState::Settled => {
                    log::error!(
                        "lnd holds a payment for the invoice of expired box_payment_id={payment_id} payment_hash={}; it was not credited and needs a person",
                        row.payment_hash
                    );
                    false
                }
            },
            // An answer too large to read is an invoice with many parts, so with payments.
            Ok(InvoiceLookup::TooLarge) => {
                log::error!(
                    "lnd holds payments for the invoice of expired box_payment_id={payment_id} payment_hash={}; they were not credited and need a person",
                    row.payment_hash
                );
                false
            }
            Err(err) => {
                log::warn!("cannot look up expired custodial invoices in lnd: {err}");
                sweep.end_round();
                return Ok(false);
            }
        };
        sweep.after = Some((row.updated_at, payment_id));
        if !invoice_gone {
            continue;
        }
        match db
            .call(move |conn| Ok(store::delete_expired_payment(conn, payment_id)?))
            .await
        {
            Ok(_) => {}
            Err(DbError::Closed) => return Err(DbError::Closed),
            Err(err) => {
                log::warn!("failed to delete expired box_payment_id={payment_id}: {err}");
            }
        }
    }
    if last_page {
        sweep.end_round();
    }
    Ok(!last_page)
}

async fn advance_payment(
    db: &Db,
    lnd: &Lnd,
    hub: &Hub<ClientKey>,
    payment_id: i64,
    prefetched: Option<&LndInvoice>,
    not_found_grace_secs: u64,
) -> Result<(), AdvanceError> {
    let Some(row) = db
        .call(move |conn| Ok(store::get_payment(conn, payment_id)?))
        .await?
    else {
        return Ok(());
    };

    if row.state.is_final() {
        return Ok(());
    }

    let lnd_view = if matches!(
        row.state,
        BoxPaymentState::Settled | BoxPaymentState::Review
    ) {
        LndPaymentView::NotAsked
    } else if let Some(inv) = prefetched {
        lnd_invoice_to_view(inv)
    } else {
        let hash_bytes = decode_payment_hash(&row)?;
        match lnd.lookup_invoice(&hash_bytes).await? {
            InvoiceLookup::Found(inv) => lnd_invoice_to_view(&inv),
            InvoiceLookup::NotFound => LndPaymentView::NotFound,
            InvoiceLookup::TooLarge => LndPaymentView::TooLarge,
        }
    };

    let now_secs = time::unix_now_secs();
    let cancelled_on_lnd = lnd_view == LndPaymentView::Cancelled;
    let step = decide_payment_step(&row, &lnd_view, now_secs, not_found_grace_secs);
    match step {
        CustodialPaymentStep::Wait => Ok(()),

        CustodialPaymentStep::LogError(msg) => {
            log::error!(
                "box_payment_id={} payment_hash={} state={}: {msg}",
                row.id,
                row.payment_hash,
                row.state
            );
            Ok(())
        }

        CustodialPaymentStep::MarkExpired { reason } => {
            let seen_with_invoice = row.lnd_add_index.is_some();
            let moved = db
                .call(move |conn| {
                    Ok(store::expire_payment(
                        conn,
                        payment_id,
                        seen_with_invoice,
                        now_secs,
                    )?)
                })
                .await?;
            if moved {
                log::info!(
                    "box_payment_id={} payment_hash={} state unpaid -> expired ({reason})",
                    row.id,
                    row.payment_hash
                );
                // The row is final, so the cancelled invoice is of no more use. lnd keeps
                // cancelled invoices, and anyone can ask for a custodial invoice. If this
                // fails the invoice stays in lnd, which costs space and nothing else.
                if cancelled_on_lnd
                    && let Err(err) = lnd.delete_canceled_invoice(&row.payment_hash).await
                {
                    log::debug!(
                        "box_payment_id={} payment_hash={} could not delete the cancelled invoice from lnd: {err}",
                        row.id,
                        row.payment_hash
                    );
                }
            }
            Ok(())
        }

        CustodialPaymentStep::MarkSettled { htlcs } => {
            let htlc_count = htlcs.len();
            let moved = db
                .call(move |conn| {
                    Ok(store::settle_payment_with_htlcs(
                        conn, payment_id, &htlcs, now_secs,
                    )?)
                })
                .await?;
            if moved {
                log::info!(
                    "box_payment_id={} payment_hash={} state unpaid -> settled htlc_parts={htlc_count}",
                    row.id,
                    row.payment_hash
                );
            }
            Ok(())
        }

        CustodialPaymentStep::CheckHtlcResolutions => {
            check_htlc_resolutions(db, lnd, hub, &row, now_secs).await
        }
    }
}

async fn check_htlc_resolutions(
    db: &Db,
    lnd: &Lnd,
    hub: &Hub<ClientKey>,
    row: &BoxPayment,
    now_secs: i64,
) -> Result<(), AdvanceError> {
    let payment_id = row.id;
    let parts = db
        .call(move |conn| Ok(store::list_payment_htlcs(conn, payment_id)?))
        .await?;
    if parts.is_empty() {
        log::error!(
            "box_payment_id={} payment_hash={} {} payment has no recorded box_payment_htlc rows",
            row.id,
            row.payment_hash,
            row.state
        );
        return Ok(());
    }

    let mut has_pending = false;
    let mut updates = Vec::new();
    for part in &parts {
        if part.resolution != BoxHtlcResolution::Pending {
            continue;
        }
        has_pending = true;
        match lnd
            .lookup_htlc_resolution(part.chan_id, part.htlc_index)
            .await
        {
            Ok(Some(res)) => {
                let target = if res.settled {
                    BoxHtlcResolution::Settled
                } else {
                    BoxHtlcResolution::Failed
                };
                updates.push(BoxHtlcResolutionUpdate {
                    chan_id: part.chan_id,
                    htlc_index: part.htlc_index,
                    resolution: target,
                    offchain: res.offchain,
                });
            }
            Ok(None) => {
                // Not final yet; leave pending until a later pass.
            }
            Err(err) => {
                // Never treat an error as settled; retry on the next pass.
                log::warn!(
                    "box_payment_id={} payment_hash={} LookupHtlcResolution failed for chan_id={} htlc_index={}: {err}",
                    row.id,
                    row.payment_hash,
                    part.chan_id,
                    part.htlc_index
                );
            }
        }
    }

    if updates.is_empty() && (has_pending || row.state != BoxPaymentState::Settled) {
        return Ok(());
    }

    let user_id = row.user_id;
    let (outcome, balance_notify) = db
        .call(move |conn| {
            let outcome =
                store::apply_payment_htlc_resolutions(conn, payment_id, &updates, now_secs)?;
            let notify = if outcome.moved_to_credited.is_some() {
                let user = store::get_user_by_id(conn, user_id)?;
                let balance_msat = store::get_user_balance_msat(conn, user_id)?;
                user.map(|u| (u.pubkey, balance_msat))
            } else {
                None
            };
            Ok((outcome, notify))
        })
        .await?;

    if let Some(credited_msat) = outcome.moved_to_credited {
        log::info!(
            "box_payment_id={} payment_hash={} state settled -> credited credited_msat={credited_msat}",
            row.id,
            row.payment_hash
        );
        if let Some((pubkey, balance_msat)) = balance_notify {
            if let Ok(balance_u64) = u64::try_from(balance_msat) {
                hub.send_balance(&pubkey, balance_u64);
            } else {
                log::error!(
                    "box_payment_id={} negative balance_msat={balance_msat} for user_id={user_id}",
                    row.id
                );
            }
        }
    } else if outcome.moved_to_review {
        log::warn!(
            "box_payment_id={} payment_hash={} state settled -> review (an HTLC part failed or was resolved on-chain)",
            row.id,
            row.payment_hash
        );
    } else if outcome.no_part_pending && outcome.updated_parts > 0 {
        log::info!(
            "box_payment_id={} payment_hash={} state={} all {} HTLC part(s) are final",
            row.id,
            row.payment_hash,
            row.state,
            parts.len()
        );
    }

    Ok(())
}
