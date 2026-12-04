use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use lnd_grpc_rust::lnrpc::ChannelPoint as ProtoChannelPoint;
use lnd_grpc_rust::lnrpc::channel_point::FundingTxid;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinSet;

use crate::config::Config;
use crate::db::{
    ChannelOpenAttempt, ChannelRequest, CommittedRequests, Db, DbError, FailureKind,
    NewChannelOpenAttempt, OpenAttemptState, RecentFailedAttempts,
};
use crate::fees::{self, BalanceCheck};
use crate::hex;
use crate::lnd::{
    Lnd, LndError, ObservedChannel, OpenChannelParams, PeerChannelsSnapshot, WalletBalance,
};
use crate::random;
use crate::time;

/// Maximum number of concurrent `OpenChannelSync` RPCs in flight at once.
pub const MAX_CONCURRENT_OPENS: usize = 4;

/// Prefix of the local lnd channel memo binding a channel to its open attempt.
pub const CHANNEL_OPEN_MEMO_PREFIX: &str = "dunder-payout:";

/// Maximum UTF-8 byte length stored in `channel_open_attempt.error`.
const MAX_ATTEMPT_ERROR_BYTES: usize = 512;

/// Confirmation target passed to `EstimateFee` before opening (matches M2).
const OPEN_FEE_TARGET_CONF: u32 = 1;

/// Wait before releasing an attempt lnd explicitly rejected (re-check for a channel).
pub const DEFAULT_REJECTED_RELEASE_DELAY_SECS: u64 = 60;

/// Wait before releasing an attempt whose outcome is unknown (30 minutes).
///
/// Checked in lnd v0.21 (`lnwallet/chanfunding/wallet_assembler.go`:
/// `DefaultReservationTimeout = 10 * time.Minute`, `lncfg/config.go`:
/// `DefaultZombieSweeperInterval = 1 * time.Minute`, `funding/manager.go`:
/// `pruneZombieReservations`): lnd fails a funding reservation that sees no progress for
/// 10 minutes, swept every minute. The initiator waits on the peer twice (`accept_channel`
/// and `funding_signed`), resetting `lastUpdated` between steps, so a stalled funding flow
/// is pruned within about 22 minutes. 30 minutes is safely longer.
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
        }
    }
}

/// Returns the local lnd channel memo that binds a channel to `attempt_id`.
pub fn attempt_memo(attempt_id: &str) -> String {
    format!("{CHANNEL_OPEN_MEMO_PREFIX}{attempt_id}")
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

/// Classifies a gRPC error from `OpenChannelSync`.
///
/// `Rejected` (short release delay) means lnd itself answered that the open failed, so no
/// funding flow is left running. That is only certain when both hold:
///
/// - the status came from lnd's response (`from_lnd`), not from the gRPC client reporting
///   a broken connection or a local failure. lnd does not stop a funding flow when the
///   client goes away (`rpcserver.go`: `OpenChannelSync` does not watch the request
///   context), so after a transport failure the channel may still open;
/// - the code is one lnd's handler uses for a failed open: `UNKNOWN` (2, a plain Go error,
///   which is what the funding manager and the peer's rejection produce),
///   `INVALID_ARGUMENT` (3) or `FAILED_PRECONDITION` (9).
///
/// Everything else is `Ambiguous` (long release delay), including `CANCELLED` (1),
/// `DEADLINE_EXCEEDED` (4), `INTERNAL` (13), `UNAVAILABLE` (14) and codes the gRPC client
/// derives from an HTTP status.
pub const fn classify_grpc_error(code: i32, from_lnd: bool) -> FailureKind {
    if from_lnd && matches!(code, 2 | 3 | 9) {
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
            failure_kind: classify_grpc_error(code, from_lnd),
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
    ReleaseDelayNotElapsed { release_at: i64 },
    MatchingMemoMissingChannelPoint,
    MultipleMatchingMemos { count: usize },
    MatchingMemoInClosingChannel { channel_point: String },
    CorruptBaseline,
    UnidentifiedPeerChannel,
    UnexpectedOpenChannel { channel_point: String },
    UnexpectedClosedChannel { channel_point: String },
}

/// Coarse tag used to deduplicate log messages per attempt per reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum UnknownReasonTag {
    LndUnavailable,
    ReleaseDelayNotElapsed,
    MatchingMemoMissingChannelPoint,
    MultipleMatchingMemos,
    MatchingMemoInClosingChannel,
    CorruptBaseline,
    UnidentifiedPeerChannel,
    UnexpectedOpenChannel,
    UnexpectedClosedChannel,
}

impl UnknownReason {
    const fn tag(&self) -> UnknownReasonTag {
        match self {
            Self::LndUnavailable => UnknownReasonTag::LndUnavailable,
            Self::ReleaseDelayNotElapsed { .. } => UnknownReasonTag::ReleaseDelayNotElapsed,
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
    /// Release delay elapsed and all evidence matches baselines with no memo match -> `cancelled`.
    CancelConfirmedDead,
    /// Keep `unknown` and log once per attempt per reason.
    LeaveUnknown(UnknownReason),
}

/// Pure reconciliation decision for a single open attempt.
///
/// Nothing except an exact unique memo match on an open or pending-open channel yields
/// [`ReconcileDecision::FinalizeOpened`]. An `unknown` attempt is cancelled only when
/// the release delay has elapsed AND every piece of peer-channel evidence is clean against
/// the baselines captured before the attempt was reserved.
pub fn decide_reconcile(
    attempt: &ChannelOpenAttempt,
    in_flight: bool,
    snapshot: Option<&PeerChannelsSnapshot>,
    now_secs: i64,
    timings: ChannelTimings,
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

            // 3. Baselines must parse cleanly as JSON string arrays.
            let (Some(open_baseline), Some(closed_baseline)) = (
                parse_baseline_channel_points(&attempt.baseline_open_channel_points),
                parse_baseline_channel_points(&attempt.baseline_closed_channel_points),
            ) else {
                return ReconcileDecision::LeaveUnknown(UnknownReason::CorruptBaseline);
            };

            // 4. Every channel with the peer must carry a channel point, and every open or
            // pending-open channel point must be in the open baseline.
            for ch in &snapshot.open_channels {
                let Some(cp) = ch.channel_point.as_deref() else {
                    return ReconcileDecision::LeaveUnknown(UnknownReason::UnidentifiedPeerChannel);
                };
                if !open_baseline.contains(cp) {
                    return ReconcileDecision::LeaveUnknown(UnknownReason::UnexpectedOpenChannel {
                        channel_point: cp.to_string(),
                    });
                }
            }

            // 5. Every waiting-close, force-closing, or closed channel must carry a channel
            // point, must not carry this attempt's memo, and must appear in either the closed
            // baseline or the open baseline (a pre-existing channel that closed since).
            for ch in &snapshot.closed_channels {
                let Some(cp) = ch.channel_point.as_deref() else {
                    return ReconcileDecision::LeaveUnknown(UnknownReason::UnidentifiedPeerChannel);
                };
                if ch.memo.as_deref() == Some(expected_memo.as_str()) {
                    return ReconcileDecision::LeaveUnknown(
                        UnknownReason::MatchingMemoInClosingChannel {
                            channel_point: cp.to_string(),
                        },
                    );
                }
                if !closed_baseline.contains(cp) && !open_baseline.contains(cp) {
                    return ReconcileDecision::LeaveUnknown(
                        UnknownReason::UnexpectedClosedChannel {
                            channel_point: cp.to_string(),
                        },
                    );
                }
            }

            ReconcileDecision::CancelConfirmedDead
        }
    }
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
    ZeroFeeRate,
    InsufficientBalance,
    UnidentifiedBaselineChannel,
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
    unknown_last_checked: HashMap<String, (Instant, Option<i64>)>,
    last_guard_reason: HashMap<i64, GuardSkipReason>,
    /// Requests held back by a guard that asks lnd, and when to ask again.
    guard_recheck_at: HashMap<i64, Instant>,
    last_unknown_reason: HashMap<String, UnknownReasonTag>,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            in_flight_tasks: JoinSet::new(),
            in_flight_by_task: HashMap::new(),
            in_flight_attempts: HashSet::new(),
            unknown_last_checked: HashMap::new(),
            last_guard_reason: HashMap::new(),
            guard_recheck_at: HashMap::new(),
            last_unknown_reason: HashMap::new(),
        }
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
        () = Box::pin(run_pass(&config, &db, &lnd, timings, &mut state)) => {}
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
            () = Box::pin(run_pass(&config, &db, &lnd, timings, &mut state)) => {}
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
                    state.unknown_last_checked.remove(&attempt_id);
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

async fn run_pass(
    config: &Config,
    db: &Db,
    lnd: &Lnd,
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
    state
        .unknown_last_checked
        .retain(|id, _| active_ids.contains(id.as_str()));
    state
        .last_unknown_reason
        .retain(|id, _| active_ids.contains(id.as_str()));

    // Step 1: Reconcile every active attempt before considering any new open.
    // Reconciling runs even when `channel.openingEnabled` is false.
    let mut active_pubkeys: HashSet<String> = HashSet::new();
    for attempt in &active_attempts {
        let still_active = reconcile_attempt(db, lnd, timings, state, attempt).await;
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

    // Guard 1: opening is switched on.
    if !config.channel.opening_enabled {
        for req in &openable {
            state.log_guard_once(
                req,
                GuardSkipReason::OpeningDisabled,
                "channel.openingEnabled is false",
            );
        }
        return;
    }

    // Lazily read the connected peer list at most once per pass, only when a request needs it.
    let mut connected_peers: Option<HashSet<String>> = None;

    for req in openable {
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

        // Guard 2: per-wallet backoff from stored sent-then-cancelled attempts.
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

        // Guard 3: wallet is a connected peer (ListPeers read once per pass).
        let peers = match &connected_peers {
            Some(set) => set,
            None => match lnd.list_peer_pubkeys().await {
                Ok(set) => connected_peers.insert(set),
                Err(err) => {
                    log::warn!("channel pass ListPeers failed: {err}");
                    return;
                }
            },
        };
        if !peers.contains(&req.pubkey) {
            state.log_guard_once(
                &req,
                GuardSkipReason::PeerNotConnected,
                "wallet is not connected as a peer",
            );
            continue;
        }

        // The guards below ask lnd. A request one of them held back is not asked about
        // again until the recheck interval has passed.
        if state
            .guard_recheck_at
            .get(&req.id)
            .is_some_and(|at| Instant::now() < *at)
        {
            continue;
        }

        // Guard 4: no pending-open channel with this peer.
        match lnd.has_pending_open_channel(&req.pubkey).await {
            Ok(true) => {
                state.log_guard_once(
                    &req,
                    GuardSkipReason::PendingChannelExists,
                    "peer already has a pending-open channel on lnd",
                );
                state.defer_guards(req.id, timings);
                continue;
            }
            Ok(false) => {}
            Err(err) => {
                log::warn!(
                    "channel pass PendingChannels failed for request_id={}: {err}",
                    req.id
                );
                state.defer_guards(req.id, timings);
                continue;
            }
        }

        let Ok(capacity_sat) = u64::try_from(req.capacity_sat) else {
            log::error!(
                "invalid negative capacity_sat {} on request_id={}",
                req.capacity_sat,
                req.id
            );
            state.defer_guards(req.id, timings);
            continue;
        };

        // Guard 5: fresh on-chain fee estimate within ceilings and rate >= 1 sat/vbyte.
        // The exact checked rate is passed to OpenChannelSync (`sat_per_vbyte`).
        let estimate = match lnd.estimate_fee(capacity_sat, OPEN_FEE_TARGET_CONF).await {
            Ok(est) => est,
            Err(err) => {
                log::warn!(
                    "channel pass EstimateFee failed for request_id={}: {err}",
                    req.id
                );
                state.defer_guards(req.id, timings);
                continue;
            }
        };
        if fees::is_fee_too_high(estimate, &config.on_chain_fee) {
            state.log_guard_once(
                &req,
                GuardSkipReason::FeeTooHigh,
                &format!(
                    "on-chain fee {} sat ({} sat/vB) exceeds configured ceiling",
                    estimate.fee_sat, estimate.fee_rate_sat_per_vbyte
                ),
            );
            state.defer_guards(req.id, timings);
            continue;
        }
        if estimate.fee_rate_sat_per_vbyte == 0 {
            state.log_guard_once(
                &req,
                GuardSkipReason::ZeroFeeRate,
                "on-chain fee estimate returned 0 sat/vbyte",
            );
            state.defer_guards(req.id, timings);
            continue;
        }

        // Guard 6: confirmed default-account balance covers this channel + other active attempts.
        let balance = match lnd.wallet_balance().await {
            Ok(b) => b,
            Err(err) => {
                log::warn!(
                    "channel pass WalletBalance failed for request_id={}: {err}",
                    req.id
                );
                state.defer_guards(req.id, timings);
                continue;
            }
        };
        let other_active = match db.active_open_attempts_budget().await {
            Ok(b) => b,
            Err(DbError::Closed) => return,
            Err(err) => {
                log::warn!("channel pass failed to query active open attempts budget: {err}");
                state.defer_guards(req.id, timings);
                continue;
            }
        };
        if !has_sufficient_open_balance(
            balance,
            other_active,
            config.on_chain_fee.max_fee_sat,
            capacity_sat,
            estimate.fee_sat,
        ) {
            state.log_guard_once(
                &req,
                GuardSkipReason::InsufficientBalance,
                &format!(
                    "confirmed balance {} sat (anchor reserve {} sat) does not cover channel {} sat + fee {} sat and {} other active attempt(s)",
                    balance.confirmed_balance_sat,
                    balance.anchor_reserve_sat,
                    capacity_sat,
                    estimate.fee_sat,
                    other_active.count
                ),
            );
            state.defer_guards(req.id, timings);
            continue;
        }

        // Reserve -> mark sent -> spawn OpenChannelSync.
        if Box::pin(reserve_and_spawn_open(
            config,
            db,
            lnd,
            timings,
            state,
            &req,
            estimate.fee_rate_sat_per_vbyte,
        ))
        .await
        {
            active_pubkeys.insert(req.pubkey.clone());
            state.last_guard_reason.remove(&req.id);
        } else {
            state.defer_guards(req.id, timings);
        }
    }
}

/// Reconciles one active attempt. Returns `true` if the attempt remains active (so the
/// wallet should not start another open on this pass).
async fn reconcile_attempt(
    db: &Db,
    lnd: &Lnd,
    timings: ChannelTimings,
    state: &mut WorkerState,
    attempt: &ChannelOpenAttempt,
) -> bool {
    let in_flight = state.in_flight_attempts.contains(&attempt.id);
    let now_secs = time::unix_now_secs();

    let snapshot = if attempt.state == OpenAttemptState::Unknown {
        // Re-check immediately on first sighting, when `unknown_recheck_interval` has
        // elapsed, or once the previously computed `release_at` time has been reached.
        let due = match state.unknown_last_checked.get(&attempt.id) {
            None => true,
            Some((last_checked, release_at)) => {
                last_checked.elapsed() >= timings.unknown_recheck_interval
                    || release_at.is_some_and(|at| now_secs >= at)
            }
        };
        if !due {
            return true;
        }

        match lnd.peer_channels_snapshot(&attempt.pubkey).await {
            Ok(snap) => Some(snap),
            Err(err) => {
                log::warn!(
                    "reconcile snapshot failed for attempt_id={} pubkey={}: {err}",
                    attempt.id,
                    attempt.pubkey
                );
                state
                    .unknown_last_checked
                    .insert(attempt.id.clone(), (Instant::now(), None));
                state.log_unknown_once(attempt, &UnknownReason::LndUnavailable);
                return true;
            }
        }
    } else {
        None
    };

    let now_secs = time::unix_now_secs();
    let decision = decide_reconcile(attempt, in_flight, snapshot.as_ref(), now_secs, timings);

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
                Ok(false) => true,
                Err(DbError::Closed) => true,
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
                    state.unknown_last_checked.remove(&attempt.id);
                    // Re-check immediately on this pass in case the channel already exists on lnd.
                    let mut updated = attempt.clone();
                    updated.state = OpenAttemptState::Unknown;
                    updated.failure_kind = Some(FailureKind::Ambiguous);
                    updated.updated_at = now_secs;
                    return Box::pin(reconcile_attempt(db, lnd, timings, state, &updated)).await;
                }
                Ok(false) => true,
                Err(DbError::Closed) => true,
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
                    state.unknown_last_checked.remove(&attempt.id);
                    state.last_unknown_reason.remove(&attempt.id);
                    false
                }
                Ok(false) => true,
                Err(DbError::Closed) => true,
                Err(err) => {
                    log::error!(
                        "failed to finalize reconciled attempt_id={} channel_point={channel_point}: {err}",
                        attempt.id
                    );
                    true
                }
            }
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
                        "attempt_id={} request_id={} pubkey={} state unknown -> cancelled (release delay elapsed, evidence clean)",
                        attempt.id,
                        attempt.request_id,
                        attempt.pubkey
                    );
                    state.unknown_last_checked.remove(&attempt.id);
                    state.last_unknown_reason.remove(&attempt.id);
                    false
                }
                Ok(false) => true,
                Err(DbError::Closed) => true,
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
            let release_at = match reason {
                UnknownReason::ReleaseDelayNotElapsed { release_at } => Some(release_at),
                _ => None,
            };
            state
                .unknown_last_checked
                .insert(attempt.id.clone(), (Instant::now(), release_at));
            state.log_unknown_once(attempt, &reason);
            true
        }
    }
}

/// Captures baseline, reserves `reserved`, marks `sent`, and spawns `OpenChannelSync`.
/// Returns `true` if a new attempt was reserved (even if marking `sent` failed, so this
/// pass does not touch the wallet again until the next reconcile).
async fn reserve_and_spawn_open(
    config: &Config,
    db: &Db,
    lnd: &Lnd,
    timings: ChannelTimings,
    state: &mut WorkerState,
    req: &ChannelRequest,
    sat_per_vbyte: u64,
) -> bool {
    // Step 1: Read baseline from lnd. If any call fails, stop; nothing was stored.
    let baseline = match lnd.peer_channels_snapshot(&req.pubkey).await {
        Ok(snap) => snap,
        Err(err) => {
            log::warn!(
                "baseline snapshot failed before reserving request_id={} pubkey={}: {err}",
                req.id,
                req.pubkey
            );
            return false;
        }
    };
    if baseline.pending_open_count > 0 {
        state.log_guard_once(
            req,
            GuardSkipReason::PendingChannelExists,
            "peer already has a pending-open channel on lnd",
        );
        return false;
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
        return false;
    };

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

    fn clean_snapshot() -> PeerChannelsSnapshot {
        PeerChannelsSnapshot {
            open_channels: vec![ObservedChannel {
                channel_point: Some("aaaa:0".to_string()),
                memo: Some(String::new()),
            }],
            closed_channels: vec![ObservedChannel {
                channel_point: Some("bbbb:1".to_string()),
                memo: None,
            }],
            pending_open_count: 0,
        }
    }

    #[test]
    fn reconcile_reserved_sent_and_terminal_states() {
        let timings = ChannelTimings::default();

        // Terminal states are no-ops.
        for terminal in [OpenAttemptState::Opened, OpenAttemptState::Cancelled] {
            let attempt = sample_attempt(terminal, None);
            assert_eq!(
                decide_reconcile(&attempt, false, None, NOW, timings),
                ReconcileDecision::Noop
            );
        }

        // `reserved` with no call in flight -> CancelPreSend.
        let reserved = sample_attempt(OpenAttemptState::Reserved, None);
        assert_eq!(
            decide_reconcile(&reserved, false, None, NOW, timings),
            ReconcileDecision::CancelPreSend
        );
        assert_eq!(
            decide_reconcile(&reserved, true, None, NOW, timings),
            ReconcileDecision::WaitInFlight
        );

        // `sent`: leave if in flight, move to ambiguous if not.
        let sent = sample_attempt(OpenAttemptState::Sent, None);
        assert_eq!(
            decide_reconcile(&sent, true, None, NOW, timings),
            ReconcileDecision::WaitInFlight
        );
        assert_eq!(
            decide_reconcile(&sent, false, None, NOW, timings),
            ReconcileDecision::MarkAmbiguous
        );
    }

    #[test]
    fn reconcile_unknown_only_opens_on_unique_memo_match() {
        let timings = ChannelTimings::default();
        let mut attempt = sample_attempt(OpenAttemptState::Unknown, Some(FailureKind::Ambiguous));
        // Even immediately after failing (delay NOT elapsed), a unique memo match finalizes.
        attempt.updated_at = NOW;

        // Missing snapshot -> LndUnavailable.
        assert_eq!(
            decide_reconcile(&attempt, false, None, NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::LndUnavailable)
        );

        // Single open channel with matching memo -> FinalizeOpened.
        let mut snap = clean_snapshot();
        snap.open_channels.push(ObservedChannel {
            channel_point: Some("cccc:0".to_string()),
            memo: Some(attempt_memo(ATTEMPT_ID)),
        });
        assert_eq!(
            decide_reconcile(&attempt, false, Some(&snap), NOW, timings),
            ReconcileDecision::FinalizeOpened {
                channel_point: "cccc:0".to_string()
            }
        );

        // Same channel observed in both ListChannels and PendingChannels (race during
        // pending_open -> open) deduplicates to a single channel point -> FinalizeOpened.
        snap.open_channels.push(ObservedChannel {
            channel_point: Some("cccc:0".to_string()),
            memo: Some(attempt_memo(ATTEMPT_ID)),
        });
        assert_eq!(
            decide_reconcile(&attempt, false, Some(&snap), NOW, timings),
            ReconcileDecision::FinalizeOpened {
                channel_point: "cccc:0".to_string()
            }
        );

        // Two distinct channel points with matching memo -> error, stay unknown.
        snap.open_channels.push(ObservedChannel {
            channel_point: Some("dddd:1".to_string()),
            memo: Some(attempt_memo(ATTEMPT_ID)),
        });
        assert_eq!(
            decide_reconcile(&attempt, false, Some(&snap), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::MultipleMatchingMemos { count: 2 })
        );

        // Matching memo with missing channel point -> stay unknown.
        let mut no_cp_memo = clean_snapshot();
        no_cp_memo.open_channels.push(ObservedChannel {
            channel_point: None,
            memo: Some(attempt_memo(ATTEMPT_ID)),
        });
        assert_eq!(
            decide_reconcile(&attempt, false, Some(&no_cp_memo), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::MatchingMemoMissingChannelPoint)
        );

        // A new open channel WITHOUT matching memo NEVER yields FinalizeOpened.
        let mut wrong_memo = clean_snapshot();
        wrong_memo.open_channels.push(ObservedChannel {
            channel_point: Some("eeee:0".to_string()),
            memo: Some("dunder-payout:ffffffffffffffffffffffffffffffff".to_string()),
        });
        attempt.updated_at = NOW - 3_600;
        assert_eq!(
            decide_reconcile(&attempt, false, Some(&wrong_memo), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnexpectedOpenChannel {
                channel_point: "eeee:0".to_string()
            })
        );
    }

    #[test]
    fn reconcile_unknown_cancel_requires_delay_and_clean_evidence() {
        let timings = ChannelTimings::default();
        let snap = clean_snapshot();

        // Rejected: 60s delay exact boundary.
        let mut rejected = sample_attempt(OpenAttemptState::Unknown, Some(FailureKind::Rejected));
        rejected.updated_at = NOW - 59;
        assert_eq!(
            decide_reconcile(&rejected, false, Some(&snap), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::ReleaseDelayNotElapsed {
                release_at: rejected.updated_at + 60
            })
        );
        rejected.updated_at = NOW - 60;
        assert_eq!(
            decide_reconcile(&rejected, false, Some(&snap), NOW, timings),
            ReconcileDecision::CancelConfirmedDead
        );

        // Ambiguous: 30m (1800s) delay exact boundary.
        let mut ambiguous = sample_attempt(OpenAttemptState::Unknown, Some(FailureKind::Ambiguous));
        ambiguous.updated_at = NOW - 1_799;
        assert_eq!(
            decide_reconcile(&ambiguous, false, Some(&snap), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::ReleaseDelayNotElapsed {
                release_at: ambiguous.updated_at + 1_800
            })
        );
        ambiguous.updated_at = NOW - 1_800;
        assert_eq!(
            decide_reconcile(&ambiguous, false, Some(&snap), NOW, timings),
            ReconcileDecision::CancelConfirmedDead
        );

        // A pre-existing open baseline channel (`aaaa:0`) that closed since the attempt was
        // reserved is allowed in `closed_channels` -> still clean!
        let closed_baseline_open = PeerChannelsSnapshot {
            open_channels: vec![],
            closed_channels: vec![
                ObservedChannel {
                    channel_point: Some("bbbb:1".to_string()),
                    memo: None,
                },
                ObservedChannel {
                    channel_point: Some("aaaa:0".to_string()),
                    memo: Some(String::new()),
                },
            ],
            pending_open_count: 0,
        };
        assert_eq!(
            decide_reconcile(&ambiguous, false, Some(&closed_baseline_open), NOW, timings),
            ReconcileDecision::CancelConfirmedDead
        );

        // Dirty 1: unexpected open/pending-open channel not in open baseline.
        let mut dirty_open = clean_snapshot();
        dirty_open.open_channels.push(ObservedChannel {
            channel_point: Some("newopen:0".to_string()),
            memo: Some(String::new()),
        });
        assert_eq!(
            decide_reconcile(&ambiguous, false, Some(&dirty_open), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnexpectedOpenChannel {
                channel_point: "newopen:0".to_string()
            })
        );

        // Dirty 2: unexpected waiting-close/force-closing/closed channel not in open or closed baseline.
        let mut dirty_closed = clean_snapshot();
        dirty_closed.closed_channels.push(ObservedChannel {
            channel_point: Some("newclosed:0".to_string()),
            memo: None,
        });
        assert_eq!(
            decide_reconcile(&ambiguous, false, Some(&dirty_closed), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnexpectedClosedChannel {
                channel_point: "newclosed:0".to_string()
            })
        );

        // Dirty 3: an open channel lacks a channel point.
        let mut missing_open_cp = clean_snapshot();
        missing_open_cp.open_channels.push(ObservedChannel {
            channel_point: None,
            memo: Some(String::new()),
        });
        assert_eq!(
            decide_reconcile(&ambiguous, false, Some(&missing_open_cp), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnidentifiedPeerChannel)
        );

        // Dirty 4: a closed/closing channel lacks a channel point.
        let mut missing_closed_cp = clean_snapshot();
        missing_closed_cp.closed_channels.push(ObservedChannel {
            channel_point: None,
            memo: None,
        });
        assert_eq!(
            decide_reconcile(&ambiguous, false, Some(&missing_closed_cp), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::UnidentifiedPeerChannel)
        );

        // Dirty 5: closing channel carries this attempt's memo (even if somehow in baseline).
        let mut memo_in_closing = clean_snapshot();
        memo_in_closing.closed_channels.push(ObservedChannel {
            channel_point: Some("aaaa:0".to_string()),
            memo: Some(attempt_memo(ATTEMPT_ID)),
        });
        assert_eq!(
            decide_reconcile(&ambiguous, false, Some(&memo_in_closing), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::MatchingMemoInClosingChannel {
                channel_point: "aaaa:0".to_string()
            })
        );

        // Dirty 6: corrupt baseline JSON.
        let mut bad_baseline = ambiguous.clone();
        bad_baseline.baseline_open_channel_points = "not-json".to_string();
        assert_eq!(
            decide_reconcile(&bad_baseline, false, Some(&snap), NOW, timings),
            ReconcileDecision::LeaveUnknown(UnknownReason::CorruptBaseline)
        );
    }

    #[test]
    fn grpc_code_classification_and_channel_point_parsing() {
        // Rejected only for a status lnd itself sent, with a code its handler uses.
        for code in [2, 3, 9] {
            assert_eq!(classify_grpc_error(code, true), FailureKind::Rejected);
        }
        // The same codes made up by the gRPC client (broken connection): lnd may still be
        // running the funding flow.
        for code in -1..=20 {
            assert_eq!(
                classify_grpc_error(code, false),
                FailureKind::Ambiguous,
                "client-side code {code} must be Ambiguous"
            );
        }
        for code in [-1, 0, 1, 4, 5, 6, 7, 8, 10, 11, 12, 13, 14, 15, 16, 17, 999] {
            assert_eq!(
                classify_grpc_error(code, true),
                FailureKind::Ambiguous,
                "code {code} must be Ambiguous"
            );
        }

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
