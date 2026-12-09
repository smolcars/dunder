use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use lnd_grpc_rust::invoicesrpc::{
    AddHoldInvoiceRequest, CancelInvoiceMsg, SettleInvoiceMsg, SubscribeSingleInvoiceRequest,
};
use lnd_grpc_rust::lnrpc::htlc_attempt::HtlcStatus as ProtoHtlcStatus;
use lnd_grpc_rust::lnrpc::invoice::InvoiceState as ProtoInvoiceState;
use lnd_grpc_rust::lnrpc::payment::PaymentStatus as ProtoPaymentStatus;
use lnd_grpc_rust::lnrpc::{
    AddressType, ChannelPoint as ProtoChannelPoint, ClosedChannelsRequest, CommitmentType,
    DelCanceledInvoiceReq, DisconnectPeerRequest, EstimateFeeRequest, GetInfoRequest,
    Hop as ProtoHop, HtlcAttempt as ProtoHtlcAttempt, Initiator as ProtoInitiator,
    Invoice as ProtoInvoice, InvoiceHtlcState as ProtoInvoiceHtlcState, ListChannelsRequest,
    ListInvoiceRequest, ListPaymentsRequest, ListPeersRequest, LookupHtlcResolutionRequest,
    NewAddressRequest, OpenChannelRequest, PayReqString, Payment as ProtoPayment,
    PaymentFailureReason as ProtoPaymentFailureReason, PaymentHash, PendingChannelsRequest,
    VerifyMessageRequest, WalletBalanceRequest, WalletBalanceResponse,
};
use lnd_grpc_rust::routerrpc::{
    ForwardHtlcInterceptRequest, ForwardHtlcInterceptResponse, SendPaymentRequest,
    TrackPaymentRequest,
};
use lnd_grpc_rust::{ConnectOptions, LndClient, LndClientError};
use tokio::sync::{OnceCell, mpsc};

use ::lightning_box::{
    DecodedPayReq, DecodedPayReqFeature, LndPaymentFailureReason, LndWithdrawalReport,
    ObservedLndPayment, ObservedLndPaymentStatus,
};

use crate::config::{ChannelConfig, LndConfig};
use crate::fees::{self, FeeEstimate};
use crate::hex;
use crate::preimage::Preimage;

// BOLT 9 / lnd v0.21 feature bit numbers (`lnwire/features.go`).
pub const FEATURE_ANCHORS_REQUIRED: u32 = 22;
pub const FEATURE_ANCHORS_OPTIONAL: u32 = 23;
pub const FEATURE_SCID_ALIAS_REQUIRED: u32 = 46;
pub const FEATURE_SCID_ALIAS_OPTIONAL: u32 = 47;
pub const FEATURE_ZERO_CONF_REQUIRED: u32 = 50;
pub const FEATURE_ZERO_CONF_OPTIONAL: u32 = 51;
pub const FEATURE_SIMPLE_TAPROOT_STAGING_REQUIRED: u32 = 180;
pub const FEATURE_SIMPLE_TAPROOT_STAGING_OPTIONAL: u32 = 181;

// gRPC status code for `NotFound` (`tonic::Code::NotFound`).
const GRPC_CODE_NOT_FOUND: i32 = 5;

/// Largest `LookupInvoice` response Dunder accepts, a bound of its own choosing.
///
/// The client library's default for every call is 4 MiB. An invoice carries every HTLC
/// ever sent to it, with the sender's custom records, so whoever holds the invoice can
/// grow it without limit. Single lookups get more room than the default; an invoice
/// larger than this is reported as [`InvoiceLookup::TooLarge`] and handled as such.
/// `ListInvoices` keeps the default: when a page is too large the pass falls back to
/// single lookups, and a page of other people's invoices is not worth the memory.
const MAX_INVOICE_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// Largest `PendingChannels` or `ClosedChannels` response the channel worker accepts.
///
/// Neither call can be filtered by peer, so both return the whole node's list, and lnd
/// keeps every closed channel for ever. At a few hundred bytes per closed channel the
/// client's default 4 MiB limit would be passed after roughly ten thousand closed channels;
/// from then on no baseline could be read and no channel opened. Only the node's own
/// channels are in these lists, so nobody outside can grow them cheaply.
const MAX_CHANNEL_LIST_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// How long an answer to an intercepted forward may wait to be handed to the stream
/// before the stream is given up.
const HTLC_RESPONSE_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an active HTTP/2 connection to lnd may go without activity before hyper sends
/// a keepalive `PING` frame.
///
/// lnd enforces `grpc.client-ping-min-wait` (default 5 s) on pings received while a call
/// or stream is open: a ping arriving sooner counts as a strike, and on the third strike
/// lnd closes the connection with `GOAWAY` (`ENHANCE_YOUR_CALM` / `too_many_pings`). 20 s
/// stays well above the 5 s default even with network jitter while still noticing a dead
/// connection promptly.
const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(20);

/// How long to wait for lnd's `PING` acknowledgement before closing the HTTP/2 connection
/// and failing every in-flight call and stream on it.
///
/// Together with [`HTTP2_KEEP_ALIVE_INTERVAL`], a connection that stops answering without
/// closing is torn down after about 30 s, well below lnd's default 80 s server-side
/// keepalive (`60 s` ping time + `20 s` timeout).
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);

/// Keepalive pings are sent only while at least one RPC or stream is open on the
/// connection.
///
/// lnd defaults to `grpc.client-allow-ping-without-stream=false`, which requires pings on
/// an idle connection to be at least two hours apart or lnd closes it with `GOAWAY`
/// (`ENHANCE_YOUR_CALM` / `too_many_pings`). Keeping this `false` works with lnd's
/// default configuration; every finished response, `Streaming`, and request sender must
/// therefore be dropped promptly when done.
///
/// One ping can still reach lnd with nothing open: a call that starts on a connection
/// that has been quiet for the whole interval sends its ping ahead of the call. lnd counts
/// that against the connection only if it has sent nothing since the previous ping, which
/// takes several calls in a row that lnd never answered; lnd then closes the connection,
/// and the calls in flight end with an unknown outcome like any other transport failure.
const HTTP2_KEEP_ALIVE_WHILE_IDLE: bool = false;

/// Largest invoice, as lnd encodes it, that Dunder will settle.
///
/// Once an invoice is `ACCEPTED` no HTLC is added to it, and settling adds only a few
/// bytes per HTLC, so an invoice within this size when Dunder decides to settle stays
/// far below the read limit afterwards and can be read back. (The one exception, a
/// settled invoice paid again in full thousands of times before Dunder has recorded the
/// settlement, is described under rule 1 in docs/design.md.) Without this, an invoice just
/// under the read limit could be settled and then never read again, with the payer's
/// money taken and the request stuck. A normal invoice is a few kilobytes.
pub const MAX_SETTLE_INVOICE_BYTES: usize = 1024 * 1024;
const _: () = assert!(MAX_SETTLE_INVOICE_BYTES * 2 <= MAX_INVOICE_MESSAGE_BYTES);

// gRPC status code tonic gives a response larger than the decode limit
// (`tonic::Code::OutOfRange`). This holds for `LookupInvoice` with lnd v0.21 and tonic
// 0.14: lnd never answers that call with this code, tonic's encoder uses it only for an
// oversized request (a 32-byte payment hash is not), and its decoder reports a truncated
// response as `Internal`. Check again before relying on the code for another call.
const GRPC_CODE_OUT_OF_RANGE: i32 = 11;

/// Page size used when paginating `ListInvoices`.
const LIST_INVOICES_PAGE_SIZE: u64 = 100;

/// Page size used when paginating `ListPayments`.
const LIST_PAYMENTS_PAGE_SIZE: u64 = 100;

/// Payment timeout passed to `SendPaymentV2` for Lightning Box withdrawals (60 seconds).
const WITHDRAWAL_SEND_TIMEOUT_SECS: i32 = 60;

/// Maximum wall-clock time Dunder waits for a final message on `SendPaymentV2` (90 seconds).
const WITHDRAWAL_SEND_WAIT_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug)]
pub enum LndError {
    ReadCredential {
        kind: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    Connect(String),
    Timeout {
        method: &'static str,
        timeout: Duration,
    },
    Rpc {
        method: &'static str,
        code: i32,
        message: String,
        /// True when the status was read from lnd's response. False when the gRPC client
        /// made it up from a local failure (broken connection, HTTP/2 error, timeout): tonic
        /// attaches the underlying error as the status's source in that case, and a status
        /// parsed from lnd's response headers or trailers has none.
        from_lnd: bool,
    },
    InvalidResponse {
        method: &'static str,
        details: String,
    },
    StoreFinalHtlcResolutionsDisabled {
        details: String,
    },
    MissingFeature {
        feature: &'static str,
        lnd_flags: &'static str,
    },
}

impl LndError {
    /// True when lnd answered the call and said no, or answered with something unusable:
    /// the failure is about this one call, and lnd itself is reachable. False for a
    /// timeout and a broken connection.
    ///
    /// lnd's "not ready" answers (wallet locked, RPC server starting) also arrive with code
    /// `UNKNOWN` and count as a refusal here. The callers ask lnd something else first in
    /// the same pass, and that call failing is what ends the pass.
    pub const fn is_refusal(&self) -> bool {
        matches!(
            self,
            Self::Rpc {
                from_lnd: true,
                code: 2,
                ..
            } | Self::InvalidResponse { .. }
        )
    }
}

impl fmt::Display for LndError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadCredential { kind, path, source } => {
                write!(
                    f,
                    "failed to read lnd {kind} at {}: {source}",
                    path.display()
                )
            }
            Self::Connect(msg) => write!(f, "failed to connect to lnd: {msg}"),
            Self::Timeout { method, timeout } => {
                write!(f, "lnd RPC {method} timed out after {}s", timeout.as_secs())
            }
            Self::Rpc {
                method,
                code,
                message,
                ..
            } => write!(f, "lnd RPC {method} failed (code {code}): {message}"),
            Self::InvalidResponse { method, details } => {
                write!(f, "lnd RPC {method} returned invalid response: {details}")
            }
            Self::StoreFinalHtlcResolutionsDisabled { details } => write!(
                f,
                "lnd must be started with store-final-htlc-resolutions=true ({details})"
            ),
            Self::MissingFeature { feature, lnd_flags } => write!(
                f,
                "lnd is missing required feature {feature} for configured channel options (start lnd with {lnd_flags})"
            ),
        }
    }
}

impl std::error::Error for LndError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ReadCredential { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInfo {
    pub identity_pubkey: String,
    pub alias: String,
    pub version: String,
    pub synced_to_chain: bool,
    pub synced_to_graph: bool,
    pub block_height: u32,
    pub store_final_htlc_resolutions: bool,
    pub features: HashSet<u32>,
}

impl NodeInfo {
    fn has_feature_pair(&self, required_bit: u32, optional_bit: u32) -> bool {
        self.features.contains(&required_bit) || self.features.contains(&optional_bit)
    }
}

/// Checks at startup that lnd advertises every feature bit required by `channel_cfg`
/// (verified against lnd v0.21 `lnwire/features.go`, `feature/default_sets.go`, and
/// `funding/commitment_type_negotiation.go`).
pub fn verify_channel_features(
    node_info: &NodeInfo,
    channel_cfg: &ChannelConfig,
) -> Result<(), LndError> {
    if channel_cfg.zero_conf
        && (!node_info.has_feature_pair(FEATURE_ZERO_CONF_REQUIRED, FEATURE_ZERO_CONF_OPTIONAL)
            || !node_info
                .has_feature_pair(FEATURE_SCID_ALIAS_REQUIRED, FEATURE_SCID_ALIAS_OPTIONAL))
    {
        return Err(LndError::MissingFeature {
            feature: "zero-conf / option-scid-alias (bits 50/51 and 46/47)",
            lnd_flags: "--protocol.option-scid-alias --protocol.zero-conf",
        });
    }
    if channel_cfg.taproot {
        if !node_info.has_feature_pair(
            FEATURE_SIMPLE_TAPROOT_STAGING_REQUIRED,
            FEATURE_SIMPLE_TAPROOT_STAGING_OPTIONAL,
        ) {
            return Err(LndError::MissingFeature {
                feature: "simple-taproot-chans (bits 180/181)",
                lnd_flags: "--protocol.simple-taproot-chans",
            });
        }
    } else if !node_info.has_feature_pair(FEATURE_ANCHORS_REQUIRED, FEATURE_ANCHORS_OPTIONAL) {
        return Err(LndError::MissingFeature {
            feature: "anchors-zero-fee-htlc-tx (bits 22/23)",
            lnd_flags: "anchor channels enabled (do not pass --protocol.no-anchors)",
        });
    }
    Ok(())
}

/// Which lnd channel list an [`ObservedChannel`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObservedChannelList {
    Open,
    PendingOpen,
    Closing,
    Closed,
}

impl ObservedChannelList {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::PendingOpen => "pendingOpen",
            Self::Closing => "closing",
            Self::Closed => "closed",
        }
    }

    pub const fn lifecycle_rank(self) -> u8 {
        match self {
            Self::PendingOpen => 0,
            Self::Open => 1,
            Self::Closing => 2,
            Self::Closed => 3,
        }
    }

    pub const fn is_open_side(self) -> bool {
        matches!(self, Self::Open | Self::PendingOpen)
    }
}

/// Who initiated opening a channel, as reported by lnd.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelInitiator {
    /// Dunder's lnd node initiated the channel open.
    Local,
    /// The remote wallet initiated the channel open.
    Remote,
    /// lnd does not know (or reported both/unrecognized) who initiated the open.
    Unknown,
}

impl ChannelInitiator {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "dunder",
            Self::Remote => "wallet",
            Self::Unknown => "unknown",
        }
    }
}

/// A channel observed on lnd for a single peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedChannel {
    /// `None` if lnd returned an empty/blank channel point.
    pub channel_point: Option<String>,
    /// Local channel memo when returned by the RPC (`ListChannels` and `PendingChannels`
    /// return `memo`; `ClosedChannels` does not).
    pub memo: Option<String>,
    /// Which lnd list the channel was observed in.
    pub list: ObservedChannelList,
    /// Channel capacity in satoshi.
    pub capacity_sat: i64,
    /// Who opened the channel as lnd reports it.
    pub initiator: ChannelInitiator,
}

/// Snapshot of pending channels reported by lnd's `PendingChannels` RPC, for the admin API.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingChannelsSummary {
    pub total_limbo_balance_sat: i64,
    pub pending_open_channels: Vec<PendingOpenChannelInfo>,
    pub waiting_close_channels: Vec<WaitingCloseChannelInfo>,
    pub pending_force_closing_channels: Vec<PendingForceClosingChannelInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOpenChannelInfo {
    pub remote_node_pub: String,
    pub channel_point: String,
    pub capacity_sat: i64,
    pub local_balance_sat: i64,
    pub remote_balance_sat: i64,
    pub private: bool,
    pub memo: String,
    pub commit_fee_sat: i64,
    pub confirmations_until_active: u32,
    pub confirmation_height: u32,
    pub funding_expiry_blocks: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingCloseChannelInfo {
    pub remote_node_pub: String,
    pub channel_point: String,
    pub capacity_sat: i64,
    pub local_balance_sat: i64,
    pub remote_balance_sat: i64,
    pub private: bool,
    pub memo: String,
    pub limbo_balance_sat: i64,
    pub closing_txid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingForceClosingChannelInfo {
    pub remote_node_pub: String,
    pub channel_point: String,
    pub capacity_sat: i64,
    pub local_balance_sat: i64,
    pub remote_balance_sat: i64,
    pub private: bool,
    pub memo: String,
    pub limbo_balance_sat: i64,
    pub closing_txid: String,
    pub maturity_height: u32,
    pub blocks_til_maturity: i32,
    pub recovered_balance_sat: i64,
}

/// Snapshot of all channels lnd reports for a single peer across `PendingChannels`,
/// `ListChannels` (including private and inactive), and `ClosedChannels`.
///
/// Memo visibility in lnd v0.21 (`rpcserver.go`):
/// - `ListChannels`: returns `memo` (`rpcserver.go:5102`), persisted in channeldb as TLV
///   type 5 (`channeldb/channel.go:1354`), so it survives lnd restarts.
/// - `PendingChannels`: returns `memo` on `pending_open_channels` (`rpcserver.go:4137`),
///   `waiting_close_channels` (`rpcserver.go:4466`), and `pending_force_closing_channels`
///   (`rpcserver.go:4237`, from `FetchHistoricalChannel`).
/// - `ClosedChannels`: does not return `memo` (`ChannelCloseSummary` has no `memo` field;
///   `rpcserver.go:5322`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerChannelsSnapshot {
    /// Channels from `ListChannels` and `PendingChannels.pending_open_channels`.
    pub open_channels: Vec<ObservedChannel>,
    /// Channels from `PendingChannels` (waiting-close, force-closing, deprecated closing)
    /// and `ClosedChannels`.
    pub closed_channels: Vec<ObservedChannel>,
    /// Count of `PendingChannels.pending_open_channels` entries for this peer.
    pub pending_open_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenChannelParams {
    pub pubkey: String,
    pub capacity_sat: i64,
    pub push_sat: i64,
    pub sat_per_vbyte: u64,
    pub zero_conf: bool,
    pub taproot: bool,
    pub memo: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedMessage {
    pub valid: bool,
    pub pubkey: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalletBalance {
    pub confirmed_balance_sat: u64,
    pub anchor_reserve_sat: u64,
}

/// The two balances the funding checks read. Only these are validated here, so that what
/// the dashboard additionally shows can never make a funding check fail.
fn confirmed_and_anchor_reserve(resp: &WalletBalanceResponse) -> Result<WalletBalance, LndError> {
    let confirmed_balance_sat =
        u64::try_from(resp.confirmed_balance).map_err(|_| LndError::InvalidResponse {
            method: "WalletBalance",
            details: format!("negative confirmed_balance {}", resp.confirmed_balance),
        })?;
    let anchor_reserve_sat = u64::try_from(resp.reserved_balance_anchor_chan).map_err(|_| {
        LndError::InvalidResponse {
            method: "WalletBalance",
            details: format!(
                "negative reserved_balance_anchor_chan {}",
                resp.reserved_balance_anchor_chan
            ),
        }
    })?;
    Ok(WalletBalance {
        confirmed_balance_sat,
        anchor_reserve_sat,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeWalletBalance {
    pub confirmed_balance_sat: u64,
    pub unconfirmed_balance_sat: u64,
    pub anchor_reserve_sat: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldInvoiceParams {
    pub payment_hash: [u8; 32],
    pub value_msat: i64,
    pub expiry_secs: i64,
    pub cltv_expiry: u64,
    pub memo: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldInvoice {
    pub payment_request: String,
    pub add_index: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddInvoiceParams {
    pub preimage: Preimage,
    pub value_msat: i64,
    pub description_hash: [u8; 32],
    pub expiry_secs: i64,
    pub memo: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedInvoice {
    pub payment_request: String,
    pub add_index: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LndInvoiceState {
    Open,
    Accepted,
    Settled,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LndHtlcState {
    Accepted,
    Settled,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LndInvoiceHtlc {
    pub chan_id: u64,
    pub htlc_index: u64,
    pub amount_msat: i64,
    pub expiry_height: u32,
    pub accept_time_secs: i64,
    pub state: LndHtlcState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LndInvoice {
    pub payment_hash: String,
    pub state: LndInvoiceState,
    pub value_msat: i64,
    pub amount_paid_msat: i64,
    pub add_index: u64,
    pub payment_request: String,
    pub htlcs: Vec<LndInvoiceHtlc>,
    /// Size of the invoice as lnd encoded it.
    pub encoded_bytes: usize,
}

/// What `LookupInvoice` found for a payment hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvoiceLookup {
    Found(LndInvoice),
    /// lnd has no invoice with this payment hash.
    NotFound,
    /// lnd has the invoice, but it is larger than Dunder accepts in one response.
    TooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HtlcFinalResolution {
    pub settled: bool,
    pub offchain: bool,
}

/// How many entries `dunder box audit` asks for in one page of one of lnd's lists.
///
/// A page that is too large for the gRPC message limit is asked for again at half the size.
/// When one entry alone is too large, it is asked for once more with the larger limit that
/// reading a single invoice uses. After a page that was read, the size starts again.
struct AuditPaging {
    default_size: u64,
    size: u64,
    large_message: bool,
}

impl AuditPaging {
    const fn new(default_size: u64) -> Self {
        Self {
            default_size,
            size: default_size,
            large_message: false,
        }
    }

    /// Called when lnd's answer was too large. Returns `true` if the same page should be
    /// asked for again, `false` if there is nothing smaller left to try.
    const fn shrink(&mut self) -> bool {
        if self.size > 1 {
            self.size /= 2;
            true
        } else if !self.large_message {
            self.large_message = true;
            true
        } else {
            false
        }
    }

    const fn reset(&mut self) {
        self.size = self.default_size;
        self.large_message = false;
    }
}

/// One settled HTLC part on a custodial invoice read by `dunder box audit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLndInvoiceHtlc {
    pub chan_id: u64,
    pub htlc_index: u64,
    pub amount_msat: i64,
}

/// A custodial invoice observed in lnd's `ListInvoices` for `dunder box audit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLndInvoiceRaw {
    pub payment_hash: String,
    pub memo: String,
    pub state: LndInvoiceState,
    /// Only populated when `state == LndInvoiceState::Settled`: every HTLC on the invoice
    /// in state `SETTLED`.
    pub settled_htlcs: Vec<AuditLndInvoiceHtlc>,
}

/// Result of paging all invoices in lnd for `dunder box audit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLndInvoices {
    pub total_invoices_read: u64,
    pub custodial_invoices: Vec<AuditLndInvoiceRaw>,
}

/// One payment observed in lnd's `ListPayments` (with incomplete payments included) for
/// `dunder box audit`. Never carries preimages or payment requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLndPaymentRaw {
    pub payment_hash: String,
    pub status: ObservedLndPaymentStatus,
    pub value_msat: i64,
    /// Last hop's public key from the routes of the payment's attempts, if it can be read.
    pub destination_pubkey: Option<String>,
}

/// Channel identity and visibility fields returned by `ListChannels`, used by the
/// node-policy HTLC interceptor.
///
/// `peer_scid_alias` is left out on purpose. It is an id the peer chose, lnd's switch
/// never uses it to find a channel for a forward, and a peer could set it to the id of
/// another channel of ours.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelVisibilityInfo {
    pub remote_pubkey: String,
    pub private: bool,
    pub chan_id: u64,
    pub zero_conf_confirmed_scid: u64,
    pub alias_scids: Vec<u64>,
}

/// Handler invoked for each intercepted forward on `routerrpc.HtlcInterceptor`.
pub trait HtlcInterceptHandler {
    fn handle(
        &mut self,
        req: ForwardHtlcInterceptRequest,
    ) -> impl std::future::Future<Output = Option<ForwardHtlcInterceptResponse>> + Send;
}

struct MpscStream<T>(mpsc::Receiver<T>);

impl<T> Stream for MpscStream<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

/// Thin wrapper over `lnd_grpc_rust::LndClient` enforcing a timeout on every RPC.
#[derive(Clone)]
pub struct Lnd {
    client: LndClient,
    /// A second connection, used only for long-lived streams. Each open stream holds one
    /// of a connection's HTTP/2 stream slots for as long as it lives; keeping them off the
    /// connection that settles payments and opens channels means they cannot use up its
    /// slots, whatever limit the endpoint in front of lnd advertises. Behind a pointer: an
    /// `LndClient` is large, and `Lnd` is carried by value in every call's future.
    stream_client: Arc<LndClient>,
    /// Messages received on invoice streams since this client was made. Nothing in Dunder
    /// acts on it; it lets an end-to-end test wait for a stream to deliver instead of
    /// guessing from elapsed time.
    invoice_stream_messages: Arc<AtomicU64>,
    call_timeout: Duration,
    fee_estimate_address: Arc<OnceCell<String>>,
}

impl fmt::Debug for Lnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lnd")
            .field("call_timeout", &self.call_timeout)
            .finish_non_exhaustive()
    }
}

impl Lnd {
    /// Not an `async fn` on purpose: it hands back the future of
    /// [`Self::connect_with_macaroon`] itself. As an `async fn` that awaited it, Dunder's
    /// start-up overflowed the stack of the channel-opening end-to-end scenario in a debug
    /// build.
    pub fn connect(config: &LndConfig) -> impl Future<Output = Result<Self, LndError>> {
        Self::connect_with_macaroon(config, None)
    }

    /// Connects to lnd using `config`, optionally substituting a different macaroon file
    /// (used by `dunder box audit --macaroon <path>`).
    pub async fn connect_with_macaroon(
        config: &LndConfig,
        macaroon_override: Option<&Path>,
    ) -> Result<Self, LndError> {
        let cert_path = PathBuf::from(&config.tls_cert_path);
        let macaroon_path = macaroon_override
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(&config.macaroon_path));
        let (cert_bytes, macaroon_bytes) = tokio::task::spawn_blocking(move || {
            let cert_bytes = fs::read(&cert_path).map_err(|source| LndError::ReadCredential {
                kind: "TLS certificate",
                path: cert_path,
                source,
            })?;
            let macaroon_bytes =
                fs::read(&macaroon_path).map_err(|source| LndError::ReadCredential {
                    kind: "macaroon",
                    path: macaroon_path,
                    source,
                })?;
            Ok::<_, LndError>((cert_bytes, macaroon_bytes))
        })
        .await
        .map_err(|err| LndError::Connect(format!("credential reader task failed: {err}")))??;

        let cert_hex = hex::encode(&cert_bytes);
        let macaroon_hex = hex::encode(&macaroon_bytes);
        let call_timeout = Duration::from_secs(config.call_timeout_secs);

        let keepalive = ConnectOptions::new()
            .http2_keep_alive_interval(HTTP2_KEEP_ALIVE_INTERVAL)
            .http2_keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT)
            .http2_keep_alive_while_idle(HTTP2_KEEP_ALIVE_WHILE_IDLE);

        // Each connect is boxed: its future is large, and this one is polled inside the
        // caller's.
        let connect = || {
            let cert_hex = cert_hex.clone();
            let macaroon_hex = macaroon_hex.clone();
            let grpc_address = config.grpc_address.clone();
            let keepalive = keepalive.clone();
            Box::pin(async move {
                tokio::time::timeout(
                    call_timeout,
                    lnd_grpc_rust::connect_with_options(
                        cert_hex,
                        macaroon_hex,
                        grpc_address,
                        keepalive,
                    ),
                )
                .await
                .map_err(|_| LndError::Timeout {
                    method: "connect",
                    timeout: call_timeout,
                })?
                .map_err(|err| LndError::Connect(err.to_string()))
            })
        };
        let client = connect().await?;
        let stream_client = Arc::new(connect().await?);
        Ok(Self {
            client,
            stream_client,
            invoice_stream_messages: Arc::new(AtomicU64::new(0)),
            call_timeout,
            fee_estimate_address: Arc::new(OnceCell::new()),
        })
    }

    pub async fn get_info(&self) -> Result<NodeInfo, LndError> {
        let mut client = self.client.clone();
        let resp = self
            .with_timeout("GetInfo", async move {
                client.lightning().get_info(GetInfoRequest {}).await
            })
            .await?
            .into_inner();

        Ok(NodeInfo {
            identity_pubkey: resp.identity_pubkey,
            alias: resp.alias,
            version: resp.version,
            synced_to_chain: resp.synced_to_chain,
            synced_to_graph: resp.synced_to_graph,
            block_height: resp.block_height,
            store_final_htlc_resolutions: resp.store_final_htlc_resolutions,
            features: resp.features.into_keys().collect(),
        })
    }

    pub async fn verify_message(
        &self,
        msg: &[u8],
        signature: &str,
    ) -> Result<VerifiedMessage, LndError> {
        let mut client = self.client.clone();
        let req = VerifyMessageRequest {
            msg: msg.to_vec(),
            signature: signature.to_string(),
        };
        let resp = self
            .with_timeout("VerifyMessage", async move {
                client.lightning().verify_message(req).await
            })
            .await?
            .into_inner();

        Ok(VerifiedMessage {
            valid: resp.valid,
            pubkey: resp.pubkey,
        })
    }

    pub async fn list_peer_pubkeys(&self) -> Result<HashSet<String>, LndError> {
        let mut client = self.client.clone();
        let req = ListPeersRequest { latest_error: true };
        let resp = self
            .with_timeout("ListPeers", async move {
                client.lightning().list_peers(req).await
            })
            .await?
            .into_inner();

        Ok(resp.peers.into_iter().map(|peer| peer.pub_key).collect())
    }

    pub async fn is_peer_connected(&self, pubkey: &str) -> Result<bool, LndError> {
        Ok(self.list_peer_pubkeys().await?.contains(pubkey))
    }

    /// Returns true if lnd has at least one open channel with `pubkey` (active or inactive,
    /// public or private). Pending channels do not count.
    pub async fn has_channel_with(&self, pubkey: &str) -> Result<bool, LndError> {
        let peer_bytes = hex::decode(pubkey).map_err(|_| LndError::InvalidResponse {
            method: "ListChannels",
            details: format!("invalid peer pubkey hex {pubkey:?}"),
        })?;
        if peer_bytes.len() != 33 {
            return Err(LndError::InvalidResponse {
                method: "ListChannels",
                details: format!("expected 33-byte peer pubkey, got {}", peer_bytes.len()),
            });
        }

        let mut client = self.client.clone();
        let resp = self
            .with_timeout("ListChannels", async move {
                client
                    .lightning()
                    .list_channels(ListChannelsRequest {
                        active_only: false,
                        inactive_only: false,
                        public_only: false,
                        private_only: false,
                        peer: peer_bytes,
                        peer_alias_lookup: false,
                    })
                    .await
            })
            .await?
            .into_inner();

        Ok(resp.channels.iter().any(|ch| ch.remote_pubkey == pubkey))
    }

    /// Returns an unused Taproot (P2TR) address from lnd's default wallet account.
    ///
    /// Using `UNUSED_TAPROOT_PUBKEY` avoids consuming a fresh address on every call.
    pub async fn unused_taproot_address(&self) -> Result<String, LndError> {
        let mut client = self.client.clone();
        let req = NewAddressRequest {
            r#type: AddressType::UnusedTaprootPubkey as i32,
            account: String::new(),
        };
        let resp = self
            .with_timeout("NewAddress", async move {
                client.lightning().new_address(req).await
            })
            .await?
            .into_inner();

        if resp.address.is_empty() {
            return Err(LndError::InvalidResponse {
                method: "NewAddress",
                details: "lnd returned an empty address".to_string(),
            });
        }
        Ok(resp.address)
    }

    /// Estimates the on-chain fee for sending `amount_sat` to one of the node's own
    /// unused Taproot addresses (fetched once and reused) with `target_conf` blocks.
    pub async fn estimate_fee(
        &self,
        amount_sat: u64,
        target_conf: u32,
    ) -> Result<FeeEstimate, LndError> {
        let amount_i64 = i64::try_from(amount_sat).map_err(|_| LndError::InvalidResponse {
            method: "EstimateFee",
            details: format!("amount_sat {amount_sat} exceeds i64::MAX"),
        })?;
        if amount_i64 <= 0 {
            return Err(LndError::InvalidResponse {
                method: "EstimateFee",
                details: "amount_sat must be greater than zero".to_string(),
            });
        }
        let target_conf_i32 =
            i32::try_from(target_conf).map_err(|_| LndError::InvalidResponse {
                method: "EstimateFee",
                details: format!("target_conf {target_conf} exceeds i32::MAX"),
            })?;
        if target_conf_i32 <= 0 {
            return Err(LndError::InvalidResponse {
                method: "EstimateFee",
                details: "target_conf must be greater than zero".to_string(),
            });
        }

        let address = self
            .fee_estimate_address
            .get_or_try_init(|| self.unused_taproot_address())
            .await?
            .clone();

        let mut addr_to_amount = HashMap::with_capacity(1);
        addr_to_amount.insert(address, amount_i64);

        let mut client = self.client.clone();
        let req = EstimateFeeRequest {
            addr_to_amount,
            target_conf: target_conf_i32,
            min_confs: 1,
            spend_unconfirmed: false,
            ..Default::default()
        };
        let resp = self
            .with_timeout("EstimateFee", async move {
                client.lightning().estimate_fee(req).await
            })
            .await?
            .into_inner();

        let fee_sat = u64::try_from(resp.fee_sat).map_err(|_| LndError::InvalidResponse {
            method: "EstimateFee",
            details: format!("negative fee_sat {}", resp.fee_sat),
        })?;
        #[allow(deprecated)]
        let fee_rate_sat_per_vbyte = if resp.sat_per_vbyte > 0 {
            resp.sat_per_vbyte
        } else if resp.feerate_sat_per_byte > 0 {
            resp.feerate_sat_per_byte as u64
        } else {
            0
        };

        Ok(FeeEstimate {
            fee_sat,
            fee_rate_sat_per_vbyte,
        })
    }

    /// Estimates what opening a channel of `capacity_sat` would cost now: lnd's estimate
    /// for the next block, at the rate an open really uses (`fees::open_fee_from_estimate`).
    pub async fn estimate_open_fee(&self, capacity_sat: u64) -> Result<FeeEstimate, LndError> {
        let estimate = self
            .estimate_fee(capacity_sat, fees::OPEN_FEE_TARGET_CONF)
            .await?;
        fees::open_fee_from_estimate(estimate).ok_or_else(|| LndError::InvalidResponse {
            method: "EstimateFee",
            details: format!(
                "unusable fee estimate: {} sat at {} sat/vbyte",
                estimate.fee_sat, estimate.fee_rate_sat_per_vbyte
            ),
        })
    }

    /// Queries the confirmed balance of lnd's `default` account (the only account
    /// channel funding spends from) along with the wallet's anchor-channel reserve.
    pub async fn wallet_balance(&self) -> Result<WalletBalance, LndError> {
        let resp = self.wallet_balance_response().await?;
        confirmed_and_anchor_reserve(&resp)
    }

    /// Queries the confirmed, unconfirmed, and anchor-channel reserve balances of lnd's
    /// `default` account (the account channel funding spends from), for display.
    pub async fn node_wallet_balance(&self) -> Result<NodeWalletBalance, LndError> {
        let resp = self.wallet_balance_response().await?;
        let WalletBalance {
            confirmed_balance_sat,
            anchor_reserve_sat,
        } = confirmed_and_anchor_reserve(&resp)?;
        // lnd works the unconfirmed balance out from two separate wallet reads (everything
        // minus the confirmed part). A block that arrives between the two can make it
        // negative for a moment. It is shown as zero then: the value is for display only,
        // and no funding decision reads it.
        let unconfirmed_balance_sat = u64::try_from(resp.unconfirmed_balance).unwrap_or(0);
        Ok(NodeWalletBalance {
            confirmed_balance_sat,
            unconfirmed_balance_sat,
            anchor_reserve_sat,
        })
    }

    async fn wallet_balance_response(&self) -> Result<WalletBalanceResponse, LndError> {
        let mut client = self.client.clone();
        let req = WalletBalanceRequest {
            account: "default".to_string(),
            min_confs: 1,
        };
        Ok(self
            .with_timeout("WalletBalance", async move {
                client.lightning().wallet_balance(req).await
            })
            .await?
            .into_inner())
    }

    pub async fn add_hold_invoice(
        &self,
        params: HoldInvoiceParams,
    ) -> Result<HoldInvoice, LndError> {
        if params.value_msat <= 0 {
            return Err(LndError::InvalidResponse {
                method: "AddHoldInvoice",
                details: "hold invoice value_msat must be greater than zero".to_string(),
            });
        }
        if params.expiry_secs <= 0 {
            return Err(LndError::InvalidResponse {
                method: "AddHoldInvoice",
                details: "hold invoice expiry_secs must be greater than zero".to_string(),
            });
        }

        let mut client = self.client.clone();
        let req = AddHoldInvoiceRequest {
            memo: params.memo,
            hash: params.payment_hash.to_vec(),
            value: 0,
            value_msat: params.value_msat,
            description_hash: Vec::new(),
            expiry: params.expiry_secs,
            fallback_addr: String::new(),
            cltv_expiry: params.cltv_expiry,
            route_hints: Vec::new(),
            private: false,
        };
        let resp = self
            .with_timeout("AddHoldInvoice", async move {
                client.invoices().add_hold_invoice(req).await
            })
            .await?
            .into_inner();

        if resp.payment_request.is_empty() {
            return Err(LndError::InvalidResponse {
                method: "AddHoldInvoice",
                details: "lnd returned an empty payment_request".to_string(),
            });
        }
        if resp.add_index == 0 {
            return Err(LndError::InvalidResponse {
                method: "AddHoldInvoice",
                details: "lnd returned add_index=0".to_string(),
            });
        }

        Ok(HoldInvoice {
            payment_request: resp.payment_request,
            add_index: resp.add_index,
        })
    }

    /// Creates a regular (non-hold) invoice on lnd using the caller's preimage, amount in
    /// millisatoshi, SHA-256 description hash, expiry, and memo.
    ///
    /// Used by the Lightning Box custodial inbox; requires `uri:/lnrpc.Lightning/AddInvoice`
    /// in the node's macaroon.
    pub async fn add_invoice(&self, params: AddInvoiceParams) -> Result<AddedInvoice, LndError> {
        if params.value_msat <= 0 {
            return Err(LndError::InvalidResponse {
                method: "AddInvoice",
                details: "invoice value_msat must be greater than zero".to_string(),
            });
        }
        if params.expiry_secs <= 0 {
            return Err(LndError::InvalidResponse {
                method: "AddInvoice",
                details: "invoice expiry_secs must be greater than zero".to_string(),
            });
        }

        let expected_hash = params.preimage.payment_hash();
        let mut client = self.client.clone();
        let req = ProtoInvoice {
            memo: params.memo,
            r_preimage: params.preimage.as_bytes().to_vec(),
            value_msat: params.value_msat,
            description_hash: params.description_hash.to_vec(),
            expiry: params.expiry_secs,
            ..Default::default()
        };
        let resp = self
            .with_timeout("AddInvoice", async move {
                client.lightning().add_invoice(req).await
            })
            .await?
            .into_inner();

        if resp.payment_request.is_empty() {
            return Err(LndError::InvalidResponse {
                method: "AddInvoice",
                details: "lnd returned an empty payment_request".to_string(),
            });
        }
        if resp.add_index == 0 {
            return Err(LndError::InvalidResponse {
                method: "AddInvoice",
                details: "lnd returned add_index=0".to_string(),
            });
        }
        if resp.r_hash != expected_hash.as_slice() {
            return Err(LndError::InvalidResponse {
                method: "AddInvoice",
                details: "lnd returned r_hash that does not match preimage".to_string(),
            });
        }

        Ok(AddedInvoice {
            payment_request: resp.payment_request,
            add_index: resp.add_index,
        })
    }

    /// Deletes one cancelled invoice from lnd (`DeleteCanceledInvoice`). lnd refuses an
    /// invoice in any other state. Used for the custodial inbox's own expired invoices, so
    /// that public invoice requests do not grow lnd's database without limit.
    pub async fn delete_canceled_invoice(&self, payment_hash_hex: &str) -> Result<(), LndError> {
        let mut client = self.client.clone();
        let req = DelCanceledInvoiceReq {
            invoice_hash: payment_hash_hex.to_string(),
        };
        self.with_timeout("DeleteCanceledInvoice", async move {
            client.lightning().delete_canceled_invoice(req).await
        })
        .await?;
        Ok(())
    }

    /// Decodes a BOLT 11 invoice via lnd's `DecodePayReq`, returning the fields validated
    /// before accepting a Lightning Box custodial withdrawal.
    pub async fn decode_pay_req(&self, payment_request: &str) -> Result<DecodedPayReq, LndError> {
        let mut client = self.client.clone();
        let req = PayReqString {
            pay_req: payment_request.to_string(),
        };
        let resp = self
            .with_timeout("DecodePayReq", async move {
                client.lightning().decode_pay_req(req).await
            })
            .await?
            .into_inner();

        let features = resp
            .features
            .into_iter()
            .map(|(bit, feat)| DecodedPayReqFeature {
                bit,
                is_required: feat.is_required,
                is_known: feat.is_known,
            })
            .collect();

        Ok(DecodedPayReq {
            destination: resp.destination,
            payment_hash: resp.payment_hash,
            amount_msat: resp.num_msat,
            timestamp: resp.timestamp,
            expiry: resp.expiry,
            cltv_expiry: resp.cltv_expiry,
            payment_addr: resp.payment_addr,
            has_blinded_paths: !resp.blinded_paths.is_empty(),
            features,
        })
    }

    /// Sends one custodial withdrawal payout via `routerrpc.Router/SendPaymentV2` with
    /// `fee_limit_msat = 0`, `max_parts = 1`, `allow_self_payment = false`,
    /// `timeout_seconds = 60`, and `no_inflight_updates = true`.
    ///
    /// Waits up to 90 seconds for one final payment status. Any gRPC error, closed stream,
    /// or timeout is returned as [`LndWithdrawalReport::NoAnswer`] so the caller leaves the
    /// withdrawal `unknown` and resolves it by tracking.
    pub async fn send_payment(&self, payment_request: &str) -> LndWithdrawalReport {
        let mut client = self.client.clone();
        let req = SendPaymentRequest {
            payment_request: payment_request.to_string(),
            fee_limit_msat: 0,
            max_parts: 1,
            allow_self_payment: false,
            timeout_seconds: WITHDRAWAL_SEND_TIMEOUT_SECS,
            no_inflight_updates: true,
            ..Default::default()
        };

        let fut = async move {
            let mut stream = match Box::pin(client.router().send_payment_v2(req)).await {
                Ok(resp) => resp.into_inner(),
                Err(status) => {
                    log::warn!(
                        "lnd RPC SendPaymentV2 failed (code {}): {}",
                        status.code() as i32,
                        status.message()
                    );
                    return LndWithdrawalReport::NoAnswer;
                }
            };

            loop {
                match stream.message().await {
                    Ok(Some(payment)) => {
                        let observed = parse_observed_payment(payment);
                        if !matches!(
                            observed.status,
                            ObservedLndPaymentStatus::Initiated
                                | ObservedLndPaymentStatus::InFlight
                        ) {
                            return LndWithdrawalReport::Payment(observed);
                        }
                    }
                    Ok(None) => {
                        log::warn!(
                            "lnd RPC SendPaymentV2 stream ended without a final payment status"
                        );
                        return LndWithdrawalReport::NoAnswer;
                    }
                    Err(status) => {
                        log::warn!(
                            "lnd RPC SendPaymentV2 stream failed (code {}): {}",
                            status.code() as i32,
                            status.message()
                        );
                        return LndWithdrawalReport::NoAnswer;
                    }
                }
            }
        };

        match tokio::time::timeout(WITHDRAWAL_SEND_WAIT_TIMEOUT, Box::pin(fut)).await {
            Ok(report) => report,
            Err(_) => {
                log::warn!(
                    "lnd RPC SendPaymentV2 timed out after {}s waiting for final status",
                    WITHDRAWAL_SEND_WAIT_TIMEOUT.as_secs()
                );
                LndWithdrawalReport::NoAnswer
            }
        }
    }

    /// Reads one payment status update from `routerrpc.Router/TrackPaymentV2`
    /// (`no_inflight_updates = false`) within `lnd.callTimeoutSecs` and drops the stream.
    ///
    /// Recognises "lnd knows no such payment" strictly by gRPC status `NOT_FOUND` received
    /// from lnd (never by inspecting error text); every other error or timeout returns
    /// [`LndWithdrawalReport::NoAnswer`].
    pub async fn track_payment_once(&self, payment_hash: &[u8; 32]) -> LndWithdrawalReport {
        let mut client = self.client.clone();
        let req = TrackPaymentRequest {
            payment_hash: payment_hash.to_vec(),
            no_inflight_updates: false,
        };
        let call_timeout = self.call_timeout;

        let fut = async move {
            let mut stream = match Box::pin(client.router().track_payment_v2(req)).await {
                Ok(resp) => resp.into_inner(),
                Err(status) => return classify_track_payment_status(status),
            };

            match stream.message().await {
                Ok(Some(payment)) => LndWithdrawalReport::Payment(parse_observed_payment(payment)),
                Ok(None) => {
                    log::warn!("lnd RPC TrackPaymentV2 stream ended without a message");
                    LndWithdrawalReport::NoAnswer
                }
                Err(status) => classify_track_payment_status(status),
            }
        };

        match tokio::time::timeout(call_timeout, Box::pin(fut)).await {
            Ok(report) => report,
            Err(_) => {
                log::warn!(
                    "lnd RPC TrackPaymentV2 timed out after {}s",
                    call_timeout.as_secs()
                );
                LndWithdrawalReport::NoAnswer
            }
        }
    }

    /// Returns the node's current block height via `GetInfo`.
    pub async fn block_height(&self) -> Result<u32, LndError> {
        Ok(self.get_info().await?.block_height)
    }

    /// Returns true if lnd currently has any pending-open channel whose remote peer is `pubkey`.
    pub async fn has_pending_open_channel(&self, pubkey: &str) -> Result<bool, LndError> {
        let mut client = self.client.clone();
        let req = PendingChannelsRequest {
            include_raw_tx: false,
        };
        let resp = self
            .with_timeout("PendingChannels", async move {
                client.lightning().pending_channels(req).await
            })
            .await?
            .into_inner();

        Ok(resp.pending_open_channels.iter().any(|pending| {
            pending
                .channel
                .as_ref()
                .is_some_and(|ch| ch.remote_node_pub == pubkey)
        }))
    }

    /// Looks up a single invoice by 32-byte payment hash.
    ///
    /// `NotFound` is lnd's gRPC `NotFound` (`ErrInvoiceNotFound` / `ErrNoInvoicesCreated`).
    /// `TooLarge` is a response over `MAX_INVOICE_MESSAGE_BYTES`. Any other RPC or timeout
    /// error is returned as `Err`.
    pub async fn lookup_invoice(&self, payment_hash: &[u8; 32]) -> Result<InvoiceLookup, LndError> {
        let mut client = self.client.clone();
        let req = PaymentHash {
            r_hash: payment_hash.to_vec(),
            ..Default::default()
        };
        match self
            .with_timeout("LookupInvoice", async move {
                client
                    .lightning()
                    .clone()
                    .max_decoding_message_size(MAX_INVOICE_MESSAGE_BYTES)
                    .lookup_invoice(req)
                    .await
            })
            .await
        {
            Ok(resp) => Ok(InvoiceLookup::Found(parse_invoice(
                "LookupInvoice",
                resp.into_inner(),
            )?)),
            Err(LndError::Rpc {
                code: GRPC_CODE_NOT_FOUND,
                from_lnd: true,
                ..
            }) => Ok(InvoiceLookup::NotFound),
            Err(LndError::Rpc {
                code: GRPC_CODE_OUT_OF_RANGE,
                ..
            }) => Ok(InvoiceLookup::TooLarge),
            Err(err) => Err(err),
        }
    }

    /// Paginates `ListInvoices` with `pending_only = true` starting from `min_add_index`
    /// (inclusive: `index_offset = min_add_index.saturating_sub(1)`) and returns every
    /// matching invoice whose payment hash is in `wanted_hashes`, indexed by payment hash.
    ///
    /// Invoices of the node whose payment hash is not in `wanted_hashes` are ignored.
    pub async fn list_pending_invoices(
        &self,
        min_add_index: u64,
        wanted_hashes: &HashSet<String>,
    ) -> Result<HashMap<String, LndInvoice>, LndError> {
        if wanted_hashes.is_empty() {
            return Ok(HashMap::new());
        }

        let mut out = HashMap::with_capacity(wanted_hashes.len());
        let mut index_offset = min_add_index.saturating_sub(1);

        loop {
            let mut client = self.client.clone();
            let req = ListInvoiceRequest {
                pending_only: true,
                index_offset,
                num_max_invoices: LIST_INVOICES_PAGE_SIZE,
                reversed: false,
                creation_date_start: 0,
                creation_date_end: 0,
            };
            let resp = self
                .with_timeout("ListInvoices", async move {
                    client.lightning().list_invoices(req).await
                })
                .await?
                .into_inner();

            let count = resp.invoices.len();
            for inv in resp.invoices {
                if inv.r_hash.len() != 32 {
                    continue;
                }
                let hash_hex = hex::encode(&inv.r_hash);
                if !wanted_hashes.contains(&hash_hex) {
                    continue;
                }
                let parsed = parse_invoice("ListInvoices", inv)?;
                out.insert(hash_hex, parsed);
            }

            if (count as u64) < LIST_INVOICES_PAGE_SIZE || resp.last_index_offset <= index_offset {
                break;
            }
            index_offset = resp.last_index_offset;
        }

        Ok(out)
    }

    /// Pages `ListInvoices` from the start to the end (`pending_only = false`,
    /// `reversed = false`) and returns every invoice whose memo matches `match_memo`, along
    /// with the total number of invoices read from lnd.
    ///
    /// Keeps the gRPC client's default message size per page for multi-invoice pages and
    /// halves the page size on `OutOfRange` (oversized page), falling back to
    /// `MAX_INVOICE_MESSAGE_BYTES` only when reading a single invoice (`page_size == 1`).
    /// Never returns a partial list: any RPC, decode, or pagination error fails the call.
    pub async fn list_all_invoices_for_audit<F>(
        &self,
        mut match_memo: F,
    ) -> Result<AuditLndInvoices, LndError>
    where
        F: FnMut(&str) -> bool,
    {
        let mut total_invoices_read: u64 = 0;
        let mut custodial_invoices = Vec::new();
        let mut index_offset: u64 = 0;
        let mut paging = AuditPaging::new(LIST_INVOICES_PAGE_SIZE);

        loop {
            let mut client = self.client.clone();
            let req = ListInvoiceRequest {
                pending_only: false,
                index_offset,
                num_max_invoices: paging.size,
                reversed: false,
                creation_date_start: 0,
                creation_date_end: 0,
            };
            let large_message = paging.large_message;
            let call_res = self
                .with_timeout("ListInvoices", async move {
                    if large_message {
                        client
                            .lightning()
                            .clone()
                            .max_decoding_message_size(MAX_INVOICE_MESSAGE_BYTES)
                            .list_invoices(req)
                            .await
                    } else {
                        client.lightning().list_invoices(req).await
                    }
                })
                .await;

            let resp = match call_res {
                Ok(resp) => resp.into_inner(),
                Err(LndError::Rpc {
                    code: GRPC_CODE_OUT_OF_RANGE,
                    ..
                }) if paging.shrink() => continue,
                Err(err) => return Err(err),
            };

            let count = resp.invoices.len();
            if count == 0 {
                break;
            }
            if resp.last_index_offset <= index_offset {
                return Err(LndError::InvalidResponse {
                    method: "ListInvoices",
                    details: format!(
                        "pagination did not advance: last_index_offset={} <= index_offset={}",
                        resp.last_index_offset, index_offset
                    ),
                });
            }

            for inv in resp.invoices {
                total_invoices_read = total_invoices_read.checked_add(1).ok_or_else(|| {
                    LndError::InvalidResponse {
                        method: "ListInvoices",
                        details: "invoice count overflows u64".to_string(),
                    }
                })?;
                if !match_memo(&inv.memo) {
                    continue;
                }
                custodial_invoices.push(parse_audit_invoice(inv)?);
            }

            // The page size is a maximum: a page shorter than asked for does not mean the
            // list has ended. Only an empty page does.
            index_offset = resp.last_index_offset;
            paging.reset();
        }

        Ok(AuditLndInvoices {
            total_invoices_read,
            custodial_invoices,
        })
    }

    /// Pages `ListPayments` (`include_incomplete = true`, `reversed = false`) from the start
    /// to the end. Keeps the default gRPC message size for multi-payment pages and halves the
    /// page size on `OutOfRange`, falling back to `MAX_INVOICE_MESSAGE_BYTES` only when
    /// reading a single payment (`page_size == 1`).
    /// Never returns a partial list: any RPC, decode, or pagination error fails the call.
    pub async fn list_all_payments_for_audit(&self) -> Result<Vec<AuditLndPaymentRaw>, LndError> {
        let mut payments = Vec::new();
        let mut index_offset: u64 = 0;
        let mut paging = AuditPaging::new(LIST_PAYMENTS_PAGE_SIZE);

        loop {
            let mut client = self.client.clone();
            let req = ListPaymentsRequest {
                include_incomplete: true,
                index_offset,
                max_payments: paging.size,
                reversed: false,
                count_total_payments: false,
                creation_date_start: 0,
                creation_date_end: 0,
                omit_hops: false,
            };
            let large_message = paging.large_message;
            let call_res = self
                .with_timeout("ListPayments", async move {
                    if large_message {
                        client
                            .lightning()
                            .clone()
                            .max_decoding_message_size(MAX_INVOICE_MESSAGE_BYTES)
                            .list_payments(req)
                            .await
                    } else {
                        client.lightning().list_payments(req).await
                    }
                })
                .await;

            let resp = match call_res {
                Ok(resp) => resp.into_inner(),
                Err(LndError::Rpc {
                    code: GRPC_CODE_OUT_OF_RANGE,
                    ..
                }) if paging.shrink() => continue,
                Err(err) => return Err(err),
            };

            let count = resp.payments.len();
            if count == 0 {
                break;
            }
            if resp.last_index_offset <= index_offset {
                return Err(LndError::InvalidResponse {
                    method: "ListPayments",
                    details: format!(
                        "pagination did not advance: last_index_offset={} <= index_offset={}",
                        resp.last_index_offset, index_offset
                    ),
                });
            }

            for payment in resp.payments {
                payments.push(parse_audit_payment(payment)?);
            }

            // The page size is a maximum: a page shorter than asked for does not mean the
            // list has ended. Only an empty page does.
            index_offset = resp.last_index_offset;
            paging.reset();
        }

        Ok(payments)
    }

    /// Number of messages received on invoice streams so far.
    pub fn invoice_stream_messages(&self) -> u64 {
        self.invoice_stream_messages.load(Ordering::Relaxed)
    }

    /// Subscribes to `invoicesrpc.SubscribeSingleInvoice` for `payment_hash` and runs until
    /// lnd closes the stream (`Ok(())`) or an RPC/transport error occurs (`Err`).
    ///
    /// Opening the stream is bounded by `lnd.callTimeoutSecs`; reading subsequent messages
    /// has no timeout. Each incoming message invokes `on_message` without inspecting the
    /// invoice payload.
    pub async fn subscribe_single_invoice_events<F>(
        &self,
        payment_hash: &[u8; 32],
        mut on_message: F,
    ) -> Result<(), LndError>
    where
        F: FnMut(),
    {
        let mut client = LndClient::clone(&self.stream_client);
        let req = SubscribeSingleInvoiceRequest {
            r_hash: payment_hash.to_vec(),
        };
        let mut stream = self
            .with_timeout("SubscribeSingleInvoice", async move {
                client.invoices().subscribe_single_invoice(req).await
            })
            .await?
            .into_inner();

        loop {
            match stream.message().await {
                Ok(Some(_invoice)) => {
                    self.invoice_stream_messages.fetch_add(1, Ordering::Relaxed);
                    on_message();
                }
                Ok(None) => return Ok(()),
                Err(status) => {
                    return Err(LndError::Rpc {
                        method: "SubscribeSingleInvoice",
                        code: status.code() as i32,
                        message: status.message().to_string(),
                        from_lnd: std::error::Error::source(&status).is_none(),
                    });
                }
            }
        }
    }

    /// Lists all channels (active or inactive, public or private) with a caller-chosen
    /// short deadline, returning the IDs and visibility needed by the node-policy
    /// interceptor.
    pub async fn list_channels_for_policy(
        &self,
        deadline: Duration,
    ) -> Result<Vec<ChannelVisibilityInfo>, LndError> {
        let mut client = self.client.clone();
        let resp = self
            .with_deadline("ListChannels", deadline, async move {
                client
                    .lightning()
                    .clone()
                    .max_decoding_message_size(MAX_CHANNEL_LIST_MESSAGE_BYTES)
                    .list_channels(ListChannelsRequest {
                        active_only: false,
                        inactive_only: false,
                        public_only: false,
                        private_only: false,
                        peer: Vec::new(),
                        peer_alias_lookup: false,
                    })
                    .await
            })
            .await?
            .into_inner();

        Ok(resp
            .channels
            .into_iter()
            .map(|ch| ChannelVisibilityInfo {
                remote_pubkey: ch.remote_pubkey,
                private: ch.private,
                chan_id: ch.chan_id,
                zero_conf_confirmed_scid: ch.zero_conf_confirmed_scid,
                alias_scids: ch.alias_scids,
            })
            .collect())
    }

    /// Opens `routerrpc.HtlcInterceptor` on the dedicated stream connection and drives it
    /// until lnd ends the stream (`Ok(())`) or an RPC/transport error occurs (`Err`).
    ///
    /// lnd does not flush HTTP/2 response headers until it sends the first intercepted
    /// forward (or rejects registration immediately, e.g. when another interceptor is
    /// already active), so opening the stream has no timeout; callers cancel the future on
    /// shutdown. For each request, `decide` returns `Some(response)` to send or `None` to
    /// leave the request unanswered (used for on-chain HTLCs, for which lnd accepts only
    /// `SETTLE` and terminates the stream on `RESUME` or `FAIL`).
    pub async fn run_htlc_interceptor<H>(&self, handler: &mut H) -> Result<(), LndError>
    where
        H: HtlcInterceptHandler + Send,
    {
        let mut client = LndClient::clone(&self.stream_client);
        let (resp_tx, resp_rx) = mpsc::channel::<ForwardHtlcInterceptResponse>(64);

        // Boxed: tonic's bidirectional stream setup future is large.
        let mut stream = Box::pin(client.router().htlc_interceptor(MpscStream(resp_rx)))
            .await
            .map_err(|status| LndError::Rpc {
                method: "HtlcInterceptor",
                code: status.code() as i32,
                message: status.message().to_string(),
                from_lnd: std::error::Error::source(&status).is_none(),
            })?
            .into_inner();

        loop {
            match stream.message().await {
                Ok(Some(req)) => {
                    let Some(resp) = handler.handle(req).await else {
                        continue;
                    };
                    // If the stream does not take an answer in time, stop waiting: end our
                    // side of the stream so the caller logs it and tries again. This cannot
                    // make lnd let go of the forwards it holds: the HTTP/2 layer keeps the
                    // request open until what is queued has been sent, and lnd releases held
                    // forwards only when it unregisters the interceptor, on seeing the
                    // stream end or the connection close. The queue fills only while the
                    // stream's send window stays closed (lnd not reading, or a transport
                    // fault).
                    match tokio::time::timeout(HTLC_RESPONSE_SEND_TIMEOUT, resp_tx.send(resp)).await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => return Ok(()),
                        Err(_) => {
                            return Err(LndError::Timeout {
                                method: "HtlcInterceptor",
                                timeout: HTLC_RESPONSE_SEND_TIMEOUT,
                            });
                        }
                    }
                }
                Ok(None) => return Ok(()),
                Err(status) => {
                    return Err(LndError::Rpc {
                        method: "HtlcInterceptor",
                        code: status.code() as i32,
                        message: status.message().to_string(),
                        from_lnd: std::error::Error::source(&status).is_none(),
                    });
                }
            }
        }
    }

    /// Settles an accepted hold invoice with its preimage.
    ///
    /// Callers must never infer settlement from the return value; they must look up
    /// the invoice again on the next pass.
    pub async fn settle_invoice(&self, preimage: &Preimage) -> Result<(), LndError> {
        let mut client = self.client.clone();
        let req = SettleInvoiceMsg {
            preimage: preimage.as_bytes().to_vec(),
        };
        self.with_timeout("SettleInvoice", async move {
            client.invoices().settle_invoice(req).await
        })
        .await?;
        Ok(())
    }

    /// Cancels an open or accepted hold invoice by its 32-byte payment hash.
    ///
    /// lnd answers OK only when the invoice is now cancelled or already was; for a settled
    /// or missing invoice it answers with an error. Callers still look the invoice up
    /// again on the next pass and record what lnd reports. The one caller that relies on
    /// the OK answer is the step for an invoice too large to be read at all.
    pub async fn cancel_invoice(&self, payment_hash: &[u8; 32]) -> Result<(), LndError> {
        let mut client = self.client.clone();
        let req = CancelInvoiceMsg {
            payment_hash: payment_hash.to_vec(),
        };
        self.with_timeout("CancelInvoice", async move {
            client.invoices().cancel_invoice(req).await
        })
        .await?;
        Ok(())
    }

    /// Looks up the final resolution of an incoming HTLC.
    ///
    /// Returns `Ok(None)` when lnd reports gRPC `NotFound` (the HTLC has no final
    /// resolution yet). Any other error is returned as `Err` and must never be treated
    /// as settled.
    pub async fn lookup_htlc_resolution(
        &self,
        chan_id: u64,
        htlc_index: u64,
    ) -> Result<Option<HtlcFinalResolution>, LndError> {
        let mut client = self.client.clone();
        let req = LookupHtlcResolutionRequest {
            chan_id,
            htlc_index,
        };
        match self
            .with_timeout("LookupHtlcResolution", async move {
                client.lightning().lookup_htlc_resolution(req).await
            })
            .await
        {
            Ok(resp) => {
                let inner = resp.into_inner();
                Ok(Some(HtlcFinalResolution {
                    settled: inner.settled,
                    offchain: inner.offchain,
                }))
            }
            Err(LndError::Rpc {
                code: GRPC_CODE_NOT_FOUND,
                from_lnd: true,
                ..
            }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Reads all channels lnd knows about for `pubkey` via `PendingChannels`, `ListChannels`
    /// (including private and inactive), and `ClosedChannels`.
    ///
    /// A channel only moves forward: pending-open, open, waiting-close or force-closing,
    /// closed. The lists are therefore read in that order, which takes `PendingChannels`
    /// twice (once for the pending-open list, once more after `ListChannels` for the closing
    /// lists). A channel that moves on while the lists are being read is then still seen in
    /// a later list. Reading the closing lists before the open list would miss a channel
    /// that starts to close in between: it would be in neither, and not yet in
    /// `ClosedChannels` either, and the caller would take its absence as proof that no
    /// channel exists.
    pub async fn peer_channels_snapshot(
        &self,
        pubkey: &str,
    ) -> Result<PeerChannelsSnapshot, LndError> {
        let peer_bytes = hex::decode(pubkey).map_err(|_| LndError::InvalidResponse {
            method: "ListChannels",
            details: format!("invalid peer pubkey hex {pubkey:?}"),
        })?;
        if peer_bytes.len() != 33 {
            return Err(LndError::InvalidResponse {
                method: "ListChannels",
                details: format!("expected 33-byte peer pubkey, got {}", peer_bytes.len()),
            });
        }

        let pending_first = self.pending_channels().await?;

        let mut list_client = self.client.clone();
        let list_resp = self
            .with_timeout("ListChannels", async move {
                list_client
                    .lightning()
                    .list_channels(ListChannelsRequest {
                        active_only: false,
                        inactive_only: false,
                        public_only: false,
                        private_only: false,
                        peer: peer_bytes,
                        peer_alias_lookup: false,
                    })
                    .await
            })
            .await?
            .into_inner();

        let pending_second = self.pending_channels().await?;

        let mut closed_client = self.client.clone();
        let closed_resp = self
            .with_timeout("ClosedChannels", async move {
                closed_client
                    .lightning()
                    .clone()
                    .max_decoding_message_size(MAX_CHANNEL_LIST_MESSAGE_BYTES)
                    .closed_channels(ClosedChannelsRequest::default())
                    .await
            })
            .await?
            .into_inner();

        let mut open_channels = Vec::new();
        let mut closed_channels = Vec::new();
        let mut pending_open_points: HashSet<Option<String>> = HashSet::new();

        for ch in list_resp.channels {
            if ch.remote_pubkey == pubkey {
                open_channels.push(ObservedChannel {
                    channel_point: non_empty(ch.channel_point),
                    memo: Some(ch.memo),
                    list: ObservedChannelList::Open,
                    capacity_sat: ch.capacity,
                    initiator: if ch.initiator {
                        ChannelInitiator::Local
                    } else {
                        ChannelInitiator::Remote
                    },
                });
            }
        }

        // Both reads count: the first for a channel that became open since, the second for
        // a funding flow that completed after the first read.
        for pending_resp in [pending_first, pending_second] {
            for pending in pending_resp.pending_open_channels {
                if let Some(ch) = pending.channel
                    && ch.remote_node_pub == pubkey
                {
                    let channel_point = non_empty(ch.channel_point);
                    pending_open_points.insert(channel_point.clone());
                    open_channels.push(ObservedChannel {
                        channel_point,
                        memo: Some(ch.memo),
                        list: ObservedChannelList::PendingOpen,
                        capacity_sat: ch.capacity,
                        initiator: parse_proto_initiator(ch.initiator),
                    });
                }
            }

            for waiting in pending_resp.waiting_close_channels {
                if let Some(ch) = waiting.channel
                    && ch.remote_node_pub == pubkey
                {
                    closed_channels.push(ObservedChannel {
                        channel_point: non_empty(ch.channel_point),
                        memo: Some(ch.memo),
                        list: ObservedChannelList::Closing,
                        capacity_sat: ch.capacity,
                        initiator: parse_proto_initiator(ch.initiator),
                    });
                }
            }

            for force in pending_resp.pending_force_closing_channels {
                if let Some(ch) = force.channel
                    && ch.remote_node_pub == pubkey
                {
                    closed_channels.push(ObservedChannel {
                        channel_point: non_empty(ch.channel_point),
                        memo: Some(ch.memo),
                        list: ObservedChannelList::Closing,
                        capacity_sat: ch.capacity,
                        initiator: parse_proto_initiator(ch.initiator),
                    });
                }
            }

            #[allow(deprecated)]
            for closing in pending_resp.pending_closing_channels {
                if let Some(ch) = closing.channel
                    && ch.remote_node_pub == pubkey
                {
                    closed_channels.push(ObservedChannel {
                        channel_point: non_empty(ch.channel_point),
                        memo: Some(ch.memo),
                        list: ObservedChannelList::Closing,
                        capacity_sat: ch.capacity,
                        initiator: parse_proto_initiator(ch.initiator),
                    });
                }
            }
        }

        for closed in closed_resp.channels {
            if closed.remote_pubkey == pubkey {
                closed_channels.push(ObservedChannel {
                    channel_point: non_empty(closed.channel_point),
                    memo: None,
                    list: ObservedChannelList::Closed,
                    capacity_sat: closed.capacity,
                    initiator: parse_proto_initiator(closed.open_initiator),
                });
            }
        }

        Ok(PeerChannelsSnapshot {
            open_channels,
            closed_channels,
            pending_open_count: pending_open_points.len(),
        })
    }

    /// Queries `PendingChannels` with a caller-chosen deadline and returns a structured
    /// summary for the admin dashboard.
    pub async fn pending_channels_summary(
        &self,
        deadline: Duration,
    ) -> Result<PendingChannelsSummary, LndError> {
        let resp = self.pending_channels_with_deadline(deadline).await?;

        let pending_open_channels = resp
            .pending_open_channels
            .into_iter()
            .filter_map(|entry| {
                let ch = entry.channel?;
                Some(PendingOpenChannelInfo {
                    remote_node_pub: ch.remote_node_pub,
                    channel_point: ch.channel_point,
                    capacity_sat: ch.capacity,
                    local_balance_sat: ch.local_balance,
                    remote_balance_sat: ch.remote_balance,
                    private: ch.private,
                    memo: ch.memo,
                    commit_fee_sat: entry.commit_fee,
                    confirmations_until_active: entry.confirmations_until_active,
                    confirmation_height: entry.confirmation_height,
                    funding_expiry_blocks: entry.funding_expiry_blocks,
                })
            })
            .collect();

        let waiting_close_channels = resp
            .waiting_close_channels
            .into_iter()
            .filter_map(|entry| {
                let ch = entry.channel?;
                Some(WaitingCloseChannelInfo {
                    remote_node_pub: ch.remote_node_pub,
                    channel_point: ch.channel_point,
                    capacity_sat: ch.capacity,
                    local_balance_sat: ch.local_balance,
                    remote_balance_sat: ch.remote_balance,
                    private: ch.private,
                    memo: ch.memo,
                    limbo_balance_sat: entry.limbo_balance,
                    closing_txid: entry.closing_txid,
                })
            })
            .collect();

        let pending_force_closing_channels = resp
            .pending_force_closing_channels
            .into_iter()
            .filter_map(|entry| {
                let ch = entry.channel?;
                Some(PendingForceClosingChannelInfo {
                    remote_node_pub: ch.remote_node_pub,
                    channel_point: ch.channel_point,
                    capacity_sat: ch.capacity,
                    local_balance_sat: ch.local_balance,
                    remote_balance_sat: ch.remote_balance,
                    private: ch.private,
                    memo: ch.memo,
                    limbo_balance_sat: entry.limbo_balance,
                    closing_txid: entry.closing_txid,
                    maturity_height: entry.maturity_height,
                    blocks_til_maturity: entry.blocks_til_maturity,
                    recovered_balance_sat: entry.recovered_balance,
                })
            })
            .collect();

        Ok(PendingChannelsSummary {
            total_limbo_balance_sat: resp.total_limbo_balance,
            pending_open_channels,
            waiting_close_channels,
            pending_force_closing_channels,
        })
    }

    async fn pending_channels(
        &self,
    ) -> Result<lnd_grpc_rust::lnrpc::PendingChannelsResponse, LndError> {
        self.pending_channels_with_deadline(self.call_timeout).await
    }

    async fn pending_channels_with_deadline(
        &self,
        deadline: Duration,
    ) -> Result<lnd_grpc_rust::lnrpc::PendingChannelsResponse, LndError> {
        let mut client = self.client.clone();
        Ok(self
            .with_deadline("PendingChannels", deadline, async move {
                client
                    .lightning()
                    .clone()
                    .max_decoding_message_size(MAX_CHANNEL_LIST_MESSAGE_BYTES)
                    .pending_channels(PendingChannelsRequest {
                        include_raw_tx: false,
                    })
                    .await
            })
            .await?
            .into_inner())
    }

    /// Asks lnd to drop its connection to `pubkey`.
    ///
    /// lnd cancels every funding flow it has in progress with a peer when that peer's
    /// connection ends (`server.go` `peerTerminationWatcher` calls
    /// `fundingMgr.CancelPeerReservations` before the peer is removed from the peer list;
    /// when a new connection from the same peer replaces the old one, the peer is removed
    /// first and the cancellation follows). lnd also forgets the peer as one to reconnect
    /// to, which matters only for a peer lnd dials itself; wallets dial Dunder.
    /// lnd refuses this call when the peer is not connected, and a build of lnd may refuse it
    /// for a peer it has a channel with (`rpcserver.go` `DisconnectPeer`; release builds of
    /// v0.21 allow it, `lncfg/dev.go` says that may change). The caller looks at the peer
    /// list afterwards and does not rely on the answer.
    pub async fn disconnect_peer(&self, pubkey: &str) -> Result<(), LndError> {
        let mut client = self.client.clone();
        let req = DisconnectPeerRequest {
            pub_key: pubkey.to_string(),
        };
        self.with_timeout("DisconnectPeer", async move {
            client.lightning().disconnect_peer(req).await
        })
        .await?;
        Ok(())
    }

    /// Calls `OpenChannelSync` with an explicit client deadline (not `lnd.callTimeoutSecs`).
    ///
    /// Uses `CommitmentType::SimpleTaproot` when `params.taproot` is true and
    /// `CommitmentType::Anchors` otherwise, with `private = true`, `min_confs = 1`,
    /// `spend_unconfirmed = false`, explicit `sat_per_vbyte` (`target_conf = 0`), and
    /// `zero_conf = params.zero_conf` (`scid_alias = false`: lnd v0.21 `rpcserver.go:2327-2387`
    /// and `funding/commitment_type_negotiation.go:140-154, 316-330` negotiate `ZeroConfRequired`
    /// directly and `funding/manager.go:5080, 5154` assigns an alias SCID automatically when
    /// both peers signal `ScidAliasOptional`).
    pub async fn open_channel_sync(
        &self,
        params: OpenChannelParams,
        deadline: Duration,
    ) -> Result<ProtoChannelPoint, LndError> {
        let node_pubkey = hex::decode(&params.pubkey).map_err(|_| LndError::InvalidResponse {
            method: "OpenChannelSync",
            details: format!("invalid peer pubkey hex {:?}", params.pubkey),
        })?;
        if node_pubkey.len() != 33 {
            return Err(LndError::InvalidResponse {
                method: "OpenChannelSync",
                details: format!("expected 33-byte peer pubkey, got {}", node_pubkey.len()),
            });
        }
        if params.sat_per_vbyte == 0 {
            return Err(LndError::InvalidResponse {
                method: "OpenChannelSync",
                details: "sat_per_vbyte must be at least 1".to_string(),
            });
        }

        let commitment_type = if params.taproot {
            CommitmentType::SimpleTaproot as i32
        } else {
            CommitmentType::Anchors as i32
        };

        let mut client = self.client.clone();
        let req = OpenChannelRequest {
            node_pubkey,
            local_funding_amount: params.capacity_sat,
            push_sat: params.push_sat,
            sat_per_vbyte: params.sat_per_vbyte,
            target_conf: 0,
            private: true,
            min_confs: 1,
            spend_unconfirmed: false,
            zero_conf: params.zero_conf,
            scid_alias: false,
            commitment_type,
            memo: params.memo,
            ..Default::default()
        };

        let resp = self
            .with_deadline("OpenChannelSync", deadline, async move {
                client.lightning().open_channel_sync(req).await
            })
            .await?;
        Ok(resp.into_inner())
    }

    async fn with_timeout<F, T>(&self, method: &'static str, fut: F) -> Result<T, LndError>
    where
        F: std::future::Future<Output = Result<T, LndClientError>>,
    {
        self.with_deadline(method, self.call_timeout, fut).await
    }

    async fn with_deadline<F, T>(
        &self,
        method: &'static str,
        timeout: Duration,
        fut: F,
    ) -> Result<T, LndError>
    where
        F: std::future::Future<Output = Result<T, LndClientError>>,
    {
        // Boxed: a tonic call future is about 10 KB, and every caller would otherwise carry
        // it inline in its own future. Request handlers make several lnd calls, and their
        // futures grew large enough to overflow a 2 MB thread stack in a debug build.
        let result = tokio::time::timeout(timeout, Box::pin(fut))
            .await
            .map_err(|_| LndError::Timeout { method, timeout })?;

        result.map_err(|status| LndError::Rpc {
            method,
            code: status.code() as i32,
            message: status.message().to_string(),
            from_lnd: std::error::Error::source(&status).is_none(),
        })
    }
}

fn parse_proto_initiator(raw: i32) -> ChannelInitiator {
    match ProtoInitiator::try_from(raw) {
        Ok(ProtoInitiator::Local) => ChannelInitiator::Local,
        Ok(ProtoInitiator::Remote) => ChannelInitiator::Remote,
        Ok(ProtoInitiator::Unknown | ProtoInitiator::Both) | Err(_) => ChannelInitiator::Unknown,
    }
}

fn classify_track_payment_status(status: LndClientError) -> LndWithdrawalReport {
    let from_lnd = std::error::Error::source(&status).is_none();
    if from_lnd && status.code() as i32 == GRPC_CODE_NOT_FOUND {
        LndWithdrawalReport::NotFound
    } else {
        log::warn!(
            "lnd RPC TrackPaymentV2 failed (code {} from_lnd={from_lnd}): {}",
            status.code() as i32,
            status.message()
        );
        LndWithdrawalReport::NoAnswer
    }
}

fn parse_observed_payment(payment: ProtoPayment) -> ObservedLndPayment {
    let status = match ProtoPaymentStatus::try_from(payment.status) {
        Ok(ProtoPaymentStatus::Initiated) => ObservedLndPaymentStatus::Initiated,
        Ok(ProtoPaymentStatus::InFlight) => ObservedLndPaymentStatus::InFlight,
        Ok(ProtoPaymentStatus::Succeeded) => ObservedLndPaymentStatus::Succeeded,
        Ok(ProtoPaymentStatus::Failed) => ObservedLndPaymentStatus::Failed,
        #[allow(deprecated)]
        Ok(ProtoPaymentStatus::Unknown) | Err(_) => ObservedLndPaymentStatus::Other,
    };

    let failure_reason = match ProtoPaymentFailureReason::try_from(payment.failure_reason) {
        Ok(ProtoPaymentFailureReason::FailureReasonTimeout) => {
            Some(LndPaymentFailureReason::Timeout)
        }
        Ok(ProtoPaymentFailureReason::FailureReasonNoRoute) => {
            Some(LndPaymentFailureReason::NoRoute)
        }
        Ok(ProtoPaymentFailureReason::FailureReasonError) => Some(LndPaymentFailureReason::Error),
        Ok(ProtoPaymentFailureReason::FailureReasonIncorrectPaymentDetails) => {
            Some(LndPaymentFailureReason::IncorrectPaymentDetails)
        }
        Ok(ProtoPaymentFailureReason::FailureReasonInsufficientBalance) => {
            Some(LndPaymentFailureReason::InsufficientBalance)
        }
        Ok(ProtoPaymentFailureReason::FailureReasonCanceled) => {
            Some(LndPaymentFailureReason::Canceled)
        }
        Ok(ProtoPaymentFailureReason::FailureReasonNone) | Err(_) => None,
    };

    ObservedLndPayment {
        status,
        payment_hash: payment.payment_hash,
        payment_request: payment.payment_request,
        value_msat: payment.value_msat,
        failure_reason,
    }
}

fn non_empty(value: String) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value)
    }
}

fn parse_invoice(method: &'static str, inv: ProtoInvoice) -> Result<LndInvoice, LndError> {
    let encoded_bytes = lnd_grpc_rust::prost::Message::encoded_len(&inv);
    if inv.r_hash.len() != 32 {
        return Err(LndError::InvalidResponse {
            method,
            details: format!("expected 32-byte r_hash, got {} bytes", inv.r_hash.len()),
        });
    }
    let state = match ProtoInvoiceState::try_from(inv.state) {
        Ok(ProtoInvoiceState::Open) => LndInvoiceState::Open,
        Ok(ProtoInvoiceState::Accepted) => LndInvoiceState::Accepted,
        Ok(ProtoInvoiceState::Settled) => LndInvoiceState::Settled,
        Ok(ProtoInvoiceState::Canceled) => LndInvoiceState::Cancelled,
        Err(_) => {
            return Err(LndError::InvalidResponse {
                method,
                details: format!("unknown invoice state {}", inv.state),
            });
        }
    };
    if inv.value_msat < 0 {
        return Err(LndError::InvalidResponse {
            method,
            details: format!("negative value_msat {}", inv.value_msat),
        });
    }
    if inv.amt_paid_msat < 0 {
        return Err(LndError::InvalidResponse {
            method,
            details: format!("negative amt_paid_msat {}", inv.amt_paid_msat),
        });
    }

    let mut htlcs = Vec::with_capacity(inv.htlcs.len());
    for htlc in inv.htlcs {
        let amount_msat = i64::try_from(htlc.amt_msat).map_err(|_| LndError::InvalidResponse {
            method,
            details: format!("htlc amt_msat {} exceeds i64::MAX", htlc.amt_msat),
        })?;
        let expiry_height =
            u32::try_from(htlc.expiry_height).map_err(|_| LndError::InvalidResponse {
                method,
                details: format!("negative htlc expiry_height {}", htlc.expiry_height),
            })?;
        let htlc_state = match ProtoInvoiceHtlcState::try_from(htlc.state) {
            Ok(ProtoInvoiceHtlcState::Accepted) => LndHtlcState::Accepted,
            Ok(ProtoInvoiceHtlcState::Settled) => LndHtlcState::Settled,
            Ok(ProtoInvoiceHtlcState::Canceled) => LndHtlcState::Cancelled,
            Err(_) => {
                return Err(LndError::InvalidResponse {
                    method,
                    details: format!("unknown invoice HTLC state {}", htlc.state),
                });
            }
        };
        htlcs.push(LndInvoiceHtlc {
            chan_id: htlc.chan_id,
            htlc_index: htlc.htlc_index,
            amount_msat,
            expiry_height,
            accept_time_secs: htlc.accept_time,
            state: htlc_state,
        });
    }

    Ok(LndInvoice {
        payment_hash: hex::encode(&inv.r_hash),
        state,
        value_msat: inv.value_msat,
        amount_paid_msat: inv.amt_paid_msat,
        add_index: inv.add_index,
        payment_request: inv.payment_request,
        htlcs,
        encoded_bytes,
    })
}

fn parse_audit_invoice(inv: ProtoInvoice) -> Result<AuditLndInvoiceRaw, LndError> {
    if inv.r_hash.len() != 32 {
        return Err(LndError::InvalidResponse {
            method: "ListInvoices",
            details: format!("expected 32-byte r_hash, got {} bytes", inv.r_hash.len()),
        });
    }
    let state = match ProtoInvoiceState::try_from(inv.state) {
        Ok(ProtoInvoiceState::Open) => LndInvoiceState::Open,
        Ok(ProtoInvoiceState::Accepted) => LndInvoiceState::Accepted,
        Ok(ProtoInvoiceState::Settled) => LndInvoiceState::Settled,
        Ok(ProtoInvoiceState::Canceled) => LndInvoiceState::Cancelled,
        Err(_) => {
            return Err(LndError::InvalidResponse {
                method: "ListInvoices",
                details: format!("unknown invoice state {}", inv.state),
            });
        }
    };

    let mut settled_htlcs = Vec::new();
    if state == LndInvoiceState::Settled {
        for htlc in inv.htlcs {
            let htlc_state = ProtoInvoiceHtlcState::try_from(htlc.state).map_err(|_| {
                LndError::InvalidResponse {
                    method: "ListInvoices",
                    details: format!("unknown invoice HTLC state {}", htlc.state),
                }
            })?;
            if htlc_state != ProtoInvoiceHtlcState::Settled {
                continue;
            }
            let amount_msat =
                i64::try_from(htlc.amt_msat).map_err(|_| LndError::InvalidResponse {
                    method: "ListInvoices",
                    details: format!("htlc amt_msat {} exceeds i64::MAX", htlc.amt_msat),
                })?;
            settled_htlcs.push(AuditLndInvoiceHtlc {
                chan_id: htlc.chan_id,
                htlc_index: htlc.htlc_index,
                amount_msat,
            });
        }
    }

    Ok(AuditLndInvoiceRaw {
        payment_hash: hex::encode(&inv.r_hash),
        memo: inv.memo,
        state,
        settled_htlcs,
    })
}

fn parse_audit_payment(payment: ProtoPayment) -> Result<AuditLndPaymentRaw, LndError> {
    if !hex::is_lower_hex(&payment.payment_hash, 64) {
        return Err(LndError::InvalidResponse {
            method: "ListPayments",
            details: format!(
                "payment_hash is not 64 lower-case hex characters (len={})",
                payment.payment_hash.len()
            ),
        });
    }
    if payment.value_msat < 0 {
        return Err(LndError::InvalidResponse {
            method: "ListPayments",
            details: format!("negative value_msat {}", payment.value_msat),
        });
    }
    let status = match ProtoPaymentStatus::try_from(payment.status) {
        Ok(ProtoPaymentStatus::Initiated) => ObservedLndPaymentStatus::Initiated,
        Ok(ProtoPaymentStatus::InFlight) => ObservedLndPaymentStatus::InFlight,
        Ok(ProtoPaymentStatus::Succeeded) => ObservedLndPaymentStatus::Succeeded,
        Ok(ProtoPaymentStatus::Failed) => ObservedLndPaymentStatus::Failed,
        #[allow(deprecated)]
        Ok(ProtoPaymentStatus::Unknown) | Err(_) => ObservedLndPaymentStatus::Other,
    };
    let destination_pubkey = extract_payment_destination_pubkey(&payment.htlcs);

    Ok(AuditLndPaymentRaw {
        payment_hash: payment.payment_hash,
        status,
        value_msat: payment.value_msat,
        destination_pubkey,
    })
}

/// The public key a payment was sent to: the last hop of its succeeded attempts' routes, or of
/// its in-flight attempts' if none succeeded, or of its failed attempts' if none is in flight
/// (lnd reports a payment between two tries as in flight with only failed attempts).
///
/// `None` when the destination cannot be read from the routes: the payment has no attempt yet;
/// an attempt ends in a blinded hop, whose key is a blinded one that names no node; or the
/// attempts end at different keys.
fn extract_payment_destination_pubkey(htlcs: &[ProtoHtlcAttempt]) -> Option<String> {
    for target in [
        ProtoHtlcStatus::Succeeded,
        ProtoHtlcStatus::InFlight,
        ProtoHtlcStatus::Failed,
    ] {
        let mut last_hops = htlcs
            .iter()
            .filter(|attempt| ProtoHtlcStatus::try_from(attempt.status).ok() == Some(target))
            .filter_map(|attempt| attempt.route.as_ref().and_then(|r| r.hops.last()));
        let Some(first) = last_hops.next() else {
            continue;
        };
        let names_a_node = |hop: &ProtoHop| {
            !hop.pub_key.is_empty()
                && hop.encrypted_data.is_empty()
                && hop.blinding_point.is_empty()
        };
        if !names_a_node(first)
            || last_hops.any(|other| !names_a_node(other) || other.pub_key != first.pub_key)
        {
            return None;
        }
        return Some(first.pub_key.clone());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use lnd_grpc_rust::lnrpc::Route as ProtoRoute;

    /// The audit counts a payout for the wallet this function names, so a wrong key hides a
    /// payout and a guessed one charges it to the wrong wallet.
    #[test]
    fn payment_destination_is_read_only_when_the_routes_name_one_node() {
        let attempt = |status: ProtoHtlcStatus, last_hop: ProtoHop| ProtoHtlcAttempt {
            status: status as i32,
            route: Some(ProtoRoute {
                hops: vec![
                    ProtoHop {
                        pub_key: "first-hop".to_string(),
                        ..ProtoHop::default()
                    },
                    last_hop,
                ],
                ..ProtoRoute::default()
            }),
            ..ProtoHtlcAttempt::default()
        };
        let to = |pub_key: &str| ProtoHop {
            pub_key: pub_key.to_string(),
            ..ProtoHop::default()
        };
        let blinded = |pub_key: &str| ProtoHop {
            encrypted_data: vec![1],
            ..to(pub_key)
        };
        use ProtoHtlcStatus::{Failed, InFlight, Succeeded};

        let cases: Vec<(&str, Vec<ProtoHtlcAttempt>, Option<&str>)> = vec![
            ("no attempt yet", vec![], None),
            (
                "succeeded attempts decide, whatever failed ones tried",
                vec![
                    attempt(Failed, to("other")),
                    attempt(Succeeded, to("alice")),
                    attempt(Succeeded, to("alice")),
                ],
                Some("alice"),
            ),
            (
                "in flight before failed",
                vec![attempt(Failed, to("other")), attempt(InFlight, to("alice"))],
                Some("alice"),
            ),
            (
                "between two tries only failed attempts exist",
                vec![attempt(Failed, to("alice"))],
                Some("alice"),
            ),
            (
                "attempts ending at different keys",
                vec![
                    attempt(Succeeded, to("alice")),
                    attempt(Succeeded, to("bob")),
                ],
                None,
            ),
            (
                "a single blinded route names no node",
                vec![attempt(Succeeded, blinded("blinded-key"))],
                None,
            ),
            (
                "one blinded part among others",
                vec![
                    attempt(Succeeded, to("alice")),
                    attempt(Succeeded, blinded("alice")),
                ],
                None,
            ),
        ];
        for (name, htlcs, expected) in cases {
            assert_eq!(
                extract_payment_destination_pubkey(&htlcs).as_deref(),
                expected,
                "{name}"
            );
        }
    }
}
