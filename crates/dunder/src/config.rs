use std::fmt;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use log::LevelFilter;
use serde::{Deserialize, Serialize};

use crate::logging;

/// Minimum channel funding size accepted by lnd (20,000 sat).
pub const MIN_LND_CHANNEL_CAPACITY_SAT: u64 = 20_000;
/// Largest channel lnd opens unless both peers have large ("wumbo") channels switched on:
/// 2^24 - 1 sat. Dunder cannot see whether a wallet supports them, and a quote for a
/// channel that cannot be opened must never be paid, so larger channels are not sold.
pub const MAX_LND_CHANNEL_CAPACITY_SAT: u64 = 16_777_215;
/// Minimum extra capacity on Dunder's side for Product A (10,000 sat).
/// When the wallet receives the maximum payment with the fee fully subsidised, this extra
/// capacity is all that remains on Dunder's side to pay the commitment fee and anchor outputs,
/// and lnd refuses to open a channel whose funder cannot afford them. 10,000 sat is the fixed
/// value the original Dunder used in production.
pub const MIN_EXTRA_CHANNEL_CAPACITY_SAT: u64 = 10_000;
/// Maximum invoice expiry accepted by lnd (`time.Hour * 24 * 365` in `lnrpc/invoicesrpc/addinvoice.go`).
pub const MAX_LND_INVOICE_EXPIRY_SECS: u64 = 365 * 24 * 60 * 60;
/// Minimum user-chosen final CLTV delta accepted by lnd (`routing.MinCLTVDelta` in `routing/router.go`).
pub const MIN_LND_FINAL_CLTV_DELTA: u32 = 24;
/// Smallest allowed `invoice.minHtlcExpiryBlocks`: one more than lnd's hold-invoice expiry
/// delta (18 blocks, at which lnd cancels a held payment itself). Settling any closer to
/// expiry would leave lnd no room to claim the payment before it has to go on-chain.
pub const MIN_HTLC_EXPIRY_BLOCKS: u32 = 19;
/// Maximum final CLTV delta accepted by lnd (`invoices.MaxFinalCltvDelta` in `invoices/invoices.go`).
pub const MAX_LND_FINAL_CLTV_DELTA: u32 = 65_535;
/// Maximum parts-per-million rate (100%).
pub const MAX_FEE_RATE_PPM: u64 = 1_000_000;
/// Default maximum concurrent authenticated Lightning Box WebSocket connections.
pub const DEFAULT_LIGHTNING_BOX_MAX_CONNECTIONS: usize = 10_000;
/// Upper bound on `lightningBox.maxConnections`.
pub const MAX_LIGHTNING_BOX_MAX_CONNECTIONS: usize = 100_000;
/// Default cap on unpaid custodial invoices per user.
pub const DEFAULT_CUSTODIAL_MAX_UNPAID_INVOICES_PER_USER: u32 = 20;
/// Default per-IP custodial invoice rate limit per minute.
pub const DEFAULT_CUSTODIAL_INVOICES_PER_IP_PER_MINUTE: u32 = 10;
/// Default custodial invoice expiry in seconds.
pub const DEFAULT_CUSTODIAL_INVOICE_EXPIRY_SECS: u64 = 600;
/// Minimum allowed `lightningBox.custodial.invoiceExpirySecs`.
pub const MIN_CUSTODIAL_INVOICE_EXPIRY_SECS: u64 = 60;
/// Maximum allowed `lightningBox.custodial.invoiceExpirySecs`.
pub const MAX_CUSTODIAL_INVOICE_EXPIRY_SECS: u64 = 86_400;
/// Largest satoshi amount whose millisatoshi value fits within JSON's exact integer bound (`2^53 - 1`).
pub const MAX_CUSTODIAL_SAFE_SAT: u64 = ::lightning_box::protocol::MAX_SAFE_INT / 1_000;

#[derive(Debug)]
pub enum ConfigError {
    ReadFile {
        path: PathBuf,
        source: std::io::Error,
    },
    ParseJson {
        path: Option<PathBuf>,
        source: serde_json::Error,
    },
    Validation(Vec<String>),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadFile { path, source } => {
                write!(f, "failed to read config file {}: {source}", path.display())
            }
            Self::ParseJson {
                path: Some(path),
                source,
            } => write!(
                f,
                "failed to parse config file {}: {source}",
                path.display()
            ),
            Self::ParseJson { path: None, source } => {
                write!(f, "failed to parse config JSON: {source}")
            }
            Self::Validation(errors) => {
                writeln!(f, "invalid configuration ({} problem(s)):", errors.len())?;
                for err in errors {
                    writeln!(f, "  - {err}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ReadFile { source, .. } => Some(source),
            Self::ParseJson { source, .. } => Some(source),
            Self::Validation(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub listen_addr: String,
    pub public_domain: String,
    pub database_path: String,
    #[serde(default = "default_log_level")]
    pub log_level: String,
    pub lnd: LndConfig,
    pub on_chain_fee: OnChainFeeConfig,
    pub receive: ReceiveConfig,
    pub purchase: PurchaseConfig,
    pub channel: ChannelConfig,
    #[serde(default)]
    pub invoice: InvoiceConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    pub node_policy: NodePolicyConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard: Option<DashboardConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightning_box: Option<LightningBoxConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DashboardConfig {
    pub dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LightningBoxConfig {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default)]
    pub reserved_aliases: Vec<String>,
    #[serde(default = "default_lightning_box_max_connections")]
    pub max_connections: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custodial: Option<LightningBoxCustodialConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LightningBoxCustodialConfig {
    pub enabled: bool,
    #[serde(default = "default_custodial_withdrawals_enabled")]
    pub withdrawals_enabled: bool,
    pub max_payment_sat: u64,
    pub max_balance_sat: u64,
    pub max_total_balance_sat: u64,
    #[serde(default = "default_custodial_max_unpaid_invoices_per_user")]
    pub max_unpaid_invoices_per_user: u32,
    #[serde(default = "default_custodial_invoices_per_ip_per_minute")]
    pub invoices_per_ip_per_minute: u32,
    #[serde(default = "default_custodial_invoice_expiry_secs")]
    pub invoice_expiry_secs: u64,
}

impl LightningBoxCustodialConfig {
    pub fn max_payment_msat(&self) -> Option<i64> {
        sat_to_safe_msat_i64(self.max_payment_sat)
    }

    pub fn max_balance_msat(&self) -> Option<i64> {
        sat_to_safe_msat_i64(self.max_balance_sat)
    }

    pub fn max_total_balance_msat(&self) -> Option<i64> {
        sat_to_safe_msat_i64(self.max_total_balance_sat)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LndConfig {
    pub grpc_address: String,
    pub tls_cert_path: String,
    pub macaroon_path: String,
    #[serde(default = "default_call_timeout_secs")]
    pub call_timeout_secs: u64,
    pub public_node_address: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OnChainFeeConfig {
    pub max_fee_sat: u64,
    pub max_fee_rate_sat_per_vbyte: u64,
    pub user_fee_percent: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReceiveConfig {
    pub enabled: bool,
    pub max_payment_sat: u64,
    pub min_payment_fee_multiplier: u64,
    #[serde(default = "default_extra_channel_capacity_sat")]
    pub extra_channel_capacity_sat: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PurchaseConfig {
    pub enabled: bool,
    pub min_channel_capacity_sat: u64,
    pub max_channel_capacity_sat: u64,
    pub base_fee_sat: u64,
    pub fee_rate_ppm: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChannelConfig {
    pub opening_enabled: bool,
    pub zero_conf: bool,
    pub taproot: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodePolicyConfig {
    pub reject_public_to_public_forwards: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InvoiceConfig {
    #[serde(default = "default_invoice_expiry_secs")]
    pub expiry_secs: u64,
    #[serde(default = "default_final_cltv_delta")]
    pub final_cltv_delta: u32,
    #[serde(default = "default_max_hold_secs")]
    pub max_hold_secs: u64,
    #[serde(default = "default_min_htlc_expiry_blocks")]
    pub min_htlc_expiry_blocks: u32,
}

impl Default for InvoiceConfig {
    fn default() -> Self {
        Self {
            expiry_secs: default_invoice_expiry_secs(),
            final_cltv_delta: default_final_cltv_delta(),
            max_hold_secs: default_max_hold_secs(),
            min_htlc_expiry_blocks: default_min_htlc_expiry_blocks(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LimitsConfig {
    #[serde(default = "default_max_unpaid_requests_per_pubkey")]
    pub max_unpaid_requests_per_pubkey: u32,
    #[serde(default = "default_signed_requests_per_pubkey_per_minute")]
    pub signed_requests_per_pubkey_per_minute: u32,
    #[serde(default = "default_requests_per_ip_per_minute")]
    pub requests_per_ip_per_minute: u32,
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_unpaid_requests_per_pubkey: default_max_unpaid_requests_per_pubkey(),
            signed_requests_per_pubkey_per_minute: default_signed_requests_per_pubkey_per_minute(),
            requests_per_ip_per_minute: default_requests_per_ip_per_minute(),
            trusted_proxies: Vec::new(),
        }
    }
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_call_timeout_secs() -> u64 {
    30
}

fn default_extra_channel_capacity_sat() -> u64 {
    10_000
}

fn default_invoice_expiry_secs() -> u64 {
    600
}

fn default_final_cltv_delta() -> u32 {
    144
}

fn default_max_hold_secs() -> u64 {
    60
}

fn default_min_htlc_expiry_blocks() -> u32 {
    40
}

fn default_max_unpaid_requests_per_pubkey() -> u32 {
    5
}

fn default_signed_requests_per_pubkey_per_minute() -> u32 {
    30
}

fn default_requests_per_ip_per_minute() -> u32 {
    120
}

fn default_lightning_box_max_connections() -> usize {
    DEFAULT_LIGHTNING_BOX_MAX_CONNECTIONS
}

fn default_custodial_withdrawals_enabled() -> bool {
    true
}

fn default_custodial_max_unpaid_invoices_per_user() -> u32 {
    DEFAULT_CUSTODIAL_MAX_UNPAID_INVOICES_PER_USER
}

fn default_custodial_invoices_per_ip_per_minute() -> u32 {
    DEFAULT_CUSTODIAL_INVOICES_PER_IP_PER_MINUTE
}

fn default_custodial_invoice_expiry_secs() -> u64 {
    DEFAULT_CUSTODIAL_INVOICE_EXPIRY_SECS
}

impl Config {
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::ReadFile {
            path: path.to_path_buf(),
            source,
        })?;
        let mut config: Self =
            serde_json::from_str(&raw).map_err(|source| ConfigError::ParseJson {
                path: Some(path.to_path_buf()),
                source,
            })?;
        config.validate()?;

        // Resolve a relative databasePath against the config file's directory, not cwd.
        let abs_config = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(config_dir) = abs_config.parent() {
            let db_path = Path::new(&config.database_path);
            if !db_path.is_absolute() {
                let joined = config_dir.join(db_path);
                let resolved = std::path::absolute(&joined).unwrap_or(joined);
                config.database_path = resolved.to_string_lossy().into_owned();
            }
            if let Some(dashboard) = &mut config.dashboard {
                let dash_path = Path::new(&dashboard.dir);
                if !dash_path.is_absolute() {
                    let joined = config_dir.join(dash_path);
                    let resolved = std::path::absolute(&joined).unwrap_or(joined);
                    dashboard.dir = resolved.to_string_lossy().into_owned();
                }
            }
        }

        Ok(config)
    }

    pub fn parse_json(raw: &str) -> Result<Self, ConfigError> {
        let config: Self = serde_json::from_str(raw)
            .map_err(|source| ConfigError::ParseJson { path: None, source })?;
        config.validate()?;
        Ok(config)
    }

    pub fn parsed_log_level(&self) -> LevelFilter {
        logging::parse_level(&self.log_level).unwrap_or(LevelFilter::Info)
    }

    /// Returns the lower-case `host` (with `:port`, if any) of `publicDomain`.
    pub fn public_domain_host(&self) -> Option<String> {
        extract_http_origin_host(&self.public_domain)
    }

    /// Returns the canonical `<scheme>://<host>[:<port>]` origin of `publicDomain`
    /// (lower-case scheme and host, no trailing slash or path).
    pub fn public_origin(&self) -> Option<String> {
        parse_http_origin(&self.public_domain)
            .ok()
            .map(|(scheme, authority)| format!("{scheme}://{authority}"))
    }

    /// Returns true iff `publicDomain` uses the `https` scheme.
    pub fn is_https_public_origin(&self) -> bool {
        matches!(parse_http_origin(&self.public_domain), Ok(("https", _)))
    }

    /// Returns the bare lower-case domain used for Lightning Addresses
    /// (`lightningBox.domain`, or the host of `publicDomain` by default), and `None` when
    /// Lightning Box is absent or switched off. This is the one place that decides whether
    /// Lightning Box is on.
    pub fn lightning_box_domain(&self) -> Option<String> {
        let lb = self.lightning_box.as_ref().filter(|lb| lb.enabled)?;
        if let Some(domain) = &lb.domain {
            Some(domain.clone())
        } else {
            extract_http_origin_bare_host(&self.public_domain)
        }
    }

    /// Validates all fields and returns every detected error together.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut errors = Vec::new();

        if self.listen_addr.parse::<SocketAddr>().is_err() {
            errors.push(format!(
                "listenAddr must be a valid host:port socket address, got {:?}",
                self.listen_addr
            ));
        }

        match parse_http_origin(&self.public_domain) {
            Ok(_) => {}
            Err(HttpOriginError::ExplicitDefaultPort { scheme, port }) => {
                errors.push(format!(
                    "publicDomain must not include the default {scheme} port :{port} (drop the port because wallet URL parsers strip default ports), got {:?}",
                    self.public_domain
                ));
            }
            Err(HttpOriginError::Invalid) => {
                errors.push(format!(
                    "publicDomain must be a valid http:// or https:// URL with a host, got {:?}",
                    self.public_domain
                ));
            }
        }

        let db_path = self.database_path.trim();
        if db_path.is_empty() {
            errors.push("databasePath must not be empty".to_string());
        } else if db_path == ":memory:" || db_path.starts_with("file:") {
            errors.push(format!(
                "databasePath must be a filesystem path, not a SQLite URI or in-memory database, got {:?}",
                self.database_path
            ));
        }

        if logging::parse_level(&self.log_level).is_none() {
            errors.push(format!(
                "logLevel must be one of off, error, warn, info, debug, trace, got {:?}",
                self.log_level
            ));
        }

        // lnd
        if !is_valid_host_port(&self.lnd.grpc_address) {
            errors.push(format!(
                "lnd.grpcAddress must be a valid host:port without a scheme, got {:?}",
                self.lnd.grpc_address
            ));
        }
        if self.lnd.tls_cert_path.trim().is_empty() {
            errors.push("lnd.tlsCertPath must not be empty".to_string());
        }
        if self.lnd.macaroon_path.trim().is_empty() {
            errors.push("lnd.macaroonPath must not be empty".to_string());
        }
        if self.lnd.call_timeout_secs == 0 {
            errors.push("lnd.callTimeoutSecs must be greater than zero".to_string());
        }
        if !is_valid_host_port(&self.lnd.public_node_address) {
            errors.push(format!(
                "lnd.publicNodeAddress must be a valid host:port, got {:?}",
                self.lnd.public_node_address
            ));
        }

        // onChainFee
        if self.on_chain_fee.max_fee_sat == 0 {
            errors.push("onChainFee.maxFeeSat must be greater than zero".to_string());
        } else if sat_to_msat_i64(self.on_chain_fee.max_fee_sat).is_none() {
            errors.push("onChainFee.maxFeeSat overflows millisatoshi representation".to_string());
        }
        // An open uses one sat/vbyte more than lnd's estimate, which is at least 1.
        if self.on_chain_fee.max_fee_rate_sat_per_vbyte < 2 {
            errors.push("onChainFee.maxFeeRateSatPerVbyte must be at least 2".to_string());
        }
        if self.on_chain_fee.user_fee_percent > 100 {
            errors.push(format!(
                "onChainFee.userFeePercent must be between 0 and 100, got {}",
                self.on_chain_fee.user_fee_percent
            ));
        }

        // receive (Product A)
        if self.receive.max_payment_sat == 0 {
            errors.push("receive.maxPaymentSat must be greater than zero".to_string());
        }
        if self.receive.min_payment_fee_multiplier < 2 {
            errors.push(format!(
                "receive.minPaymentFeeMultiplier must be at least 2 so minimum payments exceed the fee, got {}",
                self.receive.min_payment_fee_multiplier
            ));
        }
        if self.receive.extra_channel_capacity_sat < MIN_EXTRA_CHANNEL_CAPACITY_SAT {
            errors.push(format!(
                "receive.extraChannelCapacitySat must be at least {MIN_EXTRA_CHANNEL_CAPACITY_SAT} sat so Dunder's side can cover the commitment fee and anchor outputs at maximum subsidised payment, got {}",
                self.receive.extra_channel_capacity_sat
            ));
        }
        match self
            .receive
            .max_payment_sat
            .checked_add(self.receive.extra_channel_capacity_sat)
        {
            None => {
                errors.push(
                    "receive.maxPaymentSat + receive.extraChannelCapacitySat overflows u64"
                        .to_string(),
                );
            }
            Some(channel_cap) => {
                if channel_cap < MIN_LND_CHANNEL_CAPACITY_SAT {
                    errors.push(format!(
                        "receive channel capacity (maxPaymentSat + extraChannelCapacitySat = {channel_cap} sat) must be at least {MIN_LND_CHANNEL_CAPACITY_SAT} sat"
                    ));
                }
                if channel_cap > MAX_LND_CHANNEL_CAPACITY_SAT {
                    errors.push(format!(
                        "receive channel capacity (maxPaymentSat + extraChannelCapacitySat = {channel_cap} sat) must not exceed {MAX_LND_CHANNEL_CAPACITY_SAT} sat"
                    ));
                }
            }
        }

        // purchase (Product B)
        if self.purchase.min_channel_capacity_sat < MIN_LND_CHANNEL_CAPACITY_SAT {
            errors.push(format!(
                "purchase.minChannelCapacitySat must be at least {MIN_LND_CHANNEL_CAPACITY_SAT} sat, got {}",
                self.purchase.min_channel_capacity_sat
            ));
        }
        if self.purchase.max_channel_capacity_sat > MAX_LND_CHANNEL_CAPACITY_SAT {
            errors.push(format!(
                "purchase.maxChannelCapacitySat must not exceed {MAX_LND_CHANNEL_CAPACITY_SAT} sat, got {}",
                self.purchase.max_channel_capacity_sat
            ));
        }
        if self.purchase.max_channel_capacity_sat < self.purchase.min_channel_capacity_sat {
            errors.push(format!(
                "purchase.maxChannelCapacitySat ({}) must be >= purchase.minChannelCapacitySat ({})",
                self.purchase.max_channel_capacity_sat, self.purchase.min_channel_capacity_sat
            ));
        }
        if sat_to_msat_i64(self.purchase.base_fee_sat).is_none() {
            errors.push("purchase.baseFeeSat overflows millisatoshi representation".to_string());
        }
        if self.purchase.fee_rate_ppm > MAX_FEE_RATE_PPM {
            errors.push(format!(
                "purchase.feeRatePpm must be at most {MAX_FEE_RATE_PPM}, got {}",
                self.purchase.fee_rate_ppm
            ));
        }
        if max_purchase_invoice_msat(&self.purchase, &self.on_chain_fee).is_none() {
            errors.push(
                "maximum purchase invoice amount (baseFeeSat + maxChannelCapacitySat * feeRatePpm / 1_000_000 + onChainFee.maxFeeSat) overflows millisatoshi representation"
                    .to_string(),
            );
        }

        // invoice
        if self.invoice.expiry_secs == 0 || self.invoice.expiry_secs > MAX_LND_INVOICE_EXPIRY_SECS {
            errors.push(format!(
                "invoice.expirySecs must be between 1 and {MAX_LND_INVOICE_EXPIRY_SECS} seconds (lnd's 1-year maximum), got {}",
                self.invoice.expiry_secs
            ));
        }
        if self.invoice.final_cltv_delta < MIN_LND_FINAL_CLTV_DELTA
            || self.invoice.final_cltv_delta > MAX_LND_FINAL_CLTV_DELTA
        {
            errors.push(format!(
                "invoice.finalCltvDelta must be between {MIN_LND_FINAL_CLTV_DELTA} and {MAX_LND_FINAL_CLTV_DELTA} blocks (lnd's invoice CLTV bounds), got {}",
                self.invoice.final_cltv_delta
            ));
        }
        if self.invoice.max_hold_secs == 0 {
            errors.push("invoice.maxHoldSecs must be greater than zero".to_string());
        }
        if self.invoice.expiry_secs > 0 && self.invoice.max_hold_secs > self.invoice.expiry_secs {
            errors.push(format!(
                "invoice.maxHoldSecs ({}) must not exceed invoice.expirySecs ({})",
                self.invoice.max_hold_secs, self.invoice.expiry_secs
            ));
        }
        if self.invoice.min_htlc_expiry_blocks < MIN_HTLC_EXPIRY_BLOCKS {
            errors.push(format!(
                "invoice.minHtlcExpiryBlocks must be at least {MIN_HTLC_EXPIRY_BLOCKS} (lnd cancels a held payment itself 18 blocks before it expires), got {}",
                self.invoice.min_htlc_expiry_blocks
            ));
        }
        if self.invoice.final_cltv_delta > 0
            && self.invoice.min_htlc_expiry_blocks > self.invoice.final_cltv_delta
        {
            errors.push(format!(
                "invoice.minHtlcExpiryBlocks ({}) must not exceed invoice.finalCltvDelta ({})",
                self.invoice.min_htlc_expiry_blocks, self.invoice.final_cltv_delta
            ));
        }

        // limits
        if self.limits.max_unpaid_requests_per_pubkey == 0 {
            errors.push("limits.maxUnpaidRequestsPerPubkey must be greater than zero".to_string());
        }
        if self.limits.signed_requests_per_pubkey_per_minute == 0 {
            errors.push(
                "limits.signedRequestsPerPubkeyPerMinute must be greater than zero".to_string(),
            );
        }
        if self.limits.requests_per_ip_per_minute == 0 {
            errors.push("limits.requestsPerIpPerMinute must be greater than zero".to_string());
        }
        for proxy in &self.limits.trusted_proxies {
            if !is_valid_ip_or_cidr(proxy) {
                errors.push(format!(
                    "limits.trustedProxies entry must be an IP address or CIDR, got {proxy:?}"
                ));
            }
        }

        // dashboard (optional)
        if let Some(dashboard) = &self.dashboard
            && dashboard.dir.trim().is_empty()
        {
            errors.push("dashboard.dir must not be empty".to_string());
        }

        // lightningBox (optional)
        if let Some(lb) = &self.lightning_box {
            if let Some(domain) = &lb.domain {
                if !is_valid_lightning_box_domain(domain) {
                    errors.push(format!(
                        "lightningBox.domain must be a bare lower-case host name without scheme, port, path or whitespace, got {domain:?}"
                    ));
                }
            } else if lb.enabled
                && parse_http_origin(&self.public_domain).is_ok()
                && extract_http_origin_bare_host(&self.public_domain).is_none()
            {
                errors.push(format!(
                    "lightningBox.domain must be set when publicDomain ({:?}) does not have a bare host name",
                    self.public_domain
                ));
            }

            for alias in &lb.reserved_aliases {
                if let Err(err) = ::lightning_box::Alias::parse(alias) {
                    errors.push(format!(
                        "lightningBox.reservedAliases entry {alias:?} is not a valid alias: {err}"
                    ));
                }
            }

            if lb.max_connections == 0 || lb.max_connections > MAX_LIGHTNING_BOX_MAX_CONNECTIONS {
                errors.push(format!(
                    "lightningBox.maxConnections must be between 1 and {MAX_LIGHTNING_BOX_MAX_CONNECTIONS}, got {}",
                    lb.max_connections
                ));
            }

            if let Some(custodial) = &lb.custodial {
                for (name, sat) in [
                    (
                        "lightningBox.custodial.maxPaymentSat",
                        custodial.max_payment_sat,
                    ),
                    (
                        "lightningBox.custodial.maxBalanceSat",
                        custodial.max_balance_sat,
                    ),
                    (
                        "lightningBox.custodial.maxTotalBalanceSat",
                        custodial.max_total_balance_sat,
                    ),
                ] {
                    if sat == 0 {
                        errors.push(format!("{name} must be greater than zero"));
                    } else if sat_to_safe_msat_i64(sat).is_none() {
                        errors.push(format!(
                            "{name} ({sat} sat) exceeds the 2^53 - 1 millisatoshi bound (max {MAX_CUSTODIAL_SAFE_SAT} sat)"
                        ));
                    }
                }
                if custodial.max_payment_sat > custodial.max_balance_sat {
                    errors.push(format!(
                        "lightningBox.custodial.maxPaymentSat ({}) must not exceed lightningBox.custodial.maxBalanceSat ({})",
                        custodial.max_payment_sat, custodial.max_balance_sat
                    ));
                }
                if custodial.max_balance_sat > custodial.max_total_balance_sat {
                    errors.push(format!(
                        "lightningBox.custodial.maxBalanceSat ({}) must not exceed lightningBox.custodial.maxTotalBalanceSat ({})",
                        custodial.max_balance_sat, custodial.max_total_balance_sat
                    ));
                }
                if custodial.max_unpaid_invoices_per_user == 0 {
                    errors.push(
                        "lightningBox.custodial.maxUnpaidInvoicesPerUser must be at least 1"
                            .to_string(),
                    );
                }
                if custodial.invoices_per_ip_per_minute == 0 {
                    errors.push(
                        "lightningBox.custodial.invoicesPerIpPerMinute must be at least 1"
                            .to_string(),
                    );
                }
                if custodial.invoice_expiry_secs < MIN_CUSTODIAL_INVOICE_EXPIRY_SECS
                    || custodial.invoice_expiry_secs > MAX_CUSTODIAL_INVOICE_EXPIRY_SECS
                {
                    errors.push(format!(
                        "lightningBox.custodial.invoiceExpirySecs must be between {MIN_CUSTODIAL_INVOICE_EXPIRY_SECS} and {MAX_CUSTODIAL_INVOICE_EXPIRY_SECS}, got {}",
                        custodial.invoice_expiry_secs
                    ));
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Validation(errors))
        }
    }
}

fn sat_to_msat_i64(sat: u64) -> Option<i64> {
    sat.checked_mul(1_000).and_then(|v| i64::try_from(v).ok())
}

fn sat_to_safe_msat_i64(sat: u64) -> Option<i64> {
    let msat = sat.checked_mul(1_000)?;
    if msat > ::lightning_box::protocol::MAX_SAFE_INT {
        return None;
    }
    i64::try_from(msat).ok()
}

fn max_purchase_invoice_msat(
    purchase: &PurchaseConfig,
    on_chain_fee: &OnChainFeeConfig,
) -> Option<i64> {
    let rate_fee_sat = purchase
        .max_channel_capacity_sat
        .checked_mul(purchase.fee_rate_ppm)?
        / 1_000_000;
    let total_sat = purchase
        .base_fee_sat
        .checked_add(rate_fee_sat)?
        .checked_add(on_chain_fee.max_fee_sat)?;
    sat_to_msat_i64(total_sat)
}

fn is_valid_host_port(value: &str) -> bool {
    if value.is_empty() || value.contains("://") || value.chars().any(char::is_whitespace) {
        return false;
    }

    let (host, port_str) = if let Some(rest) = value.strip_prefix('[') {
        let Some((ipv6, port_part)) = rest.split_once("]:") else {
            return false;
        };
        if ipv6.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        (ipv6, port_part)
    } else {
        let Some((host, port_str)) = value.rsplit_once(':') else {
            return false;
        };
        if host.is_empty() || host.contains(':') || host.contains('/') {
            return false;
        }
        (host, port_str)
    };

    if host.is_empty() {
        return false;
    }
    matches!(port_str.parse::<u16>(), Ok(p) if p > 0)
}

enum HttpOriginError {
    Invalid,
    ExplicitDefaultPort { scheme: &'static str, port: u16 },
}

/// Extracts the lower-case authority (`host` or `host:port`) from a validated
/// `http://` or `https://` origin URL.
pub(crate) fn extract_http_origin_host(value: &str) -> Option<String> {
    parse_http_origin(value)
        .ok()
        .map(|(_, authority)| authority)
}

/// Extracts the bare lower-case host name (no port, no IPv6 brackets) from a validated
/// `http://` or `https://` origin URL, if it is a valid Lightning Address domain.
fn extract_http_origin_bare_host(value: &str) -> Option<String> {
    let (_, authority) = parse_http_origin(value).ok()?;
    if authority.starts_with('[') {
        return None;
    }
    let host = authority
        .split_once(':')
        .map_or(authority.as_str(), |(h, _)| h);
    if is_valid_lightning_box_domain(host) {
        Some(host.to_string())
    } else {
        None
    }
}

fn is_valid_lightning_box_domain(value: &str) -> bool {
    if value.is_empty() || value.len() > 253 {
        return false;
    }
    let labels_ok = value.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    });
    // A payer's wallet builds `https://<domain>/.well-known/lnurlp/<alias>`, and a URL
    // parser reads a host that ends in a number as an IPv4 address.
    labels_ok && (!host_ends_in_number(value) || value.parse::<std::net::Ipv4Addr>().is_ok())
}

/// The URL standard's ends-in-a-number check: the last label is all decimal digits, or
/// `0x` followed only by hex digits. `0xdunder` is an ordinary name.
fn host_ends_in_number(host: &str) -> bool {
    let last_label = host.rsplit('.').next().unwrap_or(host).to_ascii_lowercase();
    last_label.bytes().all(|b| b.is_ascii_digit())
        || last_label
            .strip_prefix("0x")
            .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn parse_http_origin(value: &str) -> Result<(&'static str, String), HttpOriginError> {
    let (scheme, default_port, rest) = if let Some(rest) = value.strip_prefix("https://") {
        ("https", 443u16, rest)
    } else if let Some(rest) = value.strip_prefix("http://") {
        ("http", 80u16, rest)
    } else {
        return Err(HttpOriginError::Invalid);
    };

    if rest.is_empty()
        || rest.chars().any(char::is_whitespace)
        || rest.contains('@')
        || rest.contains('?')
        || rest.contains('#')
    {
        return Err(HttpOriginError::Invalid);
    }

    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(HttpOriginError::Invalid);
    }

    if let Some(after_open) = authority.strip_prefix('[') {
        let (ipv6, after_close) = after_open.split_once(']').ok_or(HttpOriginError::Invalid)?;
        // Only the canonical spelling is accepted (see `parse_nonzero_port`).
        match ipv6.parse::<std::net::Ipv6Addr>() {
            Ok(addr) if !ipv6.contains('.') && addr.to_string() == ipv6.to_ascii_lowercase() => {}
            _ => return Err(HttpOriginError::Invalid),
        }
        if after_close.is_empty() {
            return Ok((scheme, authority.to_ascii_lowercase()));
        }
        let port_str = after_close
            .strip_prefix(':')
            .ok_or(HttpOriginError::Invalid)?;
        let port = parse_nonzero_port(port_str)?;
        if port == default_port {
            return Err(HttpOriginError::ExplicitDefaultPort { scheme, port });
        }
        return Ok((scheme, authority.to_ascii_lowercase()));
    }

    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };

    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return Err(HttpOriginError::Invalid);
    }

    // A URL parser reads a host whose last label is a number as an IPv4 address and
    // rewrites it (`127.1` becomes `127.0.0.1`), so only the full dotted form is accepted.
    if host_ends_in_number(host) && host.parse::<std::net::Ipv4Addr>().is_err() {
        return Err(HttpOriginError::Invalid);
    }

    match port_opt {
        None => Ok((scheme, authority.to_ascii_lowercase())),
        Some(p) => {
            let port = parse_nonzero_port(p)?;
            if port == default_port {
                return Err(HttpOriginError::ExplicitDefaultPort { scheme, port });
            }
            Ok((scheme, authority.to_ascii_lowercase()))
        }
    }
}

/// Wallets take the signed `domain` from a URL parser, which rewrites the host and port
/// into one canonical spelling (`:08443` becomes `:8443`, an IPv6 address is compressed).
/// A `publicDomain` spelt any other way would never match what wallets sign, so it is
/// refused at startup.
fn parse_nonzero_port(raw: &str) -> Result<u16, HttpOriginError> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HttpOriginError::Invalid);
    }
    match raw.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(HttpOriginError::Invalid),
    }
}

fn is_valid_ip_or_cidr(value: &str) -> bool {
    if let Some((ip_str, prefix_str)) = value.split_once('/') {
        let Ok(ip) = ip_str.parse::<IpAddr>() else {
            return false;
        };
        let Ok(prefix) = prefix_str.parse::<u8>() else {
            return false;
        };
        match ip {
            IpAddr::V4(_) => prefix <= 32,
            IpAddr::V6(_) => prefix <= 128,
        }
    } else {
        value.parse::<IpAddr>().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE_CONFIG: &str = include_str!("../../../config.example.json");

    #[test]
    fn example_config_passes_validation() {
        let cfg = Config::parse_json(EXAMPLE_CONFIG).expect("config.example.json must be valid");
        assert!(cfg.channel.opening_enabled);
        assert_eq!(cfg.on_chain_fee.user_fee_percent, 100);
        assert_eq!(cfg.receive.extra_channel_capacity_sat, 10_000);
        assert_eq!(cfg.invoice.expiry_secs, 600);
        assert_eq!(cfg.invoice.final_cltv_delta, 144);
        assert_eq!(cfg.invoice.max_hold_secs, 60);
        assert_eq!(cfg.invoice.min_htlc_expiry_blocks, 40);
        assert!(cfg.node_policy.reject_public_to_public_forwards);
    }

    #[test]
    fn requires_node_policy_reject_public_to_public_forwards_field() {
        let mut val: serde_json::Value = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        val.as_object_mut().unwrap().remove("nodePolicy");
        let err = Config::parse_json(&val.to_string()).unwrap_err();
        assert!(matches!(err, ConfigError::ParseJson { .. }));

        let mut val: serde_json::Value = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        val["nodePolicy"]
            .as_object_mut()
            .unwrap()
            .remove("rejectPublicToPublicForwards");
        let err = Config::parse_json(&val.to_string()).unwrap_err();
        assert!(matches!(err, ConfigError::ParseJson { .. }));

        let mut val: serde_json::Value = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        val["nodePolicy"]
            .as_object_mut()
            .unwrap()
            .insert("unexpected".to_string(), serde_json::json!(true));
        let err = Config::parse_json(&val.to_string()).unwrap_err();
        assert!(matches!(err, ConfigError::ParseJson { .. }));
    }

    #[test]
    fn requires_channel_opening_enabled_field() {
        let mut val: serde_json::Value = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        val["channel"]
            .as_object_mut()
            .unwrap()
            .remove("openingEnabled");
        let err = Config::parse_json(&val.to_string()).unwrap_err();
        assert!(matches!(err, ConfigError::ParseJson { .. }));
    }

    #[test]
    fn rejects_unknown_fields() {
        let mut val: serde_json::Value = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        val.as_object_mut()
            .unwrap()
            .insert("unexpectedKey".to_string(), serde_json::json!(true));
        let err = Config::parse_json(&val.to_string()).unwrap_err();
        assert!(matches!(err, ConfigError::ParseJson { .. }));
    }

    #[test]
    fn collects_multiple_money_and_safety_violations() {
        let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
        cfg.public_domain = "ftp://example.com".to_string();
        cfg.database_path = ":memory:".to_string();
        cfg.on_chain_fee.user_fee_percent = 101;
        cfg.receive.min_payment_fee_multiplier = 1;
        cfg.receive.extra_channel_capacity_sat = 0;
        cfg.purchase.min_channel_capacity_sat = 10_000;
        cfg.purchase.max_channel_capacity_sat = 5_000;
        cfg.purchase.base_fee_sat = (i64::MAX as u64) / 1_000;
        cfg.purchase.fee_rate_ppm = 1_000_001;
        cfg.invoice.min_htlc_expiry_blocks = cfg.invoice.final_cltv_delta + 1;
        cfg.invoice.max_hold_secs = cfg.invoice.expiry_secs + 1;
        cfg.lnd.call_timeout_secs = 0;

        let err = cfg.validate().unwrap_err();
        let ConfigError::Validation(problems) = err else {
            panic!("expected validation error");
        };
        // Every violation is reported together in one pass.
        assert!(
            problems.len() >= 11,
            "expected all violations, got {problems:#?}"
        );
        assert!(problems.iter().any(|p| p.contains("publicDomain")));
        assert!(problems.iter().any(|p| p.contains("databasePath")));
        assert!(problems.iter().any(|p| p.contains("userFeePercent")));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("minPaymentFeeMultiplier"))
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("extraChannelCapacitySat"))
        );
        assert!(problems.iter().any(|p| p.contains("minChannelCapacitySat")));
        assert!(problems.iter().any(|p| p.contains("maxChannelCapacitySat")));
        assert!(problems.iter().any(|p| p.contains("feeRatePpm")));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("maximum purchase invoice amount"))
        );
        assert!(problems.iter().any(|p| p.contains("minHtlcExpiryBlocks")));
        assert!(problems.iter().any(|p| p.contains("maxHoldSecs")));
        assert!(problems.iter().any(|p| p.contains("callTimeoutSecs")));

        // SQLite URI and empty databasePath are also rejected.
        for bad_db in ["", "   ", ":memory:", "file:dunder.db?mode=memory"] {
            let mut db_cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
            db_cfg.database_path = bad_db.to_string();
            assert!(
                db_cfg.validate().is_err(),
                "expected databasePath {bad_db:?} to be rejected"
            );
        }
    }

    #[test]
    fn load_file_resolves_relative_database_path_against_config_dir() {
        let dir = std::env::temp_dir().join(format!(
            "dunder-cfg-path-{}",
            crate::random::random_hex::<8>().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        // The example config has no dashboard section (the dashboard is opt-in, so that the
        // quick start works without building it), and that parses as `None`.
        assert!(
            Config::parse_json(EXAMPLE_CONFIG)
                .unwrap()
                .dashboard
                .is_none()
        );
        let mut with_dash: serde_json::Value = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        with_dash["dashboard"] = serde_json::json!({ "dir": "./dashboard/dist" });
        fs::write(&cfg_path, with_dash.to_string()).unwrap();

        let loaded = Config::load_file(&cfg_path).unwrap();
        assert_eq!(Path::new(&loaded.database_path), dir.join("dunder.db"));
        assert_eq!(
            loaded.dashboard.as_ref().map(|d| Path::new(&d.dir)),
            Some(dir.join("dashboard/dist").as_path())
        );

        let mut bad_dash: serde_json::Value = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        bad_dash["dashboard"] = serde_json::json!({ "dir": "   " });
        assert!(Config::parse_json(&bad_dash.to_string()).is_err());

        let mut extra_dash: serde_json::Value = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        extra_dash["dashboard"] = serde_json::json!({ "dir": "./dist", "extra": true });
        assert!(Config::parse_json(&extra_dash.to_string()).is_err());

        // Invalid databasePath values like :memory: are rejected before resolution.
        let mut val: serde_json::Value = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        val.as_object_mut()
            .unwrap()
            .insert("databasePath".to_string(), serde_json::json!(":memory:"));
        fs::write(&cfg_path, val.to_string()).unwrap();
        assert!(Config::load_file(&cfg_path).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_receive_capacity_below_lnd_minimum() {
        let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
        cfg.receive.max_payment_sat = 5_000;
        cfg.receive.extra_channel_capacity_sat = 10_000;
        let err = cfg.validate().unwrap_err();
        let ConfigError::Validation(problems) = err else {
            panic!("expected validation error");
        };
        assert!(
            problems
                .iter()
                .any(|p| p.contains("receive channel capacity"))
        );
    }

    #[test]
    fn enforces_minimum_extra_channel_capacity() {
        let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
        cfg.receive.extra_channel_capacity_sat = MIN_EXTRA_CHANNEL_CAPACITY_SAT - 1;
        let ConfigError::Validation(problems) = cfg.validate().unwrap_err() else {
            panic!("expected validation error");
        };
        assert!(
            problems
                .iter()
                .any(|p| p.contains("extraChannelCapacitySat") && p.contains("10000"))
        );

        cfg.receive.extra_channel_capacity_sat = MIN_EXTRA_CHANNEL_CAPACITY_SAT;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn enforces_lnd_invoice_expiry_and_cltv_bounds() {
        let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
        cfg.invoice.expiry_secs = MAX_LND_INVOICE_EXPIRY_SECS + 1;
        let ConfigError::Validation(problems) = cfg.validate().unwrap_err() else {
            panic!("expected validation error");
        };
        assert!(problems.iter().any(|p| p.contains("invoice.expirySecs")));

        cfg.invoice.expiry_secs = MAX_LND_INVOICE_EXPIRY_SECS;
        assert!(cfg.validate().is_ok());

        // Below lnd's MinCLTVDelta (24) and above MaxFinalCltvDelta (65535) are rejected.
        cfg.invoice.min_htlc_expiry_blocks = 20;
        cfg.invoice.final_cltv_delta = MIN_LND_FINAL_CLTV_DELTA - 1;
        let ConfigError::Validation(low_problems) = cfg.validate().unwrap_err() else {
            panic!("expected validation error");
        };
        assert!(
            low_problems
                .iter()
                .any(|p| p.contains("invoice.finalCltvDelta"))
        );

        cfg.invoice.final_cltv_delta = MAX_LND_FINAL_CLTV_DELTA + 1;
        let ConfigError::Validation(high_problems) = cfg.validate().unwrap_err() else {
            panic!("expected validation error");
        };
        assert!(
            high_problems
                .iter()
                .any(|p| p.contains("invoice.finalCltvDelta"))
        );

        // Exact lnd bounds pass.
        cfg.invoice.final_cltv_delta = MIN_LND_FINAL_CLTV_DELTA;
        assert!(cfg.validate().is_ok());
        cfg.invoice.final_cltv_delta = MAX_LND_FINAL_CLTV_DELTA;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn rejects_public_domain_a_url_parser_would_spell_differently() {
        // A wallet's URL parser turns each of these into another string, so the `domain`
        // it signs would never equal the configured one.
        for bad in [
            "https://dunder.example.com:08443",
            "https://[0:0:0:0:0:0:0:1]:8443",
            "https://[::ffff:1.2.3.4]:8443",
            "https://127.1:8443",
            "https://0x7f.0.0.1:8443",
            "https://dunder.0x7f:8443",
            "https://0x:8443",
        ] {
            let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
            cfg.public_domain = bad.to_string();
            assert!(cfg.validate().is_err(), "{bad:?} must be refused");
        }
        // Not numbers to a URL parser, so they are left alone.
        for good in [
            "http://127.0.0.1:8080",
            "https://0xdunder:8443",
            "https://0x7f.example.com",
            "https://127.0.0.1.nip.io",
        ] {
            let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
            cfg.public_domain = good.to_string();
            assert!(cfg.validate().is_ok(), "{good:?} must be accepted");
        }
    }

    #[test]
    fn rejects_channels_larger_than_lnd_opens_without_wumbo() {
        let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
        cfg.purchase.max_channel_capacity_sat = MAX_LND_CHANNEL_CAPACITY_SAT;
        assert!(cfg.validate().is_ok());
        cfg.purchase.max_channel_capacity_sat = MAX_LND_CHANNEL_CAPACITY_SAT + 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
        cfg.receive.max_payment_sat =
            MAX_LND_CHANNEL_CAPACITY_SAT - cfg.receive.extra_channel_capacity_sat + 1;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_public_domain_with_explicit_default_port() {
        for bad in [
            "https://dunder.example.com:443",
            "https://dunder.example.com:443/",
            "http://dunder.example.com:80",
            "https://[::1]:443",
            "http://[::1]:80",
        ] {
            let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
            cfg.public_domain = bad.to_string();
            let ConfigError::Validation(problems) = cfg.validate().unwrap_err() else {
                panic!("expected validation error for {bad:?}");
            };
            assert!(
                problems
                    .iter()
                    .any(|p| p.contains("publicDomain") && p.contains("drop the port")),
                "expected explicit-default-port error for {bad:?}, got {problems:#?}"
            );
        }

        for good in [
            "https://dunder.example.com",
            "https://dunder.example.com:8443",
            "http://dunder.example.com:8080",
            "https://[::1]:8443",
        ] {
            let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
            cfg.public_domain = good.to_string();
            assert!(
                cfg.validate().is_ok(),
                "expected {good:?} to pass validation"
            );
        }
    }

    #[test]
    fn validates_lightning_box_domain_and_reserved_aliases() {
        // The example ships with Lightning Box off, which means no domain.
        let mut cfg = Config::parse_json(EXAMPLE_CONFIG).unwrap();
        assert_eq!(cfg.lightning_box_domain(), None);
        cfg.lightning_box.as_mut().unwrap().enabled = true;

        // Default domain derives from publicDomain without port.
        assert_eq!(
            cfg.lightning_box_domain().as_deref(),
            Some("dunder.example.com")
        );
        cfg.public_domain = "https://dunder.example.com:8443".to_string();
        assert!(cfg.validate().is_ok());
        assert_eq!(
            cfg.lightning_box_domain().as_deref(),
            Some("dunder.example.com")
        );

        // IPv6 publicDomain without explicit lightningBox.domain is refused when enabled,
        // and accepted once an explicit bare domain is set.
        cfg.public_domain = "https://[::1]:8443".to_string();
        assert!(cfg.validate().is_err());
        cfg.lightning_box.as_mut().unwrap().domain = Some("box.example.com".to_string());
        assert!(cfg.validate().is_ok());
        assert_eq!(
            cfg.lightning_box_domain().as_deref(),
            Some("box.example.com")
        );

        // Invalid lightningBox.domain values are refused.
        for bad_domain in [
            "",
            "Dunder.Example.com",
            "https://dunder.example.com",
            "dunder.example.com:8443",
            "dunder.example.com/path",
            "dunder.example.com ",
            ".dunder.example.com",
            "dunder..example.com",
            "-bad.example.com",
            "[::1]",
            "box.123",
            "box.0x1f",
        ] {
            let mut bad = Config::parse_json(EXAMPLE_CONFIG).unwrap();
            bad.lightning_box.as_mut().unwrap().domain = Some(bad_domain.to_string());
            let ConfigError::Validation(problems) = bad.validate().unwrap_err() else {
                panic!("expected validation error for domain {bad_domain:?}");
            };
            assert!(
                problems.iter().any(|p| p.contains("lightningBox.domain")),
                "expected lightningBox.domain error for {bad_domain:?}, got {problems:#?}"
            );
        }

        // Invalid reservedAliases entry fails with a message naming the entry.
        for bad_alias in ["abc", "bad_alias", "café", "0123456789abcdefg"] {
            let mut bad = Config::parse_json(EXAMPLE_CONFIG).unwrap();
            bad.lightning_box.as_mut().unwrap().reserved_aliases = vec![bad_alias.to_string()];
            let ConfigError::Validation(problems) = bad.validate().unwrap_err() else {
                panic!("expected validation error for reserved alias {bad_alias:?}");
            };
            assert!(
                problems
                    .iter()
                    .any(|p| p.contains("lightningBox.reservedAliases") && p.contains(bad_alias)),
                "expected error naming {bad_alias:?}, got {problems:#?}"
            );
        }

        // maxConnections bounds (1..=100_000, default 10_000).
        let lb_cfg = match cfg.lightning_box.as_mut() {
            Some(lb) => lb,
            None => panic!("example config should include lightningBox"),
        };
        assert_eq!(
            lb_cfg.max_connections,
            DEFAULT_LIGHTNING_BOX_MAX_CONNECTIONS
        );
        for bad_max in [0, MAX_LIGHTNING_BOX_MAX_CONNECTIONS + 1] {
            let mut bad = Config::parse_json(EXAMPLE_CONFIG).unwrap();
            bad.lightning_box.as_mut().unwrap().max_connections = bad_max;
            let ConfigError::Validation(problems) = bad.validate().unwrap_err() else {
                panic!("expected validation error for maxConnections={bad_max}");
            };
            assert!(
                problems
                    .iter()
                    .any(|p| p.contains("lightningBox.maxConnections")),
                "expected lightningBox.maxConnections error for {bad_max}, got {problems:#?}"
            );
        }

        // An absent section switches Lightning Box off as well.
        cfg.lightning_box = None;
        assert_eq!(cfg.lightning_box_domain(), None);
    }

    #[test]
    fn validates_lightning_box_custodial_limits_and_bounds() {
        let base = match Config::parse_json(EXAMPLE_CONFIG) {
            Ok(c) => c,
            Err(err) => panic!("parse example config: {err}"),
        };
        let Some(ref lb) = base.lightning_box else {
            panic!("example config must include lightningBox");
        };
        let Some(ref custodial) = lb.custodial else {
            panic!("example config must include lightningBox.custodial");
        };
        assert!(!custodial.enabled);
        assert!(custodial.withdrawals_enabled);
        assert_eq!(
            custodial.max_unpaid_invoices_per_user,
            DEFAULT_CUSTODIAL_MAX_UNPAID_INVOICES_PER_USER
        );
        assert_eq!(
            custodial.invoices_per_ip_per_minute,
            DEFAULT_CUSTODIAL_INVOICES_PER_IP_PER_MINUTE
        );
        assert_eq!(
            custodial.invoice_expiry_secs,
            DEFAULT_CUSTODIAL_INVOICE_EXPIRY_SECS
        );

        let mut at_max = base.clone();
        if let Some(c) = at_max
            .lightning_box
            .as_mut()
            .and_then(|l| l.custodial.as_mut())
        {
            c.max_payment_sat = MAX_CUSTODIAL_SAFE_SAT;
            c.max_balance_sat = MAX_CUSTODIAL_SAFE_SAT;
            c.max_total_balance_sat = MAX_CUSTODIAL_SAFE_SAT;
            c.invoice_expiry_secs = MIN_CUSTODIAL_INVOICE_EXPIRY_SECS;
        }
        assert!(at_max.validate().is_ok());

        // Ordering, zero, 2^53-1 bound, and expiry bounds are enforced.
        type MutateCustodial = fn(&mut LightningBoxCustodialConfig);
        let bad_cases: &[(&str, MutateCustodial)] = &[
            ("zero maxPaymentSat", |c| c.max_payment_sat = 0),
            ("zero maxBalanceSat", |c| c.max_balance_sat = 0),
            ("zero maxTotalBalanceSat", |c| c.max_total_balance_sat = 0),
            ("maxTotalBalanceSat over 2^53-1 msat", |c| {
                c.max_total_balance_sat = MAX_CUSTODIAL_SAFE_SAT + 1;
            }),
            ("maxPaymentSat > maxBalanceSat", |c| {
                c.max_payment_sat = 200;
                c.max_balance_sat = 100;
                c.max_total_balance_sat = 300;
            }),
            ("maxBalanceSat > maxTotalBalanceSat", |c| {
                c.max_payment_sat = 100;
                c.max_balance_sat = 300;
                c.max_total_balance_sat = 200;
            }),
            ("zero maxUnpaidInvoicesPerUser", |c| {
                c.max_unpaid_invoices_per_user = 0;
            }),
            ("zero invoicesPerIpPerMinute", |c| {
                c.invoices_per_ip_per_minute = 0;
            }),
            ("expiry below 60s", |c| {
                c.invoice_expiry_secs = MIN_CUSTODIAL_INVOICE_EXPIRY_SECS - 1;
            }),
            ("expiry above 86400s", |c| {
                c.invoice_expiry_secs = MAX_CUSTODIAL_INVOICE_EXPIRY_SECS + 1;
            }),
        ];

        for (label, mutate) in bad_cases {
            let mut cfg = base.clone();
            if let Some(c) = cfg
                .lightning_box
                .as_mut()
                .and_then(|l| l.custodial.as_mut())
            {
                mutate(c);
            }
            assert!(cfg.validate().is_err(), "expected config error for {label}");
        }
    }
}
