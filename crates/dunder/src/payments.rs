use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;

use crate::ChannelOpeningSwitch;
use crate::config::Config;
use crate::db::{
    BeginSettlingOutcome, ChannelRequest, Db, DbError, HtlcResolution, HtlcResolutionUpdate,
    NewRequestHtlc, RequestState, TransitionDetails,
};
use crate::eligibility::{self, HeldCheckFailure, HeldCheckOutcome};
use crate::hex;
use crate::lnd::{
    InvoiceLookup, Lnd, LndError, LndHtlcState, LndInvoice, LndInvoiceHtlc, LndInvoiceState,
    MAX_SETTLE_INVOICE_BYTES,
};
use crate::preimage::Preimage;
use crate::time;

/// Fast poll interval used when anything in a pass will not announce itself via a live stream.
pub const DEFAULT_FAST_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Slow fallback poll interval used when every active request is `registered` with a live stream.
pub const DEFAULT_SLOW_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Minimum pause between the end of one payment pass and the start of the next,
/// whatever wakes arrive.
pub const MIN_PASS_GAP: Duration = Duration::from_millis(100);

/// Maximum number of concurrent `SubscribeSingleInvoice` streams.
pub const MAX_INVOICE_STREAMS: usize = 32;

/// Initial delay before re-subscribing after a stream ends or fails.
pub const STREAM_RECONNECT_INITIAL: Duration = Duration::from_secs(1);

/// Maximum delay before re-subscribing after a stream ends or fails.
pub const STREAM_RECONNECT_MAX: Duration = Duration::from_secs(30);

/// Extra seconds added to `lnd.callTimeoutSecs` before cancelling a `registered` request
/// that lnd has no invoice for.
pub const NOT_FOUND_EXPIRY_MARGIN_SECS: u64 = 5;

/// Poll intervals for the payment worker (not exposed in the config file).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaymentWorkerTimings {
    pub fast_poll_interval: Duration,
    pub slow_poll_interval: Duration,
}

impl Default for PaymentWorkerTimings {
    fn default() -> Self {
        Self {
            fast_poll_interval: DEFAULT_FAST_POLL_INTERVAL,
            slow_poll_interval: DEFAULT_SLOW_POLL_INTERVAL,
        }
    }
}

impl PaymentWorkerTimings {
    /// Keeps the slow timer within half of `invoice.maxHoldSecs`.
    ///
    /// The slow timer is what notices a held payment when a stream that looked alive did
    /// not report it. A payment noticed only after its hold limit would be cancelled
    /// although nothing was wrong with it, so it must be noticed well inside the limit.
    #[must_use]
    pub fn bounded_by_hold_limit(self, max_hold_secs: u64) -> Self {
        Self {
            slow_poll_interval: self
                .slow_poll_interval
                .min(Duration::from_secs(max_hold_secs) / 2),
            ..self
        }
    }
}

/// Summary of a single payment-handling pass, used by [`next_poll_interval`] to choose
/// between the fast and slow poll intervals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassSummary {
    /// At least one request took a non-noop step in this pass (the next step may be due at once).
    pub step_taken: bool,
    /// At least one active request is in `settling`.
    pub has_settling: bool,
    /// At least one active request is waiting for payment finality (`settled` or `review`
    /// with a `pending` HTLC part).
    pub has_finality_wait: bool,
    /// At least one request was left as it is for a reason other than its invoice being
    /// open and unpaid (a held payment whose checks gave no answer, an invoice lnd does not
    /// have yet): it must be looked at again soon.
    pub has_undecided: bool,
    /// An lnd or database call failed during the pass (or `decide_step` logged an error).
    pub had_error: bool,
    /// At least one `registered` request does not have a live `SubscribeSingleInvoice` stream
    /// (not yet subscribed, failed/reconnecting, over the stream cap, or no invoice yet).
    pub has_unstreamed_registered: bool,
}

/// Chooses the timer interval until the next payment pass.
///
/// Chooses the fast interval whenever anything in the pass will not announce itself through
/// a live invoice stream, and the slow fallback interval only when every active request is
/// `registered` with a live stream (including when there are no active requests).
///
/// The slow interval counts from the start of the pass, so `pass_elapsed` is taken off it:
/// it bounds how long a payment that a stream did not report can go unseen, and what the
/// pass saw, it saw near its start. The fast interval counts from the end of the pass, so
/// that a slow lnd is not asked again the moment it has answered.
pub const fn next_poll_interval(
    summary: PassSummary,
    timings: PaymentWorkerTimings,
    pass_elapsed: Duration,
) -> Duration {
    if summary.step_taken
        || summary.has_settling
        || summary.has_finality_wait
        || summary.has_undecided
        || summary.had_error
        || summary.has_unstreamed_registered
    {
        timings.fast_poll_interval
    } else {
        timings.slow_poll_interval.saturating_sub(pass_elapsed)
    }
}

/// Timing parameters used by the pure payment decision function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaymentTimings {
    pub not_found_grace_secs: u64,
    pub max_hold_secs: u64,
}

impl PaymentTimings {
    pub const fn from_config(config: &Config) -> Self {
        Self {
            not_found_grace_secs: config
                .lnd
                .call_timeout_secs
                .saturating_add(NOT_FOUND_EXPIRY_MARGIN_SECS),
            max_hold_secs: config.invoice.max_hold_secs,
        }
    }
}

/// What lnd reported when asked about a request's invoice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LndInvoiceStatus {
    /// lnd was not queried (used for states that do not depend on invoice state).
    NotAsked,
    /// lnd reported that no invoice exists for this payment hash.
    NotFound,
    /// lnd returned the invoice.
    Found(LndInvoice),
    /// lnd has the invoice but it is too large to read.
    TooLarge,
}

/// Reason a hold invoice on lnd should be cancelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelReason {
    InvoiceMismatch(String),
    CheckFailed(HeldCheckFailure),
    HoldTimeExceeded { held_since_secs: i64 },
    SettlingInvoiceReopened,
}

impl fmt::Display for CancelReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvoiceMismatch(msg) => write!(f, "invoice does not match stored row: {msg}"),
            Self::CheckFailed(failure) => write!(f, "held-payment check failed: {failure}"),
            Self::HoldTimeExceeded { held_since_secs } => write!(
                f,
                "payment held past maxHoldSecs since {held_since_secs} without a decision to settle"
            ),
            Self::SettlingInvoiceReopened => {
                write!(f, "settling invoice returned to open state on lnd")
            }
        }
    }
}

/// Single step selected by [`decide_step`] for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaymentStep {
    Noop,
    StoreInvoice {
        payment_request: String,
        add_index: u64,
    },
    MarkCancelled {
        from: RequestState,
        reason: &'static str,
    },
    CancelInvoice {
        reason: CancelReason,
    },
    /// Cancel an invoice that cannot be read, and record `cancelled` when lnd confirms
    /// the cancel. Only for a `registered` request.
    CancelUnreadableInvoice,
    RecordAndSettle,
    RetrySettle,
    RecordUnexpectedSettle {
        htlcs: Vec<NewRequestHtlc>,
    },
    MarkSettled {
        htlcs: Vec<NewRequestHtlc>,
    },
    CheckHtlcResolutions,
    LogError(&'static str),
}

/// Verifies that an `ACCEPTED` invoice from lnd matches the stored request row before
/// running held-payment checks or deciding to settle.
///
/// Checks:
/// - payment hashes match,
/// - lnd's `value_msat` equals `row.invoice_amount_msat`,
/// - lnd's `amount_paid_msat` is at least `row.invoice_amount_msat`,
/// - at least one HTLC is in `Accepted` state, and the sum of accepted HTLC amounts is
///   at least `row.invoice_amount_msat`.
pub fn verify_accepted_invoice_matches_row<'a>(
    row: &ChannelRequest,
    inv: &'a LndInvoice,
) -> Result<Vec<&'a LndInvoiceHtlc>, String> {
    if inv.payment_hash != row.payment_hash {
        return Err(format!(
            "payment_hash mismatch: expected {}, got {}",
            row.payment_hash, inv.payment_hash
        ));
    }
    if inv.value_msat != row.invoice_amount_msat {
        return Err(format!(
            "value_msat mismatch: expected {}, got {}",
            row.invoice_amount_msat, inv.value_msat
        ));
    }
    if inv.amount_paid_msat < row.invoice_amount_msat {
        return Err(format!(
            "amount_paid_msat {} is less than expected invoice_amount_msat {}",
            inv.amount_paid_msat, row.invoice_amount_msat
        ));
    }
    // See `MAX_SETTLE_INVOICE_BYTES`: a larger invoice might not be readable once settled.
    if inv.encoded_bytes > MAX_SETTLE_INVOICE_BYTES {
        return Err(format!(
            "invoice is {} bytes, more than the {MAX_SETTLE_INVOICE_BYTES} Dunder settles",
            inv.encoded_bytes
        ));
    }

    let accepted_htlcs: Vec<&LndInvoiceHtlc> = inv
        .htlcs
        .iter()
        .filter(|h| h.state == LndHtlcState::Accepted)
        .collect();
    if accepted_htlcs.is_empty() {
        return Err("accepted invoice has no accepted HTLC parts".to_string());
    }

    let mut held_sum_msat: i128 = 0;
    for htlc in &accepted_htlcs {
        if htlc.amount_msat < 0 {
            return Err(format!("negative HTLC amount_msat {}", htlc.amount_msat));
        }
        held_sum_msat += i128::from(htlc.amount_msat);
    }
    if held_sum_msat < i128::from(row.invoice_amount_msat) {
        return Err(format!(
            "sum of accepted HTLCs ({held_sum_msat} msat) is less than invoice_amount_msat ({})",
            row.invoice_amount_msat
        ));
    }

    Ok(accepted_htlcs)
}

/// When the held payment became complete: the time lnd accepted the last of its parts.
/// The hold-time limit counts from it. lnd itself waits up to two minutes for the parts
/// of a multi-part payment, and that wait is not Dunder's to count. Nothing is added to
/// an invoice once it is `ACCEPTED`, so this time does not move.
fn held_since_secs(accepted_htlcs: &[&LndInvoiceHtlc]) -> i64 {
    accepted_htlcs
        .iter()
        .map(|h| h.accept_time_secs)
        .max()
        .unwrap_or(0)
}

/// Returns the settled parts of a `SETTLED` invoice, refusing it unless those parts alone
/// cover the invoice amount.
///
/// lnd's `amt_paid_msat` is not used: an invoice keeps the parts of earlier attempts that
/// were cancelled, and Dunder records as paid only what the settled parts add up to.
fn extract_settled_htlcs(
    row: &ChannelRequest,
    inv: &LndInvoice,
) -> Result<Vec<NewRequestHtlc>, &'static str> {
    if inv.payment_hash != row.payment_hash {
        return Err("settled invoice payment_hash does not match stored row");
    }
    let htlcs: Vec<NewRequestHtlc> = inv
        .htlcs
        .iter()
        .filter(|h| h.state == LndHtlcState::Settled)
        .map(|h| NewRequestHtlc {
            chan_id: h.chan_id,
            htlc_index: h.htlc_index,
            amount_msat: h.amount_msat,
            expiry_height: h.expiry_height,
        })
        .collect();
    if htlcs.is_empty() {
        return Err("settled invoice reported zero settled HTLC parts");
    }
    if htlcs.iter().any(|h| h.amount_msat < 0) {
        return Err("settled invoice has an HTLC part with a negative amount");
    }
    let settled_sum_msat: i128 = htlcs.iter().map(|h| i128::from(h.amount_msat)).sum();
    if settled_sum_msat < i128::from(row.invoice_amount_msat) {
        return Err("settled HTLC parts of the invoice sum to less than invoice_amount_msat");
    }
    Ok(htlcs)
}

/// Pure decision function for advancing a single channel request by at most one step.
///
/// Implements the full state-transition table without performing any I/O so every
/// combination of stored state and lnd invoice state can be tested deterministically.
pub fn decide_step(
    row: &ChannelRequest,
    lnd_status: &LndInvoiceStatus,
    held_check: Option<&HeldCheckOutcome>,
    now_secs: i64,
    timings: PaymentTimings,
) -> PaymentStep {
    match row.state {
        RequestState::Opened | RequestState::Cancelled | RequestState::Refunded => {
            PaymentStep::Noop
        }

        // A request in `review` keeps having its pending parts looked up, so an admin
        // sees how each part ended; it stays in `review`.
        RequestState::Settled | RequestState::Review => PaymentStep::CheckHtlcResolutions,

        RequestState::Registered => match lnd_status {
            LndInvoiceStatus::NotAsked => PaymentStep::Noop,

            // Nothing was settled for a `registered` request, so an invoice that cannot
            // be read is cancelled unseen; whatever is held on it goes back to the payer.
            LndInvoiceStatus::TooLarge => PaymentStep::CancelUnreadableInvoice,

            LndInvoiceStatus::NotFound => {
                let grace_i64 = i64::try_from(timings.not_found_grace_secs).unwrap_or(i64::MAX);
                let cancel_after = row.expires_at.saturating_add(grace_i64);
                if now_secs >= cancel_after {
                    PaymentStep::MarkCancelled {
                        from: RequestState::Registered,
                        reason: "invoice not found on lnd after expiry",
                    }
                } else {
                    PaymentStep::Noop
                }
            }

            LndInvoiceStatus::Found(inv) => match inv.state {
                LndInvoiceState::Open => {
                    if row.invoice.is_none() || row.lnd_add_index.is_none() {
                        if inv.payment_request.trim().is_empty() || inv.add_index == 0 {
                            PaymentStep::LogError(
                                "open invoice on lnd missing payment_request or add_index",
                            )
                        } else {
                            PaymentStep::StoreInvoice {
                                payment_request: inv.payment_request.clone(),
                                add_index: inv.add_index,
                            }
                        }
                    } else {
                        PaymentStep::Noop
                    }
                }

                LndInvoiceState::Accepted => {
                    let accepted_htlcs = match verify_accepted_invoice_matches_row(row, inv) {
                        Ok(htlcs) => htlcs,
                        Err(msg) => {
                            return PaymentStep::CancelInvoice {
                                reason: CancelReason::InvoiceMismatch(msg),
                            };
                        }
                    };

                    // The hold-time limit comes first: a payment held too long is
                    // cancelled even if the checks would now pass.
                    let held_since_secs = held_since_secs(&accepted_htlcs);
                    if eligibility::hold_time_exceeded(
                        held_since_secs,
                        now_secs,
                        timings.max_hold_secs,
                    ) {
                        return PaymentStep::CancelInvoice {
                            reason: CancelReason::HoldTimeExceeded { held_since_secs },
                        };
                    }

                    match held_check {
                        Some(HeldCheckOutcome::Passed) => PaymentStep::RecordAndSettle,
                        Some(HeldCheckOutcome::Failed(failure)) => PaymentStep::CancelInvoice {
                            reason: CancelReason::CheckFailed(failure.clone()),
                        },
                        // Could not find out; try again on the next pass.
                        Some(HeldCheckOutcome::Indeterminate(_)) | None => PaymentStep::Noop,
                    }
                }

                LndInvoiceState::Cancelled => PaymentStep::MarkCancelled {
                    from: RequestState::Registered,
                    reason: "invoice cancelled on lnd",
                },

                LndInvoiceState::Settled => match extract_settled_htlcs(row, inv) {
                    Ok(htlcs) => PaymentStep::RecordUnexpectedSettle { htlcs },
                    Err(msg) => PaymentStep::LogError(msg),
                },
            },
        },

        RequestState::Settling => match lnd_status {
            LndInvoiceStatus::NotAsked => PaymentStep::Noop,

            LndInvoiceStatus::NotFound => {
                PaymentStep::LogError("invoice not found on lnd for settling request")
            }

            // Cannot happen while Dunder settles only invoices small enough to be read
            // back. Never cancel here: the settle may already have gone through.
            LndInvoiceStatus::TooLarge => {
                PaymentStep::LogError("invoice of a settling request is too large to read")
            }

            LndInvoiceStatus::Found(inv) => match inv.state {
                // The decision to settle may be old (Dunder stopped before the call reached
                // lnd). Settle only if the same payment is still held in full and still has
                // enough blocks left; `held_check` here is the expiry check alone.
                LndInvoiceState::Accepted => match verify_accepted_invoice_matches_row(row, inv) {
                    Err(msg) => PaymentStep::CancelInvoice {
                        reason: CancelReason::InvoiceMismatch(msg),
                    },
                    Ok(_) => match held_check {
                        Some(HeldCheckOutcome::Passed) => PaymentStep::RetrySettle,
                        Some(HeldCheckOutcome::Failed(failure)) => PaymentStep::CancelInvoice {
                            reason: CancelReason::CheckFailed(failure.clone()),
                        },
                        Some(HeldCheckOutcome::Indeterminate(_)) | None => PaymentStep::Noop,
                    },
                },

                LndInvoiceState::Settled => match extract_settled_htlcs(row, inv) {
                    Ok(htlcs) => PaymentStep::MarkSettled { htlcs },
                    Err(msg) => PaymentStep::LogError(msg),
                },

                LndInvoiceState::Cancelled => PaymentStep::MarkCancelled {
                    from: RequestState::Settling,
                    reason: "invoice cancelled on lnd",
                },

                LndInvoiceState::Open => PaymentStep::CancelInvoice {
                    reason: CancelReason::SettlingInvoiceReopened,
                },
            },
        },
    }
}

#[derive(Debug)]
pub enum AdvanceError {
    Db(DbError),
    Lnd(LndError),
    CorruptPaymentHash { request_id: i64 },
}

impl fmt::Display for AdvanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "database error: {err}"),
            Self::Lnd(err) => write!(f, "lnd error: {err}"),
            Self::CorruptPaymentHash { request_id } => {
                write!(f, "corrupt payment_hash on request_id={request_id}")
            }
        }
    }
}

impl std::error::Error for AdvanceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(err) => Some(err),
            Self::Lnd(err) => Some(err),
            Self::CorruptPaymentHash { .. } => None,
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

struct InvoiceStreamHandle {
    live: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Drop for InvoiceStreamHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Manages per-invoice `SubscribeSingleInvoice` stream tasks for active `registered` and
/// `settling` requests that have an invoice in lnd, capped at [`MAX_INVOICE_STREAMS`].
struct InvoiceStreams {
    tasks: HashMap<i64, InvoiceStreamHandle>,
}

impl InvoiceStreams {
    fn new() -> Self {
        Self {
            tasks: HashMap::new(),
        }
    }

    fn is_live(&self, request_id: i64) -> bool {
        self.tasks
            .get(&request_id)
            .is_some_and(|handle| handle.live.load(Ordering::Acquire))
    }

    fn remove(&mut self, request_id: i64) {
        self.tasks.remove(&request_id);
    }

    fn sync(&mut self, active: &[ChannelRequest], lnd: &Lnd, payment_wake: &Arc<Notify>) {
        let wanted: HashSet<i64> = active
            .iter()
            .filter(|row| {
                matches!(row.state, RequestState::Registered | RequestState::Settling)
                    && row.invoice.is_some()
                    && row.lnd_add_index.is_some()
            })
            .map(|row| row.id)
            .collect();

        // Stop streams no longer needed before spawning new ones so slots under the cap free up.
        self.tasks.retain(|id, _| wanted.contains(id));

        for row in active {
            if self.tasks.len() >= MAX_INVOICE_STREAMS {
                break;
            }
            if !wanted.contains(&row.id) || self.tasks.contains_key(&row.id) {
                continue;
            }
            let Ok(payment_hash) = decode_payment_hash(row) else {
                continue;
            };
            let live = Arc::new(AtomicBool::new(false));
            let task = spawn_invoice_stream(
                row.id,
                payment_hash,
                row.payment_hash.clone(),
                lnd.clone(),
                Arc::clone(&live),
                Arc::clone(payment_wake),
            );
            self.tasks
                .insert(row.id, InvoiceStreamHandle { live, task });
        }
    }

    async fn shutdown(&mut self) {
        let handles: Vec<InvoiceStreamHandle> = self.tasks.drain().map(|(_, h)| h).collect();
        for mut handle in handles {
            handle.task.abort();
            let _ = (&mut handle.task).await;
        }
    }
}

/// Spawns one stream task for a single invoice.
///
/// The task never reads invoice contents and never touches the database or changes state:
/// every message, clean stream end, and error simply wakes the payment worker.
fn spawn_invoice_stream(
    request_id: i64,
    payment_hash: [u8; 32],
    payment_hash_hex: String,
    lnd: Lnd,
    live: Arc<AtomicBool>,
    payment_wake: Arc<Notify>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = STREAM_RECONNECT_INITIAL;
        loop {
            let mut first_message_at: Option<Instant> = None;
            let result = lnd
                .subscribe_single_invoice_events(&payment_hash, || {
                    if first_message_at.is_none() {
                        first_message_at = Some(Instant::now());
                        live.store(true, Ordering::Release);
                    }
                    payment_wake.notify_one();
                })
                .await;

            live.store(false, Ordering::Release);
            payment_wake.notify_one();

            match result {
                Ok(()) => {
                    log::debug!(
                        "invoice stream ended for request_id={request_id} payment_hash={payment_hash_hex}"
                    );
                }
                Err(err) => {
                    log::warn!(
                        "invoice stream failed for request_id={request_id} payment_hash={payment_hash_hex}: {err}"
                    );
                }
            }

            if first_message_at.is_some_and(|since| since.elapsed() >= STREAM_RECONNECT_INITIAL) {
                backoff = STREAM_RECONNECT_INITIAL;
            }

            tokio::time::sleep(backoff).await;
            backoff = backoff.saturating_mul(2).min(STREAM_RECONNECT_MAX);
        }
    })
}

enum PassOutcome {
    Completed(PassSummary),
    DbClosed,
}

#[derive(Debug, Clone, Copy, Default)]
struct AdvanceOutcome {
    step_taken: bool,
    undecided: bool,
    logged_error: bool,
    stop_stream: bool,
}

/// Runs one sequential payment-handling pass over all active requests.
///
/// Syncs the running `SubscribeSingleInvoice` streams with active `registered`/`settling`
/// requests, uses `ListInvoices(pending_only = true)` from the smallest active `lnd_add_index`
/// to fetch open/accepted invoices in bulk, and falls back to `LookupInvoice` for rows absent
/// from that list (settled, cancelled, never created, or missing `lnd_add_index`).
async fn run_pass(
    config: &Config,
    db: &Db,
    lnd: &Lnd,
    opening_switch: &ChannelOpeningSwitch,
    channel_wake: &Notify,
    payment_wake: &Arc<Notify>,
    streams: &mut InvoiceStreams,
) -> PassOutcome {
    let mut summary = PassSummary::default();

    let active = match db.list_active_payment_requests().await {
        Ok(rows) => rows,
        Err(DbError::Closed) => return PassOutcome::DbClosed,
        Err(err) => {
            log::warn!("payment pass failed to list active requests: {err}");
            summary.had_error = true;
            return PassOutcome::Completed(summary);
        }
    };

    streams.sync(&active, lnd, payment_wake);

    if active.is_empty() {
        return PassOutcome::Completed(summary);
    }

    let mut min_add_index: Option<u64> = None;
    let mut wanted_hashes = HashSet::new();
    for row in &active {
        if matches!(row.state, RequestState::Registered | RequestState::Settling) {
            wanted_hashes.insert(row.payment_hash.clone());
            if let Some(idx) = row.lnd_add_index {
                min_add_index = Some(match min_add_index {
                    Some(cur) => cur.min(idx),
                    None => idx,
                });
            }
        }
    }

    let pending_invoices: HashMap<String, LndInvoice> = match min_add_index {
        Some(min_idx) => match lnd.list_pending_invoices(min_idx, &wanted_hashes).await {
            Ok(map) => map,
            Err(err) => {
                // Carry on: every row is then looked up on its own, and settled rows
                // need no invoice at all.
                log::warn!(
                    "payment pass ListInvoices failed, looking up each invoice instead: {err}"
                );
                summary.had_error = true;
                HashMap::new()
            }
        },
        None => HashMap::new(),
    };

    // Process requests strictly one at a time so per-wallet and committed-balance checks
    // never interleave across concurrent payments.
    for row in &active {
        match row.state {
            RequestState::Settling => summary.has_settling = true,
            RequestState::Settled | RequestState::Review => summary.has_finality_wait = true,
            RequestState::Registered
            | RequestState::Opened
            | RequestState::Cancelled
            | RequestState::Refunded => {}
        }

        let prefetched = pending_invoices.get(&row.payment_hash);
        match advance(
            config,
            db,
            lnd,
            opening_switch,
            channel_wake,
            row.id,
            prefetched,
        )
        .await
        {
            Ok(outcome) => {
                if outcome.step_taken {
                    summary.step_taken = true;
                }
                if outcome.undecided {
                    summary.has_undecided = true;
                }
                if outcome.logged_error {
                    summary.had_error = true;
                }
                if outcome.stop_stream {
                    streams.remove(row.id);
                }
            }
            Err(AdvanceError::Db(DbError::Closed)) => return PassOutcome::DbClosed,
            Err(err) => {
                summary.had_error = true;
                log::warn!(
                    "failed to advance request_id={} payment_hash={}: {err}",
                    row.id,
                    row.payment_hash
                );
            }
        }
    }

    for row in &active {
        if row.state == RequestState::Registered && !streams.is_live(row.id) {
            summary.has_unstreamed_registered = true;
            break;
        }
    }

    PassOutcome::Completed(summary)
}

/// Background worker loop: runs a pass immediately at startup, then waits for the first of
/// a wake (new invoice or stream event) or the fast/slow timer until `shutdown_rx` fires.
///
/// Stopping drops a running pass at whatever lnd or database call it is waiting on and stops
/// all running invoice stream tasks. That is the same as a crash at that point, which every
/// step is built to recover from: a database write already submitted still completes before
/// [`Db::close`] returns, and an lnd call that may or may not have gone through is found out
/// about on the next start.
#[allow(clippy::too_many_arguments)]
pub async fn run_worker(
    config: Config,
    db: Db,
    lnd: Lnd,
    opening_switch: ChannelOpeningSwitch,
    timings: PaymentWorkerTimings,
    payment_wake: Arc<Notify>,
    channel_wake: Arc<Notify>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let mut streams = InvoiceStreams::new();
    let timings = timings.bounded_by_hold_limit(config.invoice.max_hold_secs);

    loop {
        let pass_started = Instant::now();
        let pass = tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            pass = Box::pin(run_pass(
                &config,
                &db,
                &lnd,
                &opening_switch,
                &channel_wake,
                &payment_wake,
                &mut streams,
            )) => pass,
        };

        let summary = match pass {
            PassOutcome::Completed(summary) => summary,
            PassOutcome::DbClosed => break,
        };

        let wait = next_poll_interval(summary, timings, pass_started.elapsed());

        // Always leave at least MIN_PASS_GAP between the end of one pass and the start of
        // the next, whatever wakes arrive, so rapid invoice events cannot spin back-to-back
        // passes. Any wake arriving during the pass or this gap stays stored in `payment_wake`.
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            () = tokio::time::sleep(MIN_PASS_GAP) => {}
        }

        let remaining = wait.saturating_sub(MIN_PASS_GAP);
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            () = payment_wake.notified() => {}
            () = tokio::time::sleep(remaining) => {}
        }
    }

    streams.shutdown().await;
    log::info!("payment worker stopped cleanly");
}

/// Advances a single request by at most one step. `prefetched` is the invoice as the
/// pass's `ListInvoices` call returned it; without it the invoice is looked up on lnd.
///
/// Safe to call any number of times, but only from the one payment worker: the checks
/// rely on requests being handled one at a time.
async fn advance(
    config: &Config,
    db: &Db,
    lnd: &Lnd,
    opening_switch: &ChannelOpeningSwitch,
    channel_wake: &Notify,
    request_id: i64,
    prefetched: Option<&LndInvoice>,
) -> Result<AdvanceOutcome, AdvanceError> {
    let Some(row) = db.get_channel_request(request_id).await? else {
        return Ok(AdvanceOutcome {
            stop_stream: true,
            ..Default::default()
        });
    };

    if matches!(
        row.state,
        RequestState::Opened | RequestState::Cancelled | RequestState::Refunded
    ) {
        return Ok(AdvanceOutcome {
            stop_stream: true,
            ..Default::default()
        });
    }

    let lnd_status = if matches!(row.state, RequestState::Settled | RequestState::Review) {
        LndInvoiceStatus::NotAsked
    } else if let Some(inv) = prefetched {
        LndInvoiceStatus::Found(inv.clone())
    } else {
        let hash_bytes = decode_payment_hash(&row)?;
        match lnd.lookup_invoice(&hash_bytes).await? {
            InvoiceLookup::Found(inv) => LndInvoiceStatus::Found(inv),
            InvoiceLookup::NotFound => LndInvoiceStatus::NotFound,
            InvoiceLookup::TooLarge => LndInvoiceStatus::TooLarge,
        }
    };

    let timings = PaymentTimings::from_config(config);
    let held_check = match (&row.state, &lnd_status) {
        (RequestState::Registered | RequestState::Settling, LndInvoiceStatus::Found(inv))
            if inv.state == LndInvoiceState::Accepted =>
        {
            match verify_accepted_invoice_matches_row(&row, inv) {
                Ok(accepted_htlcs) => {
                    let expiry_heights: Vec<u32> =
                        accepted_htlcs.iter().map(|h| h.expiry_height).collect();
                    let outcome = if row.state == RequestState::Settling {
                        if opening_switch.is_enabled() {
                            // Every other check was passed when the decision was stored.
                            Some(eligibility::check_htlc_expiry(config, lnd, &expiry_heights).await)
                        } else {
                            // Opening was switched off or paused after the decision to settle
                            // was stored and before lnd settled. Taking the money now would
                            // leave the wallet waiting for a channel nobody will open.
                            Some(HeldCheckOutcome::Failed(HeldCheckFailure::ProductDisabled(
                                row.kind,
                            )))
                        }
                    } else if eligibility::hold_time_exceeded(
                        held_since_secs(&accepted_htlcs),
                        time::unix_now_secs(),
                        timings.max_hold_secs,
                    ) {
                        // Held too long already: it will be cancelled whatever the checks say.
                        None
                    } else {
                        Some(
                            eligibility::check_held_payment_eligibility(
                                config,
                                opening_switch,
                                db,
                                lnd,
                                &row,
                                &expiry_heights,
                            )
                            .await,
                        )
                    };
                    if let Some(HeldCheckOutcome::Indeterminate(err)) = &outcome {
                        log::warn!(
                            "request_id={} payment_hash={} held-payment checks could not complete (will retry): {err}",
                            row.id,
                            row.payment_hash
                        );
                    }
                    outcome
                }
                Err(_) => None,
            }
        }
        _ => None,
    };

    // Read after the checks, which can take a while, so the hold-time limit sees them.
    let now_secs = time::unix_now_secs();
    let step = decide_step(&row, &lnd_status, held_check.as_ref(), now_secs, timings);
    let outcome = AdvanceOutcome {
        step_taken: !matches!(step, PaymentStep::Noop | PaymentStep::LogError(_)),
        // Nothing was done, and not because the invoice is simply open and unpaid: a held
        // payment whose checks gave no answer, an invoice lnd does not have yet, an
        // invoice that was not read. A stream will not announce the moment to look again.
        undecided: matches!(step, PaymentStep::Noop)
            && !matches!(
                &lnd_status,
                LndInvoiceStatus::Found(inv) if matches!(inv.state, LndInvoiceState::Open)
            ),
        logged_error: matches!(step, PaymentStep::LogError(_)),
        stop_stream: matches!(
            step,
            PaymentStep::MarkCancelled { .. }
                | PaymentStep::CancelUnreadableInvoice
                | PaymentStep::RecordUnexpectedSettle { .. }
                | PaymentStep::MarkSettled { .. }
        ),
    };
    execute_step(db, lnd, opening_switch, channel_wake, &row, step, now_secs).await?;
    Ok(outcome)
}

async fn execute_step(
    db: &Db,
    lnd: &Lnd,
    opening_switch: &ChannelOpeningSwitch,
    channel_wake: &Notify,
    row: &ChannelRequest,
    step: PaymentStep,
    now_secs: i64,
) -> Result<(), AdvanceError> {
    match step {
        PaymentStep::Noop => Ok(()),

        PaymentStep::StoreInvoice {
            payment_request,
            add_index,
        } => {
            if db
                .set_request_invoice(row.id, payment_request, add_index, now_secs)
                .await?
            {
                log::info!(
                    "request_id={} payment_hash={} stored missing invoice (lnd_add_index={add_index})",
                    row.id,
                    row.payment_hash
                );
            }
            Ok(())
        }

        PaymentStep::MarkCancelled { from, reason } => {
            let moved = db
                .transition_request_state(
                    row.id,
                    from,
                    RequestState::Cancelled,
                    TransitionDetails {
                        note: Some(reason.to_string()),
                        now: now_secs,
                        ..Default::default()
                    },
                )
                .await?;
            if moved {
                log::info!(
                    "request_id={} payment_hash={} state {from} -> cancelled ({reason})",
                    row.id,
                    row.payment_hash
                );
            }
            Ok(())
        }

        PaymentStep::CancelInvoice { reason } => {
            // Safety invariant: CancelInvoice is never called for settled or later states.
            if !matches!(row.state, RequestState::Registered | RequestState::Settling) {
                log::error!(
                    "refusing CancelInvoice for request_id={} payment_hash={} in state {}",
                    row.id,
                    row.payment_hash,
                    row.state
                );
                return Ok(());
            }
            match &reason {
                CancelReason::InvoiceMismatch(_) => {
                    log::error!(
                        "request_id={} payment_hash={} cancelling invoice due to mismatch: {reason}",
                        row.id,
                        row.payment_hash
                    );
                }
                _ => {
                    log::info!(
                        "request_id={} payment_hash={} cancelling invoice on lnd ({reason})",
                        row.id,
                        row.payment_hash
                    );
                }
            }
            let hash_bytes = decode_payment_hash(row)?;
            // Do not mark cancelled from the RPC result; the next pass reads lnd's state.
            lnd.cancel_invoice(&hash_bytes).await?;
            Ok(())
        }

        PaymentStep::CancelUnreadableInvoice => {
            if row.state != RequestState::Registered {
                return Ok(());
            }
            let hash_bytes = decode_payment_hash(row)?;
            // lnd answers OK only if the invoice is now cancelled (or already was); for a
            // settled or missing invoice it answers with an error. The state cannot be
            // read back, so this answer is what `cancelled` is recorded from.
            lnd.cancel_invoice(&hash_bytes).await?;
            let reason = "invoice too large to read; cancelled on lnd";
            let moved = db
                .transition_request_state(
                    row.id,
                    RequestState::Registered,
                    RequestState::Cancelled,
                    TransitionDetails {
                        note: Some(reason.to_string()),
                        now: now_secs,
                        ..Default::default()
                    },
                )
                .await?;
            if moved {
                log::warn!(
                    "request_id={} payment_hash={} state registered -> cancelled ({reason})",
                    row.id,
                    row.payment_hash
                );
            }
            Ok(())
        }

        PaymentStep::RecordAndSettle => {
            // Re-check the switch right before recording `settling` so a pause that happened
            // during the held-payment lnd calls does not even attempt a refused write.
            if !opening_switch.is_enabled() {
                return Ok(());
            }
            // Fixed order of operations: persist `settling` via CAS before calling SettleInvoice.
            // Also refused atomically in SQLite if a pause committed moments earlier.
            match db.begin_settling_request(row.id, now_secs).await? {
                BeginSettlingOutcome::Moved => {}
                BeginSettlingOutcome::NotMoved => return Ok(()),
                BeginSettlingOutcome::Paused => {
                    log::debug!(
                        "request_id={} payment_hash={} deferring settle decision because channel opening is paused",
                        row.id,
                        row.payment_hash
                    );
                    return Ok(());
                }
            }
            log::info!(
                "request_id={} payment_hash={} state registered -> settling",
                row.id,
                row.payment_hash
            );
            settle_if_settling(db, lnd, opening_switch, row).await
        }

        PaymentStep::RetrySettle => {
            // Safety invariant: SettleInvoice is never called unless row is in `settling`.
            if row.state != RequestState::Settling {
                return Ok(());
            }
            settle_if_settling(db, lnd, opening_switch, row).await
        }

        PaymentStep::RecordUnexpectedSettle { htlcs } => {
            log::error!(
                "request_id={} payment_hash={} invoice is already settled on lnd while request is registered; recording settled truth",
                row.id,
                row.payment_hash
            );
            let moved_settling = db
                .transition_request_state(
                    row.id,
                    RequestState::Registered,
                    RequestState::Settling,
                    TransitionDetails {
                        note: Some(
                            "invoice found already settled on lnd while request was registered"
                                .to_string(),
                        ),
                        now: now_secs,
                        ..Default::default()
                    },
                )
                .await?;
            if !moved_settling {
                return Ok(());
            }
            log::info!(
                "request_id={} payment_hash={} state registered -> settling",
                row.id,
                row.payment_hash
            );
            record_settled(db, row, htlcs, now_secs).await
        }

        PaymentStep::MarkSettled { htlcs } => record_settled(db, row, htlcs, now_secs).await,

        PaymentStep::CheckHtlcResolutions => {
            check_htlc_resolutions(db, lnd, channel_wake, row, now_secs).await
        }

        PaymentStep::LogError(msg) => {
            log::error!(
                "request_id={} payment_hash={} state={}: {msg}",
                row.id,
                row.payment_hash,
                row.state
            );
            Ok(())
        }
    }
}

async fn settle_if_settling(
    db: &Db,
    lnd: &Lnd,
    opening_switch: &ChannelOpeningSwitch,
    row: &ChannelRequest,
) -> Result<(), AdvanceError> {
    // Do not mark settled from the RPC result; the next pass reads lnd's state.
    settle_unless_paused(db, opening_switch, row.id, |preimage| async move {
        lnd.settle_invoice(&preimage).await
    })
    .await
}

/// Reads the preimage of a `settling` request and hands it to `send`, unless channel
/// opening is paused.
///
/// The settle gate is held from before the read until the call that `send` returns has
/// been started (see [`ChannelOpeningSwitch::lock_settle_gate`]); a pause holds the same
/// gate across its commit. The read returns nothing unless the row is `settling` and the
/// stored pause flag is off, so a pause that committed first stops the settle here: the
/// request stays `settling`, and the next pass sees the switch off and cancels the held
/// payment. A pause that commits later finds the call already begun. Such a call is not
/// taken back and can reach lnd after the pause has answered: the gate is not held while
/// the gRPC client connects or lnd answers, so that a pause never waits for lnd.
pub(crate) async fn settle_unless_paused<F, Fut>(
    db: &Db,
    opening_switch: &ChannelOpeningSwitch,
    request_id: i64,
    send: F,
) -> Result<(), AdvanceError>
where
    F: FnOnce(Preimage) -> Fut,
    Fut: Future<Output = Result<(), LndError>>,
{
    let settle_gate = opening_switch.lock_settle_gate().await;
    if !opening_switch.is_enabled() {
        return Ok(());
    }
    let Some(preimage) = db.get_settling_preimage(request_id).await? else {
        return Ok(());
    };
    // Begin the call under the gate. With a connection in place the first poll hands the
    // request to it; without one, the client connects first and sends afterwards.
    let mut call = pin!(send(preimage));
    let first_poll = poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await;
    drop(settle_gate);
    match first_poll {
        Poll::Ready(result) => result?,
        Poll::Pending => call.await?,
    }
    Ok(())
}

async fn record_settled(
    db: &Db,
    row: &ChannelRequest,
    htlcs: Vec<NewRequestHtlc>,
    now_secs: i64,
) -> Result<(), AdvanceError> {
    let htlc_count = htlcs.len();
    let amount_paid_msat: i128 = htlcs.iter().map(|h| i128::from(h.amount_msat)).sum();
    let moved = db
        .settle_request_with_htlcs(row.id, htlcs, now_secs)
        .await?;
    if moved {
        log::info!(
            "request_id={} payment_hash={} state settling -> settled amount_paid_msat={amount_paid_msat} htlc_parts={htlc_count}",
            row.id,
            row.payment_hash
        );
    }
    Ok(())
}

async fn check_htlc_resolutions(
    db: &Db,
    lnd: &Lnd,
    channel_wake: &Notify,
    row: &ChannelRequest,
    now_secs: i64,
) -> Result<(), AdvanceError> {
    let parts = db.list_request_htlcs(row.id).await?;
    if parts.is_empty() {
        log::error!(
            "request_id={} payment_hash={} settled request has no recorded request_htlc rows",
            row.id,
            row.payment_hash
        );
        return Ok(());
    }

    let mut updates = Vec::new();
    for part in &parts {
        if part.resolution != HtlcResolution::Pending {
            continue;
        }
        match lnd
            .lookup_htlc_resolution(part.chan_id, part.htlc_index)
            .await
        {
            Ok(Some(res)) => {
                let target = if res.settled {
                    HtlcResolution::Settled
                } else {
                    HtlcResolution::Failed
                };
                updates.push(HtlcResolutionUpdate {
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
                    "request_id={} payment_hash={} LookupHtlcResolution failed for chan_id={} htlc_index={}: {err}",
                    row.id,
                    row.payment_hash,
                    part.chan_id,
                    part.htlc_index
                );
            }
        }
    }

    if updates.is_empty() {
        return Ok(());
    }

    let outcome = db.apply_htlc_resolutions(row.id, updates, now_secs).await?;
    if outcome.moved_to_review {
        log::warn!(
            "request_id={} payment_hash={} state settled -> review (an HTLC part failed or was resolved on-chain)",
            row.id,
            row.payment_hash
        );
    } else if outcome.no_part_pending && outcome.updated_parts > 0 {
        log::info!(
            "request_id={} payment_hash={} state={} all {} HTLC part(s) are final",
            row.id,
            row.payment_hash,
            row.state,
            parts.len()
        );
        if row.state == RequestState::Settled {
            channel_wake.notify_one();
        }
    }

    Ok(())
}

fn decode_payment_hash(row: &ChannelRequest) -> Result<[u8; 32], AdvanceError> {
    let bytes = hex::decode(&row.payment_hash)
        .map_err(|_| AdvanceError::CorruptPaymentHash { request_id: row.id })?;
    bytes
        .try_into()
        .map_err(|_| AdvanceError::CorruptPaymentHash { request_id: row.id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::RequestKind;

    const PAYMENT_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NOW: i64 = 1_700_000_100;
    const TIMINGS: PaymentTimings = PaymentTimings {
        not_found_grace_secs: 35,
        max_hold_secs: 60,
    };

    fn sample_row(state: RequestState) -> ChannelRequest {
        ChannelRequest {
            id: 42,
            kind: RequestKind::Receive,
            pubkey: format!("02{}", "1".repeat(64)),
            payment_hash: PAYMENT_HASH.to_string(),
            invoice: Some("lnbc1test".to_string()),
            lnd_add_index: Some(10),
            invoice_amount_msat: 100_000_000,
            fee_msat: 5_000_000,
            capacity_sat: 200_000,
            push_sat: 95_000,
            state,
            amount_paid_msat: matches!(
                state,
                RequestState::Settled
                    | RequestState::Opened
                    | RequestState::Review
                    | RequestState::Refunded
            )
            .then_some(100_000_000),
            created_at: 1_700_000_000,
            expires_at: 1_700_000_600,
        }
    }

    fn sample_htlc(state: LndHtlcState, amount_msat: i64, accept_time_secs: i64) -> LndInvoiceHtlc {
        LndInvoiceHtlc {
            chan_id: 987_654_321,
            htlc_index: 3,
            amount_msat,
            expiry_height: 850_144,
            accept_time_secs,
            state,
        }
    }

    fn sample_invoice(state: LndInvoiceState) -> LndInvoice {
        let htlcs = match state {
            LndInvoiceState::Open | LndInvoiceState::Cancelled => Vec::new(),
            LndInvoiceState::Accepted => {
                vec![sample_htlc(LndHtlcState::Accepted, 100_000_000, NOW - 5)]
            }
            LndInvoiceState::Settled => {
                vec![sample_htlc(LndHtlcState::Settled, 100_000_000, NOW - 5)]
            }
        };
        let amount_paid_msat = match state {
            LndInvoiceState::Accepted | LndInvoiceState::Settled => 100_000_000,
            LndInvoiceState::Open | LndInvoiceState::Cancelled => 0,
        };
        LndInvoice {
            payment_hash: PAYMENT_HASH.to_string(),
            state,
            value_msat: 100_000_000,
            amount_paid_msat,
            add_index: 10,
            encoded_bytes: 400,
            payment_request: "lnbc1test".to_string(),
            htlcs,
        }
    }

    #[test]
    fn registered_not_found_cancels_only_after_expiry_plus_grace() {
        let row = sample_row(RequestState::Registered);
        let deadline = row.expires_at + TIMINGS.not_found_grace_secs as i64;

        // Before deadline: noop.
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::NotFound,
                None,
                deadline - 1,
                TIMINGS
            ),
            PaymentStep::Noop
        );

        // At and after deadline: mark cancelled.
        assert_eq!(
            decide_step(&row, &LndInvoiceStatus::NotFound, None, deadline, TIMINGS),
            PaymentStep::MarkCancelled {
                from: RequestState::Registered,
                reason: "invoice not found on lnd after expiry",
            }
        );
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::NotFound,
                None,
                deadline + 10,
                TIMINGS
            ),
            PaymentStep::MarkCancelled {
                from: RequestState::Registered,
                reason: "invoice not found on lnd after expiry",
            }
        );
    }

    #[test]
    fn registered_open_backfills_missing_invoice_otherwise_noop() {
        let row_with_invoice = sample_row(RequestState::Registered);
        let open_inv = LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Open));
        assert_eq!(
            decide_step(&row_with_invoice, &open_inv, None, NOW, TIMINGS),
            PaymentStep::Noop
        );

        let mut row_missing = sample_row(RequestState::Registered);
        row_missing.invoice = None;
        row_missing.lnd_add_index = None;
        assert_eq!(
            decide_step(&row_missing, &open_inv, None, NOW, TIMINGS),
            PaymentStep::StoreInvoice {
                payment_request: "lnbc1test".to_string(),
                add_index: 10,
            }
        );

        // Missing payment_request or add_index=0 from lnd logs error rather than writing garbage.
        let mut bad_open = sample_invoice(LndInvoiceState::Open);
        bad_open.add_index = 0;
        assert!(matches!(
            decide_step(
                &row_missing,
                &LndInvoiceStatus::Found(bad_open),
                None,
                NOW,
                TIMINGS
            ),
            PaymentStep::LogError(_)
        ));
    }

    #[test]
    fn registered_accepted_handles_pass_fail_indeterminate_watchdog_and_mismatch() {
        let row = sample_row(RequestState::Registered);
        let inv = sample_invoice(LndInvoiceState::Accepted);

        // Checks pass -> record settling and settle.
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(inv.clone()),
                Some(&HeldCheckOutcome::Passed),
                NOW,
                TIMINGS
            ),
            PaymentStep::RecordAndSettle
        );

        // Check failed -> cancel invoice immediately (row stays registered until lnd reports cancelled).
        let failed = HeldCheckOutcome::Failed(HeldCheckFailure::PeerNotConnected);
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(inv.clone()),
                Some(&failed),
                NOW,
                TIMINGS
            ),
            PaymentStep::CancelInvoice {
                reason: CancelReason::CheckFailed(HeldCheckFailure::PeerNotConnected),
            }
        );

        // Checks indeterminate within maxHoldSecs -> noop (retry later).
        let indet = HeldCheckOutcome::Indeterminate("lnd timeout".to_string());
        let mut mpp_inv = inv.clone();
        mpp_inv.htlcs = vec![
            // Earlier cancelled attempt must NOT trigger the hold watchdog.
            sample_htlc(LndHtlcState::Cancelled, 100_000_000, NOW - 500),
            // The first part arrived long before the payment was complete; lnd's wait for
            // the rest does not count against the hold time.
            sample_htlc(LndHtlcState::Accepted, 60_000_000, NOW - 170),
            sample_htlc(LndHtlcState::Accepted, 40_000_000, NOW - 60),
        ];
        // The last accepted HTLC is at NOW - 60 -> held == maxHoldSecs (60) -> still noop.
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(mpp_inv.clone()),
                Some(&indet),
                NOW,
                TIMINGS
            ),
            PaymentStep::Noop
        );
        // 1 second later (held == 61 > maxHoldSecs 60) -> cancel invoice, whatever the
        // checks say: a payment held too long is not settled even if they now pass.
        for check in [
            Some(&indet),
            Some(&HeldCheckOutcome::Passed),
            Some(&failed),
            None,
        ] {
            assert_eq!(
                decide_step(
                    &row,
                    &LndInvoiceStatus::Found(mpp_inv.clone()),
                    check,
                    NOW + 1,
                    TIMINGS
                ),
                PaymentStep::CancelInvoice {
                    reason: CancelReason::HoldTimeExceeded {
                        held_since_secs: NOW - 60,
                    },
                }
            );
        }

        // An invoice too large to be sure of reading back once settled is cancelled, not
        // settled; one byte under the limit is settled. An invoice that cannot be read at
        // all is cancelled unseen.
        let mut huge = inv.clone();
        huge.encoded_bytes = MAX_SETTLE_INVOICE_BYTES + 1;
        assert!(matches!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(huge.clone()),
                Some(&HeldCheckOutcome::Passed),
                NOW,
                TIMINGS
            ),
            PaymentStep::CancelInvoice {
                reason: CancelReason::InvoiceMismatch(_),
            }
        ));
        huge.encoded_bytes = MAX_SETTLE_INVOICE_BYTES;
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(huge),
                Some(&HeldCheckOutcome::Passed),
                NOW,
                TIMINGS
            ),
            PaymentStep::RecordAndSettle
        );
        assert_eq!(
            decide_step(&row, &LndInvoiceStatus::TooLarge, None, NOW, TIMINGS),
            PaymentStep::CancelUnreadableInvoice
        );

        // Overpayment is accepted (terms remain fixed at registration).
        let mut overpaid = inv.clone();
        overpaid.amount_paid_msat = 105_000_000;
        overpaid.htlcs[0].amount_msat = 105_000_000;
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(overpaid),
                Some(&HeldCheckOutcome::Passed),
                NOW,
                TIMINGS
            ),
            PaymentStep::RecordAndSettle
        );
    }

    #[test]
    fn registered_accepted_invoice_row_mismatch_cancels_even_if_checks_passed() {
        let row = sample_row(RequestState::Registered);

        // 1. value_msat mismatch (too low or too high).
        for bad_val in [99_999_999, 100_000_001] {
            let mut inv = sample_invoice(LndInvoiceState::Accepted);
            inv.value_msat = bad_val;
            assert!(matches!(
                decide_step(
                    &row,
                    &LndInvoiceStatus::Found(inv),
                    Some(&HeldCheckOutcome::Passed),
                    NOW,
                    TIMINGS
                ),
                PaymentStep::CancelInvoice {
                    reason: CancelReason::InvoiceMismatch(_)
                }
            ));
        }

        // 2. amount_paid_msat below invoice_amount_msat.
        let mut underpaid = sample_invoice(LndInvoiceState::Accepted);
        underpaid.amount_paid_msat = 99_999_999;
        assert!(matches!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(underpaid),
                Some(&HeldCheckOutcome::Passed),
                NOW,
                TIMINGS
            ),
            PaymentStep::CancelInvoice {
                reason: CancelReason::InvoiceMismatch(_)
            }
        ));

        // 3. Sum of accepted HTLCs below invoice_amount_msat (cancelled HTLC does not count).
        let mut short_htlcs = sample_invoice(LndInvoiceState::Accepted);
        short_htlcs.htlcs = vec![
            sample_htlc(LndHtlcState::Accepted, 50_000_000, NOW - 5),
            sample_htlc(LndHtlcState::Cancelled, 50_000_000, NOW - 10),
        ];
        assert!(matches!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(short_htlcs),
                Some(&HeldCheckOutcome::Passed),
                NOW,
                TIMINGS
            ),
            PaymentStep::CancelInvoice {
                reason: CancelReason::InvoiceMismatch(_)
            }
        ));

        // 4. Zero accepted HTLCs.
        let mut no_htlcs = sample_invoice(LndInvoiceState::Accepted);
        no_htlcs.htlcs.clear();
        assert!(matches!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(no_htlcs),
                Some(&HeldCheckOutcome::Passed),
                NOW,
                TIMINGS
            ),
            PaymentStep::CancelInvoice {
                reason: CancelReason::InvoiceMismatch(_)
            }
        ));

        // 5. Payment hash mismatch.
        let mut wrong_hash = sample_invoice(LndInvoiceState::Accepted);
        wrong_hash.payment_hash = "b".repeat(64);
        assert!(matches!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(wrong_hash),
                Some(&HeldCheckOutcome::Passed),
                NOW,
                TIMINGS
            ),
            PaymentStep::CancelInvoice {
                reason: CancelReason::InvoiceMismatch(_)
            }
        ));
    }

    #[test]
    fn registered_cancelled_and_impossible_registered_settled() {
        let row = sample_row(RequestState::Registered);

        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Cancelled)),
                None,
                NOW,
                TIMINGS
            ),
            PaymentStep::MarkCancelled {
                from: RequestState::Registered,
                reason: "invoice cancelled on lnd",
            }
        );

        // Impossible case: registered row whose invoice is already settled on lnd.
        // Only SETTLED HTLCs are extracted; any earlier cancelled HTLC is ignored.
        let mut settled_inv = sample_invoice(LndInvoiceState::Settled);
        settled_inv
            .htlcs
            .push(sample_htlc(LndHtlcState::Cancelled, 100_000_000, NOW - 20));
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(settled_inv),
                None,
                NOW,
                TIMINGS
            ),
            PaymentStep::RecordUnexpectedSettle {
                htlcs: vec![NewRequestHtlc {
                    chan_id: 987_654_321,
                    htlc_index: 3,
                    amount_msat: 100_000_000,
                    expiry_height: 850_144,
                }],
            }
        );
    }

    #[test]
    fn settling_covers_all_lnd_states() {
        let row = sample_row(RequestState::Settling);

        // settling + accepted -> retry SettleInvoice, but only once the expiry check has
        // passed again: the decision may be from before a restart.
        let accepted = LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Accepted));
        assert_eq!(
            decide_step(
                &row,
                &accepted,
                Some(&HeldCheckOutcome::Passed),
                NOW,
                TIMINGS
            ),
            PaymentStep::RetrySettle
        );
        let too_soon = HeldCheckFailure::HtlcExpiryTooSoon {
            current_block_height: 850_124,
            min_required_blocks: 40,
        };
        assert_eq!(
            decide_step(
                &row,
                &accepted,
                Some(&HeldCheckOutcome::Failed(too_soon.clone())),
                NOW,
                TIMINGS
            ),
            PaymentStep::CancelInvoice {
                reason: CancelReason::CheckFailed(too_soon),
            }
        );
        // Block height unknown -> neither settle nor cancel; ask again on the next pass.
        for check in [
            None,
            Some(&HeldCheckOutcome::Indeterminate("lnd timeout".to_string())),
        ] {
            assert_eq!(
                decide_step(&row, &accepted, check, NOW, TIMINGS),
                PaymentStep::Noop
            );
        }
        // The held payment no longer covers the invoice -> cancel, never settle.
        let mut short = sample_invoice(LndInvoiceState::Accepted);
        short.htlcs[0].amount_msat -= 1;
        assert!(matches!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(short),
                Some(&HeldCheckOutcome::Passed),
                NOW,
                TIMINGS
            ),
            PaymentStep::CancelInvoice {
                reason: CancelReason::InvoiceMismatch(_),
            }
        ));

        // settling + settled -> store settled HTLCs and move to settled.
        let mut settled_inv = sample_invoice(LndInvoiceState::Settled);
        settled_inv.amount_paid_msat = 100_000_500;
        settled_inv.htlcs = vec![
            sample_htlc(LndHtlcState::Cancelled, 100_000_000, NOW - 30),
            LndInvoiceHtlc {
                chan_id: 111,
                htlc_index: 1,
                amount_msat: 60_000_000,
                expiry_height: 850_144,
                accept_time_secs: NOW - 5,
                state: LndHtlcState::Settled,
            },
            LndInvoiceHtlc {
                chan_id: 222,
                htlc_index: 2,
                amount_msat: 40_000_500,
                expiry_height: 850_150,
                accept_time_secs: NOW - 4,
                state: LndHtlcState::Settled,
            },
        ];
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(settled_inv),
                None,
                NOW,
                TIMINGS
            ),
            PaymentStep::MarkSettled {
                htlcs: vec![
                    NewRequestHtlc {
                        chan_id: 111,
                        htlc_index: 1,
                        amount_msat: 60_000_000,
                        expiry_height: 850_144,
                    },
                    NewRequestHtlc {
                        chan_id: 222,
                        htlc_index: 2,
                        amount_msat: 40_000_500,
                        expiry_height: 850_150,
                    },
                ],
            }
        );

        // lnd says the invoice amount was paid, but the settled parts are one msat short
        // (lnd's total can include parts of cancelled attempts) -> never record it as paid.
        let mut short_settled = sample_invoice(LndInvoiceState::Settled);
        short_settled.amount_paid_msat = 120_000_000;
        short_settled.htlcs = vec![
            sample_htlc(LndHtlcState::Cancelled, 20_000_001, NOW - 30),
            sample_htlc(LndHtlcState::Settled, 99_999_999, NOW - 5),
        ];
        assert!(matches!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(short_settled),
                None,
                NOW,
                TIMINGS
            ),
            PaymentStep::LogError(_)
        ));

        // settling + settled with zero settled HTLCs -> LogError (never record empty parts).
        let mut empty_settled = sample_invoice(LndInvoiceState::Settled);
        empty_settled.htlcs.clear();
        assert!(matches!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(empty_settled),
                None,
                NOW,
                TIMINGS
            ),
            PaymentStep::LogError(_)
        ));

        // settling + cancelled -> mark cancelled.
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Cancelled)),
                None,
                NOW,
                TIMINGS
            ),
            PaymentStep::MarkCancelled {
                from: RequestState::Settling,
                reason: "invoice cancelled on lnd",
            }
        );

        // settling + open -> cancel invoice so stale checks cannot be reused.
        assert_eq!(
            decide_step(
                &row,
                &LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Open)),
                None,
                NOW,
                TIMINGS
            ),
            PaymentStep::CancelInvoice {
                reason: CancelReason::SettlingInvoiceReopened,
            }
        );

        // settling + not found or unreadable -> log error, do not cancel or settle.
        for status in [LndInvoiceStatus::NotFound, LndInvoiceStatus::TooLarge] {
            assert!(matches!(
                decide_step(&row, &status, None, NOW, TIMINGS),
                PaymentStep::LogError(_)
            ));
        }
    }

    #[test]
    fn settled_and_terminal_states_ignore_invoice_state_and_never_cancel_or_settle() {
        let all_lnd_states = [
            LndInvoiceStatus::NotAsked,
            LndInvoiceStatus::NotFound,
            LndInvoiceStatus::TooLarge,
            LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Open)),
            LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Accepted)),
            LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Settled)),
            LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Cancelled)),
        ];

        // settled and review only check HTLC resolutions (never cancel or re-settle).
        for state in [RequestState::Settled, RequestState::Review] {
            let row = sample_row(state);
            for status in &all_lnd_states {
                assert_eq!(
                    decide_step(&row, status, None, NOW, TIMINGS),
                    PaymentStep::CheckHtlcResolutions
                );
            }
        }

        // opened, cancelled, refunded always noop.
        for terminal in [
            RequestState::Opened,
            RequestState::Cancelled,
            RequestState::Refunded,
        ] {
            let row = sample_row(terminal);
            for status in &all_lnd_states {
                assert_eq!(
                    decide_step(&row, status, Some(&HeldCheckOutcome::Passed), NOW, TIMINGS),
                    PaymentStep::Noop,
                    "expected Noop for row state {terminal} with lnd status {status:?}"
                );
            }
        }
    }

    #[test]
    fn safety_invariants_hold_across_entire_state_matrix() {
        let all_lnd_states = [
            LndInvoiceStatus::NotAsked,
            LndInvoiceStatus::NotFound,
            LndInvoiceStatus::TooLarge,
            LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Open)),
            LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Accepted)),
            LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Settled)),
            LndInvoiceStatus::Found(sample_invoice(LndInvoiceState::Cancelled)),
        ];
        let check_outcomes = [
            None,
            Some(HeldCheckOutcome::Passed),
            Some(HeldCheckOutcome::Failed(
                HeldCheckFailure::InsufficientBalance,
            )),
            Some(HeldCheckOutcome::Indeterminate("err".to_string())),
        ];

        for &row_state in &RequestState::ALL {
            let row = sample_row(row_state);
            for status in &all_lnd_states {
                for check in &check_outcomes {
                    for now in [
                        NOW,
                        row.expires_at + TIMINGS.not_found_grace_secs as i64 + 10,
                    ] {
                        let step = decide_step(&row, status, check.as_ref(), now, TIMINGS);
                        match step {
                            PaymentStep::RecordAndSettle => {
                                assert_eq!(row_state, RequestState::Registered);
                            }
                            PaymentStep::RetrySettle => {
                                assert_eq!(row_state, RequestState::Settling);
                            }
                            PaymentStep::CancelUnreadableInvoice => {
                                assert_eq!(row_state, RequestState::Registered);
                            }
                            PaymentStep::CancelInvoice { .. } => {
                                assert!(
                                    matches!(
                                        row_state,
                                        RequestState::Registered | RequestState::Settling
                                    ),
                                    "CancelInvoice emitted for forbidden state {row_state}"
                                );
                            }
                            PaymentStep::MarkSettled { .. } => {
                                assert_eq!(row_state, RequestState::Settling);
                                assert!(matches!(
                                    status,
                                    LndInvoiceStatus::Found(LndInvoice {
                                        state: LndInvoiceState::Settled,
                                        ..
                                    })
                                ));
                            }
                            PaymentStep::RecordUnexpectedSettle { .. } => {
                                assert_eq!(row_state, RequestState::Registered);
                                assert!(matches!(
                                    status,
                                    LndInvoiceStatus::Found(LndInvoice {
                                        state: LndInvoiceState::Settled,
                                        ..
                                    })
                                ));
                            }
                            PaymentStep::MarkCancelled { from, .. } => {
                                assert_eq!(from, row_state);
                                assert!(
                                    matches!(
                                        status,
                                        LndInvoiceStatus::Found(LndInvoice {
                                            state: LndInvoiceState::Cancelled,
                                            ..
                                        }) | LndInvoiceStatus::NotFound
                                    ),
                                    "MarkCancelled emitted for non-cancelled/non-not-found status {status:?}"
                                );
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn next_poll_interval_chooses_slow_only_when_every_registered_request_has_a_live_stream() {
        let timings = PaymentWorkerTimings {
            fast_poll_interval: Duration::from_secs(1),
            slow_poll_interval: Duration::from_secs(30),
        };

        // Only case for slow: no step taken, no settling, no finality wait, no indeterminate
        // held check, no error, and every registered request has a live stream.
        assert_eq!(
            next_poll_interval(PassSummary::default(), timings, Duration::ZERO),
            timings.slow_poll_interval
        );
        // The slow interval counts from the start of the pass; the fast one does not.
        assert_eq!(
            next_poll_interval(PassSummary::default(), timings, Duration::from_secs(12)),
            Duration::from_secs(18)
        );
        assert_eq!(
            next_poll_interval(PassSummary::default(), timings, Duration::from_secs(40)),
            Duration::ZERO
        );

        // Each reason for fast on its own must pick the fast interval.
        let fast_cases = [
            (
                "step_taken",
                PassSummary {
                    step_taken: true,
                    ..Default::default()
                },
            ),
            (
                "has_settling",
                PassSummary {
                    has_settling: true,
                    ..Default::default()
                },
            ),
            (
                "has_finality_wait",
                PassSummary {
                    has_finality_wait: true,
                    ..Default::default()
                },
            ),
            (
                "has_undecided",
                PassSummary {
                    has_undecided: true,
                    ..Default::default()
                },
            ),
            (
                "had_error",
                PassSummary {
                    had_error: true,
                    ..Default::default()
                },
            ),
            (
                "has_unstreamed_registered",
                PassSummary {
                    has_unstreamed_registered: true,
                    ..Default::default()
                },
            ),
        ];

        // The slow timer stays well inside the hold limit, whatever it was set to.
        assert_eq!(
            timings.bounded_by_hold_limit(60).slow_poll_interval,
            Duration::from_secs(30)
        );
        assert_eq!(
            timings.bounded_by_hold_limit(10).slow_poll_interval,
            Duration::from_secs(5)
        );
        assert_eq!(
            timings.bounded_by_hold_limit(1).slow_poll_interval,
            Duration::from_millis(500)
        );

        for (label, summary) in fast_cases {
            assert_eq!(
                next_poll_interval(summary, timings, Duration::from_secs(12)),
                timings.fast_poll_interval,
                "expected fast poll interval when {label} is true"
            );
        }
    }
}
