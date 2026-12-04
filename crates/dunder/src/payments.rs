use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Notify, oneshot};

use crate::config::Config;
use crate::db::{
    ChannelRequest, Db, DbError, HtlcResolution, HtlcResolutionUpdate, NewRequestHtlc,
    RequestState, TransitionDetails,
};
use crate::eligibility::{self, HeldCheckFailure, HeldCheckOutcome};
use crate::hex;
use crate::lnd::{
    InvoiceLookup, Lnd, LndError, LndHtlcState, LndInvoice, LndInvoiceHtlc, LndInvoiceState,
    MAX_SETTLE_INVOICE_BYTES,
};
use crate::time;

/// Interval between payment-handling passes.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Extra seconds added to `lnd.callTimeoutSecs` before cancelling a `registered` request
/// that lnd has no invoice for.
pub const NOT_FOUND_EXPIRY_MARGIN_SECS: u64 = 5;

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

/// Runs one sequential payment-handling pass over all active requests.
///
/// Uses `ListInvoices(pending_only = true)` from the smallest active `lnd_add_index` to
/// fetch open/accepted invoices in bulk, and falls back to `LookupInvoice` for rows absent
/// from that list (settled, cancelled, never created, or missing `lnd_add_index`).
pub async fn run_pass(config: &Config, db: &Db, lnd: &Lnd, channel_wake: &Notify) {
    let active = match db.list_active_payment_requests().await {
        Ok(rows) => rows,
        Err(DbError::Closed) => return,
        Err(err) => {
            log::warn!("payment pass failed to list active requests: {err}");
            return;
        }
    };

    if active.is_empty() {
        return;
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
                HashMap::new()
            }
        },
        None => HashMap::new(),
    };

    // Process requests strictly one at a time so per-wallet and committed-balance checks
    // never interleave across concurrent payments.
    for row in active {
        let prefetched = pending_invoices.get(&row.payment_hash);
        if let Err(err) = advance(config, db, lnd, channel_wake, row.id, prefetched).await {
            if matches!(err, AdvanceError::Db(DbError::Closed)) {
                return;
            }
            log::warn!(
                "failed to advance request_id={} payment_hash={}: {err}",
                row.id,
                row.payment_hash
            );
        }
    }
}

/// Background worker loop: runs a pass immediately at startup, then every second until
/// `shutdown_rx` fires.
///
/// Stopping drops a running pass at whatever lnd or database call it is waiting on. That is
/// the same as a crash at that point, which every step is built to recover from: a database
/// write already submitted still completes before [`Db::close`] returns, and an lnd call
/// that may or may not have gone through is found out about on the next start.
pub async fn run_worker(
    config: Config,
    db: Db,
    lnd: Lnd,
    channel_wake: Arc<Notify>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            () = run_pass(&config, &db, &lnd, &channel_wake) => {}
        }
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            () = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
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
    channel_wake: &Notify,
    request_id: i64,
    prefetched: Option<&LndInvoice>,
) -> Result<(), AdvanceError> {
    let Some(row) = db.get_channel_request(request_id).await? else {
        return Ok(());
    };

    if matches!(
        row.state,
        RequestState::Opened | RequestState::Cancelled | RequestState::Refunded
    ) {
        return Ok(());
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
                        if config.channel.opening_enabled {
                            // Every other check was passed when the decision was stored.
                            Some(eligibility::check_htlc_expiry(config, lnd, &expiry_heights).await)
                        } else {
                            // Opening was switched off after the decision to settle was
                            // stored and before lnd settled. Taking the money now would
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
    execute_step(db, lnd, channel_wake, &row, step, now_secs).await
}

async fn execute_step(
    db: &Db,
    lnd: &Lnd,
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
            // Fixed order of operations: persist `settling` via CAS before calling SettleInvoice.
            let moved = db
                .transition_request_state(
                    row.id,
                    RequestState::Registered,
                    RequestState::Settling,
                    TransitionDetails {
                        now: now_secs,
                        ..Default::default()
                    },
                )
                .await?;
            if !moved {
                return Ok(());
            }
            log::info!(
                "request_id={} payment_hash={} state registered -> settling",
                row.id,
                row.payment_hash
            );
            settle_if_settling(db, lnd, row).await
        }

        PaymentStep::RetrySettle => {
            // Safety invariant: SettleInvoice is never called unless row is in `settling`.
            if row.state != RequestState::Settling {
                return Ok(());
            }
            settle_if_settling(db, lnd, row).await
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

async fn settle_if_settling(db: &Db, lnd: &Lnd, row: &ChannelRequest) -> Result<(), AdvanceError> {
    // Re-verified in SQL: returns `None` unless the row is in `settling`.
    let Some(preimage) = db.get_settling_preimage(row.id).await? else {
        return Ok(());
    };
    // Do not mark settled from the RPC result; the next pass reads lnd's state.
    lnd.settle_invoice(&preimage).await?;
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
}
