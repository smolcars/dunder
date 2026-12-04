use std::fmt;

use crate::ChannelOpeningSwitch;
use crate::config::Config;
use crate::db::{ChannelRequest, Db, DbError, RequestKind};
use crate::fees::{self, BalanceCheck, FeeEstimate};
use crate::lnd::{Lnd, LndError};

#[derive(Debug)]
pub enum EligibilityError {
    ProductDisabled(RequestKind),
    IncompletePaidRequest,
    PeerNotConnected,
    FeeEstimateUnavailable(LndError),
    FeeTooHigh,
    InsufficientBalance,
    Lnd(LndError),
    Db(DbError),
}

impl fmt::Display for EligibilityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProductDisabled(kind) => write!(f, "{kind} product is currently disabled"),
            Self::IncompletePaidRequest => {
                write!(
                    f,
                    "wallet already has a paid request that is still being completed"
                )
            }
            Self::PeerNotConnected => {
                write!(f, "wallet is not connected to Dunder's Lightning node")
            }
            Self::FeeEstimateUnavailable(err) => {
                write!(f, "failed to estimate on-chain fee: {err}")
            }
            Self::FeeTooHigh => write!(
                f,
                "on-chain fees are currently above the configured ceiling"
            ),
            Self::InsufficientBalance => {
                write!(
                    f,
                    "insufficient on-chain balance to fund the requested channel"
                )
            }
            Self::Lnd(err) => write!(f, "lnd check failed: {err}"),
            Self::Db(err) => write!(f, "database check failed: {err}"),
        }
    }
}

impl std::error::Error for EligibilityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::FeeEstimateUnavailable(err) | Self::Lnd(err) => Some(err),
            Self::Db(err) => Some(err),
            _ => None,
        }
    }
}

/// Checks whether Dunder can currently accept (M2) or settle (M3) a channel request,
/// ordered so cheap checks run first and an unconnected or unknown key cannot trigger
/// on-chain coin selection in lnd:
///
/// 1. Channel opening (both `channel.openingEnabled` in config and the runtime pause
///    switch) and the requested product (`receive` or `purchase`) are switched on.
/// 2. The wallet has no other paid-but-unopened request (`settling`, `settled`, or `review`).
/// 3. The wallet is connected to Dunder's node as a peer.
/// 4. An on-chain fee estimate for opening a channel of `capacity_sat` succeeds
///    (`Lnd::estimate_open_fee`: the next block, at one sat/vbyte above what lnd reports,
///    which is the rate the open is sent with).
/// 5. That estimate is within `onChainFee.maxFeeSat` and `onChainFee.maxFeeRateSatPerVbyte`.
/// 6. Confirmed on-chain balance in lnd's `default` account, minus lnd's anchor reserve and
///    minus funds committed to other `settling`/`settled`/`review` requests (each budgeting
///    `capacity_sat + onChainFee.maxFeeSat + NEW_CHANNEL_ANCHOR_RESERVE_SAT`), covers
///    `capacity_sat + estimated_fee_sat + NEW_CHANNEL_ANCHOR_RESERVE_SAT`.
///
/// Held-payment checks from `docs/design.md` NOT performed here are added by
/// [`check_held_payment_eligibility`]:
/// - No pending-open channel with the wallet.
/// - Enough blocks left on every accepted HTLC before it expires for lnd to claim on-chain.
#[allow(clippy::too_many_arguments)]
pub async fn check_request_eligibility(
    config: &Config,
    opening_switch: &ChannelOpeningSwitch,
    db: &Db,
    lnd: &Lnd,
    kind: RequestKind,
    pubkey: &str,
    capacity_sat: u64,
    exclude_request_id: Option<i64>,
) -> Result<FeeEstimate, EligibilityError> {
    let product_enabled = match kind {
        RequestKind::Receive => config.receive.enabled,
        RequestKind::Purchase => config.purchase.enabled,
    };
    if !opening_switch.is_enabled() || !product_enabled {
        return Err(EligibilityError::ProductDisabled(kind));
    }

    if db
        .has_incomplete_paid_request(pubkey.to_string(), exclude_request_id)
        .await
        .map_err(EligibilityError::Db)?
    {
        return Err(EligibilityError::IncompletePaidRequest);
    }

    if !lnd
        .is_peer_connected(pubkey)
        .await
        .map_err(EligibilityError::Lnd)?
    {
        return Err(EligibilityError::PeerNotConnected);
    }

    let estimate = lnd
        .estimate_open_fee(capacity_sat)
        .await
        .map_err(EligibilityError::FeeEstimateUnavailable)?;

    if fees::is_fee_too_high(estimate, &config.on_chain_fee) {
        return Err(EligibilityError::FeeTooHigh);
    }

    let balance = lnd.wallet_balance().await.map_err(EligibilityError::Lnd)?;
    let committed = db
        .committed_requests(exclude_request_id)
        .await
        .map_err(EligibilityError::Db)?;

    if !fees::has_sufficient_balance(BalanceCheck {
        confirmed_balance_sat: balance.confirmed_balance_sat,
        anchor_reserve_sat: balance.anchor_reserve_sat,
        committed_capacity_sat: committed.capacity_sat,
        committed_request_count: committed.count,
        max_fee_sat: config.on_chain_fee.max_fee_sat,
        required_capacity_sat: capacity_sat,
        estimated_fee_sat: estimate.fee_sat,
    }) {
        return Err(EligibilityError::InsufficientBalance);
    }

    Ok(estimate)
}

/// Specific policy or safety reason a held payment failed checks and must be cancelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldCheckFailure {
    ProductDisabled(RequestKind),
    IncompletePaidRequest,
    PeerNotConnected,
    FeeTooHigh,
    InsufficientBalance,
    PendingChannelExists,
    HtlcExpiryTooSoon {
        current_block_height: u32,
        min_required_blocks: u32,
    },
}

impl fmt::Display for HeldCheckFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProductDisabled(kind) => write!(f, "{kind} product is disabled"),
            Self::IncompletePaidRequest => {
                write!(f, "wallet already has another incomplete paid request")
            }
            Self::PeerNotConnected => write!(f, "wallet is not connected as a peer"),
            Self::FeeTooHigh => write!(f, "on-chain fee exceeds configured ceiling"),
            Self::InsufficientBalance => write!(f, "insufficient on-chain balance"),
            Self::PendingChannelExists => {
                write!(f, "wallet already has a pending-open channel with Dunder")
            }
            Self::HtlcExpiryTooSoon {
                current_block_height,
                min_required_blocks,
            } => write!(
                f,
                "accepted HTLC expires within {min_required_blocks} blocks of height {current_block_height}"
            ),
        }
    }
}

/// Result of running all held-payment checks before deciding to settle.
///
/// Distinguishes a definite policy/safety failure (cancel now) from an inability to
/// complete the checks due to an lnd or database error (retry, cancelling after `maxHoldSecs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldCheckOutcome {
    Passed,
    Failed(HeldCheckFailure),
    Indeterminate(String),
}

/// Pure check that every accepted HTLC part has at least `min_htlc_expiry_blocks` blocks
/// remaining above `current_block_height`, using checked arithmetic.
///
/// Fails closed if `accepted_expiry_heights` is empty or if any HTLC expires at or below
/// `current_block_height`.
pub fn has_enough_htlc_expiry(
    accepted_expiry_heights: &[u32],
    current_block_height: u32,
    min_htlc_expiry_blocks: u32,
) -> bool {
    if accepted_expiry_heights.is_empty() {
        return false;
    }
    accepted_expiry_heights.iter().all(|&expiry_height| {
        if expiry_height <= current_block_height {
            return false;
        }
        expiry_height
            .checked_sub(current_block_height)
            .is_some_and(|remaining| remaining >= min_htlc_expiry_blocks)
    })
}

/// Pure hold-time watchdog check: returns true when the payment has been held strictly
/// longer than `max_hold_secs` since `held_since_secs`.
///
/// Never overflows or panics, including if the wall clock steps backwards behind
/// `held_since_secs`.
pub const fn hold_time_exceeded(held_since_secs: i64, now_secs: i64, max_hold_secs: u64) -> bool {
    if now_secs <= held_since_secs {
        return false;
    }
    now_secs.abs_diff(held_since_secs) > max_hold_secs
}

/// Runs all held-payment checks from `docs/design.md` for an accepted hold invoice:
/// - All shared checks from [`check_request_eligibility`] (excluding `req.id`),
/// - No pending-open channel with the wallet (`PendingChannels`),
/// - Every accepted HTLC part has at least `invoice.minHtlcExpiryBlocks` left (`GetInfo`).
pub async fn check_held_payment_eligibility(
    config: &Config,
    opening_switch: &ChannelOpeningSwitch,
    db: &Db,
    lnd: &Lnd,
    req: &ChannelRequest,
    accepted_expiry_heights: &[u32],
) -> HeldCheckOutcome {
    let Ok(capacity_sat) = u64::try_from(req.capacity_sat) else {
        return HeldCheckOutcome::Indeterminate(format!(
            "invalid negative capacity_sat {} on request {}",
            req.capacity_sat, req.id
        ));
    };

    match check_request_eligibility(
        config,
        opening_switch,
        db,
        lnd,
        req.kind,
        &req.pubkey,
        capacity_sat,
        Some(req.id),
    )
    .await
    {
        Ok(_) => {}
        Err(EligibilityError::ProductDisabled(kind)) => {
            return HeldCheckOutcome::Failed(HeldCheckFailure::ProductDisabled(kind));
        }
        Err(EligibilityError::IncompletePaidRequest) => {
            return HeldCheckOutcome::Failed(HeldCheckFailure::IncompletePaidRequest);
        }
        Err(EligibilityError::PeerNotConnected) => {
            return HeldCheckOutcome::Failed(HeldCheckFailure::PeerNotConnected);
        }
        Err(EligibilityError::FeeTooHigh) => {
            return HeldCheckOutcome::Failed(HeldCheckFailure::FeeTooHigh);
        }
        Err(EligibilityError::InsufficientBalance) => {
            return HeldCheckOutcome::Failed(HeldCheckFailure::InsufficientBalance);
        }
        Err(
            err @ (EligibilityError::FeeEstimateUnavailable(_)
            | EligibilityError::Lnd(_)
            | EligibilityError::Db(_)),
        ) => {
            return HeldCheckOutcome::Indeterminate(err.to_string());
        }
    }

    match lnd.has_pending_open_channel(&req.pubkey).await {
        Ok(true) => return HeldCheckOutcome::Failed(HeldCheckFailure::PendingChannelExists),
        Ok(false) => {}
        Err(err) => return HeldCheckOutcome::Indeterminate(err.to_string()),
    }

    check_htlc_expiry(config, lnd, accepted_expiry_heights).await
}

/// Checks that every accepted HTLC part still has at least `invoice.minHtlcExpiryBlocks`
/// left at lnd's current block height. Run before every `SettleInvoice` call, including a
/// retry of a settle decided earlier.
pub async fn check_htlc_expiry(
    config: &Config,
    lnd: &Lnd,
    accepted_expiry_heights: &[u32],
) -> HeldCheckOutcome {
    let current_block_height = match lnd.block_height().await {
        Ok(height) => height,
        Err(err) => return HeldCheckOutcome::Indeterminate(err.to_string()),
    };

    if !has_enough_htlc_expiry(
        accepted_expiry_heights,
        current_block_height,
        config.invoice.min_htlc_expiry_blocks,
    ) {
        return HeldCheckOutcome::Failed(HeldCheckFailure::HtlcExpiryTooSoon {
            current_block_height,
            min_required_blocks: config.invoice.min_htlc_expiry_blocks,
        });
    }

    HeldCheckOutcome::Passed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn htlc_expiry_boundary_and_underflow_checks() {
        let height = 850_000;
        let min_blocks = 40;

        // Exact boundary passes.
        assert!(has_enough_htlc_expiry(
            &[height + min_blocks],
            height,
            min_blocks
        ));
        // Above boundary passes, including multiple parts.
        assert!(has_enough_htlc_expiry(
            &[height + min_blocks, height + 144],
            height,
            min_blocks
        ));
        // One block below boundary fails.
        assert!(!has_enough_htlc_expiry(
            &[height + min_blocks - 1],
            height,
            min_blocks
        ));
        // Multi-part payment where one part is short fails the whole check.
        assert!(!has_enough_htlc_expiry(
            &[height + 144, height + min_blocks - 1],
            height,
            min_blocks
        ));
        // Expiry at current height fails (even if min_blocks were 0).
        assert!(!has_enough_htlc_expiry(&[height], height, min_blocks));
        assert!(!has_enough_htlc_expiry(&[height], height, 0));
        // Expiry below current height fails without underflowing.
        assert!(!has_enough_htlc_expiry(&[height - 1], height, min_blocks));
        assert!(!has_enough_htlc_expiry(&[0], height, min_blocks));
        // Empty HTLC set fails closed.
        assert!(!has_enough_htlc_expiry(&[], height, min_blocks));
        // Extreme height values do not overflow.
        assert!(has_enough_htlc_expiry(&[u32::MAX], u32::MAX - 40, 40));
        assert!(!has_enough_htlc_expiry(&[u32::MAX], u32::MAX - 39, 40));
    }

    #[test]
    fn hold_time_watchdog_boundaries_and_clock_skew() {
        let accept_time = 1_700_000_000;
        let max_hold_secs = 60;

        // Before and exactly at max_hold_secs: not yet exceeded.
        assert!(!hold_time_exceeded(accept_time, accept_time, max_hold_secs));
        assert!(!hold_time_exceeded(
            accept_time,
            accept_time + 59,
            max_hold_secs
        ));
        assert!(!hold_time_exceeded(
            accept_time,
            accept_time + 60,
            max_hold_secs
        ));
        // One second past max_hold_secs: exceeded.
        assert!(hold_time_exceeded(
            accept_time,
            accept_time + 61,
            max_hold_secs
        ));
        // Wall clock behind accept_time: not exceeded, no underflow.
        assert!(!hold_time_exceeded(
            accept_time,
            accept_time - 100,
            max_hold_secs
        ));
        // Extreme signed timestamps do not overflow.
        assert!(hold_time_exceeded(i64::MIN, i64::MAX, u64::MAX - 1));
        assert!(!hold_time_exceeded(i64::MIN, i64::MAX, u64::MAX));
    }
}
