use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use lnd_grpc_rust::lnrpc::ChannelPoint as ProtoChannelPoint;
use lnd_grpc_rust::lnrpc::channel_point::FundingTxid;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinSet;

use crate::ChannelOpeningSwitch;
use crate::config::Config;
use crate::db::{
    ChannelOpenAttempt, ChannelRequest, CommittedRequests, Db, DbError, FailureKind,
    NewChannelOpenAttempt, OpenAttemptState, RecentFailedAttempts,
};
use crate::fees::{self, BalanceCheck};
use crate::hex;
use crate::lnd::{
    ChannelInitiator, Lnd, LndError, ObservedChannel, ObservedChannelList, OpenChannelParams,
    PeerChannelsSnapshot, WalletBalance,
};
use crate::random;
use crate::time;

/// Maximum number of concurrent `OpenChannelSync` RPCs in flight at once.
pub const MAX_CONCURRENT_OPENS: usize = 4;

/// Prefix of the local lnd channel memo binding a channel to its open attempt.
pub const CHANNEL_OPEN_MEMO_PREFIX: &str = "dunder-payout:";

/// Maximum UTF-8 byte length stored in `channel_open_attempt.error`.
const MAX_ATTEMPT_ERROR_BYTES: usize = 512;

/// Wait before releasing an attempt lnd explicitly rejected (re-check for a channel).
pub const DEFAULT_REJECTED_RELEASE_DELAY_SECS: u64 = 60;

/// Wait before releasing an attempt whose outcome is unknown (30 minutes).
///
/// lnd v0.21 fails a funding reservation that sees no progress for 10 minutes
/// (`lnwallet/chanfunding/wallet_assembler.go` `DefaultReservationTimeout`, swept every
/// minute by `funding/manager.go` `pruneZombieReservations`), and the initiator waits on
/// the peer twice, so an honest stalled flow is gone within about 22 minutes. This is
/// **not** a bound on a dishonest peer: every `accept_channel` it repeats refreshes the
/// reservation's timestamp (`funderProcessAcceptChannel` updates it before looking at the
/// state), so it can keep the flow alive as long as it likes and complete it later. The
/// delay is therefore only the first condition for a release; see [`ReleaseEvidence`].
pub const DEFAULT_AMBIGUOUS_RELEASE_DELAY_SECS: u64 = 30 * 60;

/// Initial per-wallet backoff after a sent attempt ends `cancelled` (5 minutes).
pub const DEFAULT_BACKOFF_BASE_SECS: u64 = 5 * 60;

/// Maximum per-wallet backoff cap (6 hours).
pub const DEFAULT_BACKOFF_CAP_SECS: u64 = 6 * 60 * 60;

/// Lookback window for counting a wallet's failed open attempts (24 hours).
pub const DEFAULT_BACKOFF_LOOKBACK_SECS: u64 = 24 * 60 * 60;

/// Client deadline for `OpenChannelSync` (120 seconds, independent of `lnd.callTimeoutSecs`).
pub const DEFAULT_OPEN_CALL_DEADLINE: Duration = Duration::from_secs(120);

/// Worker poll interval (picks up openable requests within ~1–2 seconds).
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Minimum cadence for re-checking `unknown` open attempts against lnd.
pub const DEFAULT_UNKNOWN_RECHECK_INTERVAL: Duration = Duration::from_secs(10);

/// How often an `unknown` attempt that only a human can resolve (or that is waiting for the
/// wallet to disconnect) gets a full re-check against lnd's channel lists.
pub const DEFAULT_STUCK_RECHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// How long after the wallet was seen disconnected before the channel lists are read for
/// the release decision. lnd cancels a peer's funding flows when its connection ends. On an
/// ordinary disconnect that is done before the peer leaves the peer list; when a second
/// connection from the same peer replaces the first, the peer leaves the list first and the
/// cancellation follows once the old connection's tasks have stopped. This wait covers that
/// gap and gives a message that was already being handled time to finish. It costs
/// nothing: a released attempt is followed by a backoff many times longer.
pub const DEFAULT_OFFLINE_SETTLE: Duration = Duration::from_secs(30);

/// How long a request waits after one of the guards that asks lnd (pending channel, fee
/// estimate, balance, baseline) held it back, before those guards are asked again. Keeps a
/// long fee spike or a low balance from costing several lnd calls per owed request per second.
pub const DEFAULT_GUARD_RECHECK_INTERVAL: Duration = Duration::from_secs(10);

/// Timing parameters for the channel-opening worker (not exposed in the config file).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelTimings {
    pub rejected_release_delay_secs: u64,
    pub ambiguous_release_delay_secs: u64,
    pub backoff_base_secs: u64,
    pub backoff_cap_secs: u64,
    pub backoff_lookback_secs: u64,
    pub open_call_deadline: Duration,
    pub poll_interval: Duration,
    pub unknown_recheck_interval: Duration,
    pub guard_recheck_interval: Duration,
    pub stuck_recheck_interval: Duration,
    pub offline_settle: Duration,
}

impl Default for ChannelTimings {
    fn default() -> Self {
        Self {
            rejected_release_delay_secs: DEFAULT_REJECTED_RELEASE_DELAY_SECS,
            ambiguous_release_delay_secs: DEFAULT_AMBIGUOUS_RELEASE_DELAY_SECS,
            backoff_base_secs: DEFAULT_BACKOFF_BASE_SECS,
            backoff_cap_secs: DEFAULT_BACKOFF_CAP_SECS,
            backoff_lookback_secs: DEFAULT_BACKOFF_LOOKBACK_SECS,
            open_call_deadline: DEFAULT_OPEN_CALL_DEADLINE,
            poll_interval: DEFAULT_POLL_INTERVAL,
            unknown_recheck_interval: DEFAULT_UNKNOWN_RECHECK_INTERVAL,
            guard_recheck_interval: DEFAULT_GUARD_RECHECK_INTERVAL,
            stuck_recheck_interval: DEFAULT_STUCK_RECHECK_INTERVAL,
            offline_settle: DEFAULT_OFFLINE_SETTLE,
        }
    }
}

/// Returns the local lnd channel memo that binds a channel to `attempt_id`.
pub fn attempt_memo(attempt_id: &str) -> String {
    format!("{CHANNEL_OPEN_MEMO_PREFIX}{attempt_id}")
}

/// Extracts the attempt id from a Dunder channel memo (`dunder-payout:<attempt_id>`).
pub fn parse_attempt_memo(memo: Option<&str>) -> Option<&str> {
    memo.and_then(|m| m.strip_prefix(CHANNEL_OPEN_MEMO_PREFIX))
        .filter(|id| !id.is_empty())
}

/// Validates a channel point string: 64 lower-case hex characters, `:`, and a `u32` index
/// (no leading zeros except for `0`).
pub fn is_valid_channel_point(raw: &str) -> bool {
    let Some((txid, index_str)) = raw.split_once(':') else {
        return false;
    };
    if !hex::is_lower_hex(txid, 64) {
        return false;
    }
    if index_str.is_empty()
        || !index_str.bytes().all(|b| b.is_ascii_digit())
        || (index_str.len() > 1 && index_str.starts_with('0'))
    {
        return false;
    }
    index_str.parse::<u32>().is_ok()
}

/// Parses an lnd `ChannelPoint` into `<64-lowercase-hex-txid>:<output_index>`.
///
/// Accepts either `funding_txid_str` (display order) or `funding_txid_bytes` (32 bytes in
/// Bitcoin internal/little-endian order, reversed to display order). Rejects missing,
/// wrong-length, non-hex, or all-zero txids.
pub fn parse_channel_point(cp: &ProtoChannelPoint) -> Option<String> {
    let txid_hex = match cp.funding_txid.as_ref()? {
        FundingTxid::FundingTxidStr(raw) => {
            if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let lower = raw.to_ascii_lowercase();
            if lower.bytes().all(|b| b == b'0') {
                return None;
            }
            lower
        }
        FundingTxid::FundingTxidBytes(bytes) => {
            if bytes.len() != 32 || bytes.iter().all(|&b| b == 0) {
                return None;
            }
            let mut reversed = bytes.clone();
            reversed.reverse();
            hex::encode(&reversed)
        }
    };
    Some(format!("{txid_hex}:{}", cp.output_index))
}

/// Error texts lnd v0.21 gives when a funding flow has ended without a channel because
/// of the peer: the peer refused (`funding/manager.go` "received funding error from"), the
/// peer's connection ended ("peer disconnected", from `CancelPeerReservations`), the peer
/// was not connected (`server.go` "is not online"), or the flow timed out waiting for the
/// peer ("reservation timed out waiting for peer").
const LND_REJECTION_TEXTS: [&str; 4] = [
    "received funding error from",
    "peer disconnected",
    "is not online",
    "reservation timed out waiting for peer",
];

/// Classifies a gRPC error from `OpenChannelSync`.
///
/// `Rejected` (short release delay) means lnd itself answered that the funding flow ended
/// without a channel. All three must hold:
///
/// - the status has no local source error (`from_lnd`): a broken connection or HTTP/2 error
///   reported by the gRPC client has one;
/// - the code is `UNKNOWN` (2), which is what a plain Go error from lnd's handler becomes;
/// - the message contains one of [`LND_REJECTION_TEXTS`].
///
/// The first two are not enough: the gRPC client also makes up a source-less `UNKNOWN`
/// when a response ends without a status (tonic `infer_grpc_status`), which says nothing
/// about the funding flow, and lnd does not stop a funding flow when the client goes away
/// (`rpcserver.go`: `OpenChannelSync` does not watch the request context). Matching on
/// lnd's own words fails safe: if lnd changes them, the attempt is `Ambiguous` and only
/// waits longer.
pub fn classify_grpc_error(code: i32, from_lnd: bool, message: &str) -> FailureKind {
    if from_lnd
        && code == 2
        && LND_REJECTION_TEXTS
            .iter()
            .any(|text| message.contains(text))
    {
        FailureKind::Rejected
    } else {
        FailureKind::Ambiguous
    }
}

/// Classified result of a single `OpenChannelSync` call.
///
/// Never produces `cancelled`: every failure transitions `sent -> unknown` first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenOutcome {
    Opened {
        channel_point: String,
    },
    Unknown {
        failure_kind: FailureKind,
        error: String,
    },
}

/// Pure classification of an `OpenChannelSync` RPC result.
pub fn classify_open_result(result: Result<ProtoChannelPoint, LndError>) -> OpenOutcome {
    match result {
        Ok(cp) => match parse_channel_point(&cp) {
            Some(channel_point) => OpenOutcome::Opened { channel_point },
            None => OpenOutcome::Unknown {
                failure_kind: FailureKind::Ambiguous,
                error: "OpenChannelSync returned no usable channel point".to_string(),
            },
        },
        Err(LndError::Rpc {
            code,
            message,
            from_lnd,
            ..
        }) => OpenOutcome::Unknown {
            failure_kind: classify_grpc_error(code, from_lnd, &message),
            error: truncate_error(&format!("gRPC code {code}: {message}")),
        },
        Err(err) => OpenOutcome::Unknown {
            failure_kind: FailureKind::Ambiguous,
            error: truncate_error(&err.to_string()),
        },
    }
}

/// Truncates `msg` on a UTF-8 character boundary to at most `MAX_ATTEMPT_ERROR_BYTES`.
pub fn truncate_error(msg: &str) -> String {
    if msg.len() <= MAX_ATTEMPT_ERROR_BYTES {
        return msg.to_string();
    }
    let mut end = MAX_ATTEMPT_ERROR_BYTES;
    while end > 0 && !msg.is_char_boundary(end) {
        end -= 1;
    }
    msg[..end].to_string()
}

/// Earliest `updated_at` included in the per-wallet backoff lookback window.
pub fn backoff_lookback_cutoff(now_secs: i64, timings: ChannelTimings) -> i64 {
    let lookback_i64 = i64::try_from(timings.backoff_lookback_secs).unwrap_or(i64::MAX);
    now_secs.saturating_sub(lookback_i64)
}

/// Computes the Unix timestamp until which a wallet must wait before a new open attempt,
/// or `None` if no backoff is currently in force.
///
/// With `n >= 1` sent-then-cancelled attempts in the lookback window, blocks until
/// `latest_updated_at + min(backoff_base * 2^(n - 1), backoff_cap)`. Overflow-safe.
pub fn compute_backoff_retry_at(
    failed: RecentFailedAttempts,
    now_secs: i64,
    timings: ChannelTimings,
) -> Option<i64> {
    if failed.count == 0 {
        return None;
    }
    let latest = failed.latest_updated_at?;
    let shift = (failed.count - 1).min(63) as u32;
    let delay_secs = 1u64
        .checked_shl(shift)
        .and_then(|mult| timings.backoff_base_secs.checked_mul(mult))
        .map_or(timings.backoff_cap_secs, |d| {
            d.min(timings.backoff_cap_secs)
        });
    let delay_i64 = i64::try_from(delay_secs).unwrap_or(i64::MAX);
    let retry_at = latest.saturating_add(delay_i64);
    (retry_at > now_secs).then_some(retry_at)
}

/// Pure balance guard before reserving a channel open: checks that lnd's confirmed
/// `default`-account balance minus its anchor reserve covers this channel, its estimated
/// fee, and a 10,000 sat anchor reserve, plus every other active attempt (`reserved`,
/// `sent`, `unknown`) budgeting its channel size, the configured fee ceiling, and 10,000 sat.
pub fn has_sufficient_open_balance(
    balance: WalletBalance,
    other_active_attempts: CommittedRequests,
    max_fee_sat: u64,
    required_capacity_sat: u64,
    estimated_fee_sat: u64,
) -> bool {
    fees::has_sufficient_balance(BalanceCheck {
        confirmed_balance_sat: balance.confirmed_balance_sat,
        anchor_reserve_sat: balance.anchor_reserve_sat,
        committed_capacity_sat: other_active_attempts.capacity_sat,
        committed_request_count: other_active_attempts.count,
        max_fee_sat,
        required_capacity_sat,
        estimated_fee_sat,
    })
}

/// Why an `unknown` attempt could not be resolved on this pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownReason {
    LndUnavailable,
    ReleaseDelayNotElapsed {
        release_at: i64,
    },
    /// The stored delay has passed, but this process has not itself watched the attempt
    /// for that long yet (it restarted, or the clock was set forward).
    WatchedTooShort {
        remaining_secs: u64,
    },
    /// Everything else allows a release, but the wallet has not been seen disconnected.
    PeerStillConnected,
    MatchingMemoMissingChannelPoint,
    MultipleMatchingMemos {
        count: usize,
    },
    MatchingMemoInClosingChannel {
        channel_point: String,
    },
    CorruptBaseline,
    UnidentifiedPeerChannel,
    UnexpectedOpenChannel {
        channel_point: String,
    },
    UnexpectedClosedChannel {
        channel_point: String,
    },
}

/// Coarse tag used to deduplicate log messages per attempt per reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum UnknownReasonTag {
    LndUnavailable,
    ReleaseDelayNotElapsed,
    WatchedTooShort,
    PeerStillConnected,
    MatchingMemoMissingChannelPoint,
    MultipleMatchingMemos,
    MatchingMemoInClosingChannel,
    CorruptBaseline,
    UnidentifiedPeerChannel,
    UnexpectedOpenChannel,
    UnexpectedClosedChannel,
}

impl UnknownReason {
    /// True when nothing the worker does will resolve the attempt: a human has to look.
    const fn needs_human(&self) -> bool {
        matches!(
            self,
            Self::MatchingMemoMissingChannelPoint
                | Self::MultipleMatchingMemos { .. }
                | Self::MatchingMemoInClosingChannel { .. }
                | Self::CorruptBaseline
                | Self::UnidentifiedPeerChannel
                | Self::UnexpectedOpenChannel { .. }
                | Self::UnexpectedClosedChannel { .. }
        )
    }

    const fn tag(&self) -> UnknownReasonTag {
        match self {
            Self::LndUnavailable => UnknownReasonTag::LndUnavailable,
            Self::ReleaseDelayNotElapsed { .. } => UnknownReasonTag::ReleaseDelayNotElapsed,
            Self::WatchedTooShort { .. } => UnknownReasonTag::WatchedTooShort,
            Self::PeerStillConnected => UnknownReasonTag::PeerStillConnected,
            Self::MatchingMemoMissingChannelPoint => {
                UnknownReasonTag::MatchingMemoMissingChannelPoint
            }
            Self::MultipleMatchingMemos { .. } => UnknownReasonTag::MultipleMatchingMemos,
            Self::MatchingMemoInClosingChannel { .. } => {
                UnknownReasonTag::MatchingMemoInClosingChannel
            }
            Self::CorruptBaseline => UnknownReasonTag::CorruptBaseline,
            Self::UnidentifiedPeerChannel => UnknownReasonTag::UnidentifiedPeerChannel,
            Self::UnexpectedOpenChannel { .. } => UnknownReasonTag::UnexpectedOpenChannel,
            Self::UnexpectedClosedChannel { .. } => UnknownReasonTag::UnexpectedClosedChannel,
        }
    }
}

/// Single step selected by [`decide_reconcile`] for an active open attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileDecision {
    Noop,
    WaitInFlight,
    /// `reserved` with no call in flight: never sent to lnd -> `cancelled` (`failure_kind` stays NULL).
    CancelPreSend,
    /// `sent` with no call in flight: process stopped or task lost -> `unknown` (`ambiguous`).
    MarkAmbiguous,
    /// Exactly one open or pending-open channel carries `dunder-payout:<attempt id>`.
    FinalizeOpened {
        channel_point: String,
    },
    /// The delays have passed and the channel lists are clean, but the wallet has not been
    /// seen disconnected since: make lnd drop the connection if it will, and look again.
    ConfirmPeerOffline,
    /// Every condition for a release holds -> `cancelled`.
    CancelConfirmedDead,
    /// Keep `unknown` and log once per attempt per reason.
    LeaveUnknown(UnknownReason),
}

/// What this process has itself seen that tells it an `unknown` attempt's funding flow is
/// over. Kept in memory only: after a restart it is gathered again.
///
/// lnd shows a funding flow in no RPC until the channel exists, and a peer can keep one
/// alive without limit (see [`DEFAULT_AMBIGUOUS_RELEASE_DELAY_SECS`]). What does end it for
/// certain is the peer's connection ending: lnd then cancels every funding flow with that
/// peer (`server.go` `peerTerminationWatcher` calls `fundingMgr.CancelPeerReservations`:
/// before the peer leaves the peer list on an ordinary disconnect, shortly after it when a
/// new connection from the same peer replaces the old one, which is what `offline_settle`
/// waits out), and a flow whose reservation is gone cannot be completed by a later
/// message. A channel that was completed before that is in lnd's database and shows in
/// the channel lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseEvidence {
    /// Seconds this process has known the attempt to be `unknown`, by a monotonic clock.
    /// The stored `updated_at` is wall-clock time and could be passed by a clock step.
    pub watched_secs: u64,
    /// The wallet was seen absent from lnd's peer list after both delays had passed and
    /// at least `offline_settle` before the channel lists given to the decision were read.
    pub peer_seen_offline: bool,
}

/// Pure reconciliation decision for a single open attempt.
///
/// Nothing except an exact unique memo match on an open or pending-open channel yields
/// [`ReconcileDecision::FinalizeOpened`]. An `unknown` attempt is cancelled only when all
/// of these hold: the release delay has passed by the stored time and by this process's
/// own clock, every channel point with the peer is explained by the baselines captured
/// before the attempt was reserved, and the wallet has been seen disconnected since.
pub fn decide_reconcile(
    attempt: &ChannelOpenAttempt,
    in_flight: bool,
    snapshot: Option<&PeerChannelsSnapshot>,
    acknowledged: &HashSet<String>,
    now_secs: i64,
    timings: ChannelTimings,
    evidence: ReleaseEvidence,
) -> ReconcileDecision {
    match attempt.state {
        OpenAttemptState::Opened | OpenAttemptState::Cancelled => ReconcileDecision::Noop,

        OpenAttemptState::Reserved => {
            if in_flight {
                ReconcileDecision::WaitInFlight
            } else {
                ReconcileDecision::CancelPreSend
            }
        }

        OpenAttemptState::Sent => {
            if in_flight {
                ReconcileDecision::WaitInFlight
            } else {
                ReconcileDecision::MarkAmbiguous
            }
        }

        OpenAttemptState::Unknown => {
            let Some(snapshot) = snapshot else {
                return ReconcileDecision::LeaveUnknown(UnknownReason::LndUnavailable);
            };

            let expected_memo = attempt_memo(&attempt.id);

            // 1. Check open and pending-open channels for this attempt's exact memo.
            let mut matched_points = BTreeSet::new();
            for ch in &snapshot.open_channels {
                if ch.memo.as_deref() == Some(expected_memo.as_str()) {
                    match &ch.channel_point {
                        Some(cp) => {
                            matched_points.insert(cp.as_str());
                        }
                        None => {
                            return ReconcileDecision::LeaveUnknown(
                                UnknownReason::MatchingMemoMissingChannelPoint,
                            );
                        }
                    }
                }
            }

            if matched_points.len() == 1
                && let Some(&cp) = matched_points.iter().next()
            {
                return ReconcileDecision::FinalizeOpened {
                    channel_point: cp.to_string(),
                };
            }
            if matched_points.len() > 1 {
                return ReconcileDecision::LeaveUnknown(UnknownReason::MultipleMatchingMemos {
                    count: matched_points.len(),
                });
            }

            // 2. None of the open/pending-open channels carries the memo.
            // Release delay must pass since the attempt entered `unknown`.
            let delay_secs = match attempt.failure_kind {
                Some(FailureKind::Rejected) => timings.rejected_release_delay_secs,
                Some(FailureKind::Ambiguous) | None => timings.ambiguous_release_delay_secs,
            };
            let delay_i64 = i64::try_from(delay_secs).unwrap_or(i64::MAX);
            let release_at = attempt.updated_at.saturating_add(delay_i64);
            if now_secs < release_at {
                return ReconcileDecision::LeaveUnknown(UnknownReason::ReleaseDelayNotElapsed {
                    release_at,
                });
            }
            if evidence.watched_secs < delay_secs {
                return ReconcileDecision::LeaveUnknown(UnknownReason::WatchedTooShort {
                    remaining_secs: delay_secs - evidence.watched_secs,
                });
            }

            // 3-5. Baselines must parse cleanly, every channel with the peer must carry a
            // channel point, no closing channel may carry this attempt's memo, and every
            // channel point must be explained by the attempt's baselines or acknowledgements.
            if let Err(failure) = check_snapshot_against_attempt_baselines(
                snapshot,
                &attempt.id,
                &attempt.baseline_open_channel_points,
                &attempt.baseline_closed_channel_points,
                acknowledged,
            ) {
                let reason = match failure {
                    SnapshotBaselineFailure::MatchingMemo {
                        channel_point: Some(channel_point),
                        in_closing: true,
                    } => UnknownReason::MatchingMemoInClosingChannel { channel_point },
                    SnapshotBaselineFailure::MatchingMemo {
                        channel_point: None,
                        ..
                    } => UnknownReason::UnidentifiedPeerChannel,
                    SnapshotBaselineFailure::MatchingMemo {
                        channel_point: Some(_),
                        in_closing: false,
                    } => {
                        // Step 1 already verified no open/pending-open channel carries the memo.
                        UnknownReason::UnidentifiedPeerChannel
                    }
                    SnapshotBaselineFailure::CorruptBaseline => UnknownReason::CorruptBaseline,
                    SnapshotBaselineFailure::UnidentifiedPeerChannel => {
                        UnknownReason::UnidentifiedPeerChannel
                    }
                    SnapshotBaselineFailure::UnexpectedOpenChannel { channel_point } => {
                        UnknownReason::UnexpectedOpenChannel { channel_point }
                    }
                    SnapshotBaselineFailure::UnexpectedClosedChannel { channel_point } => {
                        UnknownReason::UnexpectedClosedChannel { channel_point }
                    }
                };
                return ReconcileDecision::LeaveUnknown(reason);
            }

            // 6. The channel lists are clean. They only show channels that exist: a funding
            // flow still in progress shows nowhere. Release only once the wallet has been
            // seen disconnected, which is when lnd drops such a flow.
            if !evidence.peer_seen_offline {
                return ReconcileDecision::ConfirmPeerOffline;
            }

            ReconcileDecision::CancelConfirmedDead
        }
    }
}

/// Shared result of checking a peer's channel snapshot against one open attempt's memo,
/// baselines, and admin-acknowledged channel points (conditions 3 to 5 of reconciliation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotBaselineFailure {
    MatchingMemo {
        channel_point: Option<String>,
        in_closing: bool,
    },
    CorruptBaseline,
    UnidentifiedPeerChannel,
    UnexpectedOpenChannel {
        channel_point: String,
    },
    UnexpectedClosedChannel {
        channel_point: String,
    },
}

/// Parses an attempt's stored open and closed channel-point baselines.
pub fn parse_attempt_baselines(
    baseline_open_json: &str,
    baseline_closed_json: &str,
) -> Option<(HashSet<String>, HashSet<String>)> {
    Some((
        parse_baseline_channel_points(baseline_open_json)?,
        parse_baseline_channel_points(baseline_closed_json)?,
    ))
}

/// Returns true iff `channel_point` in `list` is explained by the attempt's baselines
/// (open/pending-open must be in `open_baseline`; closing/closed may be in either).
pub fn is_channel_in_attempt_baselines(
    list: ObservedChannelList,
    channel_point: &str,
    open_baseline: &HashSet<String>,
    closed_baseline: &HashSet<String>,
) -> bool {
    if list.is_open_side() {
        open_baseline.contains(channel_point)
    } else {
        closed_baseline.contains(channel_point) || open_baseline.contains(channel_point)
    }
}

/// Checks a peer's channel snapshot against one open attempt's memo, stored baselines,
/// and admin-acknowledged channel points.
///
/// This is the single comparison used by reconciliation (`decide_reconcile`), by guard 4 and
/// the pre-refund check (both through `check_sent_attempts_against_channels`), and by the
/// admin open-attempt inspection endpoint. An acknowledgement never makes a channel carrying the attempt's memo
/// acceptable.
pub fn check_snapshot_against_attempt_baselines(
    snapshot: &PeerChannelsSnapshot,
    attempt_id: &str,
    baseline_open_json: &str,
    baseline_closed_json: &str,
    acknowledged: &HashSet<String>,
) -> Result<(), SnapshotBaselineFailure> {
    let expected_memo = attempt_memo(attempt_id);

    // Check memos across open and closing/closed lists first: a channel carrying this
    // attempt's memo proves this attempt opened a channel even if a baseline is corrupt or
    // the channel point was somehow acknowledged.
    for ch in &snapshot.open_channels {
        if ch.memo.as_deref() == Some(expected_memo.as_str()) {
            return Err(SnapshotBaselineFailure::MatchingMemo {
                channel_point: ch.channel_point.clone(),
                in_closing: false,
            });
        }
    }
    for ch in &snapshot.closed_channels {
        if ch.memo.as_deref() == Some(expected_memo.as_str()) {
            return Err(SnapshotBaselineFailure::MatchingMemo {
                channel_point: ch.channel_point.clone(),
                in_closing: true,
            });
        }
    }

    // Baselines must parse cleanly as JSON string arrays.
    let Some((open_baseline, closed_baseline)) =
        parse_attempt_baselines(baseline_open_json, baseline_closed_json)
    else {
        return Err(SnapshotBaselineFailure::CorruptBaseline);
    };

    // Every open or pending-open channel with the peer must carry a channel point and appear
    // in the open baseline or the acknowledged set.
    for ch in &snapshot.open_channels {
        let Some(cp) = ch.channel_point.as_deref() else {
            return Err(SnapshotBaselineFailure::UnidentifiedPeerChannel);
        };
        if !open_baseline.contains(cp) && !acknowledged.contains(cp) {
            return Err(SnapshotBaselineFailure::UnexpectedOpenChannel {
                channel_point: cp.to_string(),
            });
        }
    }

    // Every waiting-close, force-closing, or closed channel must carry a channel point and
    // appear in the closed baseline, the open baseline (a pre-existing channel that closed
    // since), or the acknowledged set.
    for ch in &snapshot.closed_channels {
        let Some(cp) = ch.channel_point.as_deref() else {
            return Err(SnapshotBaselineFailure::UnidentifiedPeerChannel);
        };
        if !closed_baseline.contains(cp)
            && !open_baseline.contains(cp)
            && !acknowledged.contains(cp)
        {
            return Err(SnapshotBaselineFailure::UnexpectedClosedChannel {
                channel_point: cp.to_string(),
            });
        }
    }

    Ok(())
}

/// Dunder's judgement of a single observed wallet channel for one open attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelJudgement {
    /// Carries this attempt's memo (`dunder-payout:<attempt_id>`).
    AttemptMemo,
    /// Carries the memo of another attempt.
    OtherAttemptMemo { attempt_id: String },
    /// Present in this attempt's stored baselines.
    Baseline,
    /// Acknowledged by an admin as not belonging to this attempt.
    Acknowledged,
    /// Stored as the opened `channel_point` of another attempt or request.
    RecordedElsewhere { request_id: i64 },
    /// None of the above.
    Unexplained,
}

impl ChannelJudgement {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::AttemptMemo => "attemptMemo",
            Self::OtherAttemptMemo { .. } => "otherAttemptMemo",
            Self::Baseline => "baseline",
            Self::Acknowledged => "acknowledged",
            Self::RecordedElsewhere { .. } => "recordedElsewhere",
            Self::Unexplained => "unexplained",
        }
    }
}

/// Deduplicates channels observed across the four lnd calls in a [`PeerChannelsSnapshot`].
///
/// Entries sharing a `channel_point` are merged to the furthest lifecycle list
/// (`Closed > Closing > Open > PendingOpen`), keeping any non-empty memo and any known
/// initiator. Entries lacking a `channel_point` are kept as-is.
pub fn deduplicate_snapshot_channels(snapshot: &PeerChannelsSnapshot) -> Vec<ObservedChannel> {
    let mut by_point: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<ObservedChannel> = Vec::new();

    for ch in snapshot
        .open_channels
        .iter()
        .chain(snapshot.closed_channels.iter())
    {
        let Some(cp) = ch.channel_point.as_ref() else {
            out.push(ch.clone());
            continue;
        };
        if let Some(&idx) = by_point.get(cp) {
            let existing = &mut out[idx];
            if ch.list.lifecycle_rank() > existing.list.lifecycle_rank() {
                existing.list = ch.list;
            }
            let existing_has_memo = existing.memo.as_deref().is_some_and(|m| !m.is_empty());
            let new_has_memo = ch.memo.as_deref().is_some_and(|m| !m.is_empty());
            if (!existing_has_memo && new_has_memo)
                || (existing.memo.is_none() && ch.memo.is_some())
            {
                existing.memo.clone_from(&ch.memo);
            }
            if existing.capacity_sat == 0 && ch.capacity_sat != 0 {
                existing.capacity_sat = ch.capacity_sat;
            }
            if existing.initiator == ChannelInitiator::Unknown
                && ch.initiator != ChannelInitiator::Unknown
            {
                existing.initiator = ch.initiator;
            }
        } else {
            by_point.insert(cp.clone(), out.len());
            out.push(ch.clone());
        }
    }

    out
}

/// Computes Dunder's judgement of one observed channel for `attempt_id`.
pub fn judge_observed_channel(
    ch: &ObservedChannel,
    attempt_id: &str,
    baselines: Option<&(HashSet<String>, HashSet<String>)>,
    acknowledged: &HashSet<String>,
    recorded_elsewhere: &HashMap<String, i64>,
) -> ChannelJudgement {
    if let Some(memo_attempt_id) = parse_attempt_memo(ch.memo.as_deref()) {
        if memo_attempt_id == attempt_id {
            return ChannelJudgement::AttemptMemo;
        }
        return ChannelJudgement::OtherAttemptMemo {
            attempt_id: memo_attempt_id.to_string(),
        };
    }
    if let Some(cp) = ch.channel_point.as_deref() {
        if let Some((open_b, closed_b)) = baselines
            && is_channel_in_attempt_baselines(ch.list, cp, open_b, closed_b)
        {
            return ChannelJudgement::Baseline;
        }
        if acknowledged.contains(cp) {
            return ChannelJudgement::Acknowledged;
        }
        if let Some(&request_id) = recorded_elsewhere.get(cp) {
            return ChannelJudgement::RecordedElsewhere { request_id };
        }
    }
    ChannelJudgement::Unexplained
}

/// Returns true when lnd's own attributes of a channel leave open that this attempt opened
/// it, so that acknowledging it as unrelated could pay a request twice.
///
/// Dunder puts the attempt's memo on every payout open, and lnd reports the memo of open and
/// pending-open channels, so for those the memo decides and this returns false (the caller
/// has already refused a channel carrying this attempt's memo). A channel carrying the memo
/// of another attempt was made by that attempt's open call, in any list. What is left are
/// closing and closed channels without an attempt memo (lnd does not report the memo of a
/// closed channel): such a channel looks like the attempt's when lnd does not say the wallet
/// opened it and its capacity equals the attempt's `capacity_sat`.
pub fn looks_like_attempt_channel(
    channel: &ObservedChannel,
    carries_other_attempt_memo: bool,
    attempt_capacity_sat: i64,
) -> bool {
    !channel.list.is_open_side()
        && !carries_other_attempt_memo
        && channel.initiator != ChannelInitiator::Remote
        && channel.capacity_sat == attempt_capacity_sat
}

/// Why an admin acknowledgement of `channel_point` is refused against lnd's channel snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcknowledgeChannelCheckError {
    CorruptBaseline,
    ChannelNotFoundOnLnd,
    ChannelInBaseline,
    ChannelCarriesAttemptMemo,
    LooksLikeAttemptChannel {
        initiator: ChannelInitiator,
        capacity_sat: i64,
    },
}

/// Facts observed from lnd for a channel that passed the snapshot check for acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidatedAcknowledgeChannel {
    pub observed_list: ObservedChannelList,
    /// True when lnd's attributes leave open that the attempt opened the channel
    /// ([`looks_like_attempt_channel`]), meaning the write transaction must also confirm the
    /// channel point is stored on another attempt.
    pub matches_lnd_attrs: bool,
}

/// Checks whether `channel_point` in `snapshot` may be acknowledged as not belonging to
/// `attempt`.
pub fn validate_acknowledge_channel_on_snapshot(
    attempt: &ChannelOpenAttempt,
    snapshot: &PeerChannelsSnapshot,
    channel_point: &str,
    is_stored_on_other_attempt: bool,
) -> Result<ValidatedAcknowledgeChannel, AcknowledgeChannelCheckError> {
    let Some((open_baseline, closed_baseline)) = parse_attempt_baselines(
        &attempt.baseline_open_channel_points,
        &attempt.baseline_closed_channel_points,
    ) else {
        return Err(AcknowledgeChannelCheckError::CorruptBaseline);
    };

    let deduped = deduplicate_snapshot_channels(snapshot);
    let Some(channel) = deduped
        .iter()
        .find(|ch| ch.channel_point.as_deref() == Some(channel_point))
    else {
        return Err(AcknowledgeChannelCheckError::ChannelNotFoundOnLnd);
    };

    // Check both raw snapshot observations and the merged entry so a memo is never missed.
    let carries_this_memo = snapshot
        .open_channels
        .iter()
        .chain(snapshot.closed_channels.iter())
        .any(|obs| {
            obs.channel_point.as_deref() == Some(channel_point)
                && parse_attempt_memo(obs.memo.as_deref()) == Some(attempt.id.as_str())
        });
    if carries_this_memo {
        return Err(AcknowledgeChannelCheckError::ChannelCarriesAttemptMemo);
    }

    if is_channel_in_attempt_baselines(
        channel.list,
        channel_point,
        &open_baseline,
        &closed_baseline,
    ) {
        return Err(AcknowledgeChannelCheckError::ChannelInBaseline);
    }

    let carries_other_attempt_memo = snapshot
        .open_channels
        .iter()
        .chain(snapshot.closed_channels.iter())
        .any(|obs| {
            obs.channel_point.as_deref() == Some(channel_point)
                && parse_attempt_memo(obs.memo.as_deref())
                    .is_some_and(|id| id != attempt.id.as_str())
        });
    let matches_lnd_attrs =
        looks_like_attempt_channel(channel, carries_other_attempt_memo, attempt.capacity_sat);
    // A channel recorded as the channel of another attempt is that attempt's.
    if matches_lnd_attrs && !is_stored_on_other_attempt {
        return Err(AcknowledgeChannelCheckError::LooksLikeAttemptChannel {
            initiator: channel.initiator,
            capacity_sat: channel.capacity_sat,
        });
    }

    Ok(ValidatedAcknowledgeChannel {
        observed_list: channel.list,
        matches_lnd_attrs,
    })
}

/// Why marking an attempt opened with `channel_point` is refused against lnd's channel snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkOpenedCheckError {
    CorruptBaseline,
    ChannelNotFoundOnLnd,
    ChannelInBaseline,
    CapacityMismatch {
        channel_capacity_sat: i64,
        attempt_capacity_sat: i64,
    },
    OpenedByWallet,
    /// The channel is open or pending-open, where lnd reports memos, and does not carry this
    /// attempt's memo: Dunder did not open it for this attempt.
    ChannelLacksAttemptMemo,
    AttemptMemoOnDifferentChannel {
        other_channel_point: Option<String>,
    },
    ChannelCarriesOtherAttemptMemo {
        other_attempt_id: String,
    },
}

/// Checks whether `channel_point` in `snapshot` may be used to mark `attempt` as `opened`.
pub fn validate_mark_opened_on_snapshot(
    attempt: &ChannelOpenAttempt,
    snapshot: &PeerChannelsSnapshot,
    channel_point: &str,
) -> Result<(), MarkOpenedCheckError> {
    let Some((open_baseline, closed_baseline)) = parse_attempt_baselines(
        &attempt.baseline_open_channel_points,
        &attempt.baseline_closed_channel_points,
    ) else {
        return Err(MarkOpenedCheckError::CorruptBaseline);
    };

    if open_baseline.contains(channel_point) || closed_baseline.contains(channel_point) {
        return Err(MarkOpenedCheckError::ChannelInBaseline);
    }

    // If any channel with the wallet carries this attempt's memo, the chosen channel point
    // must be that exact channel (and no other channel may carry it).
    for obs in snapshot
        .open_channels
        .iter()
        .chain(snapshot.closed_channels.iter())
    {
        if parse_attempt_memo(obs.memo.as_deref()) == Some(attempt.id.as_str())
            && obs.channel_point.as_deref() != Some(channel_point)
        {
            return Err(MarkOpenedCheckError::AttemptMemoOnDifferentChannel {
                other_channel_point: obs.channel_point.clone(),
            });
        }
    }

    let deduped = deduplicate_snapshot_channels(snapshot);
    let Some(channel) = deduped
        .iter()
        .find(|ch| ch.channel_point.as_deref() == Some(channel_point))
    else {
        return Err(MarkOpenedCheckError::ChannelNotFoundOnLnd);
    };

    // Refuse if this channel carries the memo of any other attempt.
    for obs in snapshot
        .open_channels
        .iter()
        .chain(snapshot.closed_channels.iter())
    {
        if obs.channel_point.as_deref() == Some(channel_point)
            && let Some(other_id) = parse_attempt_memo(obs.memo.as_deref())
            && other_id != attempt.id
        {
            return Err(MarkOpenedCheckError::ChannelCarriesOtherAttemptMemo {
                other_attempt_id: other_id.to_string(),
            });
        }
    }

    // Dunder puts the attempt's memo on every payout open and lnd reports the memo of open
    // and pending-open channels: one without this attempt's memo was not opened by it. Only
    // a closing or closed channel can be the attempt's without showing the memo.
    let carries_this_memo = snapshot
        .open_channels
        .iter()
        .chain(snapshot.closed_channels.iter())
        .any(|obs| {
            obs.channel_point.as_deref() == Some(channel_point)
                && parse_attempt_memo(obs.memo.as_deref()) == Some(attempt.id.as_str())
        });
    if channel.list.is_open_side() && !carries_this_memo {
        return Err(MarkOpenedCheckError::ChannelLacksAttemptMemo);
    }

    if channel.capacity_sat != attempt.capacity_sat {
        return Err(MarkOpenedCheckError::CapacityMismatch {
            channel_capacity_sat: channel.capacity_sat,
            attempt_capacity_sat: attempt.capacity_sat,
        });
    }

    if channel.initiator == ChannelInitiator::Remote {
        return Err(MarkOpenedCheckError::OpenedByWallet);
    }

    Ok(())
}

/// Why a peer's channel snapshot does not fit the sent attempts of a request: the reason a
/// manual refund is refused, and the reason the worker does not open again (guard 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SentAttemptsChannelFailure {
    /// A channel in lnd's open, pending-open, or closing lists carries the memo of an
    /// earlier sent attempt of this request.
    MatchingMemo {
        attempt_id: String,
        channel_point: String,
    },
    /// One of the sent attempt's stored baselines could not be parsed.
    CorruptBaseline { attempt_id: String },
    /// lnd returned a channel with this wallet without a channel point.
    UnidentifiedPeerChannel { attempt_id: String },
    /// An open or pending-open channel with this wallet is not in the attempt's open baseline.
    UnexpectedOpenChannel {
        attempt_id: String,
        channel_point: String,
    },
    /// A waiting-close, force-closing, or closed channel with this wallet is not in the
    /// attempt's closed or open baselines.
    UnexpectedClosedChannel {
        attempt_id: String,
        channel_point: String,
    },
}

/// Checks a peer's channel snapshot against every sent open attempt (`failure_kind.is_some()`)
/// of a request. Used before a refund is recorded and, by the worker, before a request with
/// earlier attempts gets a new one (guard 4): both are ways of paying the request a second
/// time if one of those attempts did open a channel.
///
/// Shares the exact memo and baseline comparison with [`decide_reconcile`] (conditions 3 to
/// 5). Attempts cancelled while `reserved` (`failure_kind.is_none()`) never reached lnd and
/// are skipped. A memo match on any sent attempt takes precedence over an unexplained channel
/// or corrupt baseline on another attempt.
pub fn check_sent_attempts_against_channels(
    snapshot: &PeerChannelsSnapshot,
    attempts: &[ChannelOpenAttempt],
    acknowledged_by_attempt: &HashMap<String, HashSet<String>>,
) -> Result<(), SentAttemptsChannelFailure> {
    let mut first_other_failure: Option<SentAttemptsChannelFailure> = None;
    let empty_ack = HashSet::new();

    for attempt in attempts {
        if attempt.failure_kind.is_none() {
            continue;
        }
        let acknowledged = acknowledged_by_attempt
            .get(&attempt.id)
            .unwrap_or(&empty_ack);
        if let Err(err) = check_snapshot_against_attempt_baselines(
            snapshot,
            &attempt.id,
            &attempt.baseline_open_channel_points,
            &attempt.baseline_closed_channel_points,
            acknowledged,
        ) {
            match err {
                SnapshotBaselineFailure::MatchingMemo { channel_point, .. } => {
                    return Err(SentAttemptsChannelFailure::MatchingMemo {
                        attempt_id: attempt.id.clone(),
                        channel_point: channel_point
                            .unwrap_or_else(|| "(no channel point)".to_string()),
                    });
                }
                SnapshotBaselineFailure::CorruptBaseline => {
                    first_other_failure.get_or_insert(
                        SentAttemptsChannelFailure::CorruptBaseline {
                            attempt_id: attempt.id.clone(),
                        },
                    );
                }
                SnapshotBaselineFailure::UnidentifiedPeerChannel => {
                    first_other_failure.get_or_insert(
                        SentAttemptsChannelFailure::UnidentifiedPeerChannel {
                            attempt_id: attempt.id.clone(),
                        },
                    );
                }
                SnapshotBaselineFailure::UnexpectedOpenChannel { channel_point } => {
                    first_other_failure.get_or_insert(
                        SentAttemptsChannelFailure::UnexpectedOpenChannel {
                            attempt_id: attempt.id.clone(),
                            channel_point,
                        },
                    );
                }
                SnapshotBaselineFailure::UnexpectedClosedChannel { channel_point } => {
                    first_other_failure.get_or_insert(
                        SentAttemptsChannelFailure::UnexpectedClosedChannel {
                            attempt_id: attempt.id.clone(),
                            channel_point,
                        },
                    );
                }
            }
        }
    }

    match first_other_failure {
        Some(failure) => Err(failure),
        None => Ok(()),
    }
}

/// Returns the channel point of a channel with the peer that carries the memo of one of
/// `request_attempt_ids`, the request's earlier attempts.
///
/// Every earlier attempt of a request that can be opened is `cancelled`, which means Dunder
/// decided no channel came of it. A channel carrying such an attempt's memo says that
/// decision was wrong, and opening again would pay the request twice.
pub fn earlier_attempt_channel(
    snapshot: &PeerChannelsSnapshot,
    request_attempt_ids: &[String],
) -> Option<String> {
    snapshot
        .open_channels
        .iter()
        .chain(&snapshot.closed_channels)
        .find(|ch| {
            ch.memo
                .as_deref()
                .and_then(|memo| memo.strip_prefix(CHANNEL_OPEN_MEMO_PREFIX))
                .is_some_and(|id| request_attempt_ids.iter().any(|known| known == id))
        })
        .map(|ch| {
            ch.channel_point
                .clone()
                .unwrap_or_else(|| "(no channel point)".to_string())
        })
}

fn parse_baseline_channel_points(json: &str) -> Option<HashSet<String>> {
    let list: Vec<String> = serde_json::from_str(json).ok()?;
    Some(list.into_iter().collect())
}

/// Encodes observed channel points as a sorted, deduplicated JSON array.
/// Returns `None` if any observed channel lacks a channel point.
pub fn encode_baseline_channel_points(channels: &[ObservedChannel]) -> Option<String> {
    let mut sorted = BTreeSet::new();
    for ch in channels {
        let cp = ch.channel_point.as_deref()?;
        sorted.insert(cp);
    }
    serde_json::to_string(&sorted).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardSkipReason {
    OpeningDisabled,
    Backoff,
    PeerNotConnected,
    ActiveAttemptExists,
    PendingChannelExists,
    FeeTooHigh,
    FeeEstimateRefused,
    InsufficientBalance,
    UnidentifiedBaselineChannel,
    EarlierAttemptChannel,
    EarlierAttemptUnexplainedChannel,
}

struct CompletedOpen {
    attempt_id: String,
    request_id: i64,
    pubkey: String,
    outcome: OpenOutcome,
}

struct WorkerState {
    in_flight_tasks: JoinSet<CompletedOpen>,
    in_flight_by_task: HashMap<tokio::task::Id, (String, i64, String)>,
    in_flight_attempts: HashSet<String>,
    /// When this process first saw each attempt as `unknown` (monotonic).
    unknown_first_seen: HashMap<String, Instant>,
    /// Earliest time each `unknown` attempt is looked at again.
    unknown_next_check: HashMap<String, Instant>,
    /// When the wallet of each `unknown` attempt was seen disconnected, after its delays.
    offline_seen: HashMap<String, Instant>,
    /// Attempts waiting only for their wallet to disconnect, and their last full check.
    awaiting_offline: HashMap<String, Instant>,
    last_guard_reason: HashMap<i64, GuardSkipReason>,
    /// Requests held back by a guard that asks lnd, and when to ask again.
    guard_recheck_at: HashMap<i64, Instant>,
    last_unknown_reason: HashMap<String, UnknownReasonTag>,
    /// Number of admin-acknowledged channels last seen for each `unknown` attempt; when a
    /// new acknowledgement arrives, `unknown_next_check` is cleared so reconciliation runs
    /// right away instead of waiting for `stuck_recheck_interval`.
    last_ack_count: HashMap<String, usize>,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            in_flight_tasks: JoinSet::new(),
            in_flight_by_task: HashMap::new(),
            in_flight_attempts: HashSet::new(),
            unknown_first_seen: HashMap::new(),
            unknown_next_check: HashMap::new(),
            offline_seen: HashMap::new(),
            awaiting_offline: HashMap::new(),
            last_guard_reason: HashMap::new(),
            guard_recheck_at: HashMap::new(),
            last_unknown_reason: HashMap::new(),
            last_ack_count: HashMap::new(),
        }
    }

    fn retain_attempts(&mut self, active_ids: &HashSet<&str>) {
        self.unknown_first_seen
            .retain(|id, _| active_ids.contains(id.as_str()));
        self.unknown_next_check
            .retain(|id, _| active_ids.contains(id.as_str()));
        self.offline_seen
            .retain(|id, _| active_ids.contains(id.as_str()));
        self.awaiting_offline
            .retain(|id, _| active_ids.contains(id.as_str()));
        self.last_unknown_reason
            .retain(|id, _| active_ids.contains(id.as_str()));
        self.last_ack_count
            .retain(|id, _| active_ids.contains(id.as_str()));
    }

    fn check_again_in(&mut self, attempt_id: &str, wait: Duration) {
        self.unknown_next_check
            .insert(attempt_id.to_string(), Instant::now() + wait);
    }

    /// Records that the attempt's wallet was seen disconnected, and looks at the attempt
    /// again once lnd has had time to finish what it was doing with that connection.
    fn note_peer_offline(&mut self, attempt: &ChannelOpenAttempt, timings: ChannelTimings) {
        if !self.offline_seen.contains_key(&attempt.id) {
            log::info!(
                "unknown attempt_id={} request_id={} pubkey={}: wallet seen disconnected; lnd has dropped any funding flow with it",
                attempt.id,
                attempt.request_id,
                attempt.pubkey
            );
            self.offline_seen.insert(attempt.id.clone(), Instant::now());
        }
        self.awaiting_offline.remove(&attempt.id);
        self.check_again_in(&attempt.id, timings.offline_settle);
    }

    fn defer_guards(&mut self, request_id: i64, timings: ChannelTimings) {
        self.guard_recheck_at
            .insert(request_id, Instant::now() + timings.guard_recheck_interval);
    }

    fn log_guard_once(&mut self, req: &ChannelRequest, reason: GuardSkipReason, detail: &str) {
        if self.last_guard_reason.get(&req.id) != Some(&reason) {
            self.last_guard_reason.insert(req.id, reason);
            log::info!(
                "deferring channel open for request_id={} pubkey={}: {detail}",
                req.id,
                req.pubkey
            );
        }
    }

    fn log_unknown_once(&mut self, attempt: &ChannelOpenAttempt, reason: &UnknownReason) {
        let tag = reason.tag();
        if self.last_unknown_reason.get(&attempt.id) == Some(&tag) {
            return;
        }
        self.last_unknown_reason.insert(attempt.id.clone(), tag);
        match reason {
            UnknownReason::LndUnavailable => {
                log::warn!(
                    "unknown attempt_id={} request_id={} pubkey={}: lnd unavailable while reconciling; will retry",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey
                );
            }
            UnknownReason::ReleaseDelayNotElapsed { release_at } => {
                log::info!(
                    "unknown attempt_id={} request_id={} pubkey={} failure_kind={:?}: channel not seen yet; waiting until release_at={release_at}",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey,
                    attempt.failure_kind
                );
            }
            UnknownReason::WatchedTooShort { remaining_secs } => {
                log::info!(
                    "unknown attempt_id={} request_id={} pubkey={}: stored release delay has passed but this process has watched the attempt too briefly; waiting {remaining_secs}s more",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey
                );
            }
            UnknownReason::PeerStillConnected => {
                log::warn!(
                    "unknown attempt_id={} request_id={} pubkey={}: no channel found, but the wallet is still connected and lnd could still be running the funding flow; the attempt is released once the wallet has been seen disconnected (a human can resolve it sooner)",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey
                );
            }
            UnknownReason::MatchingMemoMissingChannelPoint => {
                log::error!(
                    "unknown attempt_id={} request_id={} pubkey={}: lnd reported a channel matching memo without a channel_point; manual resolution required",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey
                );
            }
            UnknownReason::MultipleMatchingMemos { count } => {
                log::error!(
                    "unknown attempt_id={} request_id={} pubkey={}: {count} distinct channels carry this attempt's memo; manual resolution required",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey
                );
            }
            UnknownReason::MatchingMemoInClosingChannel { channel_point } => {
                log::error!(
                    "unknown attempt_id={} request_id={} pubkey={}: closing channel {channel_point} carries this attempt's memo; manual resolution required",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey
                );
            }
            UnknownReason::CorruptBaseline => {
                log::error!(
                    "unknown attempt_id={} request_id={} pubkey={}: stored channel baseline is unreadable; manual resolution required",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey
                );
            }
            UnknownReason::UnidentifiedPeerChannel => {
                log::error!(
                    "unknown attempt_id={} request_id={} pubkey={}: lnd returned a peer channel without a channel_point; refusing to release attempt; manual resolution required",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey
                );
            }
            UnknownReason::UnexpectedOpenChannel { channel_point } => {
                log::warn!(
                    "unknown attempt_id={} request_id={} pubkey={}: new open/pending channel {channel_point} not in baseline; refusing to release attempt; manual resolution required",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey
                );
            }
            UnknownReason::UnexpectedClosedChannel { channel_point } => {
                log::warn!(
                    "unknown attempt_id={} request_id={} pubkey={}: new closing/closed channel {channel_point} not in baseline; refusing to release attempt; manual resolution required",
                    attempt.id,
                    attempt.request_id,
                    attempt.pubkey
                );
            }
        }
    }
}

/// Runs the single channel-opening worker until `shutdown_rx` fires.
///
/// This worker is the only code in Dunder that calls `OpenChannelSync` and the only code
/// that transitions `channel_open_attempt` rows. At startup it reconciles all active
/// attempts before considering any new open. On shutdown, spawned open tasks are dropped;
/// their database rows stay `sent` and are reconciled on the next start.
pub async fn run_worker(
    config: Config,
    db: Db,
    lnd: Lnd,
    opening_switch: ChannelOpeningSwitch,
    timings: ChannelTimings,
    wake: std::sync::Arc<Notify>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let mut state = WorkerState::new();

    // Startup pass: reconciles any attempts left `reserved`, `sent`, or `unknown` by a
    // previous run before opening any new channels.
    tokio::select! {
        biased;
        _ = &mut shutdown_rx => {
            log::info!("channel worker stopped cleanly");
            return;
        }
        () = Box::pin(run_pass(&config, &db, &lnd, &opening_switch, timings, &mut state)) => {}
    }

    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            Some(join_res) = state.in_flight_tasks.join_next_with_id(), if !state.in_flight_tasks.is_empty() => {
                Box::pin(handle_completed_open(&db, &mut state, join_res)).await;
            }
            () = wake.notified() => {}
            () = tokio::time::sleep(timings.poll_interval) => {}
        }

        tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            () = Box::pin(run_pass(&config, &db, &lnd, &opening_switch, timings, &mut state)) => {}
        }
    }

    // Dropping `state.in_flight_tasks` aborts every in-flight OpenChannelSync task; their
    // rows stay `sent` and are reconciled as `unknown/ambiguous` on the next start.
    drop(state.in_flight_tasks);
    log::info!("channel worker stopped cleanly");
}

async fn handle_completed_open(
    db: &Db,
    state: &mut WorkerState,
    join_res: Result<(tokio::task::Id, CompletedOpen), tokio::task::JoinError>,
) {
    let now_secs = time::unix_now_secs();
    let (attempt_id, request_id, pubkey, outcome) = match join_res {
        Ok((task_id, completed)) => {
            state.in_flight_by_task.remove(&task_id);
            state.in_flight_attempts.remove(&completed.attempt_id);
            (
                completed.attempt_id,
                completed.request_id,
                completed.pubkey,
                completed.outcome,
            )
        }
        Err(join_err) => {
            let task_id = join_err.id();
            let Some((attempt_id, request_id, pubkey)) = state.in_flight_by_task.remove(&task_id)
            else {
                log::error!("unknown open task {task_id} ended abnormally: {join_err}");
                return;
            };
            state.in_flight_attempts.remove(&attempt_id);
            (
                attempt_id,
                request_id,
                pubkey,
                OpenOutcome::Unknown {
                    failure_kind: FailureKind::Ambiguous,
                    error: truncate_error(&format!("open task ended without result: {join_err}")),
                },
            )
        }
    };

    match outcome {
        OpenOutcome::Opened { channel_point } => {
            match db
                .finalize_open_attempt(
                    attempt_id.clone(),
                    request_id,
                    OpenAttemptState::Sent,
                    channel_point.clone(),
                    now_secs,
                )
                .await
            {
                Ok(true) => {
                    log::info!(
                        "attempt_id={attempt_id} request_id={request_id} pubkey={pubkey} opened channel {channel_point}"
                    );
                }
                Ok(false) => {
                    log::warn!(
                        "attempt_id={attempt_id} request_id={request_id} finalize CAS returned false after OpenChannelSync OK ({channel_point})"
                    );
                }
                Err(DbError::Closed) => {}
                Err(err) => {
                    // Row remains `sent` (no longer in-flight), so the next reconcile pass
                    // moves it to `unknown/ambiguous` and matches the channel by memo.
                    log::error!(
                        "attempt_id={attempt_id} request_id={request_id} failed to finalize opened channel {channel_point}: {err}"
                    );
                }
            }
        }
        OpenOutcome::Unknown {
            failure_kind,
            error,
        } => {
            match db
                .mark_open_attempt_unknown(
                    attempt_id.clone(),
                    failure_kind,
                    Some(error.clone()),
                    now_secs,
                )
                .await
            {
                Ok(true) => {
                    log::warn!(
                        "attempt_id={attempt_id} request_id={request_id} pubkey={pubkey} state sent -> unknown ({failure_kind}): {error}"
                    );
                }
                Ok(false) => {
                    log::warn!(
                        "attempt_id={attempt_id} request_id={request_id} mark_open_attempt_unknown CAS returned false"
                    );
                }
                Err(DbError::Closed) => {}
                Err(err) => {
                    log::error!(
                        "attempt_id={attempt_id} request_id={request_id} failed to record unknown outcome: {err}"
                    );
                }
            }
        }
    }
}

/// What one pass has learned from lnd, shared by every step of the pass.
struct PassCtx {
    /// lnd's connected peers, read at most once per pass (and again after a disconnect).
    peers: Option<HashSet<String>>,
    /// An lnd call failed in this pass. The rest of the pass makes no further lnd calls:
    /// with lnd down or slow, each would wait for its timeout, and results of open calls
    /// that have come back would wait behind them.
    lnd_failed: bool,
}

impl PassCtx {
    const fn new() -> Self {
        Self {
            peers: None,
            lnd_failed: false,
        }
    }

    async fn is_connected(&mut self, lnd: &Lnd, pubkey: &str) -> Result<bool, LndError> {
        if self.peers.is_none() {
            match lnd.list_peer_pubkeys().await {
                Ok(set) => self.peers = Some(set),
                Err(err) => {
                    self.lnd_failed = true;
                    return Err(err);
                }
            }
        }
        Ok(self.peers.as_ref().is_some_and(|set| set.contains(pubkey)))
    }
}

/// Records the results of open calls that have come back, without waiting for any.
async fn record_completed_opens(db: &Db, state: &mut WorkerState) {
    while let Some(join_res) = state.in_flight_tasks.try_join_next_with_id() {
        Box::pin(handle_completed_open(db, state, join_res)).await;
    }
}

async fn run_pass(
    config: &Config,
    db: &Db,
    lnd: &Lnd,
    opening_switch: &ChannelOpeningSwitch,
    timings: ChannelTimings,
    state: &mut WorkerState,
) {
    let active_attempts = match db.list_active_open_attempts().await {
        Ok(rows) => rows,
        Err(DbError::Closed) => return,
        Err(err) => {
            log::warn!("channel pass failed to list active open attempts: {err}");
            return;
        }
    };

    // Prune per-attempt tracking maps for attempts that are no longer active.
    let active_ids: HashSet<&str> = active_attempts.iter().map(|a| a.id.as_str()).collect();
    state.retain_attempts(&active_ids);

    let mut ctx = PassCtx::new();

    // Step 1: Reconcile every active attempt before considering any new open.
    // Reconciling runs even when channel opening is disabled or paused.
    let mut active_pubkeys: HashSet<String> = HashSet::new();
    for attempt in &active_attempts {
        record_completed_opens(db, state).await;
        let still_active = reconcile_attempt(db, lnd, timings, state, &mut ctx, attempt).await;
        if still_active {
            active_pubkeys.insert(attempt.pubkey.clone());
        }
    }

    // Step 2: Consider openable requests, oldest first, each wallet at most one attempt at a time.
    let openable = match db.list_openable_requests().await {
        Ok(rows) => rows,
        Err(DbError::Closed) => return,
        Err(err) => {
            log::warn!("channel pass failed to list openable requests: {err}");
            return;
        }
    };

    let openable_ids: HashSet<i64> = openable.iter().map(|r| r.id).collect();
    state
        .last_guard_reason
        .retain(|id, _| openable_ids.contains(id));
    state
        .guard_recheck_at
        .retain(|id, _| openable_ids.contains(id));

    if openable.is_empty() {
        return;
    }

    // Guard 1: opening is switched on (both config and runtime switch allow it).
    if !opening_switch.is_enabled() {
        let detail = if !opening_switch.config_enabled() {
            "channel.openingEnabled is false"
        } else {
            "channel opening is paused"
        };
        for req in &openable {
            state.log_guard_once(req, GuardSkipReason::OpeningDisabled, detail);
        }
        return;
    }

    for req in openable {
        record_completed_opens(db, state).await;
        if ctx.lnd_failed {
            return;
        }
        if !opening_switch.is_enabled() {
            return;
        }
        if state.in_flight_attempts.len() >= MAX_CONCURRENT_OPENS {
            break;
        }

        if active_pubkeys.contains(&req.pubkey) {
            state.log_guard_once(
                &req,
                GuardSkipReason::ActiveAttemptExists,
                "wallet already has an active open attempt",
            );
            continue;
        }

        // Guard 2: wallet is a connected peer (ListPeers read once per pass). Checked
        // before anything that costs a query or an lnd call per request: most owed wallets
        // that cannot be opened for are simply offline.
        match ctx.is_connected(lnd, &req.pubkey).await {
            Ok(true) => {}
            Ok(false) => {
                state.log_guard_once(
                    &req,
                    GuardSkipReason::PeerNotConnected,
                    "wallet is not connected as a peer",
                );
                continue;
            }
            Err(err) => {
                log::warn!("channel pass ListPeers failed: {err}");
                return;
            }
        }

        // Guard 3: per-wallet backoff from stored sent-then-cancelled attempts.
        let now_secs = time::unix_now_secs();
        let cutoff = backoff_lookback_cutoff(now_secs, timings);
        let recent_failed = match db
            .recent_failed_open_attempts(req.pubkey.clone(), cutoff)
            .await
        {
            Ok(f) => f,
            Err(DbError::Closed) => return,
            Err(err) => {
                log::warn!(
                    "channel pass failed to read backoff history for request_id={}: {err}",
                    req.id
                );
                continue;
            }
        };
        if let Some(retry_at) = compute_backoff_retry_at(recent_failed, now_secs, timings) {
            state.log_guard_once(
                &req,
                GuardSkipReason::Backoff,
                &format!("wallet in backoff until {retry_at}"),
            );
            continue;
        }

        // The guards below ask lnd about this request alone. A request one of them held
        // back is not asked about again until the recheck interval has passed.
        if state
            .guard_recheck_at
            .get(&req.id)
            .is_some_and(|at| Instant::now() < *at)
        {
            continue;
        }

        match Box::pin(guard_and_open(config, db, lnd, timings, state, &req)).await {
            GuardOutcome::Opened => {
                active_pubkeys.insert(req.pubkey.clone());
                state.last_guard_reason.remove(&req.id);
            }
            GuardOutcome::Held => state.defer_guards(req.id, timings),
            GuardOutcome::LndFailed => {
                state.defer_guards(req.id, timings);
                ctx.lnd_failed = true;
            }
            GuardOutcome::DbClosed => return,
        }
    }
}

enum GuardOutcome {
    /// An attempt was stored (and, unless marking it `sent` failed, the open call sent).
    Opened,
    /// A guard held the request back; nothing was stored.
    Held,
    /// An lnd call failed; nothing was stored.
    LndFailed,
    DbClosed,
}

/// Runs the guards that ask lnd about one request and, when they pass, reserves and sends
/// the open.
async fn guard_and_open(
    config: &Config,
    db: &Db,
    lnd: &Lnd,
    timings: ChannelTimings,
    state: &mut WorkerState,
    req: &ChannelRequest,
) -> GuardOutcome {
    let Ok(capacity_sat) = u64::try_from(req.capacity_sat) else {
        log::error!(
            "invalid negative capacity_sat {} on request_id={}",
            req.capacity_sat,
            req.id
        );
        return GuardOutcome::Held;
    };

    // Guard 4: no pending-open channel with this peer, and no channel left by an earlier
    // attempt of this request. The same read is the baseline for the new attempt.
    let baseline = match lnd.peer_channels_snapshot(&req.pubkey).await {
        Ok(snap) => snap,
        Err(err) => {
            log::warn!(
                "baseline snapshot failed before reserving request_id={} pubkey={}: {err}",
                req.id,
                req.pubkey
            );
            return GuardOutcome::LndFailed;
        }
    };
    if baseline.pending_open_count > 0 {
        state.log_guard_once(
            req,
            GuardSkipReason::PendingChannelExists,
            "peer already has a pending-open channel on lnd",
        );
        return GuardOutcome::Held;
    }
    let earlier = match db.load_refund_precheck(req.id).await {
        Ok(Some(earlier)) => earlier,
        Ok(None) => {
            log::error!("request_id={} disappeared before reserving", req.id);
            return GuardOutcome::Held;
        }
        Err(DbError::Closed) => return GuardOutcome::DbClosed,
        Err(err) => {
            log::warn!(
                "failed to read earlier attempts of request_id={}: {err}",
                req.id
            );
            return GuardOutcome::Held;
        }
    };
    let earlier_ids: Vec<String> = earlier.attempts.iter().map(|a| a.id.clone()).collect();
    if let Some(channel_point) = earlier_attempt_channel(&baseline, &earlier_ids) {
        if state.last_guard_reason.get(&req.id) != Some(&GuardSkipReason::EarlierAttemptChannel) {
            log::error!(
                "request_id={} pubkey={}: channel {channel_point} carries the memo of an earlier, cancelled attempt of this request; not opening again; manual resolution required",
                req.id,
                req.pubkey
            );
        }
        state
            .last_guard_reason
            .insert(req.id, GuardSkipReason::EarlierAttemptChannel);
        return GuardOutcome::Held;
    }
    // The memo check cannot see a channel that has fully closed: lnd reports no memo for
    // it. So every earlier attempt that reached lnd is held to the comparison that released
    // it, on the lists as they are now: a channel with the wallet that the attempt's
    // baselines and acknowledgements do not explain may be that attempt's channel turning
    // up late, and opening again would pay the request twice.
    if let Err(failure) = check_sent_attempts_against_channels(
        &baseline,
        &earlier.attempts,
        &earlier.acknowledged_by_attempt,
    ) {
        if state.last_guard_reason.get(&req.id)
            != Some(&GuardSkipReason::EarlierAttemptUnexplainedChannel)
        {
            log::error!(
                "request_id={} pubkey={}: not opening again, the wallet's channels are not explained for an earlier attempt of this request ({failure:?}); manual resolution required",
                req.id,
                req.pubkey
            );
        }
        state
            .last_guard_reason
            .insert(req.id, GuardSkipReason::EarlierAttemptUnexplainedChannel);
        return GuardOutcome::Held;
    }
    let (Some(baseline_open_json), Some(baseline_closed_json)) = (
        encode_baseline_channel_points(&baseline.open_channels),
        encode_baseline_channel_points(&baseline.closed_channels),
    ) else {
        state.log_guard_once(
            req,
            GuardSkipReason::UnidentifiedBaselineChannel,
            "lnd reported a peer channel without a channel_point during baseline capture",
        );
        return GuardOutcome::Held;
    };

    // Guard 5: fresh on-chain fee estimate. The open uses one sat/vbyte more than lnd
    // reports (see `fees::open_fee_from_estimate`); that rate and the fee it implies must
    // be within the ceilings, and that exact rate is passed to OpenChannelSync.
    let open_fee = match lnd.estimate_open_fee(capacity_sat).await {
        Ok(est) => est,
        // lnd answered, and the answer is about this request alone (for example its
        // coins do not cover this channel's size). Other requests are still tried.
        Err(err) if err.is_refusal() => {
            state.log_guard_once(
                req,
                GuardSkipReason::FeeEstimateRefused,
                &format!("lnd gave no usable on-chain fee estimate: {err}"),
            );
            return GuardOutcome::Held;
        }
        Err(err) => {
            log::warn!(
                "channel pass EstimateFee failed for request_id={}: {err}",
                req.id
            );
            return GuardOutcome::LndFailed;
        }
    };
    if fees::is_fee_too_high(open_fee, &config.on_chain_fee) {
        state.log_guard_once(
            req,
            GuardSkipReason::FeeTooHigh,
            &format!(
                "on-chain fee {} sat ({} sat/vB) exceeds configured ceiling",
                open_fee.fee_sat, open_fee.fee_rate_sat_per_vbyte
            ),
        );
        return GuardOutcome::Held;
    }

    // Guard 6: confirmed default-account balance covers this channel + other active attempts.
    let balance = match lnd.wallet_balance().await {
        Ok(b) => b,
        Err(err) => {
            log::warn!(
                "channel pass WalletBalance failed for request_id={}: {err}",
                req.id
            );
            return GuardOutcome::LndFailed;
        }
    };
    let other_active = match db.active_open_attempts_budget().await {
        Ok(b) => b,
        Err(DbError::Closed) => return GuardOutcome::DbClosed,
        Err(err) => {
            log::warn!("channel pass failed to query active open attempts budget: {err}");
            return GuardOutcome::Held;
        }
    };
    if !has_sufficient_open_balance(
        balance,
        other_active,
        config.on_chain_fee.max_fee_sat,
        capacity_sat,
        open_fee.fee_sat,
    ) {
        state.log_guard_once(
            req,
            GuardSkipReason::InsufficientBalance,
            &format!(
                "confirmed balance {} sat (anchor reserve {} sat) does not cover channel {} sat + fee {} sat and {} other active attempt(s)",
                balance.confirmed_balance_sat,
                balance.anchor_reserve_sat,
                capacity_sat,
                open_fee.fee_sat,
                other_active.count
            ),
        );
        return GuardOutcome::Held;
    }

    // Reserve -> mark sent -> spawn OpenChannelSync.
    if Box::pin(reserve_and_spawn_open(
        config,
        db,
        timings,
        lnd,
        state,
        req,
        (baseline_open_json, baseline_closed_json),
        open_fee.fee_rate_sat_per_vbyte,
    ))
    .await
    {
        GuardOutcome::Opened
    } else {
        GuardOutcome::Held
    }
}

/// How often and how many times the peer list is read after asking lnd to disconnect a
/// peer, to see it gone before it reconnects.
const OFFLINE_POLL_INTERVAL: Duration = Duration::from_millis(100);
const OFFLINE_POLL_ATTEMPTS: u32 = 20;

/// Reconciles one active attempt. Returns `true` if the attempt remains active (so the
/// wallet should not start another open on this pass).
async fn reconcile_attempt(
    db: &Db,
    lnd: &Lnd,
    timings: ChannelTimings,
    state: &mut WorkerState,
    ctx: &mut PassCtx,
    attempt: &ChannelOpenAttempt,
) -> bool {
    let in_flight = state.in_flight_attempts.contains(&attempt.id);
    let mut evidence = ReleaseEvidence {
        watched_secs: 0,
        peer_seen_offline: false,
    };

    let mut acknowledged: HashSet<String> = HashSet::new();

    let snapshot = if attempt.state == OpenAttemptState::Unknown {
        // The monotonic clock for this attempt starts the first time this process sees it.
        let first_seen = *state
            .unknown_first_seen
            .entry(attempt.id.clone())
            .or_insert_with(Instant::now);

        // Read admin-acknowledged channel points on every pass; if an admin acknowledged a
        // new channel since the last check, drop the stuck-recheck wait so reconciliation
        // re-evaluates immediately on the wake.
        acknowledged = match db
            .list_attempt_acknowledged_channel_points(attempt.id.clone())
            .await
        {
            Ok(set) => set,
            Err(DbError::Closed) => return true,
            Err(err) => {
                log::warn!(
                    "failed to load acknowledged channels for attempt_id={}: {err}",
                    attempt.id
                );
                return true;
            }
        };
        let prev_ack_count = state
            .last_ack_count
            .insert(attempt.id.clone(), acknowledged.len());
        if prev_ack_count.is_some_and(|prev| prev != acknowledged.len()) {
            state.unknown_next_check.remove(&attempt.id);
            state.last_unknown_reason.remove(&attempt.id);
        }

        if state
            .unknown_next_check
            .get(&attempt.id)
            .is_some_and(|at| Instant::now() < *at)
        {
            return true;
        }
        if ctx.lnd_failed {
            return true;
        }

        // Waiting only for the wallet to disconnect: look at the peer list, which is
        // cheap, and read the channel lists again only now and then.
        if let Some(last_full_check) = state.awaiting_offline.get(&attempt.id).copied() {
            match ctx.is_connected(lnd, &attempt.pubkey).await {
                Ok(false) => {
                    state.note_peer_offline(attempt, timings);
                    return true;
                }
                Ok(true) if last_full_check.elapsed() < timings.stuck_recheck_interval => {
                    state.check_again_in(&attempt.id, timings.unknown_recheck_interval);
                    return true;
                }
                // A full check follows. It puts the attempt back on this list if the
                // wallet being connected is still the only thing in the way.
                Ok(true) => {
                    state.awaiting_offline.remove(&attempt.id);
                }
                Err(err) => {
                    log::warn!(
                        "ListPeers failed while reconciling attempt_id={}: {err}",
                        attempt.id
                    );
                    state.check_again_in(&attempt.id, timings.unknown_recheck_interval);
                    return true;
                }
            }
        }

        // Read before the channel lists, so that the lists are newer than the evidence.
        evidence = ReleaseEvidence {
            watched_secs: first_seen.elapsed().as_secs(),
            peer_seen_offline: state
                .offline_seen
                .get(&attempt.id)
                .is_some_and(|at| at.elapsed() >= timings.offline_settle),
        };

        match lnd.peer_channels_snapshot(&attempt.pubkey).await {
            Ok(snap) => Some(snap),
            Err(err) => {
                log::warn!(
                    "reconcile snapshot failed for attempt_id={} pubkey={}: {err}",
                    attempt.id,
                    attempt.pubkey
                );
                ctx.lnd_failed = true;
                state.check_again_in(&attempt.id, timings.unknown_recheck_interval);
                state.log_unknown_once(attempt, &UnknownReason::LndUnavailable);
                return true;
            }
        }
    } else {
        None
    };

    let now_secs = time::unix_now_secs();
    let decision = decide_reconcile(
        attempt,
        in_flight,
        snapshot.as_ref(),
        &acknowledged,
        now_secs,
        timings,
        evidence,
    );

    match decision {
        ReconcileDecision::Noop => false,
        ReconcileDecision::WaitInFlight => true,

        ReconcileDecision::CancelPreSend => {
            match db
                .cancel_open_attempt(
                    attempt.id.clone(),
                    OpenAttemptState::Reserved,
                    Some("cancelled pre-send reservation that never reached lnd".to_string()),
                    now_secs,
                )
                .await
            {
                Ok(true) => {
                    log::info!(
                        "attempt_id={} request_id={} pubkey={} state reserved -> cancelled (never sent)",
                        attempt.id,
                        attempt.request_id,
                        attempt.pubkey
                    );
                    false
                }
                Ok(false) | Err(DbError::Closed) => true,
                Err(err) => {
                    log::error!("failed to cancel pre-send attempt_id={}: {err}", attempt.id);
                    true
                }
            }
        }

        ReconcileDecision::MarkAmbiguous => {
            match db
                .mark_open_attempt_unknown(
                    attempt.id.clone(),
                    FailureKind::Ambiguous,
                    Some(
                        "open call was not in flight in this process (previous run stopped)"
                            .to_string(),
                    ),
                    now_secs,
                )
                .await
            {
                Ok(true) => {
                    log::warn!(
                        "attempt_id={} request_id={} pubkey={} state sent -> unknown (ambiguous; not in flight)",
                        attempt.id,
                        attempt.request_id,
                        attempt.pubkey
                    );
                    // Re-check immediately on this pass in case the channel already exists on lnd.
                    let mut updated = attempt.clone();
                    updated.state = OpenAttemptState::Unknown;
                    updated.failure_kind = Some(FailureKind::Ambiguous);
                    updated.updated_at = now_secs;
                    Box::pin(reconcile_attempt(db, lnd, timings, state, ctx, &updated)).await
                }
                Ok(false) | Err(DbError::Closed) => true,
                Err(err) => {
                    log::error!(
                        "failed to move orphaned sent attempt_id={} to unknown: {err}",
                        attempt.id
                    );
                    true
                }
            }
        }

        ReconcileDecision::FinalizeOpened { channel_point } => {
            match db
                .finalize_open_attempt(
                    attempt.id.clone(),
                    attempt.request_id,
                    OpenAttemptState::Unknown,
                    channel_point.clone(),
                    now_secs,
                )
                .await
            {
                Ok(true) => {
                    log::info!(
                        "attempt_id={} request_id={} pubkey={} reconciled unknown -> opened via memo ({channel_point})",
                        attempt.id,
                        attempt.request_id,
                        attempt.pubkey
                    );
                    false
                }
                Ok(false) | Err(DbError::Closed) => true,
                Err(err) => {
                    log::error!(
                        "failed to finalize reconciled attempt_id={} channel_point={channel_point}: {err}",
                        attempt.id
                    );
                    true
                }
            }
        }

        ReconcileDecision::ConfirmPeerOffline => {
            Box::pin(confirm_peer_offline(lnd, timings, state, ctx, attempt)).await;
            true
        }

        ReconcileDecision::CancelConfirmedDead => {
            match db
                .cancel_open_attempt(
                    attempt.id.clone(),
                    OpenAttemptState::Unknown,
                    None,
                    now_secs,
                )
                .await
            {
                Ok(true) => {
                    log::warn!(
                        "attempt_id={} request_id={} pubkey={} state unknown -> cancelled (delay passed, channel lists clean, wallet seen disconnected)",
                        attempt.id,
                        attempt.request_id,
                        attempt.pubkey
                    );
                    false
                }
                Ok(false) | Err(DbError::Closed) => true,
                Err(err) => {
                    log::error!(
                        "failed to cancel confirmed-dead attempt_id={}: {err}",
                        attempt.id
                    );
                    true
                }
            }
        }

        ReconcileDecision::LeaveUnknown(reason) => {
            let recheck_in = match reason {
                UnknownReason::ReleaseDelayNotElapsed { release_at } => {
                    let wait_secs = u64::try_from(release_at.saturating_sub(now_secs)).unwrap_or(0);
                    timings
                        .unknown_recheck_interval
                        .min(Duration::from_secs(wait_secs))
                }
                UnknownReason::WatchedTooShort { remaining_secs } => timings
                    .unknown_recheck_interval
                    .min(Duration::from_secs(remaining_secs)),
                ref other if other.needs_human() => timings.stuck_recheck_interval,
                _ => timings.unknown_recheck_interval,
            };
            state.check_again_in(&attempt.id, recheck_in);
            state.log_unknown_once(attempt, &reason);
            true
        }
    }
}

/// Makes sure the wallet has been disconnected since the attempt's delays passed.
///
/// If the wallet is not connected now, that is the evidence. If it is, lnd is asked to
/// disconnect it (the wallet reconnects by itself) and the peer list is read until it is
/// gone. If lnd will not disconnect it, or it is back before it was seen gone, the attempt
/// waits until the wallet is seen offline on its own, or a human resolves it. While it
/// waits, each full re-check (every `stuck_recheck_interval`) asks lnd to disconnect the
/// wallet again.
async fn confirm_peer_offline(
    lnd: &Lnd,
    timings: ChannelTimings,
    state: &mut WorkerState,
    ctx: &mut PassCtx,
    attempt: &ChannelOpenAttempt,
) {
    // The peer list of this pass may have been read before the attempt's delays passed.
    ctx.peers = None;
    match ctx.is_connected(lnd, &attempt.pubkey).await {
        Ok(false) => {
            state.note_peer_offline(attempt, timings);
            return;
        }
        Ok(true) => {}
        Err(err) => {
            log::warn!(
                "ListPeers failed while reconciling attempt_id={}: {err}",
                attempt.id
            );
            state.check_again_in(&attempt.id, timings.unknown_recheck_interval);
            return;
        }
    }

    match lnd.disconnect_peer(&attempt.pubkey).await {
        Ok(()) => {
            // The peer list read earlier in this pass is no longer true.
            ctx.peers = None;
            for _ in 0..OFFLINE_POLL_ATTEMPTS {
                match lnd.list_peer_pubkeys().await {
                    Ok(peers) if !peers.contains(&attempt.pubkey) => {
                        state.note_peer_offline(attempt, timings);
                        return;
                    }
                    Ok(_) => tokio::time::sleep(OFFLINE_POLL_INTERVAL).await,
                    Err(err) => {
                        log::warn!(
                            "ListPeers failed after disconnecting pubkey={}: {err}",
                            attempt.pubkey
                        );
                        ctx.lnd_failed = true;
                        break;
                    }
                }
            }
        }
        Err(err) => {
            log::info!(
                "attempt_id={} pubkey={}: lnd did not disconnect the wallet: {err}",
                attempt.id,
                attempt.pubkey
            );
            if !err.is_refusal() {
                ctx.lnd_failed = true;
            }
        }
    }

    state
        .awaiting_offline
        .insert(attempt.id.clone(), Instant::now());
    state.check_again_in(&attempt.id, timings.unknown_recheck_interval);
    state.log_unknown_once(attempt, &UnknownReason::PeerStillConnected);
}

/// Reserves the attempt with the given baselines, marks it `sent`, and spawns
/// `OpenChannelSync`. Returns `true` if a new attempt was reserved (even if marking `sent`
/// failed, so this pass does not touch the wallet again until the next reconcile).
#[allow(clippy::too_many_arguments)]
async fn reserve_and_spawn_open(
    config: &Config,
    db: &Db,
    timings: ChannelTimings,
    lnd: &Lnd,
    state: &mut WorkerState,
    req: &ChannelRequest,
    (baseline_open_json, baseline_closed_json): (String, String),
    sat_per_vbyte: u64,
) -> bool {
    let attempt_id = match random::random_hex::<16>() {
        Ok(id) => id,
        Err(err) => {
            log::error!("failed to generate open attempt id: {err}");
            return false;
        }
    };

    // Step 2: Insert attempt as `reserved` in one DB transaction (triggers re-check request).
    let now_secs = time::unix_now_secs();
    let new_attempt = NewChannelOpenAttempt {
        id: attempt_id,
        request_id: req.id,
        pubkey: req.pubkey.clone(),
        capacity_sat: req.capacity_sat,
        push_sat: req.push_sat,
        zero_conf: config.channel.zero_conf,
        taproot: config.channel.taproot,
        baseline_open_channel_points: baseline_open_json,
        baseline_closed_channel_points: baseline_closed_json,
        created_at: now_secs,
    };

    let attempt = match db.reserve_channel_open_attempt(new_attempt).await {
        Ok(stored) => stored,
        Err(DbError::Closed) => return false,
        Err(err) => {
            log::warn!(
                "failed to reserve channel_open_attempt for request_id={}: {err}",
                req.id
            );
            return false;
        }
    };

    // Step 3: Mark as `sent` BEFORE spawning OpenChannelSync.
    let marked_sent = match db
        .mark_open_attempt_sent(attempt.id.clone(), time::unix_now_secs())
        .await
    {
        Ok(moved) => moved,
        Err(DbError::Closed) => return true,
        Err(err) => {
            log::error!(
                "failed to mark attempt_id={} request_id={} as sent (leaving reserved for reconcile): {err}",
                attempt.id,
                attempt.request_id
            );
            return true;
        }
    };
    if !marked_sent {
        log::warn!(
            "mark_open_attempt_sent CAS returned false for attempt_id={} request_id={}",
            attempt.id,
            attempt.request_id
        );
        return true;
    }

    // Step 4: Spawn OpenChannelSync reading ALL amounts and flags from the stored attempt row.
    let memo = attempt_memo(&attempt.id);
    log::info!(
        "attempt_id={} request_id={} pubkey={} sending OpenChannelSync capacity_sat={} push_sat={} sat_per_vbyte={} zero_conf={} taproot={}",
        attempt.id,
        attempt.request_id,
        attempt.pubkey,
        attempt.capacity_sat,
        attempt.push_sat,
        sat_per_vbyte,
        attempt.zero_conf,
        attempt.taproot
    );

    let call_params = OpenChannelParams {
        pubkey: attempt.pubkey.clone(),
        capacity_sat: attempt.capacity_sat,
        push_sat: attempt.push_sat,
        sat_per_vbyte,
        zero_conf: attempt.zero_conf,
        taproot: attempt.taproot,
        memo,
    };
    let lnd_clone = lnd.clone();
    let deadline = timings.open_call_deadline;
    let task_attempt_id = attempt.id.clone();
    let task_request_id = attempt.request_id;
    let task_pubkey = attempt.pubkey.clone();

    let abort_handle = state.in_flight_tasks.spawn(async move {
        let res = lnd_clone.open_channel_sync(call_params, deadline).await;
        let outcome = classify_open_result(res);
        CompletedOpen {
            attempt_id: task_attempt_id,
            request_id: task_request_id,
            pubkey: task_pubkey,
            outcome,
        }
    });
    let task_id = abort_handle.id();
    state.in_flight_attempts.insert(attempt.id.clone());
    state
        .in_flight_by_task
        .insert(task_id, (attempt.id, attempt.request_id, attempt.pubkey));

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const ATTEMPT_ID: &str = "0123456789abcdef0123456789abcdef";
    const NOW: i64 = 1_700_005_000;

    /// Evidence that allows a release: watched long enough, wallet seen disconnected.
    const READY: ReleaseEvidence = ReleaseEvidence {
        watched_secs: 7 * 24 * 3_600,
        peer_seen_offline: true,
    };

    fn sample_attempt(
        state: OpenAttemptState,
        failure_kind: Option<FailureKind>,
    ) -> ChannelOpenAttempt {
        ChannelOpenAttempt {
            id: ATTEMPT_ID.to_string(),
            request_id: 7,
            pubkey: format!("02{}", "1".repeat(64)),
            state,
            capacity_sat: 1_010_000,
            push_sat: 995_000,
            zero_conf: true,
            taproot: true,
            baseline_open_channel_points: r#"["aaaa:0"]"#.to_string(),
            baseline_closed_channel_points: r#"["bbbb:1"]"#.to_string(),
            channel_point: None,
            failure_kind,
            error: None,
            created_at: NOW - 2_000,
            updated_at: NOW - 2_000,
        }
    }

    fn obs(
        channel_point: Option<&str>,
        memo: Option<String>,
        list: ObservedChannelList,
        capacity_sat: i64,
        initiator: ChannelInitiator,
    ) -> ObservedChannel {
        ObservedChannel {
            channel_point: channel_point.map(str::to_string),
            memo,
            list,
            capacity_sat,
            initiator,
        }
    }

    fn obs_open(cp: Option<&str>, memo: Option<String>) -> ObservedChannel {
        obs(
            cp,
            memo,
            ObservedChannelList::Open,
            1_010_000,
            ChannelInitiator::Local,
        )
    }

    fn obs_closed(cp: Option<&str>, memo: Option<String>) -> ObservedChannel {
        obs(
            cp,
            memo,
            ObservedChannelList::Closed,
            1_010_000,
            ChannelInitiator::Unknown,
        )
    }

    fn clean_snapshot() -> PeerChannelsSnapshot {
        PeerChannelsSnapshot {
            open_channels: vec![obs_open(Some("aaaa:0"), Some(String::new()))],
            closed_channels: vec![obs_closed(Some("bbbb:1"), None)],
            pending_open_count: 0,
        }
    }

    #[test]
    fn reconcile_reserved_sent_and_terminal_states() {
        let timings = ChannelTimings::default();
        let no_ack = HashSet::new();

        // Terminal states are no-ops.
        for terminal in [OpenAttemptState::Opened, OpenAttemptState::Cancelled] {
            let attempt = sample_attempt(terminal, None);
            assert_eq!(
                decide_reconcile(&attempt, false, None, &no_ack, NOW, timings, READY),
                ReconcileDecision::Noop
            );
        }

        // `reserved` with no call in flight -> CancelPreSend.
        let reserved = sample_attempt(OpenAttemptState::Reserved, None);
        assert_eq!(
            decide_reconcile(&reserved, false, None, &no_ack, NOW, timings, READY),
            ReconcileDecision::CancelPreSend
        );
        assert_eq!(
            decide_reconcile(&reserved, true, None, &no_ack, NOW, timings, READY),
            ReconcileDecision::WaitInFlight
        );

        // `sent`: leave if in flight, move to ambiguous if not.
        let sent = sample_attempt(OpenAttemptState::Sent, None);
        assert_eq!(
            decide_reconcile(&sent, true, None, &no_ack, NOW, timings, READY),
            ReconcileDecision::WaitInFlight
        );
        assert_eq!(
            decide_reconcile(&sent, false, None, &no_ack, NOW, timings, READY),
            ReconcileDecision::MarkAmbiguous
        );
    }

    #[test]
    fn reconcile_unknown_only_opens_on_unique_memo_match() {
        let timings = ChannelTimings::default();
        let no_ack = HashSet::new();
        let mut attempt = sample_attempt(OpenAttemptState::Unknown, Some(FailureKind::Ambiguous));
        // Even immediately after failing (delay NOT elapsed), a unique memo match finalizes.
        attempt.updated_at = NOW;

        // Missing snapshot -> LndUnavailable.
        assert_eq!(
            decide_reconcile(&attempt, false, None, &no_ack, NOW, timings, READY),
            ReconcileDecision::LeaveUnknown(UnknownReason::LndUnavailable)
        );

        // Single open channel with matching memo -> FinalizeOpened, with no evidence at all.
        let mut snap = clean_snapshot();
        snap.open_channels
            .push(obs_open(Some("cccc:0"), Some(attempt_memo(ATTEMPT_ID))));
        let no_evidence = ReleaseEvidence {
            watched_secs: 0,
            peer_seen_offline: false,
        };
        assert_eq!(
            decide_reconcile(
                &attempt,
                false,
                Some(&snap),
                &no_ack,
                NOW,
                timings,
                no_evidence
            ),
            ReconcileDecision::FinalizeOpened {
                channel_point: "cccc:0".to_string()
            }
        );
        assert_eq!(
            decide_reconcile(&attempt, false, Some(&snap), &no_ack, NOW, timings, READY),
            ReconcileDecision::FinalizeOpened {
                channel_point: "cccc:0".to_string()
            }
        );

        // Same channel observed in both ListChannels and PendingChannels (race during
        // pending_open -> open) deduplicates to a single channel point -> FinalizeOpened.
        snap.open_channels
            .push(obs_open(Some("cccc:0"), Some(attempt_memo(ATTEMPT_ID))));
        assert_eq!(
            decide_reconcile(&attempt, false, Some(&snap), &no_ack, NOW, timings, READY),
            ReconcileDecision::FinalizeOpened {
                channel_point: "cccc:0".to_string()
            }
        );

        // Two distinct channel points with matching memo -> error, stay unknown.
        snap.open_channels
            .push(obs_open(Some("dddd:1"), Some(attempt_memo(ATTEMPT_ID))));
        assert_eq!(
            decide_reconcile(&attempt, false, Some(&snap), &no_ack, NOW, timings, READY),
            ReconcileDecision::LeaveUnknown(UnknownReason::MultipleMatchingMemos { count: 2 })
        );

        // Matching memo with missing channel point -> stay unknown.
        let mut no_cp_memo = clean_snapshot();
        no_cp_memo
            .open_channels
            .push(obs_open(None, Some(attempt_memo(ATTEMPT_ID))));
        assert_eq!(
            decide_reconcile(
                &attempt,
                false,
                Some(&no_cp_memo),
                &no_ack,
                NOW,
                timings,
                READY
            ),
            ReconcileDecision::LeaveUnknown(UnknownReason::MatchingMemoMissingChannelPoint)
        );

        // A new open channel WITHOUT matching memo NEVER yields FinalizeOpened.
        let mut wrong_memo = clean_snapshot();
        wrong_memo.open_channels.push(obs_open(
            Some("eeee:0"),
            Some("dunder-payout:ffffffffffffffffffffffffffffffff".to_string()),
        ));
        attempt.updated_at = NOW - 3_600;
        assert_eq!(
            decide_reconcile(
                &attempt,
                false,
                Some(&wrong_memo),
                &no_ack,
                NOW,
                timings,
                READY
            ),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnexpectedOpenChannel {
                channel_point: "eeee:0".to_string()
            })
        );
    }

    #[test]
    fn reconcile_unknown_cancel_requires_delay_and_clean_evidence() {
        let timings = ChannelTimings::default();
        let no_ack = HashSet::new();
        let snap = clean_snapshot();

        // Rejected: 60s delay exact boundary.
        let mut rejected = sample_attempt(OpenAttemptState::Unknown, Some(FailureKind::Rejected));
        rejected.updated_at = NOW - 59;
        assert_eq!(
            decide_reconcile(&rejected, false, Some(&snap), &no_ack, NOW, timings, READY),
            ReconcileDecision::LeaveUnknown(UnknownReason::ReleaseDelayNotElapsed {
                release_at: rejected.updated_at + 60
            })
        );
        rejected.updated_at = NOW - 60;
        assert_eq!(
            decide_reconcile(&rejected, false, Some(&snap), &no_ack, NOW, timings, READY),
            ReconcileDecision::CancelConfirmedDead
        );

        // Ambiguous: 30m (1800s) delay exact boundary.
        let mut ambiguous = sample_attempt(OpenAttemptState::Unknown, Some(FailureKind::Ambiguous));
        ambiguous.updated_at = NOW - 1_799;
        assert_eq!(
            decide_reconcile(&ambiguous, false, Some(&snap), &no_ack, NOW, timings, READY),
            ReconcileDecision::LeaveUnknown(UnknownReason::ReleaseDelayNotElapsed {
                release_at: ambiguous.updated_at + 1_800
            })
        );
        ambiguous.updated_at = NOW - 1_800;
        assert_eq!(
            decide_reconcile(&ambiguous, false, Some(&snap), &no_ack, NOW, timings, READY),
            ReconcileDecision::CancelConfirmedDead
        );

        // The stored delay has passed (a clock step, or a restart) but this process has not
        // itself watched the attempt that long: no release.
        let watched_briefly = ReleaseEvidence {
            watched_secs: 1_799,
            peer_seen_offline: true,
        };
        assert_eq!(
            decide_reconcile(
                &ambiguous,
                false,
                Some(&snap),
                &no_ack,
                NOW,
                timings,
                watched_briefly
            ),
            ReconcileDecision::LeaveUnknown(UnknownReason::WatchedTooShort { remaining_secs: 1 })
        );

        // Delay passed and the channel lists are clean, but the wallet has stayed connected:
        // lnd could still be running the funding flow (a peer can keep one alive without
        // limit), so the attempt is not released.
        let still_connected = ReleaseEvidence {
            watched_secs: 7 * 24 * 3_600,
            peer_seen_offline: false,
        };
        for attempt in [&rejected, &ambiguous] {
            assert_eq!(
                decide_reconcile(
                    attempt,
                    false,
                    Some(&snap),
                    &no_ack,
                    NOW,
                    timings,
                    still_connected
                ),
                ReconcileDecision::ConfirmPeerOffline
            );
        }
        // Dirty channel lists are reported as such before the wallet is disconnected for nothing.
        let mut dirty_first = clean_snapshot();
        dirty_first
            .open_channels
            .push(obs_open(Some("newopen:0"), Some(String::new())));
        assert_eq!(
            decide_reconcile(
                &ambiguous,
                false,
                Some(&dirty_first),
                &no_ack,
                NOW,
                timings,
                still_connected
            ),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnexpectedOpenChannel {
                channel_point: "newopen:0".to_string()
            })
        );

        // A pre-existing open baseline channel (`aaaa:0`) that closed since the attempt was
        // reserved is allowed in `closed_channels` -> still clean!
        let closed_baseline_open = PeerChannelsSnapshot {
            open_channels: vec![],
            closed_channels: vec![
                obs_closed(Some("bbbb:1"), None),
                obs_closed(Some("aaaa:0"), Some(String::new())),
            ],
            pending_open_count: 0,
        };
        assert_eq!(
            decide_reconcile(
                &ambiguous,
                false,
                Some(&closed_baseline_open),
                &no_ack,
                NOW,
                timings,
                READY
            ),
            ReconcileDecision::CancelConfirmedDead
        );

        // Dirty 1: unexpected open/pending-open channel not in open baseline.
        let mut dirty_open = clean_snapshot();
        dirty_open
            .open_channels
            .push(obs_open(Some("newopen:0"), Some(String::new())));
        assert_eq!(
            decide_reconcile(
                &ambiguous,
                false,
                Some(&dirty_open),
                &no_ack,
                NOW,
                timings,
                READY
            ),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnexpectedOpenChannel {
                channel_point: "newopen:0".to_string()
            })
        );

        // Dirty 2: unexpected waiting-close/force-closing/closed channel not in open or closed baseline.
        let mut dirty_closed = clean_snapshot();
        dirty_closed
            .closed_channels
            .push(obs_closed(Some("newclosed:0"), None));
        assert_eq!(
            decide_reconcile(
                &ambiguous,
                false,
                Some(&dirty_closed),
                &no_ack,
                NOW,
                timings,
                READY
            ),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnexpectedClosedChannel {
                channel_point: "newclosed:0".to_string()
            })
        );

        // Dirty 3: an open channel lacks a channel point.
        let mut missing_open_cp = clean_snapshot();
        missing_open_cp
            .open_channels
            .push(obs_open(None, Some(String::new())));
        assert_eq!(
            decide_reconcile(
                &ambiguous,
                false,
                Some(&missing_open_cp),
                &no_ack,
                NOW,
                timings,
                READY
            ),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnidentifiedPeerChannel)
        );

        // Dirty 4: a closed/closing channel lacks a channel point.
        let mut missing_closed_cp = clean_snapshot();
        missing_closed_cp
            .closed_channels
            .push(obs_closed(None, None));
        assert_eq!(
            decide_reconcile(
                &ambiguous,
                false,
                Some(&missing_closed_cp),
                &no_ack,
                NOW,
                timings,
                READY
            ),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnidentifiedPeerChannel)
        );

        // Dirty 5: closing channel carries this attempt's memo (even if somehow in baseline).
        let mut memo_in_closing = clean_snapshot();
        memo_in_closing
            .closed_channels
            .push(obs_closed(Some("aaaa:0"), Some(attempt_memo(ATTEMPT_ID))));
        assert_eq!(
            decide_reconcile(
                &ambiguous,
                false,
                Some(&memo_in_closing),
                &no_ack,
                NOW,
                timings,
                READY
            ),
            ReconcileDecision::LeaveUnknown(UnknownReason::MatchingMemoInClosingChannel {
                channel_point: "aaaa:0".to_string()
            })
        );

        // Dirty 6: corrupt baseline JSON.
        let mut bad_baseline = ambiguous.clone();
        bad_baseline.baseline_open_channel_points = "not-json".to_string();
        assert_eq!(
            decide_reconcile(
                &bad_baseline,
                false,
                Some(&snap),
                &no_ack,
                NOW,
                timings,
                READY
            ),
            ReconcileDecision::LeaveUnknown(UnknownReason::CorruptBaseline)
        );
    }

    #[test]
    fn a_channel_left_by_an_earlier_attempt_of_the_request_is_found() {
        let earlier = vec!["11111111111111111111111111111111".to_string()];
        // Nothing with the peer carries an earlier attempt's memo.
        let mut snap = clean_snapshot();
        snap.open_channels
            .push(obs_open(Some("other:0"), Some(attempt_memo(ATTEMPT_ID))));
        assert_eq!(earlier_attempt_channel(&snap, &earlier), None);
        // An open channel does, or a closing one.
        let mut open = clean_snapshot();
        open.open_channels
            .push(obs_open(Some("late:1"), Some(attempt_memo(&earlier[0]))));
        assert_eq!(
            earlier_attempt_channel(&open, &earlier),
            Some("late:1".to_string())
        );
        let mut closing = clean_snapshot();
        closing
            .closed_channels
            .push(obs_closed(Some("late:2"), Some(attempt_memo(&earlier[0]))));
        assert_eq!(
            earlier_attempt_channel(&closing, &earlier),
            Some("late:2".to_string())
        );
    }

    #[test]
    fn check_sent_attempts_against_channels_checks_baselines_memos_and_skips_reserved() {
        let sent_attempt = |id: &str, open_baseline: &str, closed_baseline: &str| {
            let mut a = sample_attempt(OpenAttemptState::Cancelled, Some(FailureKind::Rejected));
            a.id = id.to_string();
            a.baseline_open_channel_points = open_baseline.to_string();
            a.baseline_closed_channel_points = closed_baseline.to_string();
            a
        };
        let reserved_cancelled = |id: &str| {
            let mut a = sample_attempt(OpenAttemptState::Cancelled, None);
            a.id = id.to_string();
            a.baseline_open_channel_points = "not-json".to_string();
            a.baseline_closed_channel_points = "not-json".to_string();
            a
        };

        let id1 = "11111111111111111111111111111111";
        let id2 = "22222222222222222222222222222222";
        let id_reserved = "33333333333333333333333333333333";
        let no_acks: HashMap<String, HashSet<String>> = HashMap::new();

        let base_attempt = sent_attempt(id1, r#"["aaaa:0","bbbb:1"]"#, r#"["cccc:2"]"#);

        // 1. All channels in baselines pass (including a pre-existing open channel that
        // closed since: bbbb:1 moved from open baseline to closed_channels).
        let clean = PeerChannelsSnapshot {
            open_channels: vec![obs_open(Some("aaaa:0"), None)],
            closed_channels: vec![
                obs_closed(Some("bbbb:1"), None),
                obs_closed(Some("cccc:2"), None),
            ],
            pending_open_count: 0,
        };
        assert_eq!(
            check_sent_attempts_against_channels(
                &clean,
                std::slice::from_ref(&base_attempt),
                &no_acks,
            ),
            Ok(())
        );

        // 2. Closed channel not in either baseline refuses (covers lnd ClosedChannels
        // omitting memos).
        let mut unexpected_closed = clean.clone();
        unexpected_closed
            .closed_channels
            .push(obs_closed(Some("dddd:3"), None));
        assert_eq!(
            check_sent_attempts_against_channels(
                &unexpected_closed,
                std::slice::from_ref(&base_attempt),
                &no_acks,
            ),
            Err(SentAttemptsChannelFailure::UnexpectedClosedChannel {
                attempt_id: id1.to_string(),
                channel_point: "dddd:3".to_string(),
            })
        );

        // 3. Open channel not in open baseline refuses.
        let mut unexpected_open = clean.clone();
        unexpected_open
            .open_channels
            .push(obs_open(Some("eeee:4"), None));
        assert_eq!(
            check_sent_attempts_against_channels(
                &unexpected_open,
                std::slice::from_ref(&base_attempt),
                &no_acks,
            ),
            Err(SentAttemptsChannelFailure::UnexpectedOpenChannel {
                attempt_id: id1.to_string(),
                channel_point: "eeee:4".to_string(),
            })
        );

        // 4. Channel carrying the attempt's memo (open or closing) refuses with MatchingMemo.
        let mut open_memo = clean.clone();
        open_memo
            .open_channels
            .push(obs_open(Some("ffff:5"), Some(attempt_memo(id1))));
        assert_eq!(
            check_sent_attempts_against_channels(
                &open_memo,
                std::slice::from_ref(&base_attempt),
                &no_acks,
            ),
            Err(SentAttemptsChannelFailure::MatchingMemo {
                attempt_id: id1.to_string(),
                channel_point: "ffff:5".to_string(),
            })
        );

        let mut closing_memo = clean.clone();
        closing_memo
            .closed_channels
            .push(obs_closed(Some("ffff:6"), Some(attempt_memo(id1))));
        assert_eq!(
            check_sent_attempts_against_channels(
                &closing_memo,
                std::slice::from_ref(&base_attempt),
                &no_acks,
            ),
            Err(SentAttemptsChannelFailure::MatchingMemo {
                attempt_id: id1.to_string(),
                channel_point: "ffff:6".to_string(),
            })
        );

        // 5. Across multiple sent attempts, a memo match on a later attempt takes precedence
        // over an unexplained channel on an earlier attempt.
        let second_attempt = sent_attempt(id2, r#"["aaaa:0"]"#, r#"[]"#);
        let mut second_memo = clean.clone();
        second_memo
            .open_channels
            .push(obs_open(Some("9999:0"), Some(attempt_memo(id2))));
        assert_eq!(
            check_sent_attempts_against_channels(
                &second_memo,
                &[base_attempt.clone(), second_attempt],
                &no_acks,
            ),
            Err(SentAttemptsChannelFailure::MatchingMemo {
                attempt_id: id2.to_string(),
                channel_point: "9999:0".to_string(),
            })
        );

        // 6. An attempt cancelled while `reserved` (`failure_kind: None`) is not checked,
        // even if its baseline is unreadable and unexpected channels exist.
        let reserved_only = [reserved_cancelled(id_reserved)];
        assert_eq!(
            check_sent_attempts_against_channels(&unexpected_closed, &reserved_only, &no_acks),
            Ok(())
        );
        // Combined with a clean sent attempt, the reserved-cancelled attempt is still skipped.
        assert_eq!(
            check_sent_attempts_against_channels(
                &clean,
                &[reserved_cancelled(id_reserved), base_attempt.clone()],
                &no_acks,
            ),
            Ok(())
        );

        // 7. Corrupt baseline on a sent attempt refuses.
        let bad_open_baseline = sent_attempt(id1, "not-json", "[]");
        assert_eq!(
            check_sent_attempts_against_channels(&clean, &[bad_open_baseline], &no_acks),
            Err(SentAttemptsChannelFailure::CorruptBaseline {
                attempt_id: id1.to_string(),
            })
        );
        let bad_closed_baseline = sent_attempt(id1, r#"["aaaa:0","bbbb:1"]"#, "{bad");
        assert_eq!(
            check_sent_attempts_against_channels(&clean, &[bad_closed_baseline], &no_acks),
            Err(SentAttemptsChannelFailure::CorruptBaseline {
                attempt_id: id1.to_string(),
            })
        );

        // 8. Any channel lacking a channel point refuses.
        let mut missing_cp = clean;
        missing_cp.closed_channels.push(obs_closed(None, None));
        assert_eq!(
            check_sent_attempts_against_channels(&missing_cp, &[base_attempt], &no_acks),
            Err(SentAttemptsChannelFailure::UnidentifiedPeerChannel {
                attempt_id: id1.to_string(),
            })
        );
    }

    #[test]
    fn baseline_comparison_with_acknowledged_channels_and_memo_precedence() {
        let mut snap = clean_snapshot();
        snap.open_channels
            .push(obs_open(Some("ackopen:0"), Some(String::new())));
        snap.closed_channels
            .push(obs_closed(Some("ackclosed:1"), None));

        // Without acknowledgements: fails on unexpected open channel.
        let empty = HashSet::new();
        assert_eq!(
            check_snapshot_against_attempt_baselines(
                &snap,
                ATTEMPT_ID,
                r#"["aaaa:0"]"#,
                r#"["bbbb:1"]"#,
                &empty,
            ),
            Err(SnapshotBaselineFailure::UnexpectedOpenChannel {
                channel_point: "ackopen:0".to_string(),
            })
        );

        // Only open channel acknowledged: fails on unexpected closed channel.
        let open_only = HashSet::from(["ackopen:0".to_string()]);
        assert_eq!(
            check_snapshot_against_attempt_baselines(
                &snap,
                ATTEMPT_ID,
                r#"["aaaa:0"]"#,
                r#"["bbbb:1"]"#,
                &open_only,
            ),
            Err(SnapshotBaselineFailure::UnexpectedClosedChannel {
                channel_point: "ackclosed:1".to_string(),
            })
        );

        // Both acknowledged: passes in baseline comparison, reconcile, and refund check.
        let both = HashSet::from(["ackopen:0".to_string(), "ackclosed:1".to_string()]);
        assert_eq!(
            check_snapshot_against_attempt_baselines(
                &snap,
                ATTEMPT_ID,
                r#"["aaaa:0"]"#,
                r#"["bbbb:1"]"#,
                &both,
            ),
            Ok(())
        );
        let attempt = sample_attempt(OpenAttemptState::Unknown, Some(FailureKind::Ambiguous));
        assert_eq!(
            decide_reconcile(
                &attempt,
                false,
                Some(&snap),
                &both,
                NOW,
                ChannelTimings::default(),
                READY,
            ),
            ReconcileDecision::CancelConfirmedDead
        );
        let mut acks_map = HashMap::new();
        acks_map.insert(ATTEMPT_ID.to_string(), both.clone());
        let cancelled = sample_attempt(OpenAttemptState::Cancelled, Some(FailureKind::Rejected));
        assert_eq!(
            check_sent_attempts_against_channels(&snap, &[cancelled], &acks_map),
            Ok(())
        );

        // A channel carrying the attempt's memo ALWAYS fails even when acknowledged
        // (both open and closing).
        let mut memo_open = clean_snapshot();
        memo_open
            .open_channels
            .push(obs_open(Some("ackopen:0"), Some(attempt_memo(ATTEMPT_ID))));
        assert_eq!(
            check_snapshot_against_attempt_baselines(
                &memo_open,
                ATTEMPT_ID,
                r#"["aaaa:0"]"#,
                r#"["bbbb:1"]"#,
                &both,
            ),
            Err(SnapshotBaselineFailure::MatchingMemo {
                channel_point: Some("ackopen:0".to_string()),
                in_closing: false,
            })
        );

        let mut memo_closing = clean_snapshot();
        memo_closing.closed_channels.push(obs(
            Some("ackclosed:1"),
            Some(attempt_memo(ATTEMPT_ID)),
            ObservedChannelList::Closing,
            1_010_000,
            ChannelInitiator::Local,
        ));
        assert_eq!(
            check_snapshot_against_attempt_baselines(
                &memo_closing,
                ATTEMPT_ID,
                r#"["aaaa:0"]"#,
                r#"["bbbb:1"]"#,
                &both,
            ),
            Err(SnapshotBaselineFailure::MatchingMemo {
                channel_point: Some("ackclosed:1".to_string()),
                in_closing: true,
            })
        );
    }

    #[test]
    fn channel_judgement_and_looks_like_attempt_channel_rules() {
        let other_attempt_id = "11111111111111111111111111111111";
        let baselines = parse_attempt_baselines(r#"["baseopen:0"]"#, r#"["baseclosed:1"]"#);
        let ack = HashSet::from(["acked:0".to_string()]);
        let recorded = HashMap::from([("otherreq:0".to_string(), 99i64)]);

        // 1. This attempt's memo wins over everything (even if in baseline or ack).
        let ch_attempt_memo = obs_open(Some("acked:0"), Some(attempt_memo(ATTEMPT_ID)));
        assert_eq!(
            judge_observed_channel(
                &ch_attempt_memo,
                ATTEMPT_ID,
                baselines.as_ref(),
                &ack,
                &recorded
            ),
            ChannelJudgement::AttemptMemo
        );

        // 2. Another attempt's memo names that attempt id.
        let ch_other_memo = obs_open(Some("baseopen:0"), Some(attempt_memo(other_attempt_id)));
        assert_eq!(
            judge_observed_channel(
                &ch_other_memo,
                ATTEMPT_ID,
                baselines.as_ref(),
                &ack,
                &recorded
            ),
            ChannelJudgement::OtherAttemptMemo {
                attempt_id: other_attempt_id.to_string()
            }
        );

        // 3. Baseline: open channel in open baseline, closed channel in open OR closed baseline,
        //    but an open channel only in closed baseline is NOT explained.
        let ch_base_open = obs_open(Some("baseopen:0"), Some(String::new()));
        assert_eq!(
            judge_observed_channel(
                &ch_base_open,
                ATTEMPT_ID,
                baselines.as_ref(),
                &ack,
                &recorded
            ),
            ChannelJudgement::Baseline
        );
        let ch_base_closed_from_open = obs_closed(Some("baseopen:0"), None);
        assert_eq!(
            judge_observed_channel(
                &ch_base_closed_from_open,
                ATTEMPT_ID,
                baselines.as_ref(),
                &ack,
                &recorded
            ),
            ChannelJudgement::Baseline
        );
        let ch_base_closed = obs_closed(Some("baseclosed:1"), None);
        assert_eq!(
            judge_observed_channel(
                &ch_base_closed,
                ATTEMPT_ID,
                baselines.as_ref(),
                &ack,
                &recorded
            ),
            ChannelJudgement::Baseline
        );
        let ch_open_in_closed_only = obs_open(Some("baseclosed:1"), Some(String::new()));
        assert_eq!(
            judge_observed_channel(
                &ch_open_in_closed_only,
                ATTEMPT_ID,
                baselines.as_ref(),
                &ack,
                &recorded
            ),
            ChannelJudgement::Unexplained
        );

        // 4. Acknowledged channel.
        let ch_acked = obs_open(Some("acked:0"), Some(String::new()));
        assert_eq!(
            judge_observed_channel(&ch_acked, ATTEMPT_ID, baselines.as_ref(), &ack, &recorded),
            ChannelJudgement::Acknowledged
        );

        // 5. Recorded elsewhere names the request id.
        let ch_recorded = obs_open(Some("otherreq:0"), None);
        assert_eq!(
            judge_observed_channel(
                &ch_recorded,
                ATTEMPT_ID,
                baselines.as_ref(),
                &ack,
                &recorded
            ),
            ChannelJudgement::RecordedElsewhere { request_id: 99 }
        );

        // 6. Unexplained (including missing channel point or corrupt baselines).
        let ch_unexplained = obs_open(Some("mystery:0"), Some(String::new()));
        assert_eq!(
            judge_observed_channel(
                &ch_unexplained,
                ATTEMPT_ID,
                baselines.as_ref(),
                &ack,
                &recorded
            ),
            ChannelJudgement::Unexplained
        );
        assert_eq!(
            judge_observed_channel(&ch_base_open, ATTEMPT_ID, None, &ack, &recorded),
            ChannelJudgement::Unexplained
        );
        let ch_no_cp = obs_open(None, None);
        assert_eq!(
            judge_observed_channel(&ch_no_cp, ATTEMPT_ID, baselines.as_ref(), &ack, &recorded),
            ChannelJudgement::Unexplained
        );

        // "Looks like the attempt's own channel": only where lnd shows no memo to decide by.
        let cap = 1_010_000;
        let closed = |initiator, capacity_sat| {
            obs(
                Some("c:0"),
                None,
                ObservedChannelList::Closed,
                capacity_sat,
                initiator,
            )
        };
        assert!(looks_like_attempt_channel(
            &closed(ChannelInitiator::Local, cap),
            false,
            cap
        ));
        assert!(looks_like_attempt_channel(
            &closed(ChannelInitiator::Unknown, cap),
            false,
            cap
        ));
        assert!(!looks_like_attempt_channel(
            &closed(ChannelInitiator::Remote, cap),
            false,
            cap
        ));
        assert!(!looks_like_attempt_channel(
            &closed(ChannelInitiator::Local, cap + 1),
            false,
            cap
        ));
        // Another attempt's memo proves which open call made the channel.
        assert!(!looks_like_attempt_channel(
            &closed(ChannelInitiator::Local, cap),
            true,
            cap
        ));
        // lnd reports the memo of an open or pending-open channel, so the memo decides.
        for list in [ObservedChannelList::Open, ObservedChannelList::PendingOpen] {
            assert!(!looks_like_attempt_channel(
                &obs(
                    Some("c:0"),
                    Some(String::new()),
                    list,
                    cap,
                    ChannelInitiator::Local
                ),
                false,
                cap
            ));
        }
        let closing = obs(
            Some("c:0"),
            Some(String::new()),
            ObservedChannelList::Closing,
            cap,
            ChannelInitiator::Local,
        );
        assert!(looks_like_attempt_channel(&closing, false, cap));

        // Channel point format validation.
        let valid_txid = "a".repeat(64);
        assert!(is_valid_channel_point(&format!("{valid_txid}:0")));
        assert!(is_valid_channel_point(&format!("{valid_txid}:4294967295")));
        assert!(!is_valid_channel_point(&format!("{valid_txid}:4294967296")));
        assert!(!is_valid_channel_point(&format!("{valid_txid}:01")));
        assert!(!is_valid_channel_point(&format!("{valid_txid}:")));
        assert!(!is_valid_channel_point(&format!("{}:0", "A".repeat(64))));
        assert!(!is_valid_channel_point(&format!("{}:0", "a".repeat(63))));
        assert!(!is_valid_channel_point(&format!("{valid_txid}:-1")));
    }

    /// A snapshot of one wallet's channels: the baseline channels of `sample_attempt` plus
    /// `extra`, sorted into the two lists the way `peer_channels_snapshot` does.
    fn snapshot_with(extra: Vec<ObservedChannel>) -> PeerChannelsSnapshot {
        let mut snapshot = clean_snapshot();
        for ch in extra {
            if ch.list.is_open_side() {
                snapshot.open_channels.push(ch);
            } else {
                snapshot.closed_channels.push(ch);
            }
        }
        snapshot
    }

    const OTHER_ATTEMPT_ID: &str = "fedcba9876543210fedcba9876543210";
    const CAP: i64 = 1_010_000;

    #[test]
    fn acknowledging_a_channel_is_refused_whenever_the_attempt_could_have_opened_it() {
        use AcknowledgeChannelCheckError as E;
        use ChannelInitiator::{Local, Remote, Unknown};
        use ObservedChannelList::{Closed, Closing, Open, PendingOpen};

        let attempt = sample_attempt(OpenAttemptState::Unknown, Some(FailureKind::Ambiguous));
        let own_memo = Some(attempt_memo(ATTEMPT_ID));
        let other_memo = Some(attempt_memo(OTHER_ATTEMPT_ID));
        let no_memo = Some(String::new());
        let check = |extra: Vec<ObservedChannel>, stored_on_other_attempt: bool| {
            validate_acknowledge_channel_on_snapshot(
                &attempt,
                &snapshot_with(extra),
                "cccc:0",
                stored_on_other_attempt,
            )
            .map(|ok| ok.matches_lnd_attrs)
        };

        // Not in lnd's lists; already explained by the baselines.
        assert_eq!(check(vec![], false), Err(E::ChannelNotFoundOnLnd));
        assert_eq!(
            validate_acknowledge_channel_on_snapshot(&attempt, &clean_snapshot(), "aaaa:0", false),
            Err(E::ChannelInBaseline)
        );

        // The attempt's memo always refuses, also when the channel is listed twice during a
        // close and only the earlier listing shows the memo.
        assert_eq!(
            check(
                vec![obs(Some("cccc:0"), own_memo.clone(), Open, CAP, Local)],
                true
            ),
            Err(E::ChannelCarriesAttemptMemo)
        );
        assert_eq!(
            check(
                vec![
                    obs(Some("cccc:0"), own_memo.clone(), PendingOpen, CAP, Local),
                    obs(Some("cccc:0"), None, Closed, CAP, Unknown),
                ],
                true
            ),
            Err(E::ChannelCarriesAttemptMemo)
        );

        // Open and pending-open: lnd shows the memo, so a channel without the attempt's memo
        // is not the attempt's, whoever opened it and whatever its size.
        assert_eq!(
            check(
                vec![obs(Some("cccc:0"), no_memo.clone(), Open, 50_000, Remote)],
                false
            ),
            Ok(false)
        );
        assert_eq!(
            check(
                vec![obs(
                    Some("cccc:0"),
                    no_memo.clone(),
                    PendingOpen,
                    CAP,
                    Local
                )],
                false
            ),
            Ok(false)
        );

        // A channel made by another attempt's open call (its memo says so) is not this
        // attempt's, in any list: a late channel of a released attempt must not leave the
        // attempt that replaced it without a way forward.
        for list in [Open, Closing] {
            assert_eq!(
                check(
                    vec![obs(Some("cccc:0"), other_memo.clone(), list, CAP, Local)],
                    false
                ),
                Ok(false)
            );
        }

        // Closed (no memo from lnd) or closing without an attempt memo: refused when lnd does
        // not say the wallet opened it and the capacity is the attempt's ...
        for (list, memo, initiator) in [
            (Closed, None, Local),
            (Closed, None, Unknown),
            (Closing, no_memo.clone(), Local),
        ] {
            assert_eq!(
                check(
                    vec![obs(Some("cccc:0"), memo.clone(), list, CAP, initiator)],
                    false
                ),
                Err(E::LooksLikeAttemptChannel {
                    initiator,
                    capacity_sat: CAP
                })
            );
            // ... unless it is recorded as the channel of another attempt, which the write
            // transaction must then confirm.
            assert_eq!(
                check(vec![obs(Some("cccc:0"), memo, list, CAP, initiator)], true),
                Ok(true)
            );
        }
        assert_eq!(
            check(vec![obs(Some("cccc:0"), None, Closed, CAP, Remote)], false),
            Ok(false)
        );
        assert_eq!(
            check(
                vec![obs(Some("cccc:0"), None, Closed, CAP + 1, Local)],
                false
            ),
            Ok(false)
        );

        // Without readable baselines nothing can be judged.
        let mut corrupt = attempt.clone();
        corrupt.baseline_open_channel_points = "not-json".to_string();
        assert_eq!(
            validate_acknowledge_channel_on_snapshot(
                &corrupt,
                &snapshot_with(vec![obs(Some("cccc:0"), None, Closed, 1, Remote)]),
                "cccc:0",
                false
            ),
            Err(E::CorruptBaseline)
        );
    }

    #[test]
    fn marking_opened_accepts_only_a_channel_the_attempt_can_have_opened() {
        use ChannelInitiator::{Local, Remote, Unknown};
        use MarkOpenedCheckError as E;
        use ObservedChannelList::{Closed, Closing, Open, PendingOpen};

        let attempt = sample_attempt(OpenAttemptState::Unknown, Some(FailureKind::Ambiguous));
        let own_memo = Some(attempt_memo(ATTEMPT_ID));
        let other_memo = Some(attempt_memo(OTHER_ATTEMPT_ID));
        let no_memo = Some(String::new());
        let check = |extra: Vec<ObservedChannel>| {
            validate_mark_opened_on_snapshot(&attempt, &snapshot_with(extra), "cccc:0")
        };

        assert_eq!(check(vec![]), Err(E::ChannelNotFoundOnLnd));
        for baseline_point in ["aaaa:0", "bbbb:1"] {
            assert_eq!(
                validate_mark_opened_on_snapshot(&attempt, &clean_snapshot(), baseline_point),
                Err(E::ChannelInBaseline)
            );
        }

        // The channel carrying the attempt's memo is the attempt's, in any list.
        for list in [Open, PendingOpen, Closing] {
            assert_eq!(
                check(vec![obs(
                    Some("cccc:0"),
                    own_memo.clone(),
                    list,
                    CAP,
                    Local
                )]),
                Ok(())
            );
        }
        // Listed twice during a close: the memo of the earlier listing still counts.
        assert_eq!(
            check(vec![
                obs(Some("cccc:0"), own_memo.clone(), PendingOpen, CAP, Local),
                obs(Some("cccc:0"), None, Closed, CAP, Unknown),
            ]),
            Ok(())
        );

        // An open or pending-open channel without the attempt's memo was not opened by it,
        // even when Dunder opened it with the attempt's capacity (an operator's own open).
        for list in [Open, PendingOpen] {
            assert_eq!(
                check(vec![obs(Some("cccc:0"), no_memo.clone(), list, CAP, Local)]),
                Err(E::ChannelLacksAttemptMemo)
            );
        }

        // If the attempt's memo is on another channel, only that channel will do.
        assert_eq!(
            check(vec![
                obs(Some("cccc:0"), None, Closed, CAP, Local),
                obs(Some("dddd:0"), own_memo.clone(), Open, CAP, Local),
            ]),
            Err(E::AttemptMemoOnDifferentChannel {
                other_channel_point: Some("dddd:0".to_string())
            })
        );
        assert_eq!(
            check(vec![obs(Some("cccc:0"), other_memo, Closing, CAP, Local)]),
            Err(E::ChannelCarriesOtherAttemptMemo {
                other_attempt_id: OTHER_ATTEMPT_ID.to_string()
            })
        );

        // A closed channel shows no memo: capacity and who opened it are what is left.
        assert_eq!(
            check(vec![obs(Some("cccc:0"), None, Closed, CAP, Local)]),
            Ok(())
        );
        assert_eq!(
            check(vec![obs(Some("cccc:0"), None, Closed, CAP, Unknown)]),
            Ok(())
        );
        assert_eq!(
            check(vec![obs(Some("cccc:0"), None, Closed, CAP - 1, Local)]),
            Err(E::CapacityMismatch {
                channel_capacity_sat: CAP - 1,
                attempt_capacity_sat: CAP
            })
        );
        assert_eq!(
            check(vec![obs(Some("cccc:0"), None, Closed, CAP, Remote)]),
            Err(E::OpenedByWallet)
        );
    }

    #[test]
    fn grpc_code_classification_and_channel_point_parsing() {
        // Rejected only for lnd's own words about a funding flow that ended.
        let refused = "received funding error from 02ab: chan_id=00, err=wallet rejected";
        assert_eq!(classify_grpc_error(2, true, refused), FailureKind::Rejected);
        assert_eq!(
            classify_grpc_error(2, true, "peer disconnected"),
            FailureKind::Rejected
        );
        // The same words in a status the gRPC client made from a broken connection, or with
        // another code: lnd may still be running the funding flow.
        for code in -1..=20 {
            assert_eq!(
                classify_grpc_error(code, false, refused),
                FailureKind::Ambiguous
            );
            if code != 2 {
                assert_eq!(
                    classify_grpc_error(code, true, refused),
                    FailureKind::Ambiguous
                );
            }
        }
        // What tonic 0.14 makes up when a response ends without a status: no source, code 2.
        assert_eq!(
            classify_grpc_error(
                2,
                true,
                "protocol error: missing grpc-status trailer, stream was terminated without a final status"
            ),
            FailureKind::Ambiguous
        );
        // An lnd error that is not about the peer.
        assert_eq!(
            classify_grpc_error(
                2,
                true,
                "not enough witness outputs to create funding transaction"
            ),
            FailureKind::Ambiguous
        );

        // Channel point from bytes (reversed from internal byte order to display order).
        let mut internal_bytes = [0u8; 32];
        internal_bytes[0] = 0xef;
        internal_bytes[31] = 0x12;
        let cp_bytes = ProtoChannelPoint {
            funding_txid: Some(FundingTxid::FundingTxidBytes(internal_bytes.to_vec())),
            output_index: 3,
        };
        let expected_display = format!("12{}ef:3", "00".repeat(30));
        assert_eq!(
            parse_channel_point(&cp_bytes),
            Some(expected_display.clone())
        );

        // Channel point from string (normalized to lowercase).
        let cp_str = ProtoChannelPoint {
            funding_txid: Some(FundingTxid::FundingTxidStr(format!(
                "12{}EF",
                "00".repeat(30)
            ))),
            output_index: 3,
        };
        assert_eq!(parse_channel_point(&cp_str), Some(expected_display));

        // Unusable channel points (missing, wrong length, all-zero, non-hex) -> None / Ambiguous.
        for bad in [
            ProtoChannelPoint {
                funding_txid: None,
                output_index: 0,
            },
            ProtoChannelPoint {
                funding_txid: Some(FundingTxid::FundingTxidBytes(vec![0u8; 32])),
                output_index: 0,
            },
            ProtoChannelPoint {
                funding_txid: Some(FundingTxid::FundingTxidBytes(vec![1u8; 31])),
                output_index: 0,
            },
            ProtoChannelPoint {
                funding_txid: Some(FundingTxid::FundingTxidStr("0".repeat(64))),
                output_index: 0,
            },
            ProtoChannelPoint {
                funding_txid: Some(FundingTxid::FundingTxidStr("zz".repeat(32))),
                output_index: 0,
            },
        ] {
            assert_eq!(parse_channel_point(&bad), None);
            assert!(matches!(
                classify_open_result(Ok(bad)),
                OpenOutcome::Unknown {
                    failure_kind: FailureKind::Ambiguous,
                    ..
                }
            ));
        }

        // Timeout -> Ambiguous.
        assert!(matches!(
            classify_open_result(Err(LndError::Timeout {
                method: "OpenChannelSync",
                timeout: Duration::from_secs(120),
            })),
            OpenOutcome::Unknown {
                failure_kind: FailureKind::Ambiguous,
                ..
            }
        ));
    }

    #[test]
    fn backoff_maths_growth_cap_lookback_and_no_overflow() {
        let timings = ChannelTimings::default();

        // n = 0 -> no backoff.
        assert_eq!(
            compute_backoff_retry_at(RecentFailedAttempts::default(), NOW, timings),
            None
        );

        // n = 1 -> +5 min (300s).
        let latest = NOW - 10;
        assert_eq!(
            compute_backoff_retry_at(
                RecentFailedAttempts {
                    count: 1,
                    latest_updated_at: Some(latest),
                },
                NOW,
                timings
            ),
            Some(latest + 300)
        );
        // Exact expiry boundary: retry_at == NOW -> backoff elapsed (None).
        assert_eq!(
            compute_backoff_retry_at(
                RecentFailedAttempts {
                    count: 1,
                    latest_updated_at: Some(NOW - 300),
                },
                NOW,
                timings
            ),
            None
        );

        // Exponential growth: n=2 -> 600s, n=3 -> 1200s, n=7 -> 19200s, n=8 -> capped at 21600s (6h).
        for (n, expected_delay) in [
            (1u64, 300i64),
            (2, 600),
            (3, 1_200),
            (4, 2_400),
            (5, 4_800),
            (6, 9_600),
            (7, 19_200),
            (8, 21_600),
            (100, 21_600),
            (u64::MAX, 21_600),
        ] {
            assert_eq!(
                compute_backoff_retry_at(
                    RecentFailedAttempts {
                        count: n,
                        latest_updated_at: Some(NOW),
                    },
                    NOW,
                    timings
                ),
                Some(NOW + expected_delay),
                "unexpected backoff delay for n={n}"
            );
        }

        // Extreme timestamps do not overflow.
        assert_eq!(
            compute_backoff_retry_at(
                RecentFailedAttempts {
                    count: 3,
                    latest_updated_at: Some(i64::MAX - 10),
                },
                NOW,
                timings
            ),
            Some(i64::MAX)
        );

        // Lookback cutoff edge.
        assert_eq!(backoff_lookback_cutoff(NOW, timings), NOW - 86_400);
        assert_eq!(backoff_lookback_cutoff(100, timings), 100 - 86_400);
        assert_eq!(backoff_lookback_cutoff(i64::MIN, timings), i64::MIN);
    }

    #[test]
    fn balance_guard_counts_other_active_attempts() {
        let balance = WalletBalance {
            confirmed_balance_sat: 2_200_000,
            anchor_reserve_sat: 20_000,
        };
        let other_active = CommittedRequests {
            capacity_sat: 1_010_000,
            count: 1,
        };
        let max_fee_sat = 40_000;
        let required_capacity_sat = 1_010_000;
        let estimated_fee_sat = 5_000;

        // Needed:
        //   anchor_reserve: 20_000
        //   other_active:   1_010_000 + 40_000 + 10_000 = 1_060_000
        //   this channel:   1_010_000 +  5_000 + 10_000 = 1_025_000
        //   total:          2_105_000
        assert!(has_sufficient_open_balance(
            balance,
            other_active,
            max_fee_sat,
            required_capacity_sat,
            estimated_fee_sat
        ));

        // Exact boundary passes; 1 sat less fails.
        let exact = WalletBalance {
            confirmed_balance_sat: 2_105_000,
            anchor_reserve_sat: 20_000,
        };
        assert!(has_sufficient_open_balance(
            exact,
            other_active,
            max_fee_sat,
            required_capacity_sat,
            estimated_fee_sat
        ));
        assert!(!has_sufficient_open_balance(
            WalletBalance {
                confirmed_balance_sat: 2_104_999,
                ..exact
            },
            other_active,
            max_fee_sat,
            required_capacity_sat,
            estimated_fee_sat
        ));

        // Without the other active attempt, 1_045_000 is enough.
        assert!(has_sufficient_open_balance(
            WalletBalance {
                confirmed_balance_sat: 1_045_000,
                anchor_reserve_sat: 20_000,
            },
            CommittedRequests {
                capacity_sat: 0,
                count: 0,
            },
            max_fee_sat,
            required_capacity_sat,
            estimated_fee_sat
        ));
    }
}
