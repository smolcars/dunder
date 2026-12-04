use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use lnd_grpc_rust::lnrpc::failure::FailureCode;
use lnd_grpc_rust::routerrpc::{
    ForwardHtlcInterceptRequest, ForwardHtlcInterceptResponse, ResolveHoldForwardAction,
};
use tokio::sync::oneshot;

use crate::hex;
use crate::lnd::{ChannelVisibilityInfo, HtlcInterceptHandler, Lnd, LndError};

/// How long a `ListChannels` snapshot is reused before refreshing.
pub const CHANNEL_CACHE_TTL: Duration = Duration::from_secs(30);

/// Minimum interval between `ListChannels` reloads triggered by an unknown channel ID
/// (or after a failed load). Bounds load even under a flood of forwards naming bogus IDs.
pub const MISS_RELOAD_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Oldest channel snapshot on which a forward addressed to a **node** may be refused.
///
/// A forward that names a wallet's new private channel names an id the snapshot does not
/// have, which causes a reload. A forward that names the wallet's node does not: the peer
/// is already in the snapshot, as public-only if it had only public channels when the
/// snapshot was taken. So before such a forward is refused the snapshot must be as new as
/// the reload limit allows; otherwise the channel list is read again first.
pub const NODE_REJECT_MAX_SNAPSHOT_AGE: Duration = MISS_RELOAD_MIN_INTERVAL;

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
const NODE_ID_FORWARD_SCID: u64 = u64::MAX;

/// True when `id` cannot name a channel: missing (zero) or the node-forward marker.
fn is_not_a_channel_id(id: u64) -> bool {
    id == 0 || id == NODE_ID_FORWARD_SCID
}

/// Parses a 33-byte SEC1 compressed secp256k1 public key (`0x02` or `0x03` prefix).
fn parse_compressed_pubkey(bytes: &[u8]) -> Option<[u8; 33]> {
    let key: [u8; 33] = bytes.try_into().ok()?;
    matches!(key[0], 0x02 | 0x03).then_some(key)
}

fn parse_pubkey_hex(pubkey: &str) -> Option<[u8; 33]> {
    let bytes = hex::decode(pubkey).ok()?;
    parse_compressed_pubkey(&bytes)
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

/// Snapshot of channel and peer visibility built from `ListChannels`.
///
/// - `public_by_chan_id`: maps every non-zero id lnd's switch accepts (`chan_id`,
///   `zero_conf_confirmed_scid`, `alias_scids`) to `true` iff the channel is public **and**
///   its peer has no private channel with us.
/// - `public_by_peer`: maps each peer's 33-byte compressed public key (for peers we have
///   at least one channel with) to `true` iff that peer has **no** private channel with us.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChannelVisibility {
    pub public_by_chan_id: HashMap<u64, bool>,
    pub public_by_peer: HashMap<[u8; 33], bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutgoingTarget {
    Channel(u64),
    Node([u8; 33]),
}

fn parse_forward_targets(
    incoming_chan_id: Option<u64>,
    outgoing_chan_id: Option<u64>,
    outgoing_node_id: &[u8],
) -> Option<(u64, OutgoingTarget)> {
    let in_id = incoming_chan_id?;
    if is_not_a_channel_id(in_id) {
        return None;
    }
    let out_id = outgoing_chan_id?;
    if out_id == 0 {
        return None;
    }
    let target = if out_id == NODE_ID_FORWARD_SCID {
        OutgoingTarget::Node(parse_compressed_pubkey(outgoing_node_id)?)
    } else {
        // In lnd v0.21.8-beta (`lnrpc/routerrpc/forward_interceptor.go`), channel-addressed
        // forwards carry the requested SCID and leave `outgoing_requested_node_id` empty;
        // judge them strictly by channel ID.
        OutgoingTarget::Channel(out_id)
    };
    Some((in_id, target))
}

fn decide_parsed(
    in_id: u64,
    target: OutgoingTarget,
    visibility: &ChannelVisibility,
) -> ForwardDecision {
    if visibility.public_by_chan_id.get(&in_id) != Some(&true) {
        return ForwardDecision::Resume;
    }
    let outgoing_public = match target {
        OutgoingTarget::Channel(out_id) => visibility.public_by_chan_id.get(&out_id),
        OutgoingTarget::Node(node_id) => visibility.public_by_peer.get(&node_id),
    };
    if outgoing_public == Some(&true) {
        ForwardDecision::Reject
    } else {
        ForwardDecision::Resume
    }
}

/// Pure policy decision for a single forwarded HTLC.
///
/// For a channel-addressed forward (`outgoing_chan_id` is a real non-zero channel id),
/// rejects **only** when both channel IDs exist in `visibility.public_by_chan_id` and both
/// count as public (`true`), ignoring `outgoing_node_id`.
///
/// For a node-addressed forward (`outgoing_chan_id == Some(u64::MAX)`), rejects **only**
/// when the incoming channel exists in `visibility.public_by_chan_id` as public (`true`)
/// **and** `outgoing_node_id` is a well-formed 33-byte compressed public key that exists in
/// `visibility.public_by_peer` as public-only (`true`, meaning we have at least one channel
/// with that peer and none of them is private).
///
/// Lets the forward through in every other case: missing or zero ID, empty or malformed
/// node ID, unknown channel or peer, or either side private.
pub fn decide_forward(
    incoming_chan_id: Option<u64>,
    outgoing_chan_id: Option<u64>,
    outgoing_node_id: &[u8],
    visibility: &ChannelVisibility,
) -> ForwardDecision {
    let Some((in_id, target)) =
        parse_forward_targets(incoming_chan_id, outgoing_chan_id, outgoing_node_id)
    else {
        return ForwardDecision::Resume;
    };
    decide_parsed(in_id, target, visibility)
}

/// Builds channel and peer visibility maps from `ListChannels`.
///
/// A channel or peer counts as public only when it is public **and the peer has no private
/// channel with us**. The id in a forward names the peer more than the channel: lnd sends
/// the forward over any channel it has with the peer of the requested one
/// (`htlcswitch/switch.go`, non-strict forwarding). So a forward that names a peer's public
/// channel or node ID may be carried by that peer's private channel, and refusing it could
/// fail a wallet's payment. A peer with any private channel is treated as a wallet.
///
/// Covers `chan_id`, `zero_conf_confirmed_scid` and every entry in `alias_scids`: the ids
/// our own lnd assigned. Zero values are skipped. If two channels ever share an id, the
/// entry is public only when both are, so a doubt lets the forward through.
pub fn build_channel_visibility(channels: &[ChannelVisibilityInfo]) -> ChannelVisibility {
    let mut peers_with_private_pubkey: HashSet<[u8; 33]> = HashSet::new();
    let mut peers_with_private_raw: HashSet<&str> = HashSet::new();
    for ch in channels {
        if ch.private {
            if let Some(pk) = parse_pubkey_hex(&ch.remote_pubkey) {
                peers_with_private_pubkey.insert(pk);
            } else {
                peers_with_private_raw.insert(ch.remote_pubkey.as_str());
            }
        }
    }

    let mut public_by_chan_id = HashMap::new();
    let mut public_by_peer = HashMap::new();
    for ch in channels {
        let parsed_pk = parse_pubkey_hex(&ch.remote_pubkey);
        let peer_has_private = match parsed_pk {
            Some(pk) => peers_with_private_pubkey.contains(&pk),
            None => peers_with_private_raw.contains(ch.remote_pubkey.as_str()),
        };
        let is_public = !ch.private && !peer_has_private;

        if let Some(pk) = parsed_pk {
            public_by_peer
                .entry(pk)
                .and_modify(|existing: &mut bool| *existing = *existing && is_public)
                .or_insert(is_public);
        }

        for id in [ch.chan_id, ch.zero_conf_confirmed_scid]
            .into_iter()
            .chain(ch.alias_scids.iter().copied())
        {
            if id == 0 {
                continue;
            }
            public_by_chan_id
                .entry(id)
                .and_modify(|existing| *existing = *existing && is_public)
                .or_insert(is_public);
        }
    }

    ChannelVisibility {
        public_by_chan_id,
        public_by_peer,
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachePlan {
    Decided(ForwardDecision),
    Reload,
}

struct ChannelVisibilityCache {
    visibility: ChannelVisibility,
    loaded_at: Option<Instant>,
    last_reload_at: Option<Instant>,
    last_load_error_logged: bool,
}

impl ChannelVisibilityCache {
    fn new() -> Self {
        Self {
            visibility: ChannelVisibility::default(),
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
                self.visibility = build_channel_visibility(&channels);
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

    /// What the snapshot alone says about a forward at time `now`: a decision, or that the
    /// channel list has to be read again before deciding.
    fn plan(&self, in_id: u64, target: OutgoingTarget, now: Instant) -> CachePlan {
        let Some(age) = self
            .loaded_at
            .map(|t| now.saturating_duration_since(t))
            .filter(|age| *age < CHANNEL_CACHE_TTL)
        else {
            return CachePlan::Reload;
        };

        let in_vis = self.visibility.public_by_chan_id.get(&in_id);
        let out_vis = match target {
            OutgoingTarget::Channel(out_id) => self.visibility.public_by_chan_id.get(&out_id),
            OutgoingTarget::Node(node_id) => self.visibility.public_by_peer.get(&node_id),
        };

        match (in_vis, out_vis) {
            (Some(false), _) | (_, Some(false)) => CachePlan::Decided(ForwardDecision::Resume),
            (Some(true), Some(true)) => match target {
                OutgoingTarget::Channel(_) => CachePlan::Decided(ForwardDecision::Reject),
                // See `NODE_REJECT_MAX_SNAPSHOT_AGE`: the peer may have got its first
                // private channel since the snapshot was taken.
                OutgoingTarget::Node(_) if age < NODE_REJECT_MAX_SNAPSHOT_AGE => {
                    CachePlan::Decided(ForwardDecision::Reject)
                }
                OutgoingTarget::Node(_) => CachePlan::Reload,
            },
            // At least one channel or peer is missing from the snapshot (e.g. a channel
            // opened since the last load) and neither side is known private.
            _ => CachePlan::Reload,
        }
    }

    async fn decide(
        &mut self,
        lnd: &Lnd,
        incoming_chan_id: Option<u64>,
        outgoing_chan_id: Option<u64>,
        outgoing_node_id: &[u8],
    ) -> (ForwardDecision, Option<OutgoingTarget>) {
        let Some((in_id, target)) =
            parse_forward_targets(incoming_chan_id, outgoing_chan_id, outgoing_node_id)
        else {
            return (ForwardDecision::Resume, None);
        };

        let decision = match self.plan(in_id, target, Instant::now()) {
            CachePlan::Decided(decision) => decision,
            // Reload once if the rate limit allows; otherwise let the forward through.
            CachePlan::Reload => {
                if !self.can_reload() || !self.reload(lnd).await {
                    ForwardDecision::Resume
                } else {
                    decide_parsed(in_id, target, &self.visibility)
                }
            }
        };
        (decision, Some(target))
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

    fn record(&mut self, incoming_chan_id: u64, outgoing: OutgoingTarget) {
        if self
            .last_logged_at
            .is_some_and(|t| t.elapsed() < REJECT_LOG_INTERVAL)
        {
            self.unlogged = self.unlogged.saturating_add(1);
            return;
        }
        match outgoing {
            OutgoingTarget::Channel(outgoing_chan_id) => {
                log::info!(
                    "rejecting public-to-public HTLC forward incoming_chan_id={incoming_chan_id} outgoing_chan_id={outgoing_chan_id} ({} more rejected since the last such line)",
                    self.unlogged
                );
            }
            OutgoingTarget::Node(node_id) => {
                log::info!(
                    "rejecting public-to-public HTLC forward incoming_chan_id={incoming_chan_id} outgoing_node_id={} ({} more rejected since the last such line)",
                    hex::encode(&node_id),
                    self.unlogged
                );
            }
        }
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
    let (decision, target) = cache
        .decide(
            lnd,
            incoming_chan_id,
            outgoing_chan_id,
            &req.outgoing_requested_node_id,
        )
        .await;

    match decision {
        ForwardDecision::Reject => {
            if let Some(target) = target {
                reject_log.record(circuit_key.chan_id, target);
            }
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

    fn sample_pubkey(prefix: u8, fill: u8) -> [u8; 33] {
        let mut key = [fill; 33];
        key[0] = prefix;
        key
    }

    #[test]
    fn decide_forward_rejects_only_known_public_to_public() {
        let mut visibility = ChannelVisibility::default();
        visibility.public_by_chan_id.insert(101, true);
        visibility.public_by_chan_id.insert(102, true);
        visibility.public_by_chan_id.insert(201, false);
        visibility.public_by_chan_id.insert(202, false);
        // Even if zero or the node-forward marker somehow appeared in the map, they must
        // always resume when no valid node id is supplied.
        visibility.public_by_chan_id.insert(0, true);
        visibility.public_by_chan_id.insert(u64::MAX, true);

        let public_peer = sample_pubkey(0x02, 0x11);
        let private_peer = sample_pubkey(0x03, 0x22);
        visibility.public_by_peer.insert(public_peer, true);
        visibility.public_by_peer.insert(private_peer, false);

        assert_eq!(
            decide_forward(Some(101), Some(102), &[], &visibility),
            ForwardDecision::Reject
        );
        // A channel-addressed forward is judged strictly by channel ID even if
        // outgoing_node_id is populated.
        assert_eq!(
            decide_forward(Some(101), Some(102), &private_peer, &visibility),
            ForwardDecision::Reject
        );
        assert_eq!(
            decide_forward(Some(101), Some(201), &public_peer, &visibility),
            ForwardDecision::Resume
        );

        // Any private side resumes.
        assert_eq!(
            decide_forward(Some(101), Some(201), &[], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(201), Some(101), &[], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(201), Some(202), &[], &visibility),
            ForwardDecision::Resume
        );

        // Unknown, missing, zero, or sentinel (without node id) IDs resume.
        assert_eq!(
            decide_forward(Some(101), Some(999), &[], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(999), Some(102), &[], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(101), Some(u64::MAX), &[], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(None, Some(102), &[], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(101), None, &[], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(0), Some(102), &[], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(101), Some(0), &[], &visibility),
            ForwardDecision::Resume
        );
        // Zero outgoing channel ID with a node ID still resumes.
        assert_eq!(
            decide_forward(Some(101), Some(0), &public_peer, &visibility),
            ForwardDecision::Resume
        );
    }

    #[test]
    fn decide_forward_handles_node_addressed_forwards() {
        let public_in_peer = sample_pubkey(0x02, 0x01);
        let public_out_peer = sample_pubkey(0x03, 0x02);
        let mixed_peer = sample_pubkey(0x02, 0x03);
        let private_only_peer = sample_pubkey(0x03, 0x04);
        let unknown_peer = sample_pubkey(0x02, 0x05);

        let channels = vec![
            ChannelVisibilityInfo {
                remote_pubkey: hex::encode(&public_in_peer),
                private: false,
                chan_id: 101,
                zero_conf_confirmed_scid: 0,
                alias_scids: vec![],
            },
            ChannelVisibilityInfo {
                remote_pubkey: hex::encode(&public_out_peer),
                private: false,
                chan_id: 102,
                zero_conf_confirmed_scid: 0,
                alias_scids: vec![],
            },
            // Peer with one public and one private channel: treated as a wallet.
            ChannelVisibilityInfo {
                remote_pubkey: hex::encode(&mixed_peer),
                private: false,
                chan_id: 201,
                zero_conf_confirmed_scid: 0,
                alias_scids: vec![],
            },
            ChannelVisibilityInfo {
                remote_pubkey: hex::encode(&mixed_peer),
                private: true,
                chan_id: 202,
                zero_conf_confirmed_scid: 0,
                alias_scids: vec![],
            },
            ChannelVisibilityInfo {
                remote_pubkey: hex::encode(&private_only_peer),
                private: true,
                chan_id: 301,
                zero_conf_confirmed_scid: 0,
                alias_scids: vec![],
            },
        ];
        let visibility = build_channel_visibility(&channels);

        // Node-addressed from public channel to public-only peer -> refused.
        assert_eq!(
            decide_forward(Some(101), Some(u64::MAX), &public_out_peer, &visibility),
            ForwardDecision::Reject
        );

        // From private channel (or peer with a private channel) to public-only peer -> through.
        assert_eq!(
            decide_forward(Some(301), Some(u64::MAX), &public_out_peer, &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(201), Some(u64::MAX), &public_out_peer, &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(202), Some(u64::MAX), &public_out_peer, &visibility),
            ForwardDecision::Resume
        );

        // From public channel to a peer with one private and one public channel -> through.
        assert_eq!(
            decide_forward(Some(101), Some(u64::MAX), &mixed_peer, &visibility),
            ForwardDecision::Resume
        );
        // From public channel to a private-only peer -> through.
        assert_eq!(
            decide_forward(Some(101), Some(u64::MAX), &private_only_peer, &visibility),
            ForwardDecision::Resume
        );

        // Unknown node (no channel with us) or unknown incoming channel -> through.
        assert_eq!(
            decide_forward(Some(101), Some(u64::MAX), &unknown_peer, &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(999), Some(u64::MAX), &public_out_peer, &visibility),
            ForwardDecision::Resume
        );

        // Empty, wrong-length, or invalid-prefix node ID -> through.
        assert_eq!(
            decide_forward(Some(101), Some(u64::MAX), &[], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(101), Some(u64::MAX), &[0x02; 32], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(101), Some(u64::MAX), &[0x02; 34], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(101), Some(u64::MAX), &[0x04; 33], &visibility),
            ForwardDecision::Resume
        );

        // Channel-addressed forward on the same visibility snapshot -> unchanged.
        assert_eq!(
            decide_forward(Some(101), Some(102), &[], &visibility),
            ForwardDecision::Reject
        );
        assert_eq!(
            decide_forward(Some(101), Some(201), &[], &visibility),
            ForwardDecision::Resume
        );
    }

    #[test]
    fn build_channel_visibility_indexes_zero_conf_aliases_and_confirmed_scid() {
        let channels = vec![
            ChannelVisibilityInfo {
                remote_pubkey: hex::encode(&sample_pubkey(0x02, 0xaa)),
                private: false,
                chan_id: 1_000_001,
                zero_conf_confirmed_scid: 0,
                alias_scids: vec![],
            },
            ChannelVisibilityInfo {
                remote_pubkey: hex::encode(&sample_pubkey(0x03, 0xbb)),
                private: true,
                chan_id: 16_000_000_001,
                zero_conf_confirmed_scid: 850_000_001,
                alias_scids: vec![16_000_000_001, 16_000_000_002, 0],
            },
        ];

        let visibility = build_channel_visibility(&channels);
        assert!(!visibility.public_by_chan_id.contains_key(&0));
        assert_eq!(visibility.public_by_chan_id.get(&1_000_001), Some(&true));
        // Private zero-conf channel is found by every one of its IDs and aliases.
        assert_eq!(
            visibility.public_by_chan_id.get(&16_000_000_001),
            Some(&false)
        );
        assert_eq!(visibility.public_by_chan_id.get(&850_000_001), Some(&false));
        assert_eq!(
            visibility.public_by_chan_id.get(&16_000_000_002),
            Some(&false)
        );

        // Forwarding from the public channel to any alias or confirmed SCID of the private
        // zero-conf channel must be resumed.
        for wallet_id in [16_000_000_001, 850_000_001, 16_000_000_002] {
            assert_eq!(
                decide_forward(Some(1_000_001), Some(wallet_id), &[], &visibility),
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
        let visibility = build_channel_visibility(&channels);

        assert_eq!(
            decide_forward(Some(1), Some(2), &[], &visibility),
            ForwardDecision::Reject
        );
        assert_eq!(
            decide_forward(Some(1), Some(3), &[], &visibility),
            ForwardDecision::Resume
        );
        assert_eq!(
            decide_forward(Some(3), Some(2), &[], &visibility),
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

    #[test]
    fn node_addressed_forward_is_refused_only_on_a_snapshot_just_loaded() {
        let peer = sample_pubkey(0x02, 0x11);
        let loaded_at = Instant::now();
        let mut cache = ChannelVisibilityCache::new();
        cache.visibility.public_by_chan_id.insert(101, true);
        cache.visibility.public_by_chan_id.insert(102, true);
        cache.visibility.public_by_peer.insert(peer, true);
        cache.loaded_at = Some(loaded_at);

        let just_loaded = loaded_at + NODE_REJECT_MAX_SNAPSHOT_AGE - Duration::from_millis(1);
        let older = loaded_at + NODE_REJECT_MAX_SNAPSHOT_AGE;

        // The peer may have got its first private channel since the snapshot was taken, and
        // a forward that names the peer's node causes no miss: read the list again first.
        assert_eq!(
            cache.plan(101, OutgoingTarget::Node(peer), just_loaded),
            CachePlan::Decided(ForwardDecision::Reject)
        );
        assert_eq!(
            cache.plan(101, OutgoingTarget::Node(peer), older),
            CachePlan::Reload
        );
        // A forward that names a channel is refused on any snapshot within the TTL, as before.
        assert_eq!(
            cache.plan(101, OutgoingTarget::Channel(102), older),
            CachePlan::Decided(ForwardDecision::Reject)
        );
        assert_eq!(
            cache.plan(
                101,
                OutgoingTarget::Channel(102),
                loaded_at + CHANNEL_CACHE_TTL
            ),
            CachePlan::Reload
        );
        // A peer known to have a private channel is let through without a reload.
        cache.visibility.public_by_peer.insert(peer, false);
        assert_eq!(
            cache.plan(101, OutgoingTarget::Node(peer), older),
            CachePlan::Decided(ForwardDecision::Resume)
        );
    }
}
