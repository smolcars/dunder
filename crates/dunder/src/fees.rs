use std::fmt;

use crate::config::{OnChainFeeConfig, PurchaseConfig, ReceiveConfig};

/// On-chain transaction fee estimate returned by lnd `EstimateFee`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeEstimate {
    pub fee_sat: u64,
    pub fee_rate_sat_per_vbyte: u64,
}

/// Fixed channel and invoice terms computed at registration time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelTerms {
    pub invoice_amount_msat: i64,
    pub fee_msat: i64,
    pub fee_sat: u64,
    pub capacity_sat: i64,
    pub push_sat: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeeError {
    FeeTooHigh,
    AmountBelowMinimum { min_payment_sat: u64 },
    AmountAboveMaximum { max_payment_sat: u64 },
    CapacityBelowMinimum { min_capacity_sat: u64 },
    CapacityAboveMaximum { max_capacity_sat: u64 },
    ZeroInvoiceAmount,
    NonPositivePush,
    InvalidConfig(&'static str),
    Overflow,
}

impl fmt::Display for FeeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FeeTooHigh => write!(f, "on-chain fee exceeds configured ceiling"),
            Self::AmountBelowMinimum { min_payment_sat } => {
                write!(
                    f,
                    "requested amount is below the minimum of {min_payment_sat} sat"
                )
            }
            Self::AmountAboveMaximum { max_payment_sat } => {
                write!(
                    f,
                    "requested amount exceeds the maximum of {max_payment_sat} sat"
                )
            }
            Self::CapacityBelowMinimum { min_capacity_sat } => {
                write!(
                    f,
                    "requested channel capacity is below the minimum of {min_capacity_sat} sat"
                )
            }
            Self::CapacityAboveMaximum { max_capacity_sat } => {
                write!(
                    f,
                    "requested channel capacity exceeds the maximum of {max_capacity_sat} sat"
                )
            }
            Self::ZeroInvoiceAmount => {
                write!(f, "computed invoice amount must be greater than zero")
            }
            Self::NonPositivePush => write!(f, "pushed amount must be greater than zero"),
            Self::InvalidConfig(msg) => write!(f, "invalid fee configuration: {msg}"),
            Self::Overflow => write!(f, "integer overflow while computing channel terms"),
        }
    }
}

impl std::error::Error for FeeError {}

/// Confirmation target of the fee estimate for a channel open: the next block.
pub const OPEN_FEE_TARGET_CONF: u32 = 1;

/// The fee rate a channel open would use, and the fee it implies, from lnd's estimate.
///
/// Every place that prices or checks a channel open uses this (through
/// `Lnd::estimate_open_fee`), so that a fee accepted when a payment is settled is not
/// refused when the channel is opened.
///
/// lnd reports the estimate's rate in whole sat/vbyte, rounded down from sat/kw, and takes
/// the open's rate in whole sat/vbyte too. A rate rounded down can fall below lnd's relay
/// floor (625 sat/kw is reported as 2 sat/vbyte, sent back as 500 sat/kw and refused), so
/// the open uses one sat/vbyte more than the estimate reports. The returned fee is the
/// estimate's fee scaled up to that rate, rounded up; it is what the ceilings are checked
/// against. `None` for a zero rate or on overflow.
pub fn open_fee_from_estimate(estimate: FeeEstimate) -> Option<FeeEstimate> {
    if estimate.fee_rate_sat_per_vbyte == 0 {
        return None;
    }
    let rate = estimate.fee_rate_sat_per_vbyte.checked_add(1)?;
    let fee_sat = estimate
        .fee_sat
        .checked_mul(rate)?
        .div_ceil(estimate.fee_rate_sat_per_vbyte);
    Some(FeeEstimate {
        fee_sat,
        fee_rate_sat_per_vbyte: rate,
    })
}

/// Returns true when the on-chain fee estimate exceeds either configured ceiling.
pub const fn is_fee_too_high(estimate: FeeEstimate, cfg: &OnChainFeeConfig) -> bool {
    estimate.fee_sat > cfg.max_fee_sat
        || estimate.fee_rate_sat_per_vbyte > cfg.max_fee_rate_sat_per_vbyte
}

/// Computes the on-chain fee portion charged to the user:
/// `floor(fee_sat * user_fee_percent / 100)`.
///
/// Rounding: truncates down (floor) to whole satoshi.
pub fn charged_on_chain_fee_sat(fee_sat: u64, user_fee_percent: u8) -> Result<u64, FeeError> {
    if user_fee_percent > 100 {
        return Err(FeeError::InvalidConfig(
            "userFeePercent must be between 0 and 100",
        ));
    }
    let scaled = (u128::from(fee_sat) * u128::from(user_fee_percent)) / 100;
    u64::try_from(scaled).map_err(|_| FeeError::Overflow)
}

/// Returns the channel size for Product A (receive on demand):
/// `receive.max_payment_sat + receive.extra_channel_capacity_sat`.
///
/// Rounding: exact integer addition.
pub fn receive_channel_capacity_sat(receive: &ReceiveConfig) -> Result<u64, FeeError> {
    receive
        .max_payment_sat
        .checked_add(receive.extra_channel_capacity_sat)
        .ok_or(FeeError::Overflow)
}

/// Computes the minimum accepted payment for Product A (receive on demand):
/// `max(charged_fee_sat * receive.min_payment_fee_multiplier, charged_fee_sat + 1)`.
///
/// Rounding: exact integer arithmetic (always at least `charged_fee_sat + 1`, so push > 0).
pub fn receive_min_payment_sat(
    charged_fee_sat: u64,
    receive: &ReceiveConfig,
) -> Result<u64, FeeError> {
    let multiplied = charged_fee_sat
        .checked_mul(receive.min_payment_fee_multiplier)
        .ok_or(FeeError::Overflow)?;
    let plus_one = charged_fee_sat.checked_add(1).ok_or(FeeError::Overflow)?;
    Ok(multiplied.max(plus_one))
}

/// Computes the proportional liquidity fee for Product B (purchase):
/// `ceil(capacity_sat * fee_rate_ppm / 1_000_000)`.
///
/// Rounding: rounds up (ceiling) to whole satoshi so Dunder never under-collects fractional sats.
pub fn purchase_ppm_fee_sat(capacity_sat: u64, fee_rate_ppm: u64) -> Result<u64, FeeError> {
    let product = u128::from(capacity_sat) * u128::from(fee_rate_ppm);
    let fee = product.div_ceil(1_000_000);
    u64::try_from(fee).map_err(|_| FeeError::Overflow)
}

/// Computes fixed channel terms for Product A (receive on demand).
///
/// Rounding:
/// - `fee_sat = floor(estimate.fee_sat * on_chain_cfg.user_fee_percent / 100)`
/// - `invoice_amount_msat = amount_sat * 1000` (exact; must be > 0)
/// - `fee_msat = fee_sat * 1000` (exact)
/// - `push_sat = amount_sat - fee_sat` (exact; must be > 0)
/// - `capacity_sat = receive_cfg.max_payment_sat + receive_cfg.extra_channel_capacity_sat` (exact)
pub fn compute_receive_terms(
    amount_sat: u64,
    estimate: FeeEstimate,
    on_chain_cfg: &OnChainFeeConfig,
    receive_cfg: &ReceiveConfig,
) -> Result<ChannelTerms, FeeError> {
    if is_fee_too_high(estimate, on_chain_cfg) {
        return Err(FeeError::FeeTooHigh);
    }

    let fee_sat = charged_on_chain_fee_sat(estimate.fee_sat, on_chain_cfg.user_fee_percent)?;
    let min_payment_sat = receive_min_payment_sat(fee_sat, receive_cfg)?;

    if amount_sat < min_payment_sat {
        return Err(FeeError::AmountBelowMinimum { min_payment_sat });
    }
    if amount_sat > receive_cfg.max_payment_sat {
        return Err(FeeError::AmountAboveMaximum {
            max_payment_sat: receive_cfg.max_payment_sat,
        });
    }

    let invoice_amount_msat = sat_to_msat_i64(amount_sat)?;
    if invoice_amount_msat <= 0 {
        return Err(FeeError::ZeroInvoiceAmount);
    }

    let fee_msat = sat_to_msat_i64(fee_sat)?;
    let push_sat_u64 = amount_sat
        .checked_sub(fee_sat)
        .ok_or(FeeError::NonPositivePush)?;
    if push_sat_u64 == 0 {
        return Err(FeeError::NonPositivePush);
    }
    let capacity_sat_u64 = receive_channel_capacity_sat(receive_cfg)?;
    if push_sat_u64 >= capacity_sat_u64 {
        return Err(FeeError::Overflow);
    }

    let capacity_sat = i64::try_from(capacity_sat_u64).map_err(|_| FeeError::Overflow)?;
    let push_sat = i64::try_from(push_sat_u64).map_err(|_| FeeError::Overflow)?;

    Ok(ChannelTerms {
        invoice_amount_msat,
        fee_msat,
        fee_sat,
        capacity_sat,
        push_sat,
    })
}

/// Computes fixed channel terms for Product B (purchase a channel).
///
/// Rounding:
/// - `charged_on_chain = floor(estimate.fee_sat * on_chain_cfg.user_fee_percent / 100)`
/// - `ppm_fee = ceil(capacity_sat * purchase_cfg.fee_rate_ppm / 1_000_000)`
/// - `fee_sat = charged_on_chain + purchase_cfg.base_fee_sat + ppm_fee` (exact)
/// - `invoice_amount_msat = fee_msat = fee_sat * 1000` (exact; must be > 0)
/// - `push_sat = 0`
pub fn compute_purchase_terms(
    capacity_sat: u64,
    estimate: FeeEstimate,
    on_chain_cfg: &OnChainFeeConfig,
    purchase_cfg: &PurchaseConfig,
) -> Result<ChannelTerms, FeeError> {
    if is_fee_too_high(estimate, on_chain_cfg) {
        return Err(FeeError::FeeTooHigh);
    }

    if capacity_sat < purchase_cfg.min_channel_capacity_sat {
        return Err(FeeError::CapacityBelowMinimum {
            min_capacity_sat: purchase_cfg.min_channel_capacity_sat,
        });
    }
    if capacity_sat > purchase_cfg.max_channel_capacity_sat {
        return Err(FeeError::CapacityAboveMaximum {
            max_capacity_sat: purchase_cfg.max_channel_capacity_sat,
        });
    }

    let charged_on_chain =
        charged_on_chain_fee_sat(estimate.fee_sat, on_chain_cfg.user_fee_percent)?;
    let ppm_fee = purchase_ppm_fee_sat(capacity_sat, purchase_cfg.fee_rate_ppm)?;
    let fee_sat = charged_on_chain
        .checked_add(purchase_cfg.base_fee_sat)
        .and_then(|v| v.checked_add(ppm_fee))
        .ok_or(FeeError::Overflow)?;

    let invoice_amount_msat = sat_to_msat_i64(fee_sat)?;
    if invoice_amount_msat <= 0 {
        // An lnd invoice with value 0 accepts any amount; refuse so a zero-fee
        // configuration cannot hand out a channel for a 1 msat payment.
        return Err(FeeError::ZeroInvoiceAmount);
    }

    let capacity_sat_i64 = i64::try_from(capacity_sat).map_err(|_| FeeError::Overflow)?;

    Ok(ChannelTerms {
        invoice_amount_msat,
        fee_msat: invoice_amount_msat,
        fee_sat,
        capacity_sat: capacity_sat_i64,
        push_sat: 0,
    })
}

/// Per-channel on-chain anchor reserve required by lnd (10,000 sat).
/// `WalletBalance.reserved_balance_anchor_chan` only covers channels that already exist,
/// so each unopened or newly requested channel must budget another 10,000 sat.
pub const NEW_CHANNEL_ANCHOR_RESERVE_SAT: u64 = 10_000;

/// Inputs to the conservative on-chain balance sufficiency check [`has_sufficient_balance`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BalanceCheck {
    pub confirmed_balance_sat: u64,
    pub anchor_reserve_sat: u64,
    pub committed_capacity_sat: u64,
    pub committed_request_count: u64,
    pub max_fee_sat: u64,
    pub required_capacity_sat: u64,
    pub estimated_fee_sat: u64,
}

/// Pure conservative on-chain balance sufficiency check:
/// `confirmed_balance - anchor_reserve - committed >= capacity_sat + estimated_fee_sat + NEW_CHANNEL_ANCHOR_RESERVE_SAT`
///
/// where `committed` sums `(capacity_sat + max_fee_sat + NEW_CHANNEL_ANCHOR_RESERVE_SAT)` across
/// other requests in `settling`, `settled`, or `review`. Any underflow or overflow returns `false`
/// ("not enough") and never wraps.
pub fn has_sufficient_balance(input: BalanceCheck) -> bool {
    let Some(per_committed_overhead) = input
        .max_fee_sat
        .checked_add(NEW_CHANNEL_ANCHOR_RESERVE_SAT)
    else {
        return false;
    };
    let Some(committed_overhead) = input
        .committed_request_count
        .checked_mul(per_committed_overhead)
    else {
        return false;
    };
    let Some(committed_total) = input.committed_capacity_sat.checked_add(committed_overhead) else {
        return false;
    };
    let Some(available) = input
        .confirmed_balance_sat
        .checked_sub(input.anchor_reserve_sat)
        .and_then(|v| v.checked_sub(committed_total))
    else {
        return false;
    };
    let Some(required) = input
        .required_capacity_sat
        .checked_add(input.estimated_fee_sat)
        .and_then(|v| v.checked_add(NEW_CHANNEL_ANCHOR_RESERVE_SAT))
    else {
        return false;
    };
    available >= required
}

/// Converts satoshis to signed millisatoshis for SQLite and lnd (`int64`).
///
/// Rounding: exact multiplication by 1,000.
fn sat_to_msat_i64(sat: u64) -> Result<i64, FeeError> {
    let msat = sat.checked_mul(1_000).ok_or(FeeError::Overflow)?;
    i64::try_from(msat).map_err(|_| FeeError::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_on_chain() -> OnChainFeeConfig {
        OnChainFeeConfig {
            max_fee_sat: 40_000,
            max_fee_rate_sat_per_vbyte: 200,
            user_fee_percent: 100,
        }
    }

    fn default_receive() -> ReceiveConfig {
        ReceiveConfig {
            enabled: true,
            max_payment_sat: 1_000_000,
            min_payment_fee_multiplier: 5,
            extra_channel_capacity_sat: 10_000,
        }
    }

    fn default_purchase() -> PurchaseConfig {
        PurchaseConfig {
            enabled: true,
            min_channel_capacity_sat: 50_000,
            max_channel_capacity_sat: 5_000_000,
            base_fee_sat: 1_000,
            fee_rate_ppm: 5_000,
        }
    }

    #[test]
    fn receive_terms_normal_and_rounding() {
        let mut on_chain = default_on_chain();
        on_chain.user_fee_percent = 75;
        let receive = default_receive();
        let estimate = FeeEstimate {
            fee_sat: 1_001, // 1001 * 75 / 100 = 750.75 -> floor = 750
            fee_rate_sat_per_vbyte: 10,
        };

        let terms = compute_receive_terms(100_000, estimate, &on_chain, &receive).unwrap();
        assert_eq!(terms.fee_sat, 750);
        assert_eq!(terms.fee_msat, 750_000);
        assert_eq!(terms.invoice_amount_msat, 100_000_000);
        assert_eq!(terms.push_sat, 99_250);
        assert_eq!(terms.capacity_sat, 1_010_000);

        // Minimum payment is max(750 * 5, 750 + 1) = 3750.
        assert_eq!(
            compute_receive_terms(3_749, estimate, &on_chain, &receive),
            Err(FeeError::AmountBelowMinimum {
                min_payment_sat: 3_750
            })
        );
        assert!(compute_receive_terms(3_750, estimate, &on_chain, &receive).is_ok());
        assert_eq!(
            compute_receive_terms(1_000_001, estimate, &on_chain, &receive),
            Err(FeeError::AmountAboveMaximum {
                max_payment_sat: 1_000_000
            })
        );

        // Fully subsidized on-chain fee (0%) still requires at least 1 sat (invoice > 0, push > 0).
        on_chain.user_fee_percent = 0;
        assert_eq!(
            compute_receive_terms(0, estimate, &on_chain, &receive),
            Err(FeeError::AmountBelowMinimum { min_payment_sat: 1 })
        );
        let one_sat = compute_receive_terms(1, estimate, &on_chain, &receive).unwrap();
        assert_eq!(one_sat.invoice_amount_msat, 1_000);
        assert_eq!(one_sat.push_sat, 1);
        assert_eq!(one_sat.fee_sat, 0);
    }

    #[test]
    fn purchase_terms_normal_and_ceiling_rounding() {
        let mut on_chain = default_on_chain();
        on_chain.user_fee_percent = 50;
        let mut purchase = default_purchase();
        purchase.base_fee_sat = 1_000;
        purchase.fee_rate_ppm = 1; // 1 ppm of 50_001 sat = 0.050001 sat -> ceil = 1 sat

        let estimate = FeeEstimate {
            fee_sat: 1_001, // floor(1001 * 50 / 100) = 500
            fee_rate_sat_per_vbyte: 10,
        };

        let terms = compute_purchase_terms(50_001, estimate, &on_chain, &purchase).unwrap();
        assert_eq!(terms.fee_sat, 500 + 1_000 + 1);
        assert_eq!(terms.fee_msat, 1_501_000);
        assert_eq!(terms.invoice_amount_msat, 1_501_000);
        assert_eq!(terms.push_sat, 0);
        assert_eq!(terms.capacity_sat, 50_001);

        // Exact multiple does not round up.
        let exact = compute_purchase_terms(1_000_000, estimate, &on_chain, &purchase).unwrap();
        assert_eq!(exact.fee_sat, 500 + 1_000 + 1);
        let next = compute_purchase_terms(1_000_001, estimate, &on_chain, &purchase).unwrap();
        assert_eq!(next.fee_sat, 500 + 1_000 + 2);

        // Capacity bounds.
        assert_eq!(
            compute_purchase_terms(49_999, estimate, &on_chain, &purchase),
            Err(FeeError::CapacityBelowMinimum {
                min_capacity_sat: 50_000
            })
        );
        assert_eq!(
            compute_purchase_terms(5_000_001, estimate, &on_chain, &purchase),
            Err(FeeError::CapacityAboveMaximum {
                max_capacity_sat: 5_000_000
            })
        );
    }

    #[test]
    fn refuses_zero_invoice_amount_for_purchase() {
        let on_chain = OnChainFeeConfig {
            max_fee_sat: 40_000,
            max_fee_rate_sat_per_vbyte: 200,
            user_fee_percent: 0,
        };
        let purchase = PurchaseConfig {
            enabled: true,
            min_channel_capacity_sat: 50_000,
            max_channel_capacity_sat: 5_000_000,
            base_fee_sat: 0,
            fee_rate_ppm: 0,
        };
        let estimate = FeeEstimate {
            fee_sat: 1_000,
            fee_rate_sat_per_vbyte: 5,
        };
        assert_eq!(
            compute_purchase_terms(100_000, estimate, &on_chain, &purchase),
            Err(FeeError::ZeroInvoiceAmount)
        );
    }

    #[test]
    fn enforces_fee_ceilings() {
        let on_chain = default_on_chain();
        let receive = default_receive();
        let purchase = default_purchase();

        let at_ceiling = FeeEstimate {
            fee_sat: 40_000,
            fee_rate_sat_per_vbyte: 200,
        };
        assert!(!is_fee_too_high(at_ceiling, &on_chain));
        assert!(compute_receive_terms(500_000, at_ceiling, &on_chain, &receive).is_ok());
        assert!(compute_purchase_terms(100_000, at_ceiling, &on_chain, &purchase).is_ok());

        let fee_over = FeeEstimate {
            fee_sat: 40_001,
            fee_rate_sat_per_vbyte: 10,
        };
        assert!(is_fee_too_high(fee_over, &on_chain));
        assert_eq!(
            compute_receive_terms(500_000, fee_over, &on_chain, &receive),
            Err(FeeError::FeeTooHigh)
        );
        assert_eq!(
            compute_purchase_terms(100_000, fee_over, &on_chain, &purchase),
            Err(FeeError::FeeTooHigh)
        );

        let rate_over = FeeEstimate {
            fee_sat: 1_000,
            fee_rate_sat_per_vbyte: 201,
        };
        assert!(is_fee_too_high(rate_over, &on_chain));
        assert_eq!(
            compute_receive_terms(500_000, rate_over, &on_chain, &receive),
            Err(FeeError::FeeTooHigh)
        );
        assert_eq!(
            compute_purchase_terms(100_000, rate_over, &on_chain, &purchase),
            Err(FeeError::FeeTooHigh)
        );
    }

    #[test]
    fn overflow_inputs_return_error_instead_of_panicking() {
        let on_chain = OnChainFeeConfig {
            max_fee_sat: u64::MAX,
            max_fee_rate_sat_per_vbyte: u64::MAX,
            user_fee_percent: 100,
        };
        let huge_receive = ReceiveConfig {
            enabled: true,
            max_payment_sat: u64::MAX,
            min_payment_fee_multiplier: u64::MAX,
            extra_channel_capacity_sat: 10_000,
        };
        let huge_purchase = PurchaseConfig {
            enabled: true,
            min_channel_capacity_sat: 1,
            max_channel_capacity_sat: u64::MAX,
            base_fee_sat: u64::MAX,
            fee_rate_ppm: u64::MAX,
        };
        let huge_est = FeeEstimate {
            fee_sat: u64::MAX,
            fee_rate_sat_per_vbyte: 1,
        };

        assert_eq!(
            compute_receive_terms(u64::MAX, huge_est, &on_chain, &huge_receive),
            Err(FeeError::Overflow)
        );
        assert_eq!(
            compute_purchase_terms(u64::MAX, huge_est, &on_chain, &huge_purchase),
            Err(FeeError::Overflow)
        );
        assert_eq!(
            purchase_ppm_fee_sat(u64::MAX, u64::MAX),
            Err(FeeError::Overflow)
        );
        assert_eq!(
            receive_min_payment_sat(u64::MAX, &huge_receive),
            Err(FeeError::Overflow)
        );
        assert_eq!(
            receive_channel_capacity_sat(&huge_receive),
            Err(FeeError::Overflow)
        );
    }

    #[test]
    fn balance_check_budgets_anchor_reserves_committed_fees_and_never_wraps() {
        // Two committed requests of 100k each with max_fee_sat = 40k:
        // committed = 200_000 + 2 * (40_000 + 10_000) = 300_000.
        // Required for new channel: 500_000 + 5_000 + 10_000 = 515_000.
        // With anchor_reserve = 20_000, exact minimum confirmed balance = 20_000 + 300_000 + 515_000 = 835_000.
        let base = BalanceCheck {
            confirmed_balance_sat: 835_000,
            anchor_reserve_sat: 20_000,
            committed_capacity_sat: 200_000,
            committed_request_count: 2,
            max_fee_sat: 40_000,
            required_capacity_sat: 500_000,
            estimated_fee_sat: 5_000,
        };
        assert!(has_sufficient_balance(base));

        // 1 sat short fails.
        assert!(!has_sufficient_balance(BalanceCheck {
            confirmed_balance_sat: 834_999,
            ..base
        }));

        // Even with zero committed requests, the new channel still budgets NEW_CHANNEL_ANCHOR_RESERVE_SAT.
        assert!(has_sufficient_balance(BalanceCheck {
            confirmed_balance_sat: 100_000 + 2_000 + NEW_CHANNEL_ANCHOR_RESERVE_SAT,
            anchor_reserve_sat: 0,
            committed_capacity_sat: 0,
            committed_request_count: 0,
            max_fee_sat: 40_000,
            required_capacity_sat: 100_000,
            estimated_fee_sat: 2_000,
        }));
        assert!(!has_sufficient_balance(BalanceCheck {
            confirmed_balance_sat: 100_000 + 2_000 + NEW_CHANNEL_ANCHOR_RESERVE_SAT - 1,
            anchor_reserve_sat: 0,
            committed_capacity_sat: 0,
            committed_request_count: 0,
            max_fee_sat: 40_000,
            required_capacity_sat: 100_000,
            estimated_fee_sat: 2_000,
        }));

        // Anchor reserve exceeds confirmed balance -> underflow returns false.
        assert!(!has_sufficient_balance(BalanceCheck {
            confirmed_balance_sat: 50_000,
            anchor_reserve_sat: 100_000,
            committed_capacity_sat: 0,
            committed_request_count: 0,
            max_fee_sat: 0,
            required_capacity_sat: 1,
            estimated_fee_sat: 0,
        }));

        // Committed exceeds remaining balance -> underflow returns false.
        assert!(!has_sufficient_balance(BalanceCheck {
            confirmed_balance_sat: 150_000,
            anchor_reserve_sat: 100_000,
            committed_capacity_sat: 50_001,
            committed_request_count: 0,
            max_fee_sat: 0,
            required_capacity_sat: 0,
            estimated_fee_sat: 0,
        }));

        // Overflow in committed overhead multiplication returns false.
        assert!(!has_sufficient_balance(BalanceCheck {
            confirmed_balance_sat: u64::MAX,
            anchor_reserve_sat: 0,
            committed_capacity_sat: 0,
            committed_request_count: u64::MAX,
            max_fee_sat: 40_000,
            required_capacity_sat: 0,
            estimated_fee_sat: 0,
        }));

        // Overflow in per-committed overhead addition returns false.
        assert!(!has_sufficient_balance(BalanceCheck {
            confirmed_balance_sat: u64::MAX,
            anchor_reserve_sat: 0,
            committed_capacity_sat: 0,
            committed_request_count: 1,
            max_fee_sat: u64::MAX,
            required_capacity_sat: 0,
            estimated_fee_sat: 0,
        }));

        // Overflow in required side (capacity + fee + NEW_CHANNEL_ANCHOR_RESERVE_SAT) returns false.
        assert!(!has_sufficient_balance(BalanceCheck {
            confirmed_balance_sat: u64::MAX,
            anchor_reserve_sat: 0,
            committed_capacity_sat: 0,
            committed_request_count: 0,
            max_fee_sat: 0,
            required_capacity_sat: u64::MAX - 5_000,
            estimated_fee_sat: 0,
        }));
    }

    #[test]
    fn open_fee_rounds_the_rate_up_and_scales_the_fee() {
        // 625 sat/kw is reported as 2 sat/vbyte; 2 would be refused, 3 is sent.
        assert_eq!(
            open_fee_from_estimate(FeeEstimate {
                fee_sat: 400,
                fee_rate_sat_per_vbyte: 2,
            }),
            Some(FeeEstimate {
                fee_sat: 600,
                fee_rate_sat_per_vbyte: 3,
            })
        );
        // The scaled fee is rounded up.
        assert_eq!(
            open_fee_from_estimate(FeeEstimate {
                fee_sat: 1_001,
                fee_rate_sat_per_vbyte: 7,
            }),
            Some(FeeEstimate {
                fee_sat: 1_144,
                fee_rate_sat_per_vbyte: 8,
            })
        );
        for unusable in [
            FeeEstimate {
                fee_sat: 100,
                fee_rate_sat_per_vbyte: 0,
            },
            FeeEstimate {
                fee_sat: 100,
                fee_rate_sat_per_vbyte: u64::MAX,
            },
            FeeEstimate {
                fee_sat: u64::MAX,
                fee_rate_sat_per_vbyte: 5,
            },
        ] {
            assert_eq!(open_fee_from_estimate(unusable), None);
        }
    }
}
