use std::fmt;

/// Maximum length of a BOLT 11 withdrawal invoice string accepted by Dunder.
pub const MAX_WITHDRAWAL_PAYMENT_REQUEST_LEN: usize = 2_048;

/// Minimum time before expiry for an accepted withdrawal invoice (2 minutes).
pub const MIN_WITHDRAWAL_EXPIRY_SECS: i64 = 120;

/// Maximum time before expiry for an accepted withdrawal invoice (24 hours).
pub const MAX_WITHDRAWAL_EXPIRY_SECS: i64 = 24 * 60 * 60;

/// Maximum final CLTV delta accepted on a withdrawal invoice (300 blocks).
pub const MAX_WITHDRAWAL_CLTV_DELTA: i64 = 300;

/// Minimum time remaining before expiry for the payout worker to mark a withdrawal `sent`
/// and call `SendPaymentV2` (60 seconds).
pub const MIN_WITHDRAWAL_SEND_EXPIRY_SECS: i64 = 60;

/// BOLT 9 / lnd `FeatureBit::AmpReq` (bit 30) and `FeatureBit::AmpOpt` (bit 31).
pub const FEATURE_AMP_REQUIRED: u32 = 30;
pub const FEATURE_AMP_OPTIONAL: u32 = 31;

/// Lifecycle state of a custodial withdrawal (`box_withdrawal.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoxWithdrawalState {
    Reserved,
    Sent,
    Unknown,
    Paid,
    Failed,
}

impl BoxWithdrawalState {
    pub const ALL: [Self; 5] = [
        Self::Reserved,
        Self::Sent,
        Self::Unknown,
        Self::Paid,
        Self::Failed,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Sent => "sent",
            Self::Unknown => "unknown",
            Self::Paid => "paid",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "reserved" => Some(Self::Reserved),
            "sent" => Some(Self::Sent),
            "unknown" => Some(Self::Unknown),
            "paid" => Some(Self::Paid),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    pub const fn is_final(self) -> bool {
        matches!(self, Self::Paid | Self::Failed)
    }

    /// Single source of truth for allowed `box_withdrawal` state moves.
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Reserved, Self::Sent | Self::Failed)
                | (Self::Sent, Self::Paid | Self::Failed | Self::Unknown)
                | (Self::Unknown, Self::Paid | Self::Failed)
        )
    }
}

impl fmt::Display for BoxWithdrawalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a withdrawal became `failed` (`box_withdrawal.failure`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoxWithdrawalFailure {
    NotSent,
    LndFailed,
    Admin,
}

impl BoxWithdrawalFailure {
    pub const ALL: [Self; 3] = [Self::NotSent, Self::LndFailed, Self::Admin];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotSent => "not_sent",
            Self::LndFailed => "lnd_failed",
            Self::Admin => "admin",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "not_sent" => Some(Self::NotSent),
            "lnd_failed" => Some(Self::LndFailed),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    pub const fn allowed_from(self, from: BoxWithdrawalState) -> bool {
        match self {
            Self::NotSent => matches!(from, BoxWithdrawalState::Reserved),
            Self::LndFailed => {
                matches!(from, BoxWithdrawalState::Sent | BoxWithdrawalState::Unknown)
            }
            Self::Admin => matches!(from, BoxWithdrawalState::Unknown),
        }
    }
}

impl fmt::Display for BoxWithdrawalFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Real (non-`NONE`) payment failure reason reported by lnd (`lnrpc.PaymentFailureReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LndPaymentFailureReason {
    Timeout,
    NoRoute,
    Error,
    IncorrectPaymentDetails,
    InsufficientBalance,
    Canceled,
}

impl LndPaymentFailureReason {
    pub const ALL: [Self; 6] = [
        Self::Timeout,
        Self::NoRoute,
        Self::Error,
        Self::IncorrectPaymentDetails,
        Self::InsufficientBalance,
        Self::Canceled,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "FAILURE_REASON_TIMEOUT",
            Self::NoRoute => "FAILURE_REASON_NO_ROUTE",
            Self::Error => "FAILURE_REASON_ERROR",
            Self::IncorrectPaymentDetails => "FAILURE_REASON_INCORRECT_PAYMENT_DETAILS",
            Self::InsufficientBalance => "FAILURE_REASON_INSUFFICIENT_BALANCE",
            Self::Canceled => "FAILURE_REASON_CANCELED",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "FAILURE_REASON_TIMEOUT" => Some(Self::Timeout),
            "FAILURE_REASON_NO_ROUTE" => Some(Self::NoRoute),
            "FAILURE_REASON_ERROR" => Some(Self::Error),
            "FAILURE_REASON_INCORRECT_PAYMENT_DETAILS" => Some(Self::IncorrectPaymentDetails),
            "FAILURE_REASON_INSUFFICIENT_BALANCE" => Some(Self::InsufficientBalance),
            "FAILURE_REASON_CANCELED" => Some(Self::Canceled),
            _ => None,
        }
    }
}

impl fmt::Display for LndPaymentFailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Stored `box_withdrawal` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxWithdrawal {
    pub id: i64,
    pub user_id: i64,
    pub payment_hash: String,
    pub payment_request: String,
    pub amount_msat: i64,
    pub state: BoxWithdrawalState,
    pub failure: Option<BoxWithdrawalFailure>,
    pub lnd_failure_reason: Option<LndPaymentFailureReason>,
    pub expires_at: i64,
    pub unknown_since: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Payment status reported by lnd (`lnrpc.Payment.PaymentStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedLndPaymentStatus {
    Initiated,
    InFlight,
    Succeeded,
    Failed,
    /// Deprecated `UNKNOWN` or unrecognized status value from lnd.
    Other,
}

/// Payment fields returned by lnd's `SendPaymentV2` or `TrackPaymentV2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedLndPayment {
    pub status: ObservedLndPaymentStatus,
    pub payment_hash: String,
    pub payment_request: String,
    pub value_msat: i64,
    /// `None` when lnd reported `FAILURE_REASON_NONE` or an unrecognized code.
    pub failure_reason: Option<LndPaymentFailureReason>,
}

/// What lnd said when sending or tracking a withdrawal's payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LndWithdrawalReport {
    Payment(ObservedLndPayment),
    /// lnd returned gRPC status `NOT_FOUND` (known to have come from lnd).
    NotFound,
    /// Any other gRPC error, closed stream without a status, or timeout.
    NoAnswer,
}

/// Pure decision for a withdrawal row given a report from lnd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithdrawalOutcome {
    Paid,
    Failed(LndPaymentFailureReason),
    Wait,
    Unknown { mismatch: bool },
}

/// Pure decision function: decides what a report from lnd means for a `box_withdrawal` row.
///
/// Only `sent` and `unknown` rows act on lnd reports; `reserved`, `paid` and `failed` rows
/// yield `Wait`. A payment from lnd decides `Paid` or `Failed` only when its payment hash,
/// payment request text and millisatoshi amount all equal the row's; `FAILED` with no real
/// failure reason, any mismatch, `NotFound`, and `NoAnswer` all yield `Unknown`.
pub fn decide_withdrawal_outcome(
    row: &BoxWithdrawal,
    report: &LndWithdrawalReport,
) -> WithdrawalOutcome {
    if !matches!(
        row.state,
        BoxWithdrawalState::Sent | BoxWithdrawalState::Unknown
    ) {
        return WithdrawalOutcome::Wait;
    }

    match report {
        LndWithdrawalReport::NotFound | LndWithdrawalReport::NoAnswer => {
            WithdrawalOutcome::Unknown { mismatch: false }
        }
        LndWithdrawalReport::Payment(payment) => {
            let matches_row = payment.payment_hash == row.payment_hash
                && payment.payment_request == row.payment_request
                && payment.value_msat == row.amount_msat;
            if !matches_row {
                return WithdrawalOutcome::Unknown { mismatch: true };
            }

            match payment.status {
                ObservedLndPaymentStatus::Succeeded => WithdrawalOutcome::Paid,
                ObservedLndPaymentStatus::Failed => match payment.failure_reason {
                    Some(reason) => WithdrawalOutcome::Failed(reason),
                    None => WithdrawalOutcome::Unknown { mismatch: false },
                },
                ObservedLndPaymentStatus::Initiated | ObservedLndPaymentStatus::InFlight => {
                    WithdrawalOutcome::Wait
                }
                ObservedLndPaymentStatus::Other => WithdrawalOutcome::Unknown { mismatch: false },
            }
        }
    }
}

/// Checks the raw payment request text before passing it to lnd's `DecodePayReq`:
/// 1 to 2,048 lower-case ASCII letters and digits only.
pub fn is_valid_withdrawal_payment_request_text(raw: &str) -> bool {
    (1..=MAX_WITHDRAWAL_PAYMENT_REQUEST_LEN).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// One feature bit entry decoded from a BOLT 11 invoice by lnd's `DecodePayReq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedPayReqFeature {
    pub bit: u32,
    pub is_required: bool,
    pub is_known: bool,
}

/// Fields returned by lnd's `DecodePayReq` that Dunder validates for a withdrawal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPayReq {
    pub destination: String,
    pub payment_hash: String,
    pub amount_msat: i64,
    pub timestamp: i64,
    pub expiry: i64,
    pub cltv_expiry: i64,
    /// The invoice's payment address as lnd reports it: 32 zero bytes when it has none.
    pub payment_addr: Vec<u8>,
    pub has_blinded_paths: bool,
    pub features: Vec<DecodedPayReqFeature>,
}

/// Validated withdrawal terms extracted from a decoded BOLT 11 invoice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedWithdrawalInvoice {
    pub payment_hash: String,
    pub amount_msat: i64,
    pub expires_at: i64,
}

/// Reason a decoded BOLT 11 invoice is refused for a custodial withdrawal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithdrawalInvoiceError {
    WrongDestination,
    InvalidPaymentHash,
    MissingPaymentAddress,
    BlindedPathNotSupported,
    AmpNotSupported,
    UnknownRequiredFeature,
    MissingAmount,
    ExceedsBalance,
    ExpiryOutOfRange,
    CltvDeltaOutOfRange,
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Pure validation of a decoded BOLT 11 invoice against the withdrawal rules in
/// `docs/lightning-box.md`.
pub fn validate_withdrawal_invoice(
    decoded: &DecodedPayReq,
    expected_destination: &str,
    user_balance_msat: i64,
    now_secs: i64,
) -> Result<ValidatedWithdrawalInvoice, WithdrawalInvoiceError> {
    if decoded.destination != expected_destination {
        return Err(WithdrawalInvoiceError::WrongDestination);
    }
    if !is_lower_hex_64(&decoded.payment_hash) {
        return Err(WithdrawalInvoiceError::InvalidPaymentHash);
    }
    if decoded.payment_addr.len() != 32 || decoded.payment_addr.iter().all(|b| *b == 0) {
        return Err(WithdrawalInvoiceError::MissingPaymentAddress);
    }
    if decoded.has_blinded_paths {
        return Err(WithdrawalInvoiceError::BlindedPathNotSupported);
    }
    for feat in &decoded.features {
        if feat.bit == FEATURE_AMP_REQUIRED || feat.bit == FEATURE_AMP_OPTIONAL {
            return Err(WithdrawalInvoiceError::AmpNotSupported);
        }
        if feat.is_required && !feat.is_known {
            return Err(WithdrawalInvoiceError::UnknownRequiredFeature);
        }
    }
    if decoded.amount_msat <= 0 {
        return Err(WithdrawalInvoiceError::MissingAmount);
    }
    if user_balance_msat < 0 || decoded.amount_msat > user_balance_msat {
        return Err(WithdrawalInvoiceError::ExceedsBalance);
    }
    if decoded.timestamp <= 0 || decoded.expiry <= 0 {
        return Err(WithdrawalInvoiceError::ExpiryOutOfRange);
    }
    let expires_at = decoded
        .timestamp
        .checked_add(decoded.expiry)
        .ok_or(WithdrawalInvoiceError::ExpiryOutOfRange)?;
    let min_expires_at = now_secs
        .checked_add(MIN_WITHDRAWAL_EXPIRY_SECS)
        .ok_or(WithdrawalInvoiceError::ExpiryOutOfRange)?;
    let max_expires_at = now_secs
        .checked_add(MAX_WITHDRAWAL_EXPIRY_SECS)
        .ok_or(WithdrawalInvoiceError::ExpiryOutOfRange)?;
    if expires_at < min_expires_at || expires_at > max_expires_at {
        return Err(WithdrawalInvoiceError::ExpiryOutOfRange);
    }
    if decoded.cltv_expiry <= 0 || decoded.cltv_expiry > MAX_WITHDRAWAL_CLTV_DELTA {
        return Err(WithdrawalInvoiceError::CltvDeltaOutOfRange);
    }

    Ok(ValidatedWithdrawalInvoice {
        payment_hash: decoded.payment_hash.clone(),
        amount_msat: decoded.amount_msat,
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_withdrawal(state: BoxWithdrawalState) -> BoxWithdrawal {
        BoxWithdrawal {
            id: 1,
            user_id: 7,
            payment_hash: "a".repeat(64),
            payment_request: "lnbc100n1testinvoice".to_string(),
            amount_msat: 10_000,
            state,
            failure: if state == BoxWithdrawalState::Failed {
                Some(BoxWithdrawalFailure::NotSent)
            } else {
                None
            },
            lnd_failure_reason: None,
            expires_at: 1_700_001_000,
            unknown_since: if state == BoxWithdrawalState::Unknown {
                Some(1_700_000_050)
            } else {
                None
            },
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
        }
    }

    fn matching_payment(
        status: ObservedLndPaymentStatus,
        failure_reason: Option<LndPaymentFailureReason>,
    ) -> ObservedLndPayment {
        ObservedLndPayment {
            status,
            payment_hash: "a".repeat(64),
            payment_request: "lnbc100n1testinvoice".to_string(),
            value_msat: 10_000,
            failure_reason,
        }
    }

    #[test]
    fn decide_withdrawal_outcome_table() {
        let wrong_hash = "b".repeat(64);
        let wrong_pr = "lnbc100n1otherinvoice".to_string();

        let cases: Vec<(
            &str,
            BoxWithdrawalState,
            LndWithdrawalReport,
            WithdrawalOutcome,
        )> = vec![
            // Matching payment across every lnd status (from Sent and Unknown).
            (
                "sent + matching SUCCEEDED -> paid",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::Succeeded,
                    None,
                )),
                WithdrawalOutcome::Paid,
            ),
            (
                "unknown + matching SUCCEEDED -> paid",
                BoxWithdrawalState::Unknown,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::Succeeded,
                    None,
                )),
                WithdrawalOutcome::Paid,
            ),
            (
                "sent + matching FAILED with real reason -> failed",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::Failed,
                    Some(LndPaymentFailureReason::NoRoute),
                )),
                WithdrawalOutcome::Failed(LndPaymentFailureReason::NoRoute),
            ),
            (
                "unknown + matching FAILED with timeout -> failed",
                BoxWithdrawalState::Unknown,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::Failed,
                    Some(LndPaymentFailureReason::Timeout),
                )),
                WithdrawalOutcome::Failed(LndPaymentFailureReason::Timeout),
            ),
            (
                "sent + matching FAILED with reason none -> unknown",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::Failed,
                    None,
                )),
                WithdrawalOutcome::Unknown { mismatch: false },
            ),
            (
                "unknown + matching FAILED with reason none -> unknown",
                BoxWithdrawalState::Unknown,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::Failed,
                    None,
                )),
                WithdrawalOutcome::Unknown { mismatch: false },
            ),
            (
                "sent + matching INITIATED -> wait",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::Initiated,
                    None,
                )),
                WithdrawalOutcome::Wait,
            ),
            (
                "sent + matching IN_FLIGHT -> wait",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::InFlight,
                    None,
                )),
                WithdrawalOutcome::Wait,
            ),
            (
                "unknown + matching IN_FLIGHT -> wait",
                BoxWithdrawalState::Unknown,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::InFlight,
                    None,
                )),
                WithdrawalOutcome::Wait,
            ),
            (
                "sent + matching Other status -> unknown",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::Other,
                    None,
                )),
                WithdrawalOutcome::Unknown { mismatch: false },
            ),
            // Mismatches on hash, payment request, or amount across every status -> unknown(mismatch).
            (
                "SUCCEEDED with wrong hash -> unknown mismatch",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(ObservedLndPayment {
                    payment_hash: wrong_hash.clone(),
                    ..matching_payment(ObservedLndPaymentStatus::Succeeded, None)
                }),
                WithdrawalOutcome::Unknown { mismatch: true },
            ),
            (
                "SUCCEEDED with wrong payment_request -> unknown mismatch",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(ObservedLndPayment {
                    payment_request: wrong_pr.clone(),
                    ..matching_payment(ObservedLndPaymentStatus::Succeeded, None)
                }),
                WithdrawalOutcome::Unknown { mismatch: true },
            ),
            (
                "SUCCEEDED with wrong amount -> unknown mismatch",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(ObservedLndPayment {
                    value_msat: 9_999,
                    ..matching_payment(ObservedLndPaymentStatus::Succeeded, None)
                }),
                WithdrawalOutcome::Unknown { mismatch: true },
            ),
            (
                "FAILED with wrong hash -> unknown mismatch",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(ObservedLndPayment {
                    payment_hash: wrong_hash.clone(),
                    ..matching_payment(
                        ObservedLndPaymentStatus::Failed,
                        Some(LndPaymentFailureReason::NoRoute),
                    )
                }),
                WithdrawalOutcome::Unknown { mismatch: true },
            ),
            (
                "FAILED with wrong payment_request -> unknown mismatch",
                BoxWithdrawalState::Unknown,
                LndWithdrawalReport::Payment(ObservedLndPayment {
                    payment_request: wrong_pr.clone(),
                    ..matching_payment(
                        ObservedLndPaymentStatus::Failed,
                        Some(LndPaymentFailureReason::NoRoute),
                    )
                }),
                WithdrawalOutcome::Unknown { mismatch: true },
            ),
            (
                "FAILED with wrong amount -> unknown mismatch",
                BoxWithdrawalState::Unknown,
                LndWithdrawalReport::Payment(ObservedLndPayment {
                    value_msat: 10_001,
                    ..matching_payment(
                        ObservedLndPaymentStatus::Failed,
                        Some(LndPaymentFailureReason::InsufficientBalance),
                    )
                }),
                WithdrawalOutcome::Unknown { mismatch: true },
            ),
            (
                "IN_FLIGHT with wrong payment_request -> unknown mismatch",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(ObservedLndPayment {
                    payment_request: wrong_pr,
                    ..matching_payment(ObservedLndPaymentStatus::InFlight, None)
                }),
                WithdrawalOutcome::Unknown { mismatch: true },
            ),
            (
                "INITIATED with wrong hash -> unknown mismatch",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(ObservedLndPayment {
                    payment_hash: wrong_hash,
                    ..matching_payment(ObservedLndPaymentStatus::Initiated, None)
                }),
                WithdrawalOutcome::Unknown { mismatch: true },
            ),
            (
                "IN_FLIGHT with wrong amount -> unknown mismatch",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::Payment(ObservedLndPayment {
                    value_msat: 5_000,
                    ..matching_payment(ObservedLndPaymentStatus::InFlight, None)
                }),
                WithdrawalOutcome::Unknown { mismatch: true },
            ),
            // NotFound and NoAnswer -> unknown (never failed).
            (
                "sent + NotFound -> unknown",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::NotFound,
                WithdrawalOutcome::Unknown { mismatch: false },
            ),
            (
                "unknown + NotFound -> unknown",
                BoxWithdrawalState::Unknown,
                LndWithdrawalReport::NotFound,
                WithdrawalOutcome::Unknown { mismatch: false },
            ),
            (
                "sent + NoAnswer -> unknown",
                BoxWithdrawalState::Sent,
                LndWithdrawalReport::NoAnswer,
                WithdrawalOutcome::Unknown { mismatch: false },
            ),
            (
                "unknown + NoAnswer -> unknown",
                BoxWithdrawalState::Unknown,
                LndWithdrawalReport::NoAnswer,
                WithdrawalOutcome::Unknown { mismatch: false },
            ),
            // Non-active states never act on lnd reports.
            (
                "reserved -> wait",
                BoxWithdrawalState::Reserved,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::Succeeded,
                    None,
                )),
                WithdrawalOutcome::Wait,
            ),
            (
                "paid -> wait",
                BoxWithdrawalState::Paid,
                LndWithdrawalReport::NotFound,
                WithdrawalOutcome::Wait,
            ),
            (
                "failed -> wait",
                BoxWithdrawalState::Failed,
                LndWithdrawalReport::Payment(matching_payment(
                    ObservedLndPaymentStatus::Succeeded,
                    None,
                )),
                WithdrawalOutcome::Wait,
            ),
        ];

        for (label, state, report, expected) in cases {
            let row = sample_withdrawal(state);
            let actual = decide_withdrawal_outcome(&row, &report);
            assert_eq!(actual, expected, "case failed: {label}");
        }
    }

    #[test]
    fn validate_withdrawal_invoice_table() {
        let user_pk = format!("02{}", "a".repeat(64));
        let other_pk = format!("03{}", "b".repeat(64));
        let now: i64 = 1_700_000_000;
        let balance: i64 = 50_000;

        let valid = || DecodedPayReq {
            destination: user_pk.clone(),
            payment_hash: "c".repeat(64),
            amount_msat: 50_000,
            timestamp: now - 10,
            expiry: 600,
            cltv_expiry: 40,
            payment_addr: vec![7; 32],
            has_blinded_paths: false,
            features: vec![
                DecodedPayReqFeature {
                    bit: 9,
                    is_required: false,
                    is_known: true,
                },
                DecodedPayReqFeature {
                    bit: 14,
                    is_required: true,
                    is_known: true,
                },
                DecodedPayReqFeature {
                    bit: 17,
                    is_required: false,
                    is_known: true,
                },
                // Unknown optional feature is permitted.
                DecodedPayReqFeature {
                    bit: 999,
                    is_required: false,
                    is_known: false,
                },
            ],
        };

        assert_eq!(
            validate_withdrawal_invoice(&valid(), &user_pk, balance, now),
            Ok(ValidatedWithdrawalInvoice {
                payment_hash: "c".repeat(64),
                amount_msat: 50_000,
                expires_at: now + 590,
            })
        );

        // Exact boundary checks: expiry == now + 120, now + 86_400, cltv_expiry == 300.
        let mut at_min_expiry = valid();
        at_min_expiry.timestamp = now;
        at_min_expiry.expiry = MIN_WITHDRAWAL_EXPIRY_SECS;
        assert!(validate_withdrawal_invoice(&at_min_expiry, &user_pk, balance, now).is_ok());

        let mut at_max_expiry = valid();
        at_max_expiry.timestamp = now;
        at_max_expiry.expiry = MAX_WITHDRAWAL_EXPIRY_SECS;
        assert!(validate_withdrawal_invoice(&at_max_expiry, &user_pk, balance, now).is_ok());

        let mut at_max_cltv = valid();
        at_max_cltv.cltv_expiry = MAX_WITHDRAWAL_CLTV_DELTA;
        assert!(validate_withdrawal_invoice(&at_max_cltv, &user_pk, balance, now).is_ok());

        // Refused cases table.
        let cases: Vec<(&str, DecodedPayReq, WithdrawalInvoiceError)> = vec![
            (
                "wrong destination",
                DecodedPayReq {
                    destination: other_pk,
                    ..valid()
                },
                WithdrawalInvoiceError::WrongDestination,
            ),
            (
                "invalid payment hash",
                DecodedPayReq {
                    payment_hash: "C".repeat(64),
                    ..valid()
                },
                WithdrawalInvoiceError::InvalidPaymentHash,
            ),
            (
                // What lnd's `DecodePayReq` returns for an invoice without one.
                "missing payment address",
                DecodedPayReq {
                    payment_addr: vec![0; 32],
                    ..valid()
                },
                WithdrawalInvoiceError::MissingPaymentAddress,
            ),
            (
                "empty payment address",
                DecodedPayReq {
                    payment_addr: Vec::new(),
                    ..valid()
                },
                WithdrawalInvoiceError::MissingPaymentAddress,
            ),
            (
                "blinded path present",
                DecodedPayReq {
                    has_blinded_paths: true,
                    ..valid()
                },
                WithdrawalInvoiceError::BlindedPathNotSupported,
            ),
            (
                "AMP required feature (bit 30)",
                DecodedPayReq {
                    features: vec![DecodedPayReqFeature {
                        bit: FEATURE_AMP_REQUIRED,
                        is_required: true,
                        is_known: true,
                    }],
                    ..valid()
                },
                WithdrawalInvoiceError::AmpNotSupported,
            ),
            (
                "AMP optional feature (bit 31)",
                DecodedPayReq {
                    features: vec![DecodedPayReqFeature {
                        bit: FEATURE_AMP_OPTIONAL,
                        is_required: false,
                        is_known: true,
                    }],
                    ..valid()
                },
                WithdrawalInvoiceError::AmpNotSupported,
            ),
            (
                "unknown required feature",
                DecodedPayReq {
                    features: vec![DecodedPayReqFeature {
                        bit: 998,
                        is_required: true,
                        is_known: false,
                    }],
                    ..valid()
                },
                WithdrawalInvoiceError::UnknownRequiredFeature,
            ),
            (
                "zero amount",
                DecodedPayReq {
                    amount_msat: 0,
                    ..valid()
                },
                WithdrawalInvoiceError::MissingAmount,
            ),
            (
                "negative amount",
                DecodedPayReq {
                    amount_msat: -1,
                    ..valid()
                },
                WithdrawalInvoiceError::MissingAmount,
            ),
            (
                "amount exceeds balance by 1 msat",
                DecodedPayReq {
                    amount_msat: balance + 1,
                    ..valid()
                },
                WithdrawalInvoiceError::ExceedsBalance,
            ),
            (
                "expires in 119 seconds (below 2 min minimum)",
                DecodedPayReq {
                    timestamp: now,
                    expiry: MIN_WITHDRAWAL_EXPIRY_SECS - 1,
                    ..valid()
                },
                WithdrawalInvoiceError::ExpiryOutOfRange,
            ),
            (
                "expires in 24h + 1s (above 24h maximum)",
                DecodedPayReq {
                    timestamp: now,
                    expiry: MAX_WITHDRAWAL_EXPIRY_SECS + 1,
                    ..valid()
                },
                WithdrawalInvoiceError::ExpiryOutOfRange,
            ),
            (
                "expiry timestamp overflow",
                DecodedPayReq {
                    timestamp: i64::MAX,
                    expiry: 600,
                    ..valid()
                },
                WithdrawalInvoiceError::ExpiryOutOfRange,
            ),
            (
                "cltv delta above 300",
                DecodedPayReq {
                    cltv_expiry: MAX_WITHDRAWAL_CLTV_DELTA + 1,
                    ..valid()
                },
                WithdrawalInvoiceError::CltvDeltaOutOfRange,
            ),
            (
                "cltv delta zero",
                DecodedPayReq {
                    cltv_expiry: 0,
                    ..valid()
                },
                WithdrawalInvoiceError::CltvDeltaOutOfRange,
            ),
        ];

        for (label, invoice, expected) in cases {
            assert_eq!(
                validate_withdrawal_invoice(&invoice, &user_pk, balance, now),
                Err(expected),
                "case failed: {label}"
            );
        }

        // Raw payment request text validation.
        assert!(is_valid_withdrawal_payment_request_text("lnbc100n1abc0"));
        assert!(is_valid_withdrawal_payment_request_text(
            &"a".repeat(MAX_WITHDRAWAL_PAYMENT_REQUEST_LEN)
        ));
        assert!(!is_valid_withdrawal_payment_request_text(""));
        assert!(!is_valid_withdrawal_payment_request_text(
            &"a".repeat(MAX_WITHDRAWAL_PAYMENT_REQUEST_LEN + 1)
        ));
        assert!(!is_valid_withdrawal_payment_request_text("LNBC100N1"));
        assert!(!is_valid_withdrawal_payment_request_text("lnbc100n1 abc"));
        assert!(!is_valid_withdrawal_payment_request_text("lnbc100n1\0abc"));
    }
}
