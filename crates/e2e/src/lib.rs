pub mod ws_client;

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::future::Future;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use dunder::config::{
    ChannelConfig, Config, InvoiceConfig, LightningBoxConfig, LimitsConfig,
    LndConfig as DunderLndConfig, NodePolicyConfig, OnChainFeeConfig, PurchaseConfig,
    ReceiveConfig,
};
use dunder::payments::PaymentWorkerTimings;
use dunder::{App, AppError, AppHandle};
use futures_core::Stream;
use lnd_grpc_rust::lnrpc::channel_point::FundingTxid;
use lnd_grpc_rust::lnrpc::{
    AddressType, BakeMacaroonRequest, ChannelAcceptRequest, ChannelAcceptResponse,
    ConnectPeerRequest, GetInfoRequest, Hop, HtlcAttempt, Invoice, LightningAddress,
    ListChannelsRequest, ListUnspentRequest, MacaroonPermission, MppRecord, NewAddressRequest,
    OpenChannelRequest, PendingChannelsRequest, Route, SignMessageRequest, WalletBalanceRequest,
};
use lnd_grpc_rust::routerrpc::SendToRouteRequest;
use lnd_grpc_rust::{LndClient, LndClientError, LndNodeClients, LndNodeConfig};
use serde_json::{Value, json};
use spawn_lnd::{
    BITCOIND_P2P_PORT, BITCOIND_RPC_PORT, BitcoinCore, BitcoinRpcAuth, BitcoinRpcClient,
    ContainerRole, ContainerSpec, DEFAULT_BITCOIN_WALLET_NAME, DEFAULT_BITCOIND_IMAGE,
    DEFAULT_CHANNEL_CONFIRMATION_BLOCKS, DEFAULT_FUNDING_CONFIRMATION_BLOCKS,
    DEFAULT_GENERATE_ADDRESS, DockerClient, LABEL_CLUSTER, LND_ADMIN_MACAROON_PATH, LND_GRPC_PORT,
    LND_P2P_PORT, LND_TLS_CERT_PATH, LndDaemon, ManagedNetwork, NetworkSpec, NodeConfig,
    SpawnError, managed_container_labels,
};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

/// Single source of truth for Dunder's restricted lnd macaroon URI permissions.
const LND_MACAROON_PERMISSIONS_FILE: &str =
    include_str!("../../../deploy/lnd-macaroon-permissions.txt");

/// Additional restricted lnd macaroon URI permissions for the Lightning Box custodial inbox.
const LND_MACAROON_PERMISSIONS_CUSTODIAL_FILE: &str =
    include_str!("../../../deploy/lnd-macaroon-permissions-custodial.txt");

/// Read-only restricted lnd macaroon URI permissions for `dunder box audit`.
const LND_MACAROON_PERMISSIONS_AUDIT_FILE: &str =
    include_str!("../../../deploy/lnd-macaroon-permissions-audit.txt");

/// Parses one or more permission files (`deploy/lnd-macaroon-permissions*.txt`) into
/// `MacaroonPermission` entries.
///
/// Every non-blank, non-comment line must be a URI permission (`uri:/<package>.<Service>/<Method>`).
/// Entity/action pairs are intentionally rejected so permissions never silently widen.
fn parse_dunder_macaroon_permissions(
    files: &[(&str, &str)],
) -> Result<Vec<MacaroonPermission>, BoxError> {
    let mut permissions = Vec::new();
    let mut seen = BTreeSet::new();

    for &(file_name, raw) in files {
        let mut file_count = 0usize;
        for (index, raw_line) in raw.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((entity, action)) = line.split_once(':') else {
                return Err(format!(
                    "{file_name}:{}: expected `uri:/...`, got {line:?}",
                    index + 1
                )
                .into());
            };
            if entity != "uri"
                || !action.starts_with('/')
                || action.chars().any(char::is_whitespace)
                || action.len() < 4
            {
                return Err(format!(
                    "{file_name}:{}: expected `uri:/<service>/<method>`, got {line:?}",
                    index + 1
                )
                .into());
            }
            if !seen.insert(action.to_string()) {
                return Err(
                    format!("{file_name}:{}: duplicate permission {line:?}", index + 1).into(),
                );
            }
            permissions.push(MacaroonPermission {
                entity: entity.to_string(),
                action: action.to_string(),
            });
            file_count += 1;
        }
        if file_count == 0 {
            return Err(format!("{file_name} contains no permissions").into());
        }
    }

    Ok(permissions)
}

/// Public domain configured by [`write_dunder_config`] for e2e tests.
pub const TEST_DOMAIN: &str = "dunder.test";

/// Pinned LND Docker image used across all end-to-end tests.
pub const LND_IMAGE: &str = "lightninglabs/lnd:v0.21.8-beta";

/// Pinned Bitcoin Core Docker image used across all end-to-end tests.
pub const BITCOIND_IMAGE: &str = DEFAULT_BITCOIND_IMAGE;

/// Extra lnd CLI flags required by Dunder's default config (`zeroConf=true`, `taproot=true`).
pub const STORE_FINAL_HTLC_RESOLUTIONS_ARG: &str = "--store-final-htlc-resolutions";
pub const PROTOCOL_OPTION_SCID_ALIAS_ARG: &str = "--protocol.option-scid-alias";
pub const PROTOCOL_ZERO_CONF_ARG: &str = "--protocol.zero-conf";
pub const PROTOCOL_SIMPLE_TAPROOT_CHANS_ARG: &str = "--protocol.simple-taproot-chans";

/// Maximum wall-clock time allowed for spawning a regtest cluster before aborting and cleaning up.
pub const CLUSTER_SPAWN_TIMEOUT: Duration = Duration::from_secs(120);

/// Fast regtest-only lnd flags appended to every spawned test node unless already set.
///
/// `spawn-lnd` runs lnd with `--bitcoind.rpcpolling`, whose default block/tx polling intervals
/// are tens of seconds. Lowering those intervals, shortening graph/gossip batch delays, and
/// disabling the unused REST server and mainnet peer bootstrap only speeds up regtest startup
/// and block/edge discovery; it does not alter Lightning protocol behavior or any flag Dunder
/// validates.
const REGTEST_FAST_LND_ARGS: &[(&str, &str)] = &[
    (
        "--bitcoind.blockpollinginterval=",
        "--bitcoind.blockpollinginterval=100ms",
    ),
    (
        "--bitcoind.txpollinginterval=",
        "--bitcoind.txpollinginterval=100ms",
    ),
    (
        "--db.batch-commit-interval=",
        "--db.batch-commit-interval=50ms",
    ),
    ("--gossip.sub-batch-delay=", "--gossip.sub-batch-delay=50ms"),
    ("--norest", "--norest"),
    ("--nobootstrap", "--nobootstrap"),
    ("--trickledelay=", "--trickledelay=50"),
];

const GENERATED_SUBNET_ATTEMPTS: u32 = 64;
const FIRST_STATIC_IP_OFFSET: u32 = 10;
const CLUSTER_OP_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for one fixture operation as a whole (connecting peers, funding, opening a
/// channel), so a gRPC call that never answers fails the test with a message instead of
/// hanging it.
const FIXTURE_OP_TIMEOUT: Duration = Duration::from_secs(90);
/// Upper bound for connecting to Docker.
const DOCKER_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for making sure an image is present (a pull, on a machine without it).
const IMAGE_PULL_TIMEOUT: Duration = Duration::from_secs(600);
/// Upper bound for removing a cluster's containers and network.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(60);
/// Upper bound for the cleanup after a start-up or scenario that did not end normally. It is
/// longer than the 120 s the Docker client allows one request, so the request that creates a
/// container or network has been answered, or given up on by the client, before this limit
/// passes. (One create slot covers several requests in a row, so a slot can outlast it; and
/// a daemon that stalls for minutes can finish a create after the client gave up. Neither
/// can be ruled out from here: the leftover check that follows the tests is what catches it.)
const FAILURE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(150);
/// During that cleanup: how long to wait before removing and looking again (a Docker create
/// still under way, or a removal or listing that failed).
const CLEANUP_RETRY_INTERVAL: Duration = Duration::from_millis(250);
/// Upper bound for one scenario. The slowest file takes about a minute; a scenario that goes
/// on this long is stuck (an lnd call that never answers, say), and is stopped so that its
/// containers are still removed and the test fails with a message.
const SCENARIO_TIMEOUT: Duration = Duration::from_secs(300);
/// How long to wait for a stopped scenario's task to end before cleaning up regardless.
const SCENARIO_ABORT_WAIT: Duration = Duration::from_secs(5);
const CLUSTER_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Per-attempt timeout for startup readiness RPCs so a half-open connection during daemon
/// initialization (e.g. LND switching from WalletUnlocker to Lightning gRPC) never hangs.
const STARTUP_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
const SATOSHIS_PER_BTC: f64 = 100_000_000.0;
/// 102 regtest blocks yield 2 mature coinbase outputs (100 BTC, far above any test's funding)
/// while cutting ~32% off initial mining and every LND node's startup chain scan vs 150.
const INITIAL_MINING_BLOCKS: u64 = 102;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Fast payment-worker poll timings for e2e tests (keeps slow fallback at production default).
pub fn fast_payment_timings() -> PaymentWorkerTimings {
    PaymentWorkerTimings {
        fast_poll_interval: Duration::from_millis(100),
        ..PaymentWorkerTimings::default()
    }
}

/// Temporary directory for test artifacts (certs, macaroons, SQLite DBs) removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> std::io::Result<Self> {
        let suffix = dunder::random::random_hex::<8>()?;
        let path = std::env::temp_dir().join(format!("dunder-e2e-{prefix}-{suffix}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// A spawned LND node in a [`TestCluster`].
#[derive(Clone, Debug)]
pub struct TestNode {
    alias: String,
    daemon: LndDaemon,
}

impl TestNode {
    pub fn lnd(&self) -> &LndDaemon {
        &self.daemon
    }

    pub fn node_config(&self) -> LndNodeConfig {
        self.daemon.node_config()
    }

    pub fn public_key(&self) -> &str {
        &self.daemon.public_key
    }
}

/// Regtest Bitcoin Core + LND cluster built on `spawn-lnd`'s public Docker/RPC primitives with
/// concurrent node startup, per-attempt RPC timeouts (preventing hung readiness polls), reused
/// gRPC clients, fast parallel teardown, and a firm startup timeout that cleans up partial
/// containers on failure.
pub struct TestCluster {
    docker: DockerClient,
    cluster_id: String,
    _network: ManagedNetwork,
    bitcoinds: Vec<BitcoinCore>,
    nodes: HashMap<String, TestNode>,
    node_order: Vec<String>,
    clients: HashMap<String, LndClient>,
    shutdown: bool,
}

impl TestCluster {
    pub fn node(&self, alias: &str) -> Option<&TestNode> {
        self.nodes.get(alias)
    }

    fn node_configs(&self) -> Vec<LndNodeConfig> {
        self.node_order
            .iter()
            .filter_map(|alias| self.nodes.get(alias))
            .map(TestNode::node_config)
            .collect()
    }

    /// Connects fresh `lnd_grpc_rust` clients for all nodes in the cluster.
    pub async fn connect_nodes(&self) -> Result<LndNodeClients, SpawnError> {
        lnd_grpc_rust::connect_nodes(self.node_configs())
            .await
            .map_err(SpawnError::ConnectNodes)
    }

    fn client(&self, alias: &str) -> Result<LndClient, BoxError> {
        self.clients
            .get(alias)
            .cloned()
            .ok_or_else(|| format!("unknown node alias {alias:?}").into())
    }

    fn require_node(&self, alias: &str) -> Result<&TestNode, BoxError> {
        self.nodes
            .get(alias)
            .ok_or_else(|| format!("unknown node alias {alias:?}").into())
    }

    /// Connects `from_alias` to `to_alias` over the Docker bridge network.
    pub async fn connect_peer(&self, from_alias: &str, to_alias: &str) -> Result<(), BoxError> {
        let mut from_client = self.client(from_alias)?;
        let to = self.require_node(to_alias)?;
        let host = lnd_bridge_socket(to)?;
        bounded(
            &format!("connect_peer {from_alias}->{to_alias}"),
            connect_peer_client(&mut from_client, &to.daemon.public_key, &host),
        )
        .await
    }

    /// Connects multiple `(from_alias, to_alias)` peer pairs concurrently.
    pub async fn connect_peers(&self, pairs: &[(&str, &str)]) -> Result<(), BoxError> {
        let mut set = JoinSet::new();
        for &(from_alias, to_alias) in pairs {
            let mut from_client = self.client(from_alias)?;
            let to = self.require_node(to_alias)?;
            let pubkey = to.daemon.public_key.clone();
            let host = lnd_bridge_socket(to)?;
            let label = format!("{from_alias}->{to_alias}");
            set.spawn(async move {
                connect_peer_client(&mut from_client, &pubkey, &host)
                    .await
                    .map_err(|err| format!("connect_peer {label}: {err}"))
            });
        }
        bounded("connect_peers", async {
            while let Some(res) = set.join_next().await {
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => return Err(err.into()),
                    Err(err) => return Err(format!("connect_peers task failed: {err}").into()),
                }
            }
            Ok(())
        })
        .await
    }

    /// Batch-funds one or more LND nodes (duplicates produce distinct UTXOs in the same tx).
    pub async fn fund_nodes_with_amount<I, S>(
        &self,
        aliases: I,
        amount_btc: f64,
    ) -> Result<(), BoxError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        bounded(
            "fund_nodes_with_amount",
            self.fund_nodes_inner(aliases, amount_btc),
        )
        .await
    }

    async fn fund_nodes_inner<I, S>(&self, aliases: I, amount_btc: f64) -> Result<(), BoxError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        if !amount_btc.is_finite() || amount_btc <= 0.0 {
            return Err(format!("invalid funding amount {amount_btc} BTC").into());
        }
        let amount_sat = (amount_btc * SATOSHIS_PER_BTC).round() as i64;
        if amount_sat < 1 {
            return Err(format!("funding amount too small: {amount_btc} BTC").into());
        }

        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        for alias in aliases {
            let alias = alias.as_ref().to_string();
            let _ = self.require_node(&alias)?;
            let entry = counts.entry(alias.clone()).or_insert(0);
            if *entry == 0 {
                order.push(alias);
            }
            *entry += 1;
        }
        if order.is_empty() {
            return Ok(());
        }

        // Gather starting balances/UTXOs and fresh addresses concurrently per distinct node.
        struct PreparedFunding {
            alias: String,
            addresses: Vec<String>,
            required_balance_sat: i64,
            required_utxo_total_sat: i64,
        }

        let mut prep_set = JoinSet::new();
        for alias in order {
            let count = counts[&alias];
            let mut client = self.client(&alias)?;
            let expected_add = amount_sat
                .checked_mul(i64::try_from(count).unwrap_or(i64::MAX))
                .ok_or_else(|| format!("funding total overflow for {alias}"))?;
            prep_set.spawn(async move {
                let wb = client
                    .lightning()
                    .wallet_balance(WalletBalanceRequest {
                        account: String::new(),
                        min_confs: 1,
                    })
                    .await
                    .map_err(|e| format!("WalletBalance({alias}): {e}"))?
                    .into_inner();
                let utxos = client
                    .lightning()
                    .list_unspent(ListUnspentRequest {
                        min_confs: 1,
                        max_confs: i32::MAX,
                        account: String::new(),
                    })
                    .await
                    .map_err(|e| format!("ListUnspent({alias}): {e}"))?
                    .into_inner()
                    .utxos;
                let starting_utxo_total: i64 = utxos.iter().map(|u| u.amount_sat).sum();
                let mut addresses = Vec::with_capacity(count);
                for _ in 0..count {
                    let addr = client
                        .lightning()
                        .new_address(NewAddressRequest {
                            r#type: AddressType::WitnessPubkeyHash as i32,
                            account: String::new(),
                        })
                        .await
                        .map_err(|e| format!("NewAddress({alias}): {e}"))?
                        .into_inner()
                        .address;
                    addresses.push(addr);
                }
                Ok::<_, String>(PreparedFunding {
                    alias,
                    addresses,
                    required_balance_sat: wb.confirmed_balance + expected_add,
                    required_utxo_total_sat: starting_utxo_total + expected_add,
                })
            });
        }

        let mut prepared = Vec::with_capacity(counts.len());
        let mut amounts = HashMap::new();
        while let Some(res) = prep_set.join_next().await {
            let item = match res {
                Ok(Ok(item)) => item,
                Ok(Err(err)) => return Err(err.into()),
                Err(err) => return Err(format!("funding prep task failed: {err}").into()),
            };
            for addr in &item.addresses {
                amounts.insert(addr.clone(), amount_btc);
            }
            prepared.push(item);
        }

        let funder = &self.bitcoinds[0];
        funder.wallet_rpc.send_many(&amounts).await?;
        funder
            .rpc
            .generate_to_address(
                DEFAULT_FUNDING_CONFIRMATION_BLOCKS,
                DEFAULT_GENERATE_ADDRESS,
            )
            .await?;
        let target_height = funder.rpc.get_blockchain_info().await?.blocks;

        // Wait concurrently for all nodes to reach target_height and funded nodes to see UTXOs.
        let mut wait_set = JoinSet::new();
        for alias in &self.node_order {
            let mut client = self.client(alias)?;
            let alias = alias.clone();
            wait_set.spawn(async move {
                wait_node_synced_to_height(&mut client, &alias, target_height).await
            });
        }
        for item in prepared {
            let mut client = self.client(&item.alias)?;
            wait_set.spawn(async move {
                wait_node_funded(
                    &mut client,
                    &item.alias,
                    item.required_balance_sat,
                    item.required_utxo_total_sat,
                )
                .await
            });
        }

        while let Some(res) = wait_set.join_next().await {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return Err(err.into()),
                Err(err) => return Err(format!("funding wait task failed: {err}").into()),
            }
        }

        Ok(())
    }

    /// Opens a public channel from `from_alias` to `to_alias`, mines its confirmations, and
    /// waits until every node is synced and both sides report the channel active.
    pub async fn open_channel_with_amount(
        &self,
        from_alias: &str,
        to_alias: &str,
        local_funding_amount_sat: i64,
    ) -> Result<(), BoxError> {
        bounded(
            &format!("open_channel {from_alias}->{to_alias}"),
            self.open_channel_inner(from_alias, to_alias, local_funding_amount_sat),
        )
        .await
    }

    async fn open_channel_inner(
        &self,
        from_alias: &str,
        to_alias: &str,
        amount_sat: i64,
    ) -> Result<(), BoxError> {
        self.connect_peer(from_alias, to_alias).await?;
        let mut from_client = self.client(from_alias)?;
        let mut to_client = self.client(to_alias)?;
        let from_pub = self.require_node(from_alias)?.daemon.public_key.clone();
        let to_pub = self.require_node(to_alias)?.daemon.public_key.clone();
        let to_pub_bytes = dunder::hex::decode(&to_pub)?;

        let cp = from_client
            .lightning()
            .open_channel_sync(OpenChannelRequest {
                node_pubkey: to_pub_bytes,
                local_funding_amount: amount_sat,
                push_sat: 0,
                target_conf: 1,
                private: false,
                min_confs: 1,
                spend_unconfirmed: false,
                ..Default::default()
            })
            .await?
            .into_inner();
        let cp_str = format_channel_point(&cp)?;
        wait_pending_channel(&mut from_client, from_alias, &to_pub, &cp_str).await?;

        let bitcoind = &self.bitcoinds[0];
        bitcoind
            .rpc
            .generate_to_address(
                DEFAULT_CHANNEL_CONFIRMATION_BLOCKS,
                DEFAULT_GENERATE_ADDRESS,
            )
            .await?;
        let target_height = bitcoind.rpc.get_blockchain_info().await?.blocks;

        let mut wait_set = JoinSet::new();
        for alias in &self.node_order {
            let mut client = self.client(alias)?;
            let alias = alias.clone();
            wait_set.spawn(async move {
                wait_node_synced_to_height(&mut client, &alias, target_height).await
            });
        }
        let from_alias = from_alias.to_string();
        let to_alias = to_alias.to_string();
        let cp_for_to = cp_str.clone();
        wait_set.spawn(async move {
            wait_active_channel(&mut from_client, &from_alias, &to_pub, &cp_str).await
        });
        wait_set.spawn(async move {
            wait_active_channel(&mut to_client, &to_alias, &from_pub, &cp_for_to).await
        });

        while let Some(res) = wait_set.join_next().await {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return Err(err.into()),
                Err(err) => return Err(format!("open_channel wait task failed: {err}").into()),
            }
        }

        Ok(())
    }

    /// Bakes Dunder's restricted macaroon on `alias` from `deploy/lnd-macaroon-permissions.txt`,
    /// using the node's admin macaroon only for this `BakeMacaroon` call.
    ///
    /// Returns the hex-encoded binary macaroon returned by lnd. Because
    /// `allow_external_permissions` is `false`, lnd rejects any unknown URI in the file.
    pub async fn bake_dunder_macaroon_hex(&self, alias: &str) -> Result<String, BoxError> {
        self.bake_dunder_macaroon_hex_inner(alias, false).await
    }

    /// Bakes Dunder's restricted macaroon on `alias` combining both
    /// `deploy/lnd-macaroon-permissions.txt` and `deploy/lnd-macaroon-permissions-custodial.txt`.
    pub async fn bake_dunder_custodial_macaroon_hex(
        &self,
        alias: &str,
    ) -> Result<String, BoxError> {
        self.bake_dunder_macaroon_hex_inner(alias, true).await
    }

    /// Bakes a read-only audit macaroon on `alias` strictly from
    /// `deploy/lnd-macaroon-permissions-audit.txt`.
    pub async fn bake_dunder_audit_macaroon_hex(&self, alias: &str) -> Result<String, BoxError> {
        let permissions = parse_dunder_macaroon_permissions(&[(
            "deploy/lnd-macaroon-permissions-audit.txt",
            LND_MACAROON_PERMISSIONS_AUDIT_FILE,
        )])?;
        let mut client = self.client(alias)?;
        let resp = bounded(&format!("bake_dunder_audit_macaroon {alias}"), async move {
            let resp = client
                .lightning()
                .bake_macaroon(BakeMacaroonRequest {
                    permissions,
                    root_key_id: 0,
                    allow_external_permissions: false,
                })
                .await?;
            Ok(resp.into_inner())
        })
        .await?;
        if resp.macaroon.is_empty() {
            return Err(format!("BakeMacaroon({alias}) returned an empty audit macaroon").into());
        }
        Ok(resp.macaroon)
    }

    async fn bake_dunder_macaroon_hex_inner(
        &self,
        alias: &str,
        include_custodial: bool,
    ) -> Result<String, BoxError> {
        let mut files = vec![(
            "deploy/lnd-macaroon-permissions.txt",
            LND_MACAROON_PERMISSIONS_FILE,
        )];
        if include_custodial {
            files.push((
                "deploy/lnd-macaroon-permissions-custodial.txt",
                LND_MACAROON_PERMISSIONS_CUSTODIAL_FILE,
            ));
        }
        let permissions = parse_dunder_macaroon_permissions(&files)?;
        let mut client = self.client(alias)?;
        let resp = bounded(&format!("bake_dunder_macaroon {alias}"), async move {
            let resp = client
                .lightning()
                .bake_macaroon(BakeMacaroonRequest {
                    permissions,
                    root_key_id: 0,
                    allow_external_permissions: false,
                })
                .await?;
            Ok(resp.into_inner())
        })
        .await?;
        if resp.macaroon.is_empty() {
            return Err(format!("BakeMacaroon({alias}) returned an empty macaroon").into());
        }
        Ok(resp.macaroon)
    }

    /// Connects an `LndClient` to `alias` authenticated with a freshly baked restricted
    /// Dunder macaroon (from `deploy/lnd-macaroon-permissions.txt`).
    pub async fn connect_with_dunder_macaroon(&self, alias: &str) -> Result<LndClient, BoxError> {
        let node = self.require_node(alias)?;
        let macaroon_hex = self.bake_dunder_macaroon_hex(alias).await?;
        let cert_hex = node.lnd().cert_hex.clone();
        let rpc_socket = node.lnd().rpc_socket.clone();
        bounded(
            &format!("connect_with_dunder_macaroon {alias}"),
            async move {
                lnd_grpc_rust::connect(cert_hex, macaroon_hex, rpc_socket)
                    .await
                    .map_err(|err| format!("connect restricted client for {alias}: {err}").into())
            },
        )
        .await
    }

    /// Stops and removes all containers in parallel and deletes the cluster network.
    pub async fn shutdown(&mut self) -> Result<(), BoxError> {
        if self.shutdown {
            return Ok(());
        }
        cleanup_cluster_fast(&self.docker, &self.cluster_id).await?;
        self.shutdown = true;
        Ok(())
    }
}

impl Drop for TestCluster {
    fn drop(&mut self) {
        if !self.shutdown {
            eprintln!(
                "dunder-e2e cluster {} dropped without shutdown(); containers may remain",
                self.cluster_id
            );
        }
    }
}

/// Runs one fixture operation under [`FIXTURE_OP_TIMEOUT`].
///
/// The operation is boxed: these futures hold several gRPC call futures of about 10 KB each,
/// and kept inline they would sit in the stack frames of every scenario that awaits them.
async fn bounded<T, F>(what: &str, op: F) -> Result<T, BoxError>
where
    F: Future<Output = Result<T, BoxError>>,
{
    match tokio::time::timeout(FIXTURE_OP_TIMEOUT, Box::pin(op)).await {
        Ok(result) => result,
        Err(_) => Err(format!("{what} did not finish within {FIXTURE_OP_TIMEOUT:?}").into()),
    }
}

fn lnd_bridge_socket(node: &TestNode) -> Result<String, BoxError> {
    let ip = node
        .daemon
        .container
        .ip_address
        .as_deref()
        .ok_or_else(|| format!("LND node {} did not expose a bridge IP", node.alias))?;
    Ok(format!("{ip}:{LND_P2P_PORT}"))
}

async fn connect_peer_client(
    client: &mut LndClient,
    pubkey: &str,
    host: &str,
) -> Result<(), BoxError> {
    let deadline = Instant::now() + CLUSTER_OP_TIMEOUT;
    loop {
        match client
            .lightning()
            .connect_peer(ConnectPeerRequest {
                addr: Some(LightningAddress {
                    pubkey: pubkey.to_string(),
                    host: host.to_string(),
                }),
                perm: false,
                timeout: 10,
            })
            .await
        {
            Ok(_) => return Ok(()),
            Err(err) => {
                let msg = err.to_string();
                if msg.contains("already connected") {
                    return Ok(());
                }
                if msg.contains("server is still in the process of starting")
                    && Instant::now() < deadline
                {
                    tokio::time::sleep(CLUSTER_POLL_INTERVAL).await;
                    continue;
                }
                return Err(err.into());
            }
        }
    }
}

fn format_channel_point(cp: &lnd_grpc_rust::lnrpc::ChannelPoint) -> Result<String, BoxError> {
    let txid = match cp.funding_txid.as_ref() {
        Some(FundingTxid::FundingTxidBytes(bytes)) => {
            let mut rev = bytes.clone();
            rev.reverse();
            dunder::hex::encode(&rev)
        }
        Some(FundingTxid::FundingTxidStr(s)) => s.clone(),
        None => return Err("OpenChannelSync response missing funding txid".into()),
    };
    Ok(format!("{txid}:{}", cp.output_index))
}

async fn wait_node_synced_to_height(
    client: &mut LndClient,
    alias: &str,
    target_height: u64,
) -> Result<(), String> {
    let deadline = Instant::now() + CLUSTER_OP_TIMEOUT;
    let mut last_state = String::new();
    while Instant::now() < deadline {
        match tokio::time::timeout(
            STARTUP_ATTEMPT_TIMEOUT,
            client.lightning().get_info(GetInfoRequest {}),
        )
        .await
        {
            Ok(Ok(resp)) => {
                let info = resp.into_inner();
                if info.synced_to_chain && u64::from(info.block_height) >= target_height {
                    return Ok(());
                }
                last_state = format!(
                    "synced_to_chain={} block_height={} (need >= {target_height})",
                    info.synced_to_chain, info.block_height
                );
            }
            Ok(Err(err)) => last_state = err.to_string(),
            Err(_) => last_state = "GetInfo attempt timed out".to_string(),
        }
        tokio::time::sleep(CLUSTER_POLL_INTERVAL).await;
    }
    Err(format!(
        "timed out waiting for LND node {alias} to sync to height {target_height}: {last_state}"
    ))
}

async fn wait_node_funded(
    client: &mut LndClient,
    alias: &str,
    required_balance_sat: i64,
    required_utxo_total_sat: i64,
) -> Result<(), String> {
    let deadline = Instant::now() + CLUSTER_OP_TIMEOUT;
    let mut last_state = String::new();
    while Instant::now() < deadline {
        let balance = client
            .lightning()
            .wallet_balance(WalletBalanceRequest {
                account: String::new(),
                min_confs: 1,
            })
            .await;
        let utxos = client
            .lightning()
            .list_unspent(ListUnspentRequest {
                min_confs: 1,
                max_confs: i32::MAX,
                account: String::new(),
            })
            .await;
        match (balance, utxos) {
            (Ok(wb), Ok(utxos)) => {
                let confirmed = wb.into_inner().confirmed_balance;
                let utxo_total: i64 = utxos.into_inner().utxos.iter().map(|u| u.amount_sat).sum();
                if confirmed >= required_balance_sat && utxo_total >= required_utxo_total_sat {
                    return Ok(());
                }
                last_state = format!(
                    "confirmed={confirmed} (need {required_balance_sat}), utxo_total={utxo_total} (need {required_utxo_total_sat})"
                );
            }
            (Err(e), _) | (_, Err(e)) => last_state = e.to_string(),
        }
        tokio::time::sleep(CLUSTER_POLL_INTERVAL).await;
    }
    Err(format!(
        "timed out waiting for LND node {alias} funding: {last_state}"
    ))
}

async fn wait_pending_channel(
    client: &mut LndClient,
    alias: &str,
    remote_pubkey: &str,
    channel_point: &str,
) -> Result<(), BoxError> {
    let deadline = Instant::now() + CLUSTER_OP_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(resp) = client
            .lightning()
            .pending_channels(PendingChannelsRequest {
                include_raw_tx: false,
            })
            .await
        {
            let found = resp
                .into_inner()
                .pending_open_channels
                .iter()
                .any(|pending| {
                    pending.channel.as_ref().is_some_and(|ch| {
                        ch.remote_node_pub == remote_pubkey && ch.channel_point == channel_point
                    })
                });
            if found {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Err(format!("timed out waiting for pending channel {channel_point} on {alias}").into())
}

async fn wait_active_channel(
    client: &mut LndClient,
    alias: &str,
    remote_pubkey: &str,
    channel_point: &str,
) -> Result<(), String> {
    let peer = dunder::hex::decode(remote_pubkey).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + CLUSTER_OP_TIMEOUT;
    let mut last_state = String::new();
    while Instant::now() < deadline {
        match client
            .lightning()
            .list_channels(ListChannelsRequest {
                active_only: false,
                inactive_only: false,
                public_only: false,
                private_only: false,
                peer: peer.clone(),
                peer_alias_lookup: false,
            })
            .await
        {
            Ok(resp) => {
                let channels = resp.into_inner().channels;
                if channels
                    .iter()
                    .any(|ch| ch.channel_point == channel_point && ch.active)
                {
                    return Ok(());
                }
                last_state = format!("{} channel(s) with peer, none active yet", channels.len());
            }
            Err(err) => last_state = err.to_string(),
        }
        tokio::time::sleep(CLUSTER_POLL_INTERVAL).await;
    }
    Err(format!(
        "timed out waiting for active channel {channel_point} on {alias}: {last_state}"
    ))
}

fn with_fast_regtest_args(mut node: NodeConfig) -> NodeConfig {
    for &(prefix, flag) in REGTEST_FAST_LND_ARGS {
        if !node.lnd_args.iter().any(|arg| arg.starts_with(prefix)) {
            node.lnd_args.push(flag.to_string());
        }
    }
    node
}

fn fnv1a_u32(input: &str, attempt: u32) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in input
        .as_bytes()
        .iter()
        .copied()
        .chain(attempt.to_le_bytes())
    {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn generated_cluster_subnet(cluster_id: &str, attempt: u32) -> String {
    let slot = fnv1a_u32(cluster_id, attempt) % (64 * 16);
    let second_octet = 64 + slot / 16;
    let third_octet = (slot % 16) * 16;
    format!("10.{second_octet}.{third_octet}.0/20")
}

fn parse_subnet_network(cidr: &str) -> Result<u32, BoxError> {
    let (addr_str, prefix_str) = cidr
        .split_once('/')
        .ok_or_else(|| format!("missing CIDR prefix in {cidr:?}"))?;
    let addr: Ipv4Addr = addr_str.parse()?;
    let prefix: u8 = prefix_str.parse()?;
    if prefix > 30 {
        return Err(format!("subnet prefix {prefix} too narrow for cluster").into());
    }
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    Ok(u32::from(addr) & mask)
}

fn static_ip(network_base: u32, offset: u32) -> String {
    Ipv4Addr::from(network_base + offset).to_string()
}

/// Counts the Docker "create" requests that are under way, so cleanup can wait for them.
///
/// A create request whose caller is cancelled (the start-up time limit, a failed sibling
/// task) can still complete in Docker afterwards and leave a container or network behind
/// that a removal done in the meantime did not see. So each create runs in a task of its
/// own, which is not cancelled with its caller, and holds a slot here until Docker has
/// answered. Cleanup closes the gate, after which no create can start, and goes on removing
/// what belongs to the cluster until every slot is free and nothing is left.
#[derive(Default)]
struct CreateGate {
    state: Mutex<CreateGateState>,
}

#[derive(Default)]
struct CreateGateState {
    closed: bool,
    in_flight: usize,
}

struct CreateSlot(Arc<CreateGate>);

impl CreateGate {
    fn lock(&self) -> std::sync::MutexGuard<'_, CreateGateState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn begin(self: &Arc<Self>) -> Result<CreateSlot, BoxError> {
        let mut state = self.lock();
        if state.closed {
            return Err("the cluster is being removed; no Docker create may start".into());
        }
        state.in_flight += 1;
        Ok(CreateSlot(Arc::clone(self)))
    }

    fn close(&self) {
        self.lock().closed = true;
    }

    fn in_flight(&self) -> usize {
        self.lock().in_flight
    }
}

impl Drop for CreateSlot {
    fn drop(&mut self) {
        self.0.lock().in_flight -= 1;
    }
}

/// Runs one Docker create request to its end, whatever happens to the caller (see
/// [`CreateGate`]). An outer error means the create did not run to an answer: the gate was
/// closed and nothing was sent, or the create's task failed part-way, in which case whatever
/// it made is found by the cluster's label at cleanup.
async fn gated_create<Fut>(gate: &Arc<CreateGate>, create: Fut) -> Result<Fut::Output, BoxError>
where
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    let slot = gate.begin()?;
    let task = tokio::spawn(async move {
        let _slot = slot;
        create.await
    });
    task.await
        .map_err(|err| format!("Docker create task failed: {err}").into())
}

async fn create_cluster_network(
    docker: &DockerClient,
    gate: &Arc<CreateGate>,
    cluster_id: &str,
) -> Result<ManagedNetwork, BoxError> {
    let mut last_err = None;
    for attempt in 0..GENERATED_SUBNET_ATTEMPTS {
        let subnet = generated_cluster_subnet(cluster_id, attempt);
        let spec = NetworkSpec::new(cluster_id).subnet(subnet);
        let create_docker = docker.clone();
        let created = gated_create(
            gate,
            async move { create_docker.create_network(spec).await },
        )
        .await?;
        match created {
            Ok(net) => return Ok(net),
            Err(err) if format!("{err:?}").to_ascii_lowercase().contains("overlap") => {
                last_err = Some(err);
            }
            Err(err) => return Err(err.into()),
        }
    }
    match last_err {
        Some(err) => Err(err.into()),
        None => Err("failed to allocate cluster subnet".into()),
    }
}

/// Spawns a regtest Bitcoin Core container without unused Neutrino/coinstats indexes
/// (`-blockfilterindex`, `-coinstatsindex`) and bounds each readiness RPC attempt.
async fn spawn_regtest_bitcoind(
    docker: &DockerClient,
    gate: &Arc<CreateGate>,
    cluster_id: &str,
    network_name: &str,
    ipv4_address: &str,
) -> Result<BitcoinCore, BoxError> {
    let auth = BitcoinRpcAuth::random();
    let name = format!("spawn-lnd-{cluster_id}-bitcoind-0");
    let labels = managed_container_labels(cluster_id, ContainerRole::Bitcoind, None);
    let cmd = vec![
        "-regtest".to_string(),
        "-printtoconsole".to_string(),
        "-rpcbind=0.0.0.0".to_string(),
        "-rpcallowip=0.0.0.0/0".to_string(),
        "-fallbackfee=0.00001".to_string(),
        "-server".to_string(),
        "-txindex".to_string(),
        format!("-rpcuser={}", auth.user),
        format!("-rpcpassword={}", auth.password),
    ];
    let spec = ContainerSpec::new(name, BITCOIND_IMAGE)
        .cmd(cmd)
        .labels(labels)
        .expose_ports([BITCOIND_RPC_PORT, BITCOIND_P2P_PORT])
        .network(network_name)
        .ipv4_address(ipv4_address);
    let create_docker = docker.clone();
    let container = gated_create(
        gate,
        async move { create_docker.create_and_start(spec).await },
    )
    .await??;
    let rpc_port = container
        .host_port(BITCOIND_RPC_PORT)
        .ok_or("bitcoind container missing published RPC port")?;
    let p2p_port = container
        .host_port(BITCOIND_P2P_PORT)
        .ok_or("bitcoind container missing published P2P port")?;
    let rpc = BitcoinRpcClient::new("127.0.0.1", rpc_port, &auth.user, &auth.password);
    let wallet_rpc = rpc.wallet(DEFAULT_BITCOIN_WALLET_NAME);

    let deadline = Instant::now() + CLUSTER_OP_TIMEOUT;
    loop {
        let last_err =
            match tokio::time::timeout(STARTUP_ATTEMPT_TIMEOUT, rpc.get_blockchain_info()).await {
                Ok(Ok(_)) => break,
                Ok(Err(err)) => err.to_string(),
                Err(_) => "bitcoind getblockchaininfo attempt timed out".to_string(),
            };
        if Instant::now() >= deadline {
            let logs = docker.container_logs(&container.id).await.ok();
            return Err(format!(
                "bitcoind container {} did not become ready: {last_err}; logs: {logs:?}",
                container.id
            )
            .into());
        }
        tokio::time::sleep(CLUSTER_POLL_INTERVAL).await;
    }

    Ok(BitcoinCore {
        rpc_socket: format!("127.0.0.1:{rpc_port}"),
        p2p_socket: format!("127.0.0.1:{p2p_port}"),
        container,
        auth,
        rpc,
        wallet_rpc,
    })
}

struct LndNodeSpawnSpec {
    gate: Arc<CreateGate>,
    cluster_id: String,
    network_name: String,
    ipv4_address: String,
    node_index: usize,
    node_cfg: NodeConfig,
    target_height: u64,
}

/// Spawns one LND node (`--noseedbackup` auto-initializes the wallet) and waits for chain
/// sync with per-attempt timeouts on every Docker/gRPC call so a half-open connection during
/// startup cannot wedge the test indefinitely.
async fn spawn_regtest_lnd_node(
    docker: &DockerClient,
    bitcoind: &BitcoinCore,
    spawn_spec: LndNodeSpawnSpec,
) -> Result<(TestNode, LndClient), String> {
    let LndNodeSpawnSpec {
        gate,
        cluster_id,
        network_name,
        ipv4_address,
        node_index,
        node_cfg,
        target_height,
    } = spawn_spec;
    let bitcoind_ip = bitcoind
        .container
        .ip_address
        .as_deref()
        .ok_or_else(|| "bitcoind missing bridge IP".to_string())?;
    let node_cfg = with_fast_regtest_args(node_cfg);
    let alias = node_cfg.alias.clone();
    let name = format!("spawn-lnd-{cluster_id}-lnd-{node_index}-{alias}");
    let labels = managed_container_labels(&cluster_id, ContainerRole::Lnd, Some(&alias));

    let mut args = vec![
        "--bitcoin.regtest".to_string(),
        "--bitcoin.node=bitcoind".to_string(),
        "--bitcoind.rpcpolling".to_string(),
        format!("--bitcoind.rpchost={bitcoind_ip}:{BITCOIND_RPC_PORT}"),
        format!("--bitcoind.rpcuser={}", bitcoind.auth.user),
        format!("--bitcoind.rpcpass={}", bitcoind.auth.password),
        "--accept-keysend".to_string(),
        "--allow-circular-route".to_string(),
        "--debuglevel=info".to_string(),
        "--noseedbackup".to_string(),
        "--listen=0.0.0.0:9735".to_string(),
        "--rpclisten=0.0.0.0:10009".to_string(),
    ];
    args.extend(node_cfg.lnd_args);

    let spec = ContainerSpec::new(name, LND_IMAGE)
        .cmd(args)
        .labels(labels)
        .expose_ports([LND_GRPC_PORT, LND_P2P_PORT])
        .network(network_name)
        .ipv4_address(ipv4_address);
    let create_docker = docker.clone();
    let container = gated_create(
        &gate,
        async move { create_docker.create_and_start(spec).await },
    )
    .await
    .map_err(|err| format!("create/start LND {alias}: {err}"))?
    .map_err(|err| format!("create/start LND {alias}: {err}"))?;
    let container_id = container.id.clone();

    let rpc_port = container
        .host_port(LND_GRPC_PORT)
        .ok_or_else(|| format!("LND {alias} missing published gRPC port"))?;
    let p2p_port = container
        .host_port(LND_P2P_PORT)
        .ok_or_else(|| format!("LND {alias} missing published P2P port"))?;
    let rpc_socket = format!("127.0.0.1:{rpc_port}");
    let p2p_socket = format!("127.0.0.1:{p2p_port}");

    let deadline = Instant::now() + Duration::from_secs(90);

    // 1. With `--noseedbackup`, LND auto-initializes its wallet without serving WalletUnlocker
    //    and writes `tls.cert` before `admin.macaroon`. Poll for `admin.macaroon` first, then
    //    read `tls.cert` once.
    let macaroon_bytes = loop {
        match tokio::time::timeout(
            STARTUP_ATTEMPT_TIMEOUT,
            docker.copy_file_from_container(&container_id, LND_ADMIN_MACAROON_PATH),
        )
        .await
        {
            Ok(Ok(bytes)) if !bytes.is_empty() => break bytes,
            _ if Instant::now() < deadline => tokio::time::sleep(CLUSTER_POLL_INTERVAL).await,
            _ => {
                let logs = docker.container_logs(&container_id).await.ok();
                return Err(format!(
                    "LND {alias} did not write {LND_ADMIN_MACAROON_PATH}; logs: {logs:?}"
                ));
            }
        }
    };
    let macaroon_hex = dunder::hex::encode(&macaroon_bytes);

    let cert_bytes = loop {
        match tokio::time::timeout(
            STARTUP_ATTEMPT_TIMEOUT,
            docker.copy_file_from_container(&container_id, LND_TLS_CERT_PATH),
        )
        .await
        {
            Ok(Ok(bytes)) if !bytes.is_empty() => break bytes,
            _ if Instant::now() < deadline => tokio::time::sleep(CLUSTER_POLL_INTERVAL).await,
            _ => {
                let logs = docker.container_logs(&container_id).await.ok();
                return Err(format!(
                    "LND {alias} did not write {LND_TLS_CERT_PATH}; logs: {logs:?}"
                ));
            }
        }
    };
    let cert_hex = dunder::hex::encode(&cert_bytes);

    // 2. Connect authenticated Lightning client once and poll GetInfo until synced.
    let mut cached_client: Option<LndClient> = None;
    let (client, public_key) = loop {
        let mut client = match cached_client.take() {
            Some(c) => c,
            None => {
                let connect_res = tokio::time::timeout(
                    STARTUP_ATTEMPT_TIMEOUT,
                    lnd_grpc_rust::connect(
                        cert_hex.clone(),
                        macaroon_hex.clone(),
                        rpc_socket.clone(),
                    ),
                )
                .await
                .map(|r| r.map_err(|e| e.to_string()));
                match connect_res {
                    Ok(Ok(c)) => c,
                    Ok(Err(err_msg)) => {
                        if Instant::now() >= deadline {
                            let logs = docker.container_logs(&container_id).await.ok();
                            return Err(format!(
                                "LND {alias} connect failed: {err_msg}; logs: {logs:?}"
                            ));
                        }
                        tokio::time::sleep(CLUSTER_POLL_INTERVAL).await;
                        continue;
                    }
                    Err(_) => {
                        if Instant::now() >= deadline {
                            let logs = docker.container_logs(&container_id).await.ok();
                            return Err(format!(
                                "LND {alias} connect attempt timed out; logs: {logs:?}"
                            ));
                        }
                        tokio::time::sleep(CLUSTER_POLL_INTERVAL).await;
                        continue;
                    }
                }
            }
        };

        let last_sync_err = match tokio::time::timeout(
            STARTUP_ATTEMPT_TIMEOUT,
            client.lightning().get_info(GetInfoRequest {}),
        )
        .await
        {
            Ok(Ok(resp)) => {
                let info = resp.into_inner();
                if info.synced_to_chain && u64::from(info.block_height) >= target_height {
                    break (client, info.identity_pubkey);
                }
                cached_client = Some(client);
                format!(
                    "synced_to_chain={} block_height={} (need >= {target_height})",
                    info.synced_to_chain, info.block_height
                )
            }
            Ok(Err(err)) => format!("GetInfo: {err}"),
            Err(_) => "GetInfo attempt timed out".to_string(),
        };
        if Instant::now() >= deadline {
            let logs = docker.container_logs(&container_id).await.ok();
            return Err(format!(
                "LND {alias} did not sync to chain: {last_sync_err}; logs: {logs:?}"
            ));
        }
        tokio::time::sleep(CLUSTER_POLL_INTERVAL).await;
    };

    let daemon = LndDaemon {
        alias: alias.clone(),
        container,
        cert_hex,
        macaroon_hex,
        rpc_socket,
        p2p_socket,
        public_key,
    };
    Ok((TestNode { alias, daemon }, client))
}

/// Stops and removes all containers in `cluster_id` concurrently, then removes the network.
async fn remove_cluster_once(docker: &DockerClient, cluster_id: &str) -> Result<(), BoxError> {
    let container_ids = docker.cluster_container_ids(cluster_id).await?;
    let mut set = JoinSet::new();
    for id in container_ids {
        let docker_clone = docker.clone();
        set.spawn(async move { docker_clone.rollback_containers([id]).await });
    }
    let mut first_err = None;
    while let Some(res) = set.join_next().await {
        match res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                if first_err.is_none() {
                    first_err = Some(err.to_string());
                }
            }
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err.to_string());
                }
            }
        }
    }
    docker.cleanup_cluster(cluster_id).await?;
    if let Some(err) = first_err {
        return Err(format!("cluster {cluster_id} container cleanup error: {err}").into());
    }
    Ok(())
}

/// Removes a cluster's containers and network, within [`CLEANUP_TIMEOUT`].
async fn cleanup_cluster_fast(docker: &DockerClient, cluster_id: &str) -> Result<(), BoxError> {
    match tokio::time::timeout(
        CLEANUP_TIMEOUT,
        Box::pin(remove_cluster_once(docker, cluster_id)),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(format!(
            "cleanup of cluster {cluster_id} did not finish within {CLEANUP_TIMEOUT:?}"
        )
        .into()),
    }
}

/// Cleanup after a start-up or scenario that did not end normally.
///
/// Closes the create gate, then removes whatever belongs to the cluster, again and again,
/// until two things hold: every Docker create request that was under way has been answered
/// (only then is everything the cluster made visible), and a removal begun after that has
/// left nothing with the cluster's label. What is already there is removed at once and does
/// not wait for a slow create. A removal or a listing that fails is tried again. All of this
/// ends at [`FAILURE_CLEANUP_TIMEOUT`] with an error that says what is left to remove by hand.
async fn cleanup_after_failure(
    docker: &DockerClient,
    gate: &CreateGate,
    cluster_id: &str,
) -> Result<(), BoxError> {
    gate.close();
    let mut last_problem = String::new();
    let cleanup = async {
        loop {
            // Read before the removal: only a removal begun with no create under way has
            // seen everything.
            let in_flight = gate.in_flight();
            let removal = remove_cluster_and_verify(docker, cluster_id).await;
            match (in_flight, removal) {
                (0, Ok(())) => return,
                (0, Err(err)) => last_problem = err.to_string(),
                (n, _) => last_problem = format!("{n} Docker create request(s) still under way"),
            }
            tokio::time::sleep(CLEANUP_RETRY_INTERVAL).await;
        }
    };
    let outcome = tokio::time::timeout(FAILURE_CLEANUP_TIMEOUT, Box::pin(cleanup)).await;
    match outcome {
        Ok(()) => Ok(()),
        Err(_) => Err(format!(
            "cleanup of cluster {cluster_id} did not finish within {FAILURE_CLEANUP_TIMEOUT:?}: \
             {last_problem}; remove what is left with `docker rm -f` and `docker network rm` \
             on the output of `docker ps -aq` / `docker network ls -q` with \
             `--filter label={LABEL_CLUSTER}={cluster_id}`"
        )
        .into()),
    }
}

/// Removes the cluster, then fails if a container or network with its label is still there.
async fn remove_cluster_and_verify(
    docker: &DockerClient,
    cluster_id: &str,
) -> Result<(), BoxError> {
    remove_cluster_once(docker, cluster_id).await?;
    let containers = docker.cluster_container_ids(cluster_id).await?;
    let networks = docker.cluster_network_ids(cluster_id).await?;
    if containers.is_empty() && networks.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} container(s) and {} network(s) of cluster {cluster_id} are still present",
        containers.len(),
        networks.len()
    )
    .into())
}

/// What one start-up task of [`spawn_cluster_inner`] finished.
enum Started {
    InitialBlocksMined,
    Node(Box<(TestNode, LndClient)>),
}

/// Label for the initial mining in the list of start-up work still pending.
const INITIAL_MINING_LABEL: &str = "(initial mining)";

/// Mines the first blocks (height 0 -> [`INITIAL_MINING_BLOCKS`]).
async fn mine_initial_blocks(bitcoind: &BitcoinCore) -> Result<(), BoxError> {
    bitcoind
        .rpc
        .ensure_wallet(DEFAULT_BITCOIN_WALLET_NAME)
        .await?;
    let mining_addr = bitcoind.wallet_rpc.get_new_address().await?;
    bitcoind
        .rpc
        .generate_to_address(INITIAL_MINING_BLOCKS, &mining_addr)
        .await?;
    let height = bitcoind.rpc.get_blockchain_info().await?.blocks;
    if height < INITIAL_MINING_BLOCKS {
        return Err(
            format!("bitcoind height {height} below expected {INITIAL_MINING_BLOCKS}").into(),
        );
    }
    Ok(())
}

async fn spawn_cluster_inner(
    docker: DockerClient,
    cluster_id: String,
    nodes: Vec<NodeConfig>,
    status: Arc<Mutex<(String, BTreeSet<String>)>>,
    gate: Arc<CreateGate>,
) -> Result<TestCluster, BoxError> {
    let set_phase = |phase: &str| {
        let mut guard = status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.0 = phase.to_string();
    };

    set_phase("creating Docker network");
    let network = create_cluster_network(&docker, &gate, &cluster_id).await?;
    let network_base = parse_subnet_network(&network.subnet)?;

    set_phase("spawning bitcoind");
    let bitcoind_ip = static_ip(network_base, FIRST_STATIC_IP_OFFSET);
    let bitcoind =
        spawn_regtest_bitcoind(&docker, &gate, &cluster_id, &network.name, &bitcoind_ip).await?;

    let target_height = INITIAL_MINING_BLOCKS;

    let node_order: Vec<String> = nodes.iter().map(|n| n.alias.clone()).collect();
    {
        let mut guard = status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.0 = "mining initial blocks and spawning lnd nodes".to_string();
        guard.1 = node_order.iter().cloned().collect();
        guard.1.insert(INITIAL_MINING_LABEL.to_string());
    }

    // Overlap initial mining (height 0 -> INITIAL_MINING_BLOCKS) with LND container creation
    // and auto-wallet initialization: bitcoind is already answering RPC, and each LND node
    // waits until `block_height >= INITIAL_MINING_BLOCKS` before reporting ready. The mining
    // runs in the same task set as the nodes, so its failure is reported at once and not
    // after the nodes have waited in vain for the height, and nothing outlives this function.
    let mut spawn_set = JoinSet::new();
    {
        let mine_bitcoind = bitcoind.clone();
        let status_clone = Arc::clone(&status);
        spawn_set.spawn(async move {
            mine_initial_blocks(&mine_bitcoind)
                .await
                .map_err(|err| format!("initial mining failed: {err}"))?;
            let mut guard = status_clone
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.1.remove(INITIAL_MINING_LABEL);
            Ok::<_, String>(Started::InitialBlocksMined)
        });
    }

    // Spawn all LND nodes concurrently with per-attempt RPC timeouts.
    for (node_index, node_cfg) in nodes.into_iter().enumerate() {
        let alias = node_cfg.alias.clone();
        let lnd_ip = static_ip(network_base, FIRST_STATIC_IP_OFFSET + 1 + node_index as u32);
        let docker_clone = docker.clone();
        let bitcoind_clone = bitcoind.clone();
        let cluster_id_clone = cluster_id.clone();
        let network_name = network.name.clone();
        let status_clone = Arc::clone(&status);
        let gate_clone = Arc::clone(&gate);

        spawn_set.spawn(async move {
            let (node, client) = spawn_regtest_lnd_node(
                &docker_clone,
                &bitcoind_clone,
                LndNodeSpawnSpec {
                    gate: gate_clone,
                    cluster_id: cluster_id_clone,
                    network_name,
                    ipv4_address: lnd_ip,
                    node_index,
                    node_cfg,
                    target_height,
                },
            )
            .await?;
            let mut guard = status_clone
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.1.remove(&alias);
            Ok::<_, String>(Started::Node(Box::new((node, client))))
        });
    }

    let mut spawned_nodes = HashMap::with_capacity(node_order.len());
    let mut clients = HashMap::with_capacity(node_order.len());
    while let Some(res) = spawn_set.join_next().await {
        match res {
            Ok(Ok(Started::InitialBlocksMined)) => {}
            Ok(Ok(Started::Node(started))) => {
                let (node, client) = *started;
                let alias = node.alias.clone();
                spawned_nodes.insert(alias.clone(), node);
                clients.insert(alias, client);
            }
            Ok(Err(err)) => {
                spawn_set.abort_all();
                while spawn_set.join_next().await.is_some() {}
                return Err(err.into());
            }
            Err(err) => {
                spawn_set.abort_all();
                while spawn_set.join_next().await.is_some() {}
                return Err(format!("cluster start-up task panicked: {err}").into());
            }
        }
    }

    Ok(TestCluster {
        docker,
        cluster_id,
        _network: network,
        bitcoinds: vec![bitcoind],
        nodes: spawned_nodes,
        node_order,
        clients,
        shutdown: false,
    })
}

/// Spawns a regtest cluster with the pinned images, runs `scenario`, and always shuts
/// down and removes all Docker containers even if startup times out or `scenario` panics
/// or does not finish within [`SCENARIO_TIMEOUT`].
pub async fn with_cluster<I, F, Fut>(nodes: I, scenario: F)
where
    I: IntoIterator<Item = NodeConfig>,
    F: FnOnce(TestCluster) -> Fut + Send + 'static,
    Fut: Future<Output = TestCluster> + Send + 'static,
{
    let node_list: Vec<NodeConfig> = nodes.into_iter().collect();
    let docker = match tokio::time::timeout(DOCKER_CONNECT_TIMEOUT, DockerClient::connect()).await {
        Ok(Ok(d)) => d,
        Ok(Err(err)) => panic!("failed to connect to Docker for e2e cluster: {err}"),
        Err(_) => panic!("connecting to Docker did not finish within {DOCKER_CONNECT_TIMEOUT:?}"),
    };
    // Make sure both images are present before the start-up clock runs: on a machine without
    // them the first run pulls them, and that must not count against CLUSTER_SPAWN_TIMEOUT.
    for image in [BITCOIND_IMAGE, LND_IMAGE] {
        match tokio::time::timeout(IMAGE_PULL_TIMEOUT, Box::pin(docker.ensure_image(image))).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => panic!("failed to get Docker image {image}: {err}"),
            Err(_) => {
                panic!("getting Docker image {image} did not finish within {IMAGE_PULL_TIMEOUT:?}")
            }
        }
    }
    let suffix = match dunder::random::random_hex::<16>() {
        Ok(s) => s,
        Err(err) => panic!("failed to generate cluster id: {err}"),
    };
    let cluster_id = format!("cluster-{suffix}");
    let status = Arc::new(Mutex::new((
        "initializing".to_string(),
        BTreeSet::<String>::new(),
    )));

    let gate = Arc::new(CreateGate::default());

    let spawn_started = Instant::now();
    let spawn_result = tokio::time::timeout(
        CLUSTER_SPAWN_TIMEOUT,
        // Boxed: this future holds every node's start-up state.
        Box::pin(spawn_cluster_inner(
            docker.clone(),
            cluster_id.clone(),
            node_list,
            Arc::clone(&status),
            Arc::clone(&gate),
        )),
    )
    .await;

    let cluster = match spawn_result {
        Ok(Ok(cluster)) => cluster,
        Ok(Err(err)) => {
            let cleanup_note = match cleanup_after_failure(&docker, &gate, &cluster_id).await {
                Ok(()) => "cleaned up partial containers".to_string(),
                Err(cleanup_err) => format!("cleanup also failed: {cleanup_err}"),
            };
            panic!("failed to spawn e2e cluster {cluster_id}: {err} ({cleanup_note})");
        }
        Err(_) => {
            let (phase, pending) = {
                let guard = status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (guard.0.clone(), guard.1.clone())
            };
            let cleanup_note = match cleanup_after_failure(&docker, &gate, &cluster_id).await {
                Ok(()) => "cleaned up partial containers".to_string(),
                Err(err) => format!("cleanup also failed: {err}"),
            };
            panic!(
                "timed out after {:?} spawning e2e cluster {cluster_id} (phase={phase:?}, pending={pending:?}; {cleanup_note})",
                spawn_started.elapsed()
            );
        }
    };

    let mut join = tokio::spawn(scenario(cluster));
    let outcome = tokio::time::timeout(SCENARIO_TIMEOUT, &mut join).await;

    match outcome {
        Ok(Ok(mut cluster)) => {
            if let Err(err) = cluster.shutdown().await {
                panic!("failed to shut down e2e cluster {cluster_id}: {err}");
            }
        }
        Ok(Err(join_err)) => {
            if let Err(err) = cleanup_after_failure(&docker, &gate, &cluster_id).await {
                eprintln!("cleanup of e2e cluster {cluster_id} after a failed scenario: {err}");
            }
            if join_err.is_panic() {
                std::panic::resume_unwind(join_err.into_panic());
            }
            panic!("e2e scenario task failed: {join_err}");
        }
        Err(_) => {
            // Stop the scenario before the containers under it are removed.
            join.abort();
            let _ = tokio::time::timeout(SCENARIO_ABORT_WAIT, &mut join).await;
            let cleanup_note = match cleanup_after_failure(&docker, &gate, &cluster_id).await {
                Ok(()) => "containers removed".to_string(),
                Err(err) => format!("cleanup also failed: {err}"),
            };
            panic!(
                "e2e scenario on cluster {cluster_id} did not finish within {SCENARIO_TIMEOUT:?} ({cleanup_note})"
            );
        }
    }
}

/// Bakes a restricted macaroon from `deploy/lnd-macaroon-permissions.txt` on `alias` and
/// writes the TLS cert, baked macaroon, and a valid `Config` for `alias` into `dir`.
pub async fn write_dunder_config(
    cluster: &TestCluster,
    alias: &str,
    dir: &Path,
) -> Result<(Config, PathBuf), BoxError> {
    write_dunder_config_with_lightning_box(cluster, alias, dir, None).await
}

/// Same as [`write_dunder_config`], with an optional `lightningBox` config section,
/// baking the macaroon from `deploy/lnd-macaroon-permissions.txt` alone.
pub async fn write_dunder_config_with_lightning_box(
    cluster: &TestCluster,
    alias: &str,
    dir: &Path,
    lightning_box: Option<LightningBoxConfig>,
) -> Result<(Config, PathBuf), BoxError> {
    write_dunder_config_inner(cluster, alias, dir, lightning_box, false).await
}

/// Same as [`write_dunder_config_with_lightning_box`], baking the macaroon from both
/// `deploy/lnd-macaroon-permissions.txt` and `deploy/lnd-macaroon-permissions-custodial.txt`.
pub async fn write_dunder_config_with_custodial_lightning_box(
    cluster: &TestCluster,
    alias: &str,
    dir: &Path,
    lightning_box: LightningBoxConfig,
) -> Result<(Config, PathBuf), BoxError> {
    write_dunder_config_inner(cluster, alias, dir, Some(lightning_box), true).await
}

async fn write_dunder_config_inner(
    cluster: &TestCluster,
    alias: &str,
    dir: &Path,
    lightning_box: Option<LightningBoxConfig>,
    include_custodial_permissions: bool,
) -> Result<(Config, PathBuf), BoxError> {
    let node = cluster
        .node(alias)
        .ok_or_else(|| format!("unknown node alias {alias:?}"))?;
    let lnd = node.lnd();
    let macaroon_hex = if include_custodial_permissions {
        cluster.bake_dunder_custodial_macaroon_hex(alias).await?
    } else {
        cluster.bake_dunder_macaroon_hex(alias).await?
    };

    let node_dir = dir.join(alias);
    fs::create_dir_all(&node_dir)?;

    let cert_path = node_dir.join("tls.cert");
    let macaroon_path = node_dir.join("dunder.macaroon");
    let db_path = node_dir.join("dunder.db");
    let config_path = node_dir.join("config.json");

    fs::write(&cert_path, dunder::hex::decode(&lnd.cert_hex)?)?;
    fs::write(&macaroon_path, dunder::hex::decode(&macaroon_hex)?)?;

    let config = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        public_domain: "https://dunder.test".to_string(),
        database_path: db_path.to_string_lossy().into_owned(),
        log_level: "info".to_string(),
        lnd: DunderLndConfig {
            grpc_address: lnd.rpc_socket.clone(),
            tls_cert_path: cert_path.to_string_lossy().into_owned(),
            macaroon_path: macaroon_path.to_string_lossy().into_owned(),
            call_timeout_secs: 15,
            public_node_address: lnd.p2p_socket.clone(),
        },
        on_chain_fee: OnChainFeeConfig {
            max_fee_sat: 40_000,
            max_fee_rate_sat_per_vbyte: 200,
            user_fee_percent: 100,
        },
        receive: ReceiveConfig {
            enabled: true,
            max_payment_sat: 1_000_000,
            min_payment_fee_multiplier: 5,
            extra_channel_capacity_sat: 10_000,
        },
        purchase: PurchaseConfig {
            enabled: true,
            min_channel_capacity_sat: 50_000,
            max_channel_capacity_sat: 5_000_000,
            base_fee_sat: 1_000,
            fee_rate_ppm: 5_000,
        },
        channel: ChannelConfig {
            opening_enabled: true,
            zero_conf: true,
            taproot: true,
        },
        invoice: InvoiceConfig::default(),
        limits: LimitsConfig::default(),
        node_policy: NodePolicyConfig {
            reject_public_to_public_forwards: true,
        },
        dashboard: None,
        lightning_box,
    };

    let json = serde_json::to_string_pretty(&config)?;
    fs::write(&config_path, json)?;

    let loaded = Config::load_file(&config_path)?;
    Ok((loaded, config_path))
}

/// Convenience helper to start Dunder in-process for a given spawned node.
pub async fn start_dunder_for_node(
    cluster: &TestCluster,
    alias: &str,
    dir: &Path,
) -> Result<AppHandle, AppError> {
    let (config, _path) = write_dunder_config(cluster, alias, dir)
        .await
        .map_err(|err| {
            AppError::Config(dunder::config::ConfigError::Validation(vec![
                err.to_string(),
            ]))
        })?;
    App::start(config).await
}

/// Helper to create an LND `NodeConfig` for Dunder with `store-final-htlc-resolutions`,
/// `option-scid-alias`, `zero-conf`, and `simple-taproot-chans` enabled.
pub fn dunder_lnd_node(alias: &str) -> NodeConfig {
    NodeConfig::new(alias)
        .with_lnd_arg(STORE_FINAL_HTLC_RESOLUTIONS_ARG)
        .with_lnd_arg(PROTOCOL_OPTION_SCID_ALIAS_ARG)
        .with_lnd_arg(PROTOCOL_ZERO_CONF_ARG)
        .with_lnd_arg(PROTOCOL_SIMPLE_TAPROOT_CHANS_ARG)
}

/// Helper to create a wallet LND `NodeConfig` supporting zero-conf and simple-taproot channels.
pub fn wallet_lnd_node(alias: &str) -> NodeConfig {
    NodeConfig::new(alias)
        .with_lnd_arg(PROTOCOL_OPTION_SCID_ALIAS_ARG)
        .with_lnd_arg(PROTOCOL_ZERO_CONF_ARG)
        .with_lnd_arg(PROTOCOL_SIMPLE_TAPROOT_CHANS_ARG)
}

/// Decision a wallet's `ChannelAcceptor` makes for an incoming channel open request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptAction {
    /// Accept the channel (setting `zero_conf = true` and `min_accept_depth = 0` when
    /// the initiator proposed zero-conf).
    Accept,
    /// Reject the channel with the given error string.
    Reject(String),
}

fn build_accept_response(
    req: &ChannelAcceptRequest,
    action: &AcceptAction,
) -> ChannelAcceptResponse {
    match action {
        AcceptAction::Accept => ChannelAcceptResponse {
            accept: true,
            pending_chan_id: req.pending_chan_id.clone(),
            zero_conf: req.wants_zero_conf,
            min_accept_depth: if req.wants_zero_conf { 0 } else { 1 },
            ..Default::default()
        },
        AcceptAction::Reject(reason) => ChannelAcceptResponse {
            accept: false,
            pending_chan_id: req.pending_chan_id.clone(),
            error: reason.clone(),
            ..Default::default()
        },
    }
}

struct MpscStream<T>(mpsc::Receiver<T>);

impl<T> Stream for MpscStream<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

/// Background `ChannelAcceptor` that automatically accepts or rejects incoming channel
/// open requests according to a dynamically updatable [`AcceptAction`].
pub struct AutoChannelAcceptor {
    action: Arc<Mutex<AcceptAction>>,
    stop_tx: Option<mpsc::Sender<ChannelAcceptResponse>>,
    task: JoinHandle<()>,
}

impl AutoChannelAcceptor {
    pub async fn start(
        mut client: LndClient,
        initial_action: AcceptAction,
    ) -> Result<Self, LndClientError> {
        let (resp_tx, resp_rx) = mpsc::channel::<ChannelAcceptResponse>(32);
        let action = Arc::new(Mutex::new(initial_action));
        let action_for_task = Arc::clone(&action);
        let tx_for_task = resp_tx.clone();

        // lnd's ChannelAcceptor does not flush HTTP/2 response headers until it sends its
        // first ChannelAcceptRequest, so awaiting `channel_acceptor(...).await` on the
        // caller's task before any open happens would deadlock. Run it in the spawned task.
        let task = tokio::spawn(async move {
            let mut req_stream = match client
                .lightning()
                .channel_acceptor(MpscStream(resp_rx))
                .await
            {
                Ok(resp) => resp.into_inner(),
                Err(err) => {
                    eprintln!("AutoChannelAcceptor stream failed: {err}");
                    return;
                }
            };
            while let Ok(Some(req)) = req_stream.message().await {
                let current = action_for_task
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let resp = build_accept_response(&req, &current);
                if tx_for_task.send(resp).await.is_err() {
                    break;
                }
            }
        });

        // Give HTTP/2 headers time to reach lnd and register the acceptor before opens start.
        tokio::time::sleep(Duration::from_millis(150)).await;

        Ok(Self {
            action,
            stop_tx: Some(resp_tx),
            task,
        })
    }

    pub fn set_action(&self, next: AcceptAction) {
        let mut guard = self
            .action
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = next;
    }

    pub async fn stop(mut self) {
        drop(self.stop_tx.take());
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Manual `ChannelAcceptor` that holds incoming channel requests open until the test
/// explicitly inspects and responds to each one.
pub struct ManualChannelAcceptor {
    resp_tx: Option<mpsc::Sender<ChannelAcceptResponse>>,
    req_rx: mpsc::Receiver<ChannelAcceptRequest>,
    task: JoinHandle<()>,
}

impl ManualChannelAcceptor {
    pub async fn start(mut client: LndClient) -> Result<Self, LndClientError> {
        let (resp_tx, resp_rx) = mpsc::channel::<ChannelAcceptResponse>(32);
        let (req_tx, req_rx) = mpsc::channel::<ChannelAcceptRequest>(32);

        // See comment in AutoChannelAcceptor::start.
        let task = tokio::spawn(async move {
            let mut req_stream = match client
                .lightning()
                .channel_acceptor(MpscStream(resp_rx))
                .await
            {
                Ok(resp) => resp.into_inner(),
                Err(err) => {
                    eprintln!("ManualChannelAcceptor stream failed: {err}");
                    return;
                }
            };
            while let Ok(Some(req)) = req_stream.message().await {
                if req_tx.send(req).await.is_err() {
                    break;
                }
            }
        });

        tokio::time::sleep(Duration::from_millis(150)).await;

        Ok(Self {
            resp_tx: Some(resp_tx),
            req_rx,
            task,
        })
    }

    pub async fn next_request(&mut self) -> Option<ChannelAcceptRequest> {
        self.req_rx.recv().await
    }

    pub async fn respond(
        &self,
        req: &ChannelAcceptRequest,
        action: AcceptAction,
    ) -> Result<(), &'static str> {
        let Some(tx) = &self.resp_tx else {
            return Err("manual channel acceptor already stopped");
        };
        tx.send(build_accept_response(req, &action))
            .await
            .map_err(|_| "channel acceptor response stream closed")
    }

    pub async fn stop(mut self) {
        drop(self.resp_tx.take());
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Builds and signs a Wallet API `POST` request body with `signer`.
pub async fn sign_wallet_request(
    signer: &mut LndClient,
    claimed_pubkey: &str,
    endpoint: &str,
    data: Value,
) -> Result<Value, BoxError> {
    let nonce = dunder::random::random_hex::<16>()?;
    let message = json!({
        "endpoint": endpoint,
        "domain": TEST_DOMAIN,
        "timestamp": dunder::time::unix_now_secs(),
        "nonce": nonce,
        "data": data,
    })
    .to_string();

    let signature = signer
        .lightning()
        .sign_message(SignMessageRequest {
            msg: message.as_bytes().to_vec(),
            single_hash: false,
        })
        .await?
        .into_inner()
        .signature;

    Ok(json!({
        "message": message,
        "signature": signature,
        "pubkey": claimed_pubkey,
    }))
}

/// Parameters for [`send_two_hop_forward`].
pub struct TwoHopForward<'a> {
    pub dunder_pub: &'a str,
    pub recipient_pub: &'a str,
    pub in_chan_id: u64,
    pub out_chan_id: u64,
    pub amount_sat: i64,
    pub block_height: u32,
}

/// Builds a two-hop `payer -> dunder -> recipient` route by hand (explicit hop pubkeys,
/// so no gossip sync is needed) and sends a payment to `recipient_lnd`'s fresh invoice via
/// `SendToRouteV2`.
pub async fn send_two_hop_forward(
    payer_lnd: &mut LndClient,
    recipient_lnd: &mut LndClient,
    params: TwoHopForward<'_>,
) -> Result<HtlcAttempt, BoxError> {
    let inv = recipient_lnd
        .lightning()
        .add_invoice(Invoice {
            value: params.amount_sat,
            cltv_expiry: 40,
            memo: "node policy forward test".to_string(),
            ..Default::default()
        })
        .await?
        .into_inner();

    let amt_msat = params.amount_sat * 1_000;
    let fee_msat = 5_000i64;
    let final_expiry = params.block_height + 60;
    let total_time_lock = final_expiry + 100;

    let route = Route {
        total_time_lock,
        total_amt_msat: amt_msat + fee_msat,
        total_fees_msat: fee_msat,
        hops: vec![
            Hop {
                chan_id: params.in_chan_id,
                pub_key: params.dunder_pub.to_string(),
                amt_to_forward_msat: amt_msat,
                fee_msat,
                expiry: final_expiry,
                ..Default::default()
            },
            Hop {
                chan_id: params.out_chan_id,
                pub_key: params.recipient_pub.to_string(),
                amt_to_forward_msat: amt_msat,
                fee_msat: 0,
                expiry: final_expiry,
                mpp_record: Some(MppRecord {
                    payment_addr: inv.payment_addr,
                    total_amt_msat: amt_msat,
                }),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let attempt = payer_lnd
        .router()
        .send_to_route_v2(SendToRouteRequest {
            payment_hash: inv.r_hash,
            route: Some(route),
            ..Default::default()
        })
        .await?
        .into_inner();
    Ok(attempt)
}

/// Re-export so test files do not need direct `spawn-lnd` imports for error handling.
pub type ClusterError = SpawnError;
