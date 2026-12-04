use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use lnd_grpc_rust::lnrpc::GetInfoRequest;
use lnd_grpc_rust::{LndClient, LndClientError};

use crate::config::LndConfig;
use crate::hex;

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
    },
    StoreFinalHtlcResolutionsDisabled {
        details: String,
    },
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
            } => write!(f, "lnd RPC {method} failed (code {code}): {message}"),
            Self::StoreFinalHtlcResolutionsDisabled { details } => write!(
                f,
                "lnd must be started with store-final-htlc-resolutions=true ({details})"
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
}

/// Thin wrapper over `lnd_grpc_rust::LndClient` enforcing a timeout on every RPC.
#[derive(Clone)]
pub struct Lnd {
    client: LndClient,
    call_timeout: Duration,
}

impl fmt::Debug for Lnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lnd")
            .field("call_timeout", &self.call_timeout)
            .finish_non_exhaustive()
    }
}

impl Lnd {
    pub async fn connect(config: &LndConfig) -> Result<Self, LndError> {
        let cert_path = PathBuf::from(&config.tls_cert_path);
        let macaroon_path = PathBuf::from(&config.macaroon_path);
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

        let connect_result = tokio::time::timeout(
            call_timeout,
            lnd_grpc_rust::connect(cert_hex, macaroon_hex, config.grpc_address.clone()),
        )
        .await
        .map_err(|_| LndError::Timeout {
            method: "connect",
            timeout: call_timeout,
        })?;

        let client = connect_result.map_err(|err| LndError::Connect(err.to_string()))?;
        Ok(Self {
            client,
            call_timeout,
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
        })
    }

    async fn with_timeout<F, T>(&self, method: &'static str, fut: F) -> Result<T, LndError>
    where
        F: std::future::Future<Output = Result<T, LndClientError>>,
    {
        let result = tokio::time::timeout(self.call_timeout, fut)
            .await
            .map_err(|_| LndError::Timeout {
                method,
                timeout: self.call_timeout,
            })?;

        result.map_err(|status| LndError::Rpc {
            method,
            code: status.code() as i32,
            message: status.message().to_string(),
        })
    }
}
