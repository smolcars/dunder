use std::fmt;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use log::LevelFilter;
use serde::{Deserialize, Serialize};

use crate::logging;

/// Minimum channel funding size accepted by lnd (20,000 sat).
pub const MIN_LND_CHANNEL_CAPACITY_SAT: u64 = 20_000;
/// Maximum wumbo channel funding size accepted by lnd (10 BTC = 1,000,000,000 sat).
pub const MAX_LND_CHANNEL_CAPACITY_SAT: u64 = 1_000_000_000;
/// Maximum parts-per-million rate (100%).
pub const MAX_FEE_RATE_PPM: u64 = 1_000_000;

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
    #[serde(default)]
    pub reject_public_to_public_forwards: bool,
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
    pub zero_conf: bool,
    pub taproot: bool,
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
        let db_path = Path::new(&config.database_path);
        if !db_path.is_absolute() {
            let abs_config = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
            if let Some(config_dir) = abs_config.parent() {
                let joined = config_dir.join(db_path);
                let resolved = std::path::absolute(&joined).unwrap_or(joined);
                config.database_path = resolved.to_string_lossy().into_owned();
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

    /// Validates all fields and returns every detected error together.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut errors = Vec::new();

        if self.listen_addr.parse::<SocketAddr>().is_err() {
            errors.push(format!(
                "listenAddr must be a valid host:port socket address, got {:?}",
                self.listen_addr
            ));
        }

        if !is_valid_http_origin(&self.public_domain) {
            errors.push(format!(
                "publicDomain must be a valid http:// or https:// URL with a host, got {:?}",
                self.public_domain
            ));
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
        if self.on_chain_fee.max_fee_rate_sat_per_vbyte == 0 {
            errors.push("onChainFee.maxFeeRateSatPerVbyte must be greater than zero".to_string());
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
        if self.receive.extra_channel_capacity_sat == 0 {
            errors.push(
                "receive.extraChannelCapacitySat must be greater than zero so push_sat < capacity_sat"
                    .to_string(),
            );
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
        if self.invoice.expiry_secs == 0 {
            errors.push("invoice.expirySecs must be greater than zero".to_string());
        }
        if self.invoice.final_cltv_delta == 0 {
            errors.push("invoice.finalCltvDelta must be greater than zero".to_string());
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
        if self.invoice.min_htlc_expiry_blocks == 0 {
            errors.push("invoice.minHtlcExpiryBlocks must be greater than zero".to_string());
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

fn is_valid_http_origin(value: &str) -> bool {
    extract_http_origin_host(value).is_some()
}

/// Extracts the lower-case authority (`host` or `host:port`) from a validated
/// `http://` or `https://` origin URL.
pub(crate) fn extract_http_origin_host(value: &str) -> Option<String> {
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))?;

    if rest.is_empty()
        || rest.chars().any(char::is_whitespace)
        || rest.contains('@')
        || rest.contains('?')
        || rest.contains('#')
    {
        return None;
    }

    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }

    if let Some(after_open) = authority.strip_prefix('[') {
        let (ipv6, after_close) = after_open.split_once(']')?;
        if ipv6.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        if after_close.is_empty() {
            return Some(authority.to_ascii_lowercase());
        }
        let port_str = after_close.strip_prefix(':')?;
        if !matches!(port_str.parse::<u16>(), Ok(p) if p > 0) {
            return None;
        }
        return Some(authority.to_ascii_lowercase());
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
        return None;
    }

    match port_opt {
        None => Some(authority.to_ascii_lowercase()),
        Some(p) if matches!(p.parse::<u16>(), Ok(port) if port > 0) => {
            Some(authority.to_ascii_lowercase())
        }
        Some(_) => None,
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
        assert_eq!(cfg.on_chain_fee.user_fee_percent, 100);
        assert_eq!(cfg.receive.extra_channel_capacity_sat, 10_000);
        assert_eq!(cfg.invoice.expiry_secs, 600);
        assert_eq!(cfg.invoice.final_cltv_delta, 144);
        assert_eq!(cfg.invoice.max_hold_secs, 60);
        assert_eq!(cfg.invoice.min_htlc_expiry_blocks, 40);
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
        fs::write(&cfg_path, EXAMPLE_CONFIG).unwrap();

        let loaded = Config::load_file(&cfg_path).unwrap();
        assert_eq!(Path::new(&loaded.database_path), dir.join("dunder.db"));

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
}
