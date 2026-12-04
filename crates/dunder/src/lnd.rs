use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lnd_grpc_rust::invoicesrpc::AddHoldInvoiceRequest;
use lnd_grpc_rust::lnrpc::{
    AddressType, EstimateFeeRequest, GetInfoRequest, ListPeersRequest, NewAddressRequest,
    VerifyMessageRequest, WalletBalanceRequest,
};
use lnd_grpc_rust::{LndClient, LndClientError};
use tokio::sync::OnceCell;

use crate::config::LndConfig;
use crate::fees::FeeEstimate;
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
    InvalidResponse {
        method: &'static str,
        details: String,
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
            Self::InvalidResponse { method, details } => {
                write!(f, "lnd RPC {method} returned invalid response: {details}")
            }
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

/// Thin wrapper over `lnd_grpc_rust::LndClient` enforcing a timeout on every RPC.
#[derive(Clone)]
pub struct Lnd {
    client: LndClient,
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

    pub async fn is_peer_connected(&self, pubkey: &str) -> Result<bool, LndError> {
        let mut client = self.client.clone();
        let req = ListPeersRequest { latest_error: true };
        let resp = self
            .with_timeout("ListPeers", async move {
                client.lightning().list_peers(req).await
            })
            .await?
            .into_inner();

        Ok(resp.peers.iter().any(|peer| peer.pub_key == pubkey))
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

    /// Queries the confirmed balance of lnd's `default` account (the only account
    /// channel funding spends from) along with the wallet's anchor-channel reserve.
    pub async fn wallet_balance(&self) -> Result<WalletBalance, LndError> {
        let mut client = self.client.clone();
        let req = WalletBalanceRequest {
            account: "default".to_string(),
            min_confs: 1,
        };
        let resp = self
            .with_timeout("WalletBalance", async move {
                client.lightning().wallet_balance(req).await
            })
            .await?
            .into_inner();

        let confirmed_balance_sat =
            u64::try_from(resp.confirmed_balance).map_err(|_| LndError::InvalidResponse {
                method: "WalletBalance",
                details: format!("negative confirmed_balance {}", resp.confirmed_balance),
            })?;
        let anchor_reserve_sat =
            u64::try_from(resp.reserved_balance_anchor_chan).map_err(|_| {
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

        Ok(HoldInvoice {
            payment_request: resp.payment_request,
            add_index: resp.add_index,
        })
    }

    async fn with_timeout<F, T>(&self, method: &'static str, fut: F) -> Result<T, LndError>
    where
        F: std::future::Future<Output = Result<T, LndClientError>>,
    {
        // Boxed: a tonic call future is about 10 KB, and every caller would otherwise carry
        // it inline in its own future. Request handlers make several lnd calls, and their
        // futures grew large enough to overflow a 2 MB thread stack in a debug build.
        let result = tokio::time::timeout(self.call_timeout, Box::pin(fut))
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
