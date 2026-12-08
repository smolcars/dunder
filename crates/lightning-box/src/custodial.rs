use std::fmt;

/// Minimum amount accepted for a custodial LNURL-pay payment (1 sat in msat).
pub const MIN_CUSTODIAL_SENDABLE_MSAT: i64 = 1_000;

/// Maximum comment length (in Unicode scalar values) accepted for custodial payments.
pub const MAX_CUSTODIAL_COMMENT_CHARS: usize = 144;

/// Retention period before `expired` custodial payment rows are deleted (24 hours).
pub const EXPIRED_PAYMENT_RETENTION_SECS: i64 = 24 * 60 * 60;

/// Serialises the fixed LUD-06/LUD-16 metadata string for a custodial Lightning Address.
///
/// Both the terms response (`/.well-known/lnurlp/<name>`) and invoice creation
/// (`/api/v1/box/pay/<pay id>/custodial`) call this single function so the SHA-256
/// `description_hash` on the invoice always matches the metadata returned in step 1.
pub fn custodial_metadata(address: &str) -> Result<String, serde_json::Error> {
    let plain = format!("Payment to {address}");
    serde_json::to_string(&[["text/plain", plain.as_str()], ["text/identifier", address]])
}

/// Lifecycle state of a custodial incoming payment (`box_payment.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoxPaymentState {
    Unpaid,
    Settled,
    Credited,
    Review,
    Expired,
}

impl BoxPaymentState {
    pub const ALL: [Self; 5] = [
        Self::Unpaid,
        Self::Settled,
        Self::Credited,
        Self::Review,
        Self::Expired,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unpaid => "unpaid",
            Self::Settled => "settled",
            Self::Credited => "credited",
            Self::Review => "review",
            Self::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "unpaid" => Some(Self::Unpaid),
            "settled" => Some(Self::Settled),
            "credited" => Some(Self::Credited),
            "review" => Some(Self::Review),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }

    pub const fn is_final(self) -> bool {
        matches!(self, Self::Credited | Self::Expired)
    }

    /// Single source of truth for allowed `box_payment` state moves.
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Unpaid, Self::Settled | Self::Expired)
                | (Self::Settled, Self::Credited | Self::Review)
                | (Self::Review, Self::Credited)
        )
    }
}

impl fmt::Display for BoxPaymentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Finality state of one HTLC part of a custodial payment (`box_payment_htlc.resolution`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoxHtlcResolution {
    Pending,
    Settled,
    Failed,
}

impl BoxHtlcResolution {
    pub const ALL: [Self; 3] = [Self::Pending, Self::Settled, Self::Failed];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Settled => "settled",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "settled" => Some(Self::Settled),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    /// Allowed resolution transitions: `pending -> settled` or `pending -> failed`.
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!((self, next), (Self::Pending, Self::Settled | Self::Failed))
    }
}

impl fmt::Display for BoxHtlcResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Stored `box_payment` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxPayment {
    pub id: i64,
    pub user_id: i64,
    pub payment_hash: String,
    pub amount_msat: i64,
    pub comment: Option<String>,
    pub state: BoxPaymentState,
    pub payment_request: Option<String>,
    pub lnd_add_index: Option<u64>,
    pub expires_at: i64,
    pub credited_msat: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Stored `box_payment_htlc` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxPaymentHtlc {
    pub payment_id: i64,
    pub chan_id: u64,
    pub htlc_index: u64,
    pub amount_msat: i64,
    pub resolution: BoxHtlcResolution,
    pub offchain: Option<bool>,
}

/// HTLC part recorded when a custodial payment moves `unpaid -> settled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewBoxPaymentHtlc {
    pub chan_id: u64,
    pub htlc_index: u64,
    pub amount_msat: i64,
}

/// Final HTLC resolution reported by lnd's `LookupHtlcResolution`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxHtlcResolutionUpdate {
    pub chan_id: u64,
    pub htlc_index: u64,
    pub resolution: BoxHtlcResolution,
    pub offchain: bool,
}

/// State of an HTLC reported on an lnd invoice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedHtlcState {
    Accepted,
    Settled,
    Cancelled,
}

/// One HTLC entry observed on an lnd invoice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedHtlc {
    pub chan_id: u64,
    pub htlc_index: u64,
    pub amount_msat: i64,
    pub state: ObservedHtlcState,
}

/// What lnd reported when asked about a custodial payment's invoice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LndPaymentView {
    /// lnd was not queried (used for states that do not depend on invoice state).
    NotAsked,
    /// lnd reported that no invoice exists for this payment hash.
    NotFound,
    /// lnd has the invoice, but it is larger than Dunder accepts in one response.
    TooLarge,
    /// lnd reports the invoice open and unpaid.
    Open,
    /// lnd reports the invoice accepted (not yet settled or cancelled).
    Accepted,
    /// lnd reports the invoice cancelled.
    Cancelled,
    /// lnd reports the invoice settled, along with its HTLC list.
    Settled {
        payment_hash: String,
        htlcs: Vec<ObservedHtlc>,
    },
}

/// Single step chosen by [`decide_payment_step`] for a custodial payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustodialPaymentStep {
    Wait,
    MarkSettled { htlcs: Vec<NewBoxPaymentHtlc> },
    MarkExpired { reason: &'static str },
    CheckHtlcResolutions,
    LogError(&'static str),
}

/// Pure decision function for advancing one custodial payment by at most one step.
pub fn decide_payment_step(
    row: &BoxPayment,
    lnd_view: &LndPaymentView,
    now_secs: i64,
    not_found_grace_secs: u64,
) -> CustodialPaymentStep {
    match row.state {
        BoxPaymentState::Credited | BoxPaymentState::Expired => CustodialPaymentStep::Wait,

        // Both `settled` and `review` keep resolving any `pending` HTLC parts.
        BoxPaymentState::Settled | BoxPaymentState::Review => {
            CustodialPaymentStep::CheckHtlcResolutions
        }

        BoxPaymentState::Unpaid => match lnd_view {
            LndPaymentView::NotAsked | LndPaymentView::Open | LndPaymentView::Accepted => {
                CustodialPaymentStep::Wait
            }

            LndPaymentView::TooLarge => {
                CustodialPaymentStep::LogError("custodial invoice is too large to read")
            }

            LndPaymentView::Cancelled => CustodialPaymentStep::MarkExpired {
                reason: "invoice cancelled on lnd",
            },

            LndPaymentView::NotFound => {
                let grace_i64 = i64::try_from(not_found_grace_secs).unwrap_or(i64::MAX);
                let expire_after = row.expires_at.saturating_add(grace_i64);
                if now_secs >= expire_after {
                    CustodialPaymentStep::MarkExpired {
                        reason: "invoice not found on lnd after expiry",
                    }
                } else {
                    CustodialPaymentStep::Wait
                }
            }

            LndPaymentView::Settled {
                payment_hash,
                htlcs,
            } => match extract_settled_htlcs(row, payment_hash, htlcs) {
                Ok(parts) => CustodialPaymentStep::MarkSettled { htlcs: parts },
                Err(msg) => CustodialPaymentStep::LogError(msg),
            },
        },
    }
}

fn extract_settled_htlcs(
    row: &BoxPayment,
    payment_hash: &str,
    htlcs: &[ObservedHtlc],
) -> Result<Vec<NewBoxPaymentHtlc>, &'static str> {
    if payment_hash != row.payment_hash {
        return Err("settled invoice payment_hash does not match stored row");
    }

    let settled: Vec<NewBoxPaymentHtlc> = htlcs
        .iter()
        .filter(|h| h.state == ObservedHtlcState::Settled)
        .map(|h| NewBoxPaymentHtlc {
            chan_id: h.chan_id,
            htlc_index: h.htlc_index,
            amount_msat: h.amount_msat,
        })
        .collect();

    if settled.is_empty() {
        return Err("settled invoice reported zero settled HTLC parts");
    }

    let mut sum_msat: i64 = 0;
    for part in &settled {
        if part.amount_msat < 0 {
            return Err("settled invoice has an HTLC part with a negative amount");
        }
        sum_msat = sum_msat
            .checked_add(part.amount_msat)
            .ok_or("settled HTLC parts sum overflows i64")?;
    }

    if sum_msat < row.amount_msat {
        return Err("settled HTLC parts sum to less than payment amount_msat");
    }

    Ok(settled)
}

/// Decision made after inspecting all recorded HTLC parts of a `settled` or `review` payment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalityDecision {
    /// Still waiting on pending parts, or already in `review` (no state move).
    Wait,
    /// Every part is final and settled off-chain; move `settled -> credited`.
    Credit { credited_msat: i64 },
    /// At least one part failed or settled on-chain; move `settled -> review`.
    Review,
}

/// Evaluates all stored parts of a `settled` or `review` payment to determine whether
/// the payment should move to `credited`, move to `review`, or wait.
///
/// Returns `Err` if a stored part has a negative amount or their sum overflows `i64`.
pub fn decide_finality(
    state: BoxPaymentState,
    parts: &[BoxPaymentHtlc],
) -> Result<FinalityDecision, &'static str> {
    if state != BoxPaymentState::Settled || parts.is_empty() {
        return Ok(FinalityDecision::Wait);
    }

    let mut any_pending = false;
    let mut sum_msat: i64 = 0;

    for part in parts {
        if part.amount_msat < 0 {
            return Err("stored payment part has negative amount_msat");
        }
        match part.resolution {
            BoxHtlcResolution::Pending => {
                any_pending = true;
            }
            BoxHtlcResolution::Failed => {
                return Ok(FinalityDecision::Review);
            }
            BoxHtlcResolution::Settled => match part.offchain {
                Some(true) => {
                    sum_msat = sum_msat
                        .checked_add(part.amount_msat)
                        .ok_or("settled payment parts sum overflows i64")?;
                }
                Some(false) => {
                    return Ok(FinalityDecision::Review);
                }
                None => {
                    return Err("settled payment part is missing offchain flag");
                }
            },
        }
    }

    if any_pending {
        Ok(FinalityDecision::Wait)
    } else {
        Ok(FinalityDecision::Credit {
            credited_msat: sum_msat,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payment(state: BoxPaymentState) -> BoxPayment {
        BoxPayment {
            id: 1,
            user_id: 7,
            payment_hash: "a".repeat(64),
            amount_msat: 10_000,
            comment: None,
            state,
            payment_request: Some("lnbc100n1test".to_string()),
            lnd_add_index: Some(42),
            expires_at: 1_000,
            credited_msat: if state == BoxPaymentState::Credited {
                Some(10_000)
            } else {
                None
            },
            created_at: 400,
            updated_at: 400,
        }
    }

    fn htlc(
        chan_id: u64,
        htlc_index: u64,
        amount_msat: i64,
        state: ObservedHtlcState,
    ) -> ObservedHtlc {
        ObservedHtlc {
            chan_id,
            htlc_index,
            amount_msat,
            state,
        }
    }

    #[test]
    fn custodial_metadata_format_is_fixed() {
        let meta = match custodial_metadata("alice@dunder.example.com") {
            Ok(s) => s,
            Err(err) => panic!("serialize metadata: {err}"),
        };
        assert_eq!(
            meta,
            r#"[["text/plain","Payment to alice@dunder.example.com"],["text/identifier","alice@dunder.example.com"]]"#
        );
    }

    #[test]
    fn decide_payment_step_table() {
        let grace = 35; // e.g. 30s call timeout + 5s margin
        let hash = "a".repeat(64);
        let wrong_hash = "b".repeat(64);

        let cases: Vec<(
            &str,
            BoxPaymentState,
            LndPaymentView,
            i64,
            CustodialPaymentStep,
        )> = vec![
            (
                "unpaid + open -> wait",
                BoxPaymentState::Unpaid,
                LndPaymentView::Open,
                900,
                CustodialPaymentStep::Wait,
            ),
            (
                "unpaid + accepted -> wait",
                BoxPaymentState::Unpaid,
                LndPaymentView::Accepted,
                900,
                CustodialPaymentStep::Wait,
            ),
            (
                "unpaid + not asked -> wait",
                BoxPaymentState::Unpaid,
                LndPaymentView::NotAsked,
                900,
                CustodialPaymentStep::Wait,
            ),
            (
                "unpaid + cancelled -> expired",
                BoxPaymentState::Unpaid,
                LndPaymentView::Cancelled,
                500,
                CustodialPaymentStep::MarkExpired {
                    reason: "invoice cancelled on lnd",
                },
            ),
            (
                "unpaid + not found before expiry+grace -> wait",
                BoxPaymentState::Unpaid,
                LndPaymentView::NotFound,
                1_034,
                CustodialPaymentStep::Wait,
            ),
            (
                "unpaid + not found at exact expiry+grace -> expired",
                BoxPaymentState::Unpaid,
                LndPaymentView::NotFound,
                1_035,
                CustodialPaymentStep::MarkExpired {
                    reason: "invoice not found on lnd after expiry",
                },
            ),
            (
                "unpaid + too large -> log error",
                BoxPaymentState::Unpaid,
                LndPaymentView::TooLarge,
                900,
                CustodialPaymentStep::LogError("custodial invoice is too large to read"),
            ),
            (
                "unpaid + settled keeps only SETTLED parts (ignores cancelled earlier attempt) and allows overpayment",
                BoxPaymentState::Unpaid,
                LndPaymentView::Settled {
                    payment_hash: hash.clone(),
                    htlcs: vec![
                        htlc(10, 1, 10_000, ObservedHtlcState::Cancelled),
                        htlc(10, 2, 6_000, ObservedHtlcState::Settled),
                        htlc(20, 3, 5_500, ObservedHtlcState::Settled),
                    ],
                },
                900,
                CustodialPaymentStep::MarkSettled {
                    htlcs: vec![
                        NewBoxPaymentHtlc {
                            chan_id: 10,
                            htlc_index: 2,
                            amount_msat: 6_000,
                        },
                        NewBoxPaymentHtlc {
                            chan_id: 20,
                            htlc_index: 3,
                            amount_msat: 5_500,
                        },
                    ],
                },
            ),
            (
                "unpaid + settled with zero settled HTLCs -> log error",
                BoxPaymentState::Unpaid,
                LndPaymentView::Settled {
                    payment_hash: hash.clone(),
                    htlcs: vec![htlc(10, 1, 10_000, ObservedHtlcState::Cancelled)],
                },
                900,
                CustodialPaymentStep::LogError("settled invoice reported zero settled HTLC parts"),
            ),
            (
                "unpaid + settled below invoice amount -> log error",
                BoxPaymentState::Unpaid,
                LndPaymentView::Settled {
                    payment_hash: hash.clone(),
                    htlcs: vec![htlc(10, 1, 9_999, ObservedHtlcState::Settled)],
                },
                900,
                CustodialPaymentStep::LogError(
                    "settled HTLC parts sum to less than payment amount_msat",
                ),
            ),
            (
                "unpaid + settled negative part -> log error",
                BoxPaymentState::Unpaid,
                LndPaymentView::Settled {
                    payment_hash: hash.clone(),
                    htlcs: vec![
                        htlc(10, 1, 20_000, ObservedHtlcState::Settled),
                        htlc(10, 2, -1, ObservedHtlcState::Settled),
                    ],
                },
                900,
                CustodialPaymentStep::LogError(
                    "settled invoice has an HTLC part with a negative amount",
                ),
            ),
            (
                "unpaid + settled overflowing part sum -> log error",
                BoxPaymentState::Unpaid,
                LndPaymentView::Settled {
                    payment_hash: hash.clone(),
                    htlcs: vec![
                        htlc(10, 1, i64::MAX, ObservedHtlcState::Settled),
                        htlc(10, 2, 1, ObservedHtlcState::Settled),
                    ],
                },
                900,
                CustodialPaymentStep::LogError("settled HTLC parts sum overflows i64"),
            ),
            (
                "unpaid + settled payment_hash mismatch -> log error",
                BoxPaymentState::Unpaid,
                LndPaymentView::Settled {
                    payment_hash: wrong_hash,
                    htlcs: vec![htlc(10, 1, 10_000, ObservedHtlcState::Settled)],
                },
                900,
                CustodialPaymentStep::LogError(
                    "settled invoice payment_hash does not match stored row",
                ),
            ),
            (
                "settled -> check HTLC resolutions",
                BoxPaymentState::Settled,
                LndPaymentView::NotAsked,
                900,
                CustodialPaymentStep::CheckHtlcResolutions,
            ),
            (
                "review -> check HTLC resolutions",
                BoxPaymentState::Review,
                LndPaymentView::NotAsked,
                900,
                CustodialPaymentStep::CheckHtlcResolutions,
            ),
            (
                "credited -> wait",
                BoxPaymentState::Credited,
                LndPaymentView::NotAsked,
                900,
                CustodialPaymentStep::Wait,
            ),
            (
                "expired -> wait",
                BoxPaymentState::Expired,
                LndPaymentView::NotAsked,
                900,
                CustodialPaymentStep::Wait,
            ),
        ];

        for (label, state, view, now, expected) in cases {
            let row = sample_payment(state);
            let actual = decide_payment_step(&row, &view, now, grace);
            assert_eq!(actual, expected, "case failed: {label}");
        }
    }

    #[test]
    fn decide_finality_table() {
        let part =
            |idx: u64, amount_msat: i64, resolution: BoxHtlcResolution, offchain: Option<bool>| {
                BoxPaymentHtlc {
                    payment_id: 1,
                    chan_id: 100,
                    htlc_index: idx,
                    amount_msat,
                    resolution,
                    offchain,
                }
            };

        assert_eq!(
            decide_finality(
                BoxPaymentState::Settled,
                &[
                    part(1, 6_000, BoxHtlcResolution::Settled, Some(true)),
                    part(2, 5_000, BoxHtlcResolution::Settled, Some(true)),
                ],
            ),
            Ok(FinalityDecision::Credit {
                credited_msat: 11_000
            })
        );
        assert_eq!(
            decide_finality(
                BoxPaymentState::Settled,
                &[
                    part(1, 6_000, BoxHtlcResolution::Settled, Some(true)),
                    part(2, 5_000, BoxHtlcResolution::Pending, None),
                ],
            ),
            Ok(FinalityDecision::Wait)
        );
        // A failed or on-chain part sends the payment to review even while another part is pending.
        assert_eq!(
            decide_finality(
                BoxPaymentState::Settled,
                &[
                    part(1, 6_000, BoxHtlcResolution::Pending, None),
                    part(2, 5_000, BoxHtlcResolution::Failed, Some(true)),
                ],
            ),
            Ok(FinalityDecision::Review)
        );
        assert_eq!(
            decide_finality(
                BoxPaymentState::Settled,
                &[
                    part(1, 6_000, BoxHtlcResolution::Settled, Some(true)),
                    part(2, 5_000, BoxHtlcResolution::Settled, Some(false)),
                ],
            ),
            Ok(FinalityDecision::Review)
        );
        assert_eq!(
            decide_finality(
                BoxPaymentState::Review,
                &[part(1, 10_000, BoxHtlcResolution::Settled, Some(true))],
            ),
            Ok(FinalityDecision::Wait)
        );
        assert_eq!(
            decide_finality(BoxPaymentState::Settled, &[]),
            Ok(FinalityDecision::Wait)
        );
        assert!(
            decide_finality(
                BoxPaymentState::Settled,
                &[
                    part(1, i64::MAX, BoxHtlcResolution::Settled, Some(true)),
                    part(2, 1, BoxHtlcResolution::Settled, Some(true)),
                ],
            )
            .is_err()
        );
    }
}
