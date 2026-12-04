use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use lnd_grpc_rust::lnrpc::failure::FailureCode;
use lnd_grpc_rust::routerrpc::{
    ForwardHtlcInterceptRequest, ForwardHtlcInterceptResponse, ResolveHoldForwardAction,
};
use tokio::sync::oneshot;

use crate::lnd::{ChannelVisibilityInfo, HtlcInterceptHandler, Lnd, LndError};

/// How long a `ListChannels` snapshot is reused before refreshing.
pub const CHANNEL_CACHE_TTL: Duration = Duration::from_secs(30);

/// Minimum interval between `ListChannels` reloads triggered by an unknown channel ID
/// (or after a failed load). Bounds load even under a flood of forwards naming bogus IDs.
pub const MISS_RELOAD_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Short per-call deadline for `ListChannels` inside the interceptor, independent of
/// `lnd.callTimeoutSecs`, so a slow lnd never stalls forwarded HTLCs.
pub const LIST_CHANNELS_DEADLINE: Duration = Duration::from_secs(3);

/// Initial delay before retrying the `HtlcInterceptor` stream after it ends or fails.
pub const STREAM_RECONNECT_INITIAL: Duration = Duration::from_secs(1);

/// Maximum delay before retrying the `HtlcInterceptor` stream.
pub const STREAM_RECONNECT_MAX: Duration = Duration::from_secs(30);

/// How long a stream attempt must stay open before resetting reconnect backoff and
/// re-enabling failure logging for a fresh outage.
pub const STREAM_STABLE_DURATION: Duration = Duration::from_secs(30);

/// The value lnd puts in `outgoing_requested_chan_id` for a forward addressed to a node
/// instead of a channel (a blinded route). It is not a channel id.
///
/// Such a forward is always let through, although lnd v0.21 names the node in
/// `outgoing_requested_node_id`: the snapshot of channels can be older than a peer's first
/// private channel, a forward that names the node causes no miss that would reload it, and
/// the policy must never fail a wallet's payment. See "Node policy" in docs/design.md.
const NODE_ID_FORWARD_SCID: u64 = u64::MAX;

/// True when `id` cannot name a channel: missing (zero) or the node-forward marker.
fn is_not_a_channel_id(id: u64) -> bool {
    id == 0 || id == NODE_ID_FORWARD_SCID
}

/// At most one log line about refused forwards per this interval. Anyone can send
/// forwards that will be refused, at no cost, so a line per forward would let them fill
/// the log.
pub const REJECT_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Policy decision for a single forwarded HTLC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardDecision {
    Reject,
    Resume,
}

/// Pure policy decision for a single forwarded HTLC.
///
/// Rejects **only** when both channel IDs are present and non-zero, both exist in
/// `public_by_chan_id`, and both are public (`true`). Lets the forward through in every
/// other case: missing or zero ID, a forward addressed to a node, ID absent from the map,
/// or either channel private.
pub fn decide_forward(
    incoming_chan_id: Option<u64>,
    outgoing_chan_id: Option<u64>,
    public_by_chan_id: &HashMap<u64, bool>,
) -> ForwardDecision {
    let (Some(in_id), Some(out_id)) = (incoming_chan_id, outgoing_chan_id) else {
        return ForwardDecision::Resume;
    };
    if is_not_a_channel_id(in_id) || is_not_a_channel_id(out_id) {
        return ForwardDecision::Resume;
    }
    if public_by_chan_id.get(&in_id) == Some(&true) && public_by_chan_id.get(&out_id) == Some(&true)
    {
        ForwardDecision::Reject
    } else {
        ForwardDecision::Resume
    }
}

/// Builds a map from every non-zero id lnd's switch accepts for a channel to whether that
/// channel counts as public for the policy.
///
/// A channel counts as public only when it is public **and its peer has no private
/// channel with us**. The id in a forward names the peer more than the channel: lnd sends
/// the forward over any channel it has with the peer of the requested one
/// (`htlcswitch/switch.go`, non-strict forwarding). So a forward that names a peer's public
/// channel may be carried by that peer's private channel, and refusing it could fail a
/// wallet's payment. A peer with any private channel is treated as a wallet.
///
/// Covers `chan_id`, `zero_conf_confirmed_scid` and every entry in `alias_scids`: the ids
/// our own lnd assigned. Zero values are skipped. If two channels ever share an id, the
/// entry is public only when both are, so a doubt lets the forward through.
pub fn build_channel_visibility_map(channels: &[ChannelVisibilityInfo]) -> HashMap<u64, bool> {
    let peers_with_private_channel: HashSet<&str> = channels
        .iter()
        .filter(|ch| ch.private)
        .map(|ch| ch.remote_pubkey.as_str())
        .collect();

    let mut map = HashMap::new();
    for ch in channels {
        let is_public =
            !ch.private && !peers_with_private_channel.contains(ch.remote_pubkey.as_str());
        for id in [ch.chan_id, ch.zero_conf_confirmed_scid]
            .into_iter()
            .chain(ch.alias_scids.iter().copied())
        {
            if id == 0 {
                continue;
            }
            map.entry(id)
                .and_modify(|existing| *existing = *existing && is_public)
                .or_insert(is_public);
        }
    }
    map
}

/// Returns true when lnd offered an HTLC whose incoming channel has already force-closed
/// and is being resolved on-chain.
///
/// In lnd v0.21 (`htlcswitch/interceptable_switch.go` and `witness_beacon.go`), off-chain
/// forwards have `auto_fail_height = incoming_expiry - CltvRejectDelta` (19 blocks before
/// expiry), while on-chain HTLCs report `auto_fail_height = incoming_expiry`. For an
/// on-chain HTLC lnd accepts only `SETTLE` and terminates the interceptor stream on
/// `RESUME`, `RESUME_MODIFIED`, or `FAIL` (`htlcswitch/held_htlc_set.go`). Because Dunder
/// never settles forwards, on-chain offers must be left unanswered.
pub fn is_on_chain_htlc(auto_fail_height: i32, incoming_expiry: u32) -> bool {
    auto_fail_height > 0 && u32::try_from(auto_fail_height).ok() == Some(incoming_expiry)
}

struct ChannelVisibilityCache {
    public_by_chan_id: HashMap<u64, bool>,
    loaded_at: Option<Instant>,
    last_reload_at: Option<Instant>,
    last_load_error_logged: bool,
}

impl ChannelVisibilityCache {
    fn new() -> Self {
        Self {
            public_by_chan_id: HashMap::new(),
            loaded_at: None,
            last_reload_at: None,
            last_load_error_logged: false,
        }
    }

    fn can_reload(&self) -> bool {
        self.last_reload_at
            .is_none_or(|t| t.elapsed() >= MISS_RELOAD_MIN_INTERVAL)
    }

    async fn reload(&mut self, lnd: &Lnd) -> bool {
        let result = lnd.list_channels_for_policy(LIST_CHANNELS_DEADLINE).await;
        self.last_reload_at = Some(Instant::now());
        match result {
            Ok(channels) => {
                self.public_by_chan_id = build_channel_visibility_map(&channels);
                self.loaded_at = Some(Instant::now());
                self.last_load_error_logged = false;
                true
            }
            Err(err) => {
                if !self.last_load_error_logged {
                    self.last_load_error_logged = true;
                    log::warn!(
                        "node policy failed to list channels (letting forwards through): {err}"
                    );
                }
                false
            }
        }
    }

    async fn decide(
        &mut self,
        lnd: &Lnd,
        incoming_chan_id: Option<u64>,
        outgoing_chan_id: Option<u64>,
    ) -> ForwardDecision {
        let (Some(in_id), Some(out_id)) = (incoming_chan_id, outgoing_chan_id) else {
            return ForwardDecision::Resume;
        };
        if is_not_a_channel_id(in_id) || is_not_a_channel_id(out_id) {
            return ForwardDecision::Resume;
        }

        let cache_fresh = self
            .loaded_at
            .is_some_and(|t| t.elapsed() < CHANNEL_CACHE_TTL);

        if !cache_fresh {
            if !self.can_reload() || !self.reload(lnd).await {
                return ForwardDecision::Resume;
            }
            return decide_forward(Some(in_id), Some(out_id), &self.public_by_chan_id);
        }

        match (
            self.public_by_chan_id.get(&in_id),
            self.public_by_chan_id.get(&out_id),
        ) {
            (Some(false), _) | (_, Some(false)) => ForwardDecision::Resume,
            (Some(true), Some(true)) => ForwardDecision::Reject,
            _ => {
                // At least one channel ID is missing from the cache (e.g. a channel opened
                // since the last load) and neither is known private. Reload once if the
                // rate limit allows; otherwise let the forward through.
                if !self.can_reload() || !self.reload(lnd).await {
                    return ForwardDecision::Resume;
                }
                decide_forward(Some(in_id), Some(out_id), &self.public_by_chan_id)
            }
        }
    }
}

/// Limits the log lines about refused forwards to one per [`REJECT_LOG_INTERVAL`]; the
/// next line says how many were left out.
struct RejectLog {
    last_logged_at: Option<Instant>,
    unlogged: u64,
}

impl RejectLog {
    fn new() -> Self {
        Self {
            last_logged_at: None,
            unlogged: 0,
        }
    }

    fn record(&mut self, incoming_chan_id: u64, outgoing_chan_id: u64) {
        if self
            .last_logged_at
            .is_some_and(|t| t.elapsed() < REJECT_LOG_INTERVAL)
        {
            self.unlogged = self.unlogged.saturating_add(1);
            return;
        }
        log::info!(
            "rejecting public-to-public HTLC forward incoming_chan_id={incoming_chan_id} outgoing_chan_id={outgoing_chan_id} ({} more rejected since the last such line)",
            self.unlogged
        );
        self.last_logged_at = Some(Instant::now());
        self.unlogged = 0;
    }
}

async fn handle_request(
    lnd: &Lnd,
    cache: &mut ChannelVisibilityCache,
    reject_log: &mut RejectLog,
    req: ForwardHtlcInterceptRequest,
) -> Option<ForwardHtlcInterceptResponse> {
    let Some(circuit_key) = req.incoming_circuit_key else {
        log::warn!("node policy received HTLC intercept request without incoming_circuit_key");
        return None;
    };

    if is_on_chain_htlc(req.auto_fail_height, req.incoming_expiry) {
        log::warn!(
            "leaving on-chain HTLC unanswered (lnd accepts only SETTLE) chan_id={} htlc_id={}",
            circuit_key.chan_id,
            circuit_key.htlc_id
        );
        return None;
    }

    let incoming_chan_id = Some(circuit_key.chan_id);
    let outgoing_chan_id = Some(req.outgoing_requested_chan_id);
    let decision = cache.decide(lnd, incoming_chan_id, outgoing_chan_id).await;

    match decision {
        ForwardDecision::Reject => {
            reject_log.record(circuit_key.chan_id, req.outgoing_requested_chan_id);
            Some(ForwardHtlcInterceptResponse {
                incoming_circuit_key: Some(circuit_key),
                action: ResolveHoldForwardAction::Fail as i32,
                failure_code: FailureCode::TemporaryChannelFailure as i32,
                ..Default::default()
            })
        }
        ForwardDecision::Resume => Some(ForwardHtlcInterceptResponse {
            incoming_circuit_key: Some(circuit_key),
            action: ResolveHoldForwardAction::Resume as i32,
            ..Default::default()
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamEndKind {
    Ended,
    AlreadyExists,
    LndError(i32),
    TransportError(i32),
    Other,
}

fn classify_stream_result(result: &Result<(), LndError>) -> StreamEndKind {
    match result {
        Ok(()) => StreamEndKind::Ended,
        Err(LndError::Rpc {
            from_lnd: true,
            code,
            message,
            ..
        }) => {
            if message
                .to_ascii_lowercase()
                .contains("interceptor already exists")
            {
                StreamEndKind::AlreadyExists
            } else {
                StreamEndKind::LndError(*code)
            }
        }
        Err(LndError::Rpc {
            from_lnd: false,
            code,
            ..
        }) => StreamEndKind::TransportError(*code),
        Err(_) => StreamEndKind::Other,
    }
}

/// Runs the public-to-public forward rejection HTLC interceptor until `shutdown_rx` fires.
///
/// Holds no persistent state, moves no money, and never sends `SETTLE`. Whenever lnd is
/// unreachable or another interceptor is already registered, it logs the reason once per
/// failure kind and retries with exponential backoff (1 s doubling to 30 s). While
/// disconnected, lnd forwards everything normally.
struct PolicyInterceptor {
    lnd: Lnd,
    cache: ChannelVisibilityCache,
    reject_log: RejectLog,
}

impl HtlcInterceptHandler for PolicyInterceptor {
    async fn handle(
        &mut self,
        req: ForwardHtlcInterceptRequest,
    ) -> Option<ForwardHtlcInterceptResponse> {
        handle_request(&self.lnd, &mut self.cache, &mut self.reject_log, req).await
    }
}

pub async fn run_worker(lnd: Lnd, mut shutdown_rx: oneshot::Receiver<()>) {
    let mut handler = PolicyInterceptor {
        lnd: lnd.clone(),
        cache: ChannelVisibilityCache::new(),
        reject_log: RejectLog::new(),
    };
    let mut backoff = STREAM_RECONNECT_INITIAL;
    // The kinds of failure already logged in the current outage.
    let mut logged_failures: Vec<StreamEndKind> = Vec::new();

    loop {
        // A new stream starts from a fresh channel list: what was loaded before the
        // stream ended may be from before an lnd restart.
        handler.cache = ChannelVisibilityCache::new();
        let attempt_started = Instant::now();
        let result = tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            res = Box::pin(lnd.run_htlc_interceptor(&mut handler)) => res,
        };

        if attempt_started.elapsed() >= STREAM_STABLE_DURATION {
            backoff = STREAM_RECONNECT_INITIAL;
            logged_failures.clear();
        }

        let kind = classify_stream_result(&result);
        if !logged_failures.contains(&kind) {
            logged_failures.push(kind);
            match &result {
                Ok(()) => {
                    log::warn!(
                        "node policy HTLC interceptor stream ended; retrying in {}s",
                        backoff.as_secs()
                    );
                }
                Err(err) => {
                    log::warn!(
                        "node policy HTLC interceptor stream unavailable (retrying in {}s): {err}",
                        backoff.as_secs()
                    );
                }
            }
        }

        tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            () = tokio::time::sleep(backoff) => {}
        }
        backoff = backoff.saturating_mul(2).min(STREAM_RECONNECT_MAX);
    }

    log::info!("node policy interceptor stopped cleanly");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_forward_rejects_only_known_public_to_public() {
        let mut map = HashMap::new();
        map.insert(101, true);
        map.insert(102, true);
        map.insert(201, false);
        map.insert(202, false);
        // Even if zero or the node-forward marker somehow appeared in the map, they must
        // always resume.
        map.insert(0, true);
        map.insert(u64::MAX, true);

        assert_eq!(
            decide_forward(Some(101), Some(102), &map),
            ForwardDecision::Reject
        );

        // Any private side resumes.
        assert_eq!(
            decide_forward(Some(101), Some(201), &map),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(201), Some(101), &map),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(201), Some(202), &map),
            ForwardDecision::Resume
        );

        // Unknown, missing, zero, or sentinel (node-ID forward) IDs resume.
        assert_eq!(
            decide_forward(Some(101), Some(999), &map),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(999), Some(102), &map),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(101), Some(u64::MAX), &map),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(None, Some(102), &map),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(101), None, &map),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(0), Some(102), &map),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(101), Some(0), &map),
            ForwardDecision::Resume
        );
    }

    #[test]
    fn build_channel_visibility_map_indexes_zero_conf_aliases_and_confirmed_scid() {
        let channels = vec![
            ChannelVisibilityInfo {
                remote_pubkey: "routing-peer".to_string(),
                private: false,
                chan_id: 1_000_001,
                zero_conf_confirmed_scid: 0,
                alias_scids: vec![],
            },
            ChannelVisibilityInfo {
                remote_pubkey: "wallet".to_string(),
                private: true,
                chan_id: 16_000_000_001,
                zero_conf_confirmed_scid: 850_000_001,
                alias_scids: vec![16_000_000_001, 16_000_000_002, 0],
            },
        ];

        let map = build_channel_visibility_map(&channels);
        assert!(!map.contains_key(&0));
        assert_eq!(map.get(&1_000_001), Some(&true));
        // Private zero-conf channel is found by every one of its IDs and aliases.
        assert_eq!(map.get(&16_000_000_001), Some(&false));
        assert_eq!(map.get(&850_000_001), Some(&false));
        assert_eq!(map.get(&16_000_000_002), Some(&false));

        // Forwarding from the public channel to any alias or confirmed SCID of the private
        // zero-conf channel must be resumed.
        for wallet_id in [16_000_000_001, 850_000_001, 16_000_000_002] {
            assert_eq!(
                decide_forward(Some(1_000_001), Some(wallet_id), &map),
                ForwardDecision::Resume
            );
        }
    }

    /// lnd may carry a forward over any channel it has with the requested channel's peer.
    /// A forward naming the public channel of a peer that also has a private channel must
    /// therefore pass; one between peers with only public channels is still refused.
    #[test]
    fn public_channel_of_a_peer_with_a_private_channel_is_not_refused() {
        let public = |peer: &str, chan_id: u64| ChannelVisibilityInfo {
            remote_pubkey: peer.to_string(),
            private: false,
            chan_id,
            zero_conf_confirmed_scid: 0,
            alias_scids: vec![],
        };
        let channels = vec![
            public("routing-a", 1),
            public("routing-b", 2),
            public("wallet", 3),
            ChannelVisibilityInfo {
                remote_pubkey: "wallet".to_string(),
                private: true,
                chan_id: 4,
                zero_conf_confirmed_scid: 0,
                alias_scids: vec![],
            },
        ];
        let map = build_channel_visibility_map(&channels);

        assert_eq!(
            decide_forward(Some(1), Some(2), &map),
            ForwardDecision::Reject
        );
        assert_eq!(
            decide_forward(Some(1), Some(3), &map),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(3), Some(2), &map),
            ForwardDecision::Resume
        );
    }

    #[test]
    fn detects_on_chain_htlc_offers_by_auto_fail_height() {
        // Off-chain: auto_fail_height is incoming_expiry - CltvRejectDelta (19 blocks).
        assert!(!is_on_chain_htlc(800_000 - 19, 800_000));
        // On-chain: auto_fail_height equals incoming_expiry.
        assert!(is_on_chain_htlc(800_000, 800_000));
        // Zero / negative values are never treated as on-chain.
        assert!(!is_on_chain_htlc(0, 0));
        assert!(!is_on_chain_htlc(-1, 100));
    }
}
