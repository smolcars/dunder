use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hyper::header::{CONTENT_TYPE, HeaderMap, ORIGIN};

use crate::client_ip::{ClientKey, TrustedProxies};
use crate::db::SESSION_ABSOLUTE_TIMEOUT_SECS;
use crate::hex;

/// Session cookie name using the `__Host-` prefix (`Path=/`, `Secure`, no `Domain`).
pub const SESSION_COOKIE_NAME: &str = "__Host-dunder_session";

/// Lifetime of an in-memory pending LNURL-auth login (5 minutes).
pub const PENDING_LOGIN_TTL: Duration = Duration::from_secs(5 * 60);

/// Maximum number of concurrent pending logins across all clients.
pub const MAX_PENDING_LOGINS: usize = 100;

/// Maximum number of concurrent pending logins per client IP bucket (`ClientKey`).
pub const MAX_PENDING_LOGINS_PER_CLIENT: usize = 5;

/// Maximum UTF-8 byte length of an admin's display name.
pub const MAX_ADMIN_NAME_BYTES: usize = 100;

/// Validates and trims an admin display name.
pub fn validate_admin_name(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ADMIN_NAME_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    Some(trimmed)
}

/// Computes the 64-char lowercase hex SHA-256 hash stored in `admin_session.token_hash`.
pub fn hash_session_token(token_hex: &str) -> String {
    hex::encode(&openssl::sha::sha256(token_hex.as_bytes()))
}

/// Formats the `Set-Cookie` header for a freshly authenticated session.
///
/// Always carries `Secure`, `HttpOnly`, `SameSite=Strict`, `Path=/`, and no `Domain`
/// attribute (matching the `__Host-` cookie prefix requirements).
pub fn build_session_cookie_header(token_hex: &str) -> String {
    format!(
        "{SESSION_COOKIE_NAME}={token_hex}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age={SESSION_ABSOLUTE_TIMEOUT_SECS}"
    )
}

/// Formats the `Set-Cookie` header that clears the session cookie on logout.
pub const fn build_clear_session_cookie_header() -> &'static str {
    "__Host-dunder_session=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0"
}

/// Extracts the `__Host-dunder_session` cookie value from one or more `Cookie` headers.
///
/// Returns `None` if the cookie is absent, appears more than once (ambiguous), is not
/// valid UTF-8, or is not 64 lowercase hex characters.
pub fn extract_session_cookie<'a, I>(cookie_headers: I) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a [u8]>,
{
    let mut found: Option<&'a str> = None;
    for raw_header in cookie_headers {
        let header_str = std::str::from_utf8(raw_header).ok()?;
        for pair in header_str.split(';') {
            let trimmed = pair.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            let Some((name, value)) = trimmed.split_once('=') else {
                continue;
            };
            if name.trim_ascii() == SESSION_COOKIE_NAME {
                if found.is_some() {
                    return None;
                }
                found = Some(value.trim_ascii());
            }
        }
    }
    found.filter(|val| hex::is_lower_hex(val, 64))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossSiteError {
    BadOrigin,
    BadContentType,
}

/// Enforces same-origin and JSON content-type requirements on every non-`GET` admin
/// request, before inspecting the session.
///
/// - Exactly one `Origin` header equal to `expected_origin`.
/// - Exactly one `Content-Type` header with media type `application/json` (optionally
///   with `charset=utf-8`).
pub fn check_same_origin(headers: &HeaderMap, expected_origin: &str) -> Result<(), CrossSiteError> {
    if expected_origin.is_empty() {
        return Err(CrossSiteError::BadOrigin);
    }

    let mut origins = headers.get_all(ORIGIN).iter();
    let Some(first_origin) = origins.next() else {
        return Err(CrossSiteError::BadOrigin);
    };
    if origins.next().is_some() {
        return Err(CrossSiteError::BadOrigin);
    }
    let Ok(origin_str) = first_origin.to_str() else {
        return Err(CrossSiteError::BadOrigin);
    };
    if origin_str != expected_origin {
        return Err(CrossSiteError::BadOrigin);
    }

    let mut content_types = headers.get_all(CONTENT_TYPE).iter();
    let Some(first_ct) = content_types.next() else {
        return Err(CrossSiteError::BadContentType);
    };
    if content_types.next().is_some() {
        return Err(CrossSiteError::BadContentType);
    }
    let Ok(ct_str) = first_ct.to_str() else {
        return Err(CrossSiteError::BadContentType);
    };
    if !is_json_content_type(ct_str) {
        return Err(CrossSiteError::BadContentType);
    }

    Ok(())
}

fn is_json_content_type(raw: &str) -> bool {
    let (media_type, params) = match raw.split_once(';') {
        Some((mt, rest)) => (mt.trim_ascii(), Some(rest)),
        None => (raw.trim_ascii(), None),
    };
    if !media_type.eq_ignore_ascii_case("application/json") {
        return false;
    }
    let Some(params) = params else {
        return true;
    };
    let mut saw_param = false;
    for param in params.split(';') {
        let param = param.trim_ascii();
        if param.is_empty() {
            return false;
        }
        saw_param = true;
        let Some((key, val)) = param.split_once('=') else {
            return false;
        };
        if !key.trim_ascii().eq_ignore_ascii_case("charset") {
            return false;
        }
        let val = val.trim_ascii();
        let unquoted = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(val);
        if !unquoted.eq_ignore_ascii_case("utf-8") {
            return false;
        }
    }
    saw_param
}

/// Returns true iff the request arrived from a peer in `trusted_proxies` and carries a
/// single `X-Forwarded-Proto: https` header.
pub fn is_https_via_trusted_proxy(
    peer_ip: IpAddr,
    headers: &HeaderMap,
    trusted_proxies: &TrustedProxies,
) -> bool {
    if !trusted_proxies.contains(peer_ip) {
        return false;
    }
    let mut protos = headers.get_all("x-forwarded-proto").iter();
    let Some(first) = protos.next() else {
        return false;
    };
    if protos.next().is_some() {
        return false;
    }
    let Ok(proto_str) = first.to_str() else {
        return false;
    };
    proto_str.trim_ascii().eq_ignore_ascii_case("https")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartLoginError {
    TooManyGlobal,
    TooManyForClient,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollLoginOutcome {
    Pending,
    Approved { pubkey: String },
    UnknownOrExpired,
}

struct PendingLogin {
    k1: String,
    client: ClientKey,
    expires_at: Instant,
    approved_pubkey: Option<String>,
}

struct PendingLoginInner {
    by_token: HashMap<String, PendingLogin>,
    /// Active (unapproved) `k1` -> `token`. Removed on approval or expiry so a `k1`
    /// approves at most one login and cannot be reused.
    by_k1: HashMap<String, String>,
}

/// Bounded in-memory store for LNURL-auth logins in progress.
///
/// Each login has two independent 32-byte random secrets: `k1` (shown in the QR code and
/// signed by the wallet) and `token` (returned only to the browser that started the login
/// and used to poll `/admin/api/login/complete`). Expired entries are swept on each call.
pub struct PendingLoginStore {
    max_total: usize,
    max_per_client: usize,
    ttl: Duration,
    inner: Mutex<PendingLoginInner>,
}

impl PendingLoginStore {
    pub fn new(max_total: usize, max_per_client: usize, ttl: Duration) -> Self {
        Self {
            max_total,
            max_per_client,
            ttl,
            inner: Mutex::new(PendingLoginInner {
                by_token: HashMap::new(),
                by_k1: HashMap::new(),
            }),
        }
    }

    pub fn ttl_secs(&self) -> u64 {
        self.ttl.as_secs()
    }

    pub fn start(
        &self,
        client: ClientKey,
        k1: String,
        token: String,
    ) -> Result<(), StartLoginError> {
        self.start_at(client, k1, token, Instant::now())
    }

    pub fn start_at(
        &self,
        client: ClientKey,
        k1: String,
        token: String,
        now: Instant,
    ) -> Result<(), StartLoginError> {
        let mut inner = self.lock();
        sweep_locked(&mut inner, now);

        if inner.by_token.len() >= self.max_total {
            return Err(StartLoginError::TooManyGlobal);
        }
        let client_count = inner
            .by_token
            .values()
            .filter(|entry| entry.client == client)
            .count();
        if client_count >= self.max_per_client {
            return Err(StartLoginError::TooManyForClient);
        }

        let expires_at = now + self.ttl;
        inner.by_k1.insert(k1.clone(), token.clone());
        inner.by_token.insert(
            token,
            PendingLogin {
                k1,
                client,
                expires_at,
                approved_pubkey: None,
            },
        );
        Ok(())
    }

    /// Returns true if `k1` belongs to an unexpired, not-yet-approved pending login.
    pub fn has_unapproved_k1(&self, k1: &str) -> bool {
        self.has_unapproved_k1_at(k1, Instant::now())
    }

    pub fn has_unapproved_k1_at(&self, k1: &str, now: Instant) -> bool {
        let mut inner = self.lock();
        sweep_locked(&mut inner, now);
        inner
            .by_k1
            .get(k1)
            .and_then(|token| inner.by_token.get(token))
            .is_some_and(|entry| entry.approved_pubkey.is_none() && entry.expires_at > now)
    }

    /// Atomically marks the pending login for `k1` as approved by `pubkey` and retires
    /// `k1` so it can never be used again. Returns `false` if `k1` was unknown, expired,
    /// or already used.
    pub fn approve_k1(&self, k1: &str, pubkey: String) -> bool {
        self.approve_k1_at(k1, pubkey, Instant::now())
    }

    pub fn approve_k1_at(&self, k1: &str, pubkey: String, now: Instant) -> bool {
        let mut inner = self.lock();
        sweep_locked(&mut inner, now);
        let Some(token) = inner.by_k1.remove(k1) else {
            return false;
        };
        let Some(entry) = inner.by_token.get_mut(&token) else {
            return false;
        };
        if entry.approved_pubkey.is_some() || entry.expires_at <= now {
            return false;
        }
        entry.approved_pubkey = Some(pubkey);
        true
    }

    /// Checks a browser `token`. If still awaiting wallet approval, keeps it and returns
    /// [`PollLoginOutcome::Pending`]. If approved, removes it atomically and returns
    /// [`PollLoginOutcome::Approved`].
    pub fn poll_or_take(&self, token: &str) -> PollLoginOutcome {
        self.poll_or_take_at(token, Instant::now())
    }

    pub fn poll_or_take_at(&self, token: &str, now: Instant) -> PollLoginOutcome {
        let mut inner = self.lock();
        sweep_locked(&mut inner, now);
        let Some(entry) = inner.by_token.get(token) else {
            return PollLoginOutcome::UnknownOrExpired;
        };
        if entry.approved_pubkey.is_none() {
            return PollLoginOutcome::Pending;
        }
        let Some(removed) = inner.by_token.remove(token) else {
            return PollLoginOutcome::UnknownOrExpired;
        };
        inner.by_k1.remove(&removed.k1);
        match removed.approved_pubkey {
            Some(pubkey) => PollLoginOutcome::Approved { pubkey },
            None => PollLoginOutcome::UnknownOrExpired,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PendingLoginInner> {
        self.inner.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned pending-login mutex");
            poisoned.into_inner()
        })
    }
}

fn sweep_locked(inner: &mut PendingLoginInner, now: Instant) {
    let mut expired_k1s = Vec::new();
    inner.by_token.retain(|_, entry| {
        if entry.expires_at <= now {
            expired_k1s.push(entry.k1.clone());
            false
        } else {
            true
        }
    });
    for k1 in expired_k1s {
        inner.by_k1.remove(&k1);
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use hyper::header::{HeaderName, HeaderValue};

    use super::*;

    fn client(ip: &str) -> ClientKey {
        ClientKey::from_ip(ip.parse::<IpAddr>().unwrap())
    }

    fn hex64(byte: u8) -> String {
        hex::encode(&[byte; 32])
    }

    #[test]
    fn cross_site_check_enforces_exact_origin_and_json_content_type() {
        let expected = "https://dunder.example.com";

        let make_headers = |origin: Option<&str>, ct: Option<&str>| {
            let mut h = HeaderMap::new();
            if let Some(o) = origin {
                h.insert(ORIGIN, HeaderValue::from_str(o).unwrap());
            }
            if let Some(c) = ct {
                h.insert(CONTENT_TYPE, HeaderValue::from_str(c).unwrap());
            }
            h
        };

        // Exact origin + application/json (with or without utf-8 charset) passes.
        assert_eq!(
            check_same_origin(
                &make_headers(Some("https://dunder.example.com"), Some("application/json")),
                expected,
            ),
            Ok(())
        );
        assert_eq!(
            check_same_origin(
                &make_headers(
                    Some("https://dunder.example.com"),
                    Some("Application/JSON; charset=utf-8"),
                ),
                expected,
            ),
            Ok(())
        );
        assert_eq!(
            check_same_origin(
                &make_headers(
                    Some("https://dunder.example.com"),
                    Some(r#"application/json; charset="UTF-8""#),
                ),
                expected,
            ),
            Ok(())
        );

        // Missing Origin is refused.
        assert_eq!(
            check_same_origin(&make_headers(None, Some("application/json")), expected),
            Err(CrossSiteError::BadOrigin)
        );

        // Sibling subdomain, scheme mismatch, trailing slash, null origin are all refused.
        for bad_origin in [
            "https://other.dunder.example.com",
            "https://sibling.example.com",
            "http://dunder.example.com",
            "https://dunder.example.com/",
            "https://dunder.example.com:8443",
            "null",
        ] {
            assert_eq!(
                check_same_origin(
                    &make_headers(Some(bad_origin), Some("application/json")),
                    expected,
                ),
                Err(CrossSiteError::BadOrigin),
                "expected origin {bad_origin:?} to be refused"
            );
        }

        // Duplicate Origin header is refused even if both match.
        let mut dup_origin = make_headers(Some(expected), Some("application/json"));
        dup_origin.append(
            ORIGIN,
            HeaderValue::from_static("https://dunder.example.com"),
        );
        assert_eq!(
            check_same_origin(&dup_origin, expected),
            Err(CrossSiteError::BadOrigin)
        );

        // Missing or wrong Content-Type is refused.
        assert_eq!(
            check_same_origin(&make_headers(Some(expected), None), expected),
            Err(CrossSiteError::BadContentType)
        );
        for bad_ct in [
            "text/plain",
            "application/x-www-form-urlencoded",
            "multipart/form-data",
            "application/json; charset=latin1",
            "application/json; foo=bar",
            "application/json;",
        ] {
            assert_eq!(
                check_same_origin(&make_headers(Some(expected), Some(bad_ct)), expected),
                Err(CrossSiteError::BadContentType),
                "expected content-type {bad_ct:?} to be refused"
            );
        }
    }

    #[test]
    fn https_proxy_check_requires_trusted_peer_and_single_https_header() {
        let proxies = TrustedProxies::from_config(&["127.0.0.1".to_string()]).unwrap();
        let trusted: IpAddr = "127.0.0.1".parse().unwrap();
        let untrusted: IpAddr = "198.51.100.10".parse().unwrap();
        let xfp = HeaderName::from_static("x-forwarded-proto");

        let mut h = HeaderMap::new();
        h.insert(xfp.clone(), HeaderValue::from_static("https"));
        assert!(is_https_via_trusted_proxy(trusted, &h, &proxies));
        assert!(!is_https_via_trusted_proxy(untrusted, &h, &proxies));

        // Missing header, http, comma-separated, or duplicate headers are all refused.
        assert!(!is_https_via_trusted_proxy(
            trusted,
            &HeaderMap::new(),
            &proxies
        ));
        for bad in ["http", "https, http", "http, https", ""] {
            let mut bad_h = HeaderMap::new();
            bad_h.insert(xfp.clone(), HeaderValue::from_str(bad).unwrap());
            assert!(!is_https_via_trusted_proxy(trusted, &bad_h, &proxies));
        }
        let mut dup = h.clone();
        dup.append(xfp, HeaderValue::from_static("https"));
        assert!(!is_https_via_trusted_proxy(trusted, &dup, &proxies));
    }

    #[test]
    fn cookie_parser_extracts_valid_host_cookie_and_rejects_bad_or_duplicate() {
        let tok = hex64(0xab);
        let valid = format!("other=1; {SESSION_COOKIE_NAME}={tok}; theme=dark");
        assert_eq!(
            extract_session_cookie([valid.as_bytes()]),
            Some(tok.as_str())
        );

        // Split across multiple Cookie headers works.
        let h1 = b"foo=bar".as_slice();
        let h2 = format!("{SESSION_COOKIE_NAME}={tok}");
        assert_eq!(
            extract_session_cookie([h1, h2.as_bytes()]),
            Some(tok.as_str())
        );

        // Duplicate session cookie is refused.
        let dup = format!("{SESSION_COOKIE_NAME}={tok}; {SESSION_COOKIE_NAME}={tok}");
        assert_eq!(extract_session_cookie([dup.as_bytes()]), None);

        // Wrong length, uppercase hex, or missing cookie -> None.
        let short = format!("{SESSION_COOKIE_NAME}=abcd");
        let upper = format!("{SESSION_COOKIE_NAME}={}", tok.to_ascii_uppercase());
        assert_eq!(extract_session_cookie([short.as_bytes()]), None);
        assert_eq!(extract_session_cookie([upper.as_bytes()]), None);
        assert_eq!(extract_session_cookie([b"other=1".as_slice()]), None);
        assert_eq!(extract_session_cookie([[0xff, 0xfe].as_slice()]), None);
    }

    #[test]
    fn pending_logins_enforce_single_use_k1_token_isolation_caps_and_expiry() {
        let store = PendingLoginStore::new(3, 2, Duration::from_secs(300));
        let t0 = Instant::now();
        let c1 = client("203.0.113.1");
        let c2 = client("203.0.113.2");
        let c3 = client("203.0.113.3");

        let k1_a = hex64(0x01);
        let tok_a = hex64(0x11);
        let k1_b = hex64(0x02);
        let tok_b = hex64(0x12);
        let k1_c = hex64(0x03);
        let tok_c = hex64(0x13);
        let k1_d = hex64(0x04);
        let tok_d = hex64(0x14);

        // Per-client cap = 2.
        assert_eq!(store.start_at(c1, k1_a.clone(), tok_a.clone(), t0), Ok(()));
        assert_eq!(store.start_at(c1, k1_b.clone(), tok_b.clone(), t0), Ok(()));
        assert_eq!(
            store.start_at(c1, k1_c.clone(), tok_c.clone(), t0),
            Err(StartLoginError::TooManyForClient)
        );

        // Global cap = 3.
        assert_eq!(store.start_at(c2, k1_c.clone(), tok_c.clone(), t0), Ok(()));
        assert_eq!(
            store.start_at(c3, k1_d.clone(), tok_d.clone(), t0),
            Err(StartLoginError::TooManyGlobal)
        );

        // Approving k1_a approves only tok_a, never tok_b.
        assert_eq!(store.poll_or_take_at(&tok_a, t0), PollLoginOutcome::Pending);
        assert_eq!(store.poll_or_take_at(&tok_b, t0), PollLoginOutcome::Pending);
        assert!(store.has_unapproved_k1_at(&k1_a, t0));
        assert!(store.approve_k1_at(&k1_a, "pk-admin".to_string(), t0));

        // Same k1 cannot approve a second time.
        assert!(!store.has_unapproved_k1_at(&k1_a, t0));
        assert!(!store.approve_k1_at(&k1_a, "pk-admin".to_string(), t0));

        // tok_b is still pending (token of login B cannot complete login A).
        assert_eq!(store.poll_or_take_at(&tok_b, t0), PollLoginOutcome::Pending);

        // tok_a completes once and is consumed.
        assert_eq!(
            store.poll_or_take_at(&tok_a, t0),
            PollLoginOutcome::Approved {
                pubkey: "pk-admin".to_string()
            }
        );
        assert_eq!(
            store.poll_or_take_at(&tok_a, t0),
            PollLoginOutcome::UnknownOrExpired
        );

        // Expiry cleans up remaining entries and frees both global and per-client slots.
        let after_ttl = t0 + Duration::from_secs(300);
        assert!(!store.has_unapproved_k1_at(&k1_b, after_ttl));
        assert!(!store.approve_k1_at(&k1_b, "pk-admin".to_string(), after_ttl));
        assert_eq!(
            store.poll_or_take_at(&tok_b, after_ttl),
            PollLoginOutcome::UnknownOrExpired
        );
        assert_eq!(store.start_at(c1, k1_d, tok_d, after_ttl), Ok(()));
    }
}
