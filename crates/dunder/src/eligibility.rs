use std::fmt;

use crate::config::Config;
use crate::db::{Db, DbError, RequestKind};
use crate::fees::{self, ChannelTerms, FeeEstimate};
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

/// Checks whether Dunder can currently accept (M2) or settle (M3) a channel request:
///
/// 1. The requested product (`receive` or `purchase`) is enabled in config.
/// 2. The wallet has no other request in `settling`, `settled`, or `review`.
/// 3. The wallet is connected to Dunder's node as a peer.
/// 4. The on-chain fee estimate for `terms.capacity_sat` (`target_conf = 1`) is within ceilings.
/// 5. Confirmed on-chain balance minus lnd's anchor reserve minus capacity committed to other
///    `settling`/`settled` requests covers `terms.capacity_sat + estimated_fee_sat`.
///
/// Pass `precomputed_fee_estimate = None` when calling while a payment is held so a fresh
/// fee estimate is fetched from lnd.
#[allow(clippy::too_many_arguments)]
pub async fn check_request_eligibility(
    config: &Config,
    db: &Db,
    lnd: &Lnd,
    kind: RequestKind,
    pubkey: &str,
    terms: &ChannelTerms,
    precomputed_fee_estimate: Option<FeeEstimate>,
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

    let capacity_sat = u64::try_from(terms.capacity_sat).map_err(|_| {
        EligibilityError::Lnd(LndError::InvalidResponse {
            method: "EstimateFee",
            details: format!("negative channel capacity {}", terms.capacity_sat),
        })
    })?;

    let estimate = match precomputed_fee_estimate {
        Some(est) => est,
        None => lnd
            .estimate_fee(capacity_sat, 1)
            .await
            .map_err(EligibilityError::FeeEstimateUnavailable)?,
    };

    if fees::is_fee_too_high(estimate, &config.on_chain_fee) {
        return Err(EligibilityError::FeeTooHigh);
    }

    let balance = lnd.wallet_balance().await.map_err(EligibilityError::Lnd)?;
    let committed_sat = db
        .committed_capacity_sat(exclude_request_id)
        .await
        .map_err(EligibilityError::Db)?;

    if !fees::has_sufficient_balance(
        balance.confirmed_balance_sat,
        balance.anchor_reserve_sat,
        committed_sat,
        capacity_sat,
        estimate.fee_sat,
    ) {
        return Err(EligibilityError::InsufficientBalance);
    }

    Ok(estimate)
}
