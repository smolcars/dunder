use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

use dunder::config::{
    ChannelConfig, Config, InvoiceConfig, LimitsConfig, LndConfig, OnChainFeeConfig,
    PurchaseConfig, ReceiveConfig,
};
use dunder::{App, AppError, AppHandle};
use lnd_grpc_rust::LndClient;
use lnd_grpc_rust::lnrpc::SignMessageRequest;
use serde_json::{Value, json};
use spawn_lnd::{DEFAULT_BITCOIND_IMAGE, NodeConfig, SpawnError, SpawnLnd, SpawnedCluster};

/// Public domain configured by [`write_dunder_config`] for e2e tests.
pub const TEST_DOMAIN: &str = "dunder.test";

/// Pinned LND Docker image used across all end-to-end tests.
pub const LND_IMAGE: &str = "lightninglabs/lnd:v0.21.8-beta";

/// Pinned Bitcoin Core Docker image used across all end-to-end tests.
pub const BITCOIND_IMAGE: &str = DEFAULT_BITCOIND_IMAGE;

/// Extra lnd CLI flag required by Dunder.
pub const STORE_FINAL_HTLC_RESOLUTIONS_ARG: &str = "--store-final-htlc-resolutions";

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

/// Spawns a `spawn-lnd` cluster with the pinned images, runs `scenario`, and always shuts
/// down and removes all Docker containers even if `scenario` returns an error or panics.
pub async fn with_cluster<I, F, Fut>(nodes: I, scenario: F)
where
    I: IntoIterator<Item = NodeConfig>,
    F: FnOnce(SpawnedCluster) -> Fut + Send + 'static,
    Fut: Future<Output = SpawnedCluster> + Send + 'static,
{
    let node_list: Vec<NodeConfig> = nodes.into_iter().collect();
    let mut builder = SpawnLnd::builder()
        .bitcoind_image(BITCOIND_IMAGE)
        .lnd_image(LND_IMAGE)
        .nodes_per_bitcoind(node_list.len().max(1));
    for node in node_list {
        builder = builder.node_config(node);
    }

    let cluster = match builder.spawn().await {
        Ok(cluster) => cluster,
        Err(err) => panic!("failed to spawn e2e cluster: {err}"),
    };

    let cluster_id = cluster.cluster_id().to_string();
    let join = tokio::spawn(scenario(cluster));

    match join.await {
        Ok(mut cluster) => {
            if let Err(err) = cluster.shutdown().await {
                panic!("failed to shut down e2e cluster {cluster_id}: {err}");
            }
        }
        Err(join_err) => {
            // Best-effort cleanup of Docker containers and network if the scenario panicked.
            if let Ok(docker) = spawn_lnd::DockerClient::connect().await {
                let _ = docker.cleanup_cluster(&cluster_id).await;
            }
            if join_err.is_panic() {
                std::panic::resume_unwind(join_err.into_panic());
            }
            panic!("e2e scenario task failed: {join_err}");
        }
    }
}

/// Writes TLS cert, admin macaroon, and a valid `Config` for `alias` into `dir`.
pub fn write_dunder_config(
    cluster: &SpawnedCluster,
    alias: &str,
    dir: &Path,
) -> Result<(Config, PathBuf), Box<dyn std::error::Error + Send + Sync>> {
    let node = cluster
        .node(alias)
        .ok_or_else(|| format!("unknown node alias {alias:?}"))?;
    let lnd = node.lnd();

    let node_dir = dir.join(alias);
    fs::create_dir_all(&node_dir)?;

    let cert_path = node_dir.join("tls.cert");
    let macaroon_path = node_dir.join("admin.macaroon");
    let db_path = node_dir.join("dunder.db");
    let config_path = node_dir.join("config.json");

    fs::write(&cert_path, dunder::hex::decode(&lnd.cert_hex)?)?;
    fs::write(&macaroon_path, dunder::hex::decode(&lnd.macaroon_hex)?)?;

    let config = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        public_domain: "https://dunder.test".to_string(),
        database_path: db_path.to_string_lossy().into_owned(),
        log_level: "info".to_string(),
        lnd: LndConfig {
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
            zero_conf: true,
            taproot: true,
        },
        invoice: InvoiceConfig::default(),
        limits: LimitsConfig::default(),
        reject_public_to_public_forwards: false,
    };

    let json = serde_json::to_string_pretty(&config)?;
    fs::write(&config_path, json)?;

    let loaded = Config::load_file(&config_path)?;
    Ok((loaded, config_path))
}

/// Convenience helper to start Dunder in-process for a given spawned node.
pub async fn start_dunder_for_node(
    cluster: &SpawnedCluster,
    alias: &str,
    dir: &Path,
) -> Result<AppHandle, AppError> {
    let (config, _path) = write_dunder_config(cluster, alias, dir).map_err(|err| {
        AppError::Config(dunder::config::ConfigError::Validation(vec![
            err.to_string(),
        ]))
    })?;
    App::start(config).await
}

/// Helper to create an LND `NodeConfig` with `store-final-htlc-resolutions` enabled.
pub fn dunder_lnd_node(alias: &str) -> NodeConfig {
    NodeConfig::new(alias).with_lnd_arg(STORE_FINAL_HTLC_RESOLUTIONS_ARG)
}

/// Builds and signs a Wallet API `POST` request body with `signer`.
pub async fn sign_wallet_request(
    signer: &mut LndClient,
    claimed_pubkey: &str,
    endpoint: &str,
    data: Value,
) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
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

/// Re-export so test files do not need direct `spawn-lnd` imports for error handling.
pub type ClusterError = SpawnError;
