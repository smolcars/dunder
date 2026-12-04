use std::fmt;

use crate::config::Config;
use crate::db::{Db, DbError, RequestKind};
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
/// 1. The requested product (`receive` or `purchase`) is switched on in config.
/// 2. The wallet has no other paid-but-unopened request (`settling`, `settled`, or `review`).
/// 3. The wallet is connected to Dunder's node as a peer.
/// 4. An on-chain fee estimate for `capacity_sat` (`target_conf = 1`) succeeds.
/// 5. The fee estimate is within `onChainFee.maxFeeSat` and `onChainFee.maxFeeRateSatPerVbyte`.
/// 6. Confirmed on-chain balance in lnd's `default` account, minus lnd's anchor reserve and
///    minus funds committed to other `settling`/`settled`/`review` requests (each budgeting
///    `capacity_sat + onChainFee.maxFeeSat + NEW_CHANNEL_ANCHOR_RESERVE_SAT`), covers
///    `capacity_sat + estimated_fee_sat + NEW_CHANNEL_ANCHOR_RESERVE_SAT`.
///
/// Held-payment checks from `docs/design.md` NOT performed here (added in M3):
/// - No pending channel already open/opening with the wallet.
/// - Enough blocks left on every payment part (HTLC) before it expires for lnd to claim on-chain.
pub async fn check_request_eligibility(
    config: &Config,
    db: &Db,
    lnd: &Lnd,
    kind: RequestKind,
    pubkey: &str,
    capacity_sat: u64,
    exclude_request_id: Option<i64>,
) -> Result<FeeEstimate, EligibilityError> {
    let enabled = match kind {
        RequestKind::Receive => config.receive.enabled,
        RequestKind::Purchase => config.purchase.enabled,
    };
    if !enabled {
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
        .estimate_fee(capacity_sat, 1)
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
