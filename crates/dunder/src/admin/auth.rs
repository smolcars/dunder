use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;

use hyper::Method;
use hyper::header::{CONTENT_TYPE, HeaderMap, ORIGIN};
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::sign::Signer;

use crate::client_ip::TrustedProxies;
use crate::db::SESSION_ABSOLUTE_TIMEOUT_SECS;
use crate::{hex, time};

/// Session cookie name using the `__Host-` prefix (`Path=/`, `Secure`, no `Domain`).
pub const SESSION_COOKIE_NAME: &str = "__Host-dunder_session";

/// Lifetime of an LNURL-auth login challenge and of a recorded wallet approval (5 minutes).
pub const LOGIN_TTL_SECS: i64 = 5 * 60;

/// Maximum number of active approval / used-challenge entries held in memory at once.
/// Only a valid admin wallet signature can add an entry.
pub const MAX_LOGIN_APPROVALS: usize = 1_000;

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

/// Outcome of checking `Sec-Fetch-Site` on an authenticated admin request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchSiteDecision {
    /// Request is proven to originate from our own origin (`GET` with
    /// `Sec-Fetch-Site: same-origin`, or a non-`GET` that already passed the `Origin`
    /// check): allow and refresh `last_seen_at`.
    AllowAndRefresh,
    /// Request is allowed (`GET` with `Sec-Fetch-Site: none` or header absent), but does
    /// not prove same-origin and must not refresh `last_seen_at`.
    AllowWithoutRefresh,
    /// Request carried a disallowed `Sec-Fetch-Site` header (such as `same-site` or
    /// `cross-site`, or duplicate/non-UTF-8 headers) and must be refused before session
    /// lookup.
    Refuse,
}

/// Checks `Sec-Fetch-Site` for an authenticated admin request before session lookup.
///
/// - Any present `Sec-Fetch-Site` value other than a single `same-origin` or `none`
///   (including `same-site`, `cross-site`, duplicate headers, or non-UTF-8 bytes) returns
///   [`FetchSiteDecision::Refuse`].
/// - Non-`GET` requests have already passed [`check_same_origin`], so they refresh
///   `last_seen_at` unless refused by `Sec-Fetch-Site`.
/// - `GET` requests refresh `last_seen_at` only when `Sec-Fetch-Site: same-origin`.
pub fn check_authenticated_fetch_site(method: &Method, headers: &HeaderMap) -> FetchSiteDecision {
    let mut values = headers.get_all("sec-fetch-site").iter();
    match values.next() {
        None => {
            if *method == Method::GET {
                FetchSiteDecision::AllowWithoutRefresh
            } else {
                FetchSiteDecision::AllowAndRefresh
            }
        }
        Some(first) => {
            if values.next().is_some() {
                return FetchSiteDecision::Refuse;
            }
            let Ok(raw) = first.to_str() else {
                return FetchSiteDecision::Refuse;
            };
            match raw {
                "same-origin" => FetchSiteDecision::AllowAndRefresh,
                "none" => {
                    if *method == Method::GET {
                        FetchSiteDecision::AllowWithoutRefresh
                    } else {
                        FetchSiteDecision::AllowAndRefresh
                    }
                }
                _ => FetchSiteDecision::Refuse,
            }
        }
    }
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

/// Computes `k1 = HMAC-SHA256(secret, token || expires_at_be_bytes)` for stateless
/// LNURL-auth login challenges.
pub fn derive_login_k1(
    secret: &[u8; 32],
    token: &[u8; 32],
    expires_at: i64,
) -> Result<[u8; 32], openssl::error::ErrorStack> {
    let key = PKey::hmac(secret)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &key)?;
    signer.update(token)?;
    signer.update(&expires_at.to_be_bytes())?;
    let mut out = [0u8; 32];
    let written = signer.sign(&mut out)?;
    debug_assert_eq!(written, 32);
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginChallenge {
    pub k1: [u8; 32],
    pub expires_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordApprovalError {
    AlreadyUsedOrApproved,
    CapacityReached,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompleteLoginOutcome {
    Pending,
    Approved { pubkey: String },
    InvalidOrExpired,
}

enum K1Entry {
    /// Approved by an admin wallet at `approved_at` (Unix seconds), awaiting
    /// `/admin/api/login/complete`. Dropped `ttl_secs` after `approved_at`.
    Approved { pubkey: String, approved_at: i64 },
    /// Already consumed by `/admin/api/login/complete`. Retained until the login's
    /// `expires_at` so neither a replayed callback nor a second `complete` can reuse `k1`.
    Used { expires_at: i64 },
}

/// Stateless challenge deriver + bounded in-memory approval map for LNURL-auth logins.
///
/// Starting a login stores no server state: `k1` is `HMAC-SHA256(secret, token || expires_at)`
/// using a random 32-byte in-memory secret generated at startup. Only a wallet callback
/// bearing a valid secp256k1 signature from a configured admin can insert an entry into the
/// map.
pub struct LoginApprovalStore {
    secret: [u8; 32],
    max_entries: usize,
    ttl_secs: i64,
    entries: Mutex<HashMap<[u8; 32], K1Entry>>,
}

impl LoginApprovalStore {
    pub fn new(secret: [u8; 32], max_entries: usize, ttl_secs: i64) -> Self {
        Self {
            secret,
            max_entries,
            ttl_secs,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn ttl_secs(&self) -> i64 {
        self.ttl_secs
    }

    /// Derives a login challenge `(k1, expires_at)` without storing any state.
    pub fn start_challenge(
        &self,
        token: &[u8; 32],
    ) -> Result<LoginChallenge, openssl::error::ErrorStack> {
        self.start_challenge_at(token, time::unix_now_secs())
    }

    pub fn start_challenge_at(
        &self,
        token: &[u8; 32],
        now: i64,
    ) -> Result<LoginChallenge, openssl::error::ErrorStack> {
        let expires_at = now.saturating_add(self.ttl_secs);
        let k1 = derive_login_k1(&self.secret, token, expires_at)?;
        Ok(LoginChallenge { k1, expires_at })
    }

    /// Records a verified admin wallet approval for `k1`.
    ///
    /// Refuses if `k1` is already approved or marked used, or if the approval map is full.
    pub fn record_approval(&self, k1: [u8; 32], pubkey: String) -> Result<(), RecordApprovalError> {
        self.record_approval_at(k1, pubkey, time::unix_now_secs())
    }

    pub fn record_approval_at(
        &self,
        k1: [u8; 32],
        pubkey: String,
        now: i64,
    ) -> Result<(), RecordApprovalError> {
        let mut entries = self.lock();
        sweep_entries(&mut entries, self.ttl_secs, now);

        if entries.contains_key(&k1) {
            return Err(RecordApprovalError::AlreadyUsedOrApproved);
        }
        if entries.len() >= self.max_entries {
            return Err(RecordApprovalError::CapacityReached);
        }

        entries.insert(
            k1,
            K1Entry::Approved {
                pubkey,
                approved_at: now,
            },
        );
        Ok(())
    }

    /// Checks whether `(token, expires_at)` has been approved by an admin wallet.
    ///
    /// Refuses if `expires_at` has passed or exceeds `now + ttl_secs`. Otherwise recomputes
    /// `k1 = HMAC-SHA256(secret, token || expires_at)`:
    /// - No entry: returns [`CompleteLoginOutcome::Pending`].
    /// - Marked used: returns [`CompleteLoginOutcome::InvalidOrExpired`].
    /// - Approved: marks `k1` as used until `expires_at` and returns
    ///   [`CompleteLoginOutcome::Approved`].
    pub fn complete(
        &self,
        token: &[u8; 32],
        expires_at: i64,
    ) -> Result<CompleteLoginOutcome, openssl::error::ErrorStack> {
        self.complete_at(token, expires_at, time::unix_now_secs())
    }

    pub fn complete_at(
        &self,
        token: &[u8; 32],
        expires_at: i64,
        now: i64,
    ) -> Result<CompleteLoginOutcome, openssl::error::ErrorStack> {
        if expires_at <= now || expires_at > now.saturating_add(self.ttl_secs) {
            return Ok(CompleteLoginOutcome::InvalidOrExpired);
        }

        let k1 = derive_login_k1(&self.secret, token, expires_at)?;
        let mut entries = self.lock();
        sweep_entries(&mut entries, self.ttl_secs, now);

        Ok(match entries.get_mut(&k1) {
            None => CompleteLoginOutcome::Pending,
            Some(K1Entry::Used { .. }) => CompleteLoginOutcome::InvalidOrExpired,
            Some(slot) => {
                let prev = std::mem::replace(slot, K1Entry::Used { expires_at });
                match prev {
                    K1Entry::Approved { pubkey, .. } => CompleteLoginOutcome::Approved { pubkey },
                    K1Entry::Used { .. } => CompleteLoginOutcome::InvalidOrExpired,
                }
            }
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 32], K1Entry>> {
        self.entries.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned login-approval mutex");
            poisoned.into_inner()
        })
    }
}

fn sweep_entries(entries: &mut HashMap<[u8; 32], K1Entry>, ttl_secs: i64, now: i64) {
    entries.retain(|_, entry| match entry {
        K1Entry::Approved { approved_at, .. } => now < approved_at.saturating_add(ttl_secs),
        K1Entry::Used { expires_at } => now < *expires_at,
    });
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use hyper::header::{HeaderName, HeaderValue};

    use super::*;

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
    fn authenticated_fetch_site_classifies_same_origin_non_refreshing_and_cross_site() {
        let sfs = HeaderName::from_static("sec-fetch-site");
        let with_header = |val: &str| {
            let mut h = HeaderMap::new();
            h.insert(sfs.clone(), HeaderValue::from_str(val).unwrap());
            h
        };

        // 1. Same-origin GET and non-GET (that passed Origin) are allowed and refresh.
        assert_eq!(
            check_authenticated_fetch_site(&Method::GET, &with_header("same-origin")),
            FetchSiteDecision::AllowAndRefresh
        );
        for method in [Method::POST, Method::DELETE] {
            assert_eq!(
                check_authenticated_fetch_site(&method, &with_header("same-origin")),
                FetchSiteDecision::AllowAndRefresh
            );
            assert_eq!(
                check_authenticated_fetch_site(&method, &with_header("none")),
                FetchSiteDecision::AllowAndRefresh
            );
            assert_eq!(
                check_authenticated_fetch_site(&method, &HeaderMap::new()),
                FetchSiteDecision::AllowAndRefresh
            );
        }

        // 2. GET with Sec-Fetch-Site: none or absent is allowed without refreshing last_seen_at.
        assert_eq!(
            check_authenticated_fetch_site(&Method::GET, &with_header("none")),
            FetchSiteDecision::AllowWithoutRefresh
        );
        assert_eq!(
            check_authenticated_fetch_site(&Method::GET, &HeaderMap::new()),
            FetchSiteDecision::AllowWithoutRefresh
        );

        // 3. Any other Sec-Fetch-Site value (same-site sibling subdomain, cross-site,
        // unknown, empty, duplicate) is refused for both GET and non-GET.
        for bad in [
            "same-site",
            "cross-site",
            "SAME-ORIGIN",
            "",
            "same-origin, none",
        ] {
            assert_eq!(
                check_authenticated_fetch_site(&Method::GET, &with_header(bad)),
                FetchSiteDecision::Refuse,
                "expected GET Sec-Fetch-Site={bad:?} to be refused"
            );
            assert_eq!(
                check_authenticated_fetch_site(&Method::POST, &with_header(bad)),
                FetchSiteDecision::Refuse,
                "expected POST Sec-Fetch-Site={bad:?} to be refused"
            );
        }

        let mut dup = with_header("same-origin");
        dup.append(sfs, HeaderValue::from_static("same-origin"));
        assert_eq!(
            check_authenticated_fetch_site(&Method::GET, &dup),
            FetchSiteDecision::Refuse
        );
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
    fn stateless_login_challenges_prevent_forgery_replay_cross_login_tampering_and_restart() {
        let secret1 = [0x11u8; 32];
        let secret2 = [0x22u8; 32];
        let store = LoginApprovalStore::new(secret1, 10, LOGIN_TTL_SECS);
        let t0: i64 = 1_731_628_800;

        let tok_a = [0xaa; 32];
        let tok_b = [0xbb; 32];
        let never_issued_tok = [0xcc; 32];

        // Starting logins stores nothing in the approval map.
        let chal_a = store.start_challenge_at(&tok_a, t0).unwrap();
        let chal_b = store.start_challenge_at(&tok_b, t0).unwrap();
        assert_eq!(chal_a.expires_at, t0 + LOGIN_TTL_SECS);
        assert_ne!(chal_a.k1, chal_b.k1);
        assert!(store.lock().is_empty());

        // 1. Completing with a token that was never issued can never succeed (stays pending).
        assert_eq!(
            store
                .complete_at(&never_issued_tok, t0 + LOGIN_TTL_SECS, t0)
                .unwrap(),
            CompleteLoginOutcome::Pending
        );

        // Before wallet approval, login A is pending.
        assert_eq!(
            store
                .complete_at(&tok_a, chal_a.expires_at, t0 + 5)
                .unwrap(),
            CompleteLoginOutcome::Pending
        );

        // Approve login A.
        assert_eq!(
            store.record_approval_at(chal_a.k1, "pk-admin".to_string(), t0 + 10),
            Ok(())
        );
        // Approving the same k1 again before complete is refused.
        assert_eq!(
            store.record_approval_at(chal_a.k1, "pk-admin".to_string(), t0 + 11),
            Err(RecordApprovalError::AlreadyUsedOrApproved)
        );

        // Token and expiry of login B cannot complete login A.
        assert_eq!(
            store
                .complete_at(&tok_b, chal_b.expires_at, t0 + 12)
                .unwrap(),
            CompleteLoginOutcome::Pending
        );

        // A changed expiry is refused (out-of-range -> InvalidOrExpired; in-range ->
        // different HMAC k1 -> Pending, never Approved).
        assert_eq!(
            store
                .complete_at(&tok_a, chal_a.expires_at + 1, t0)
                .unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );
        assert_eq!(
            store.complete_at(&tok_a, t0, t0).unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );
        assert_eq!(
            store
                .complete_at(&tok_a, chal_a.expires_at - 1, t0 + 12)
                .unwrap(),
            CompleteLoginOutcome::Pending
        );

        // 2. Completing once succeeds; completing twice is refused.
        assert_eq!(
            store
                .complete_at(&tok_a, chal_a.expires_at, t0 + 15)
                .unwrap(),
            CompleteLoginOutcome::Approved {
                pubkey: "pk-admin".to_string()
            }
        );
        assert_eq!(
            store
                .complete_at(&tok_a, chal_a.expires_at, t0 + 16)
                .unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );

        // 3a. Replaying the old callback URL before the login's expiry is refused because
        // k1 is marked used until expires_at.
        assert_eq!(
            store.record_approval_at(chal_a.k1, "pk-admin".to_string(), chal_a.expires_at - 1),
            Err(RecordApprovalError::AlreadyUsedOrApproved)
        );
        assert_eq!(
            store
                .complete_at(&tok_a, chal_a.expires_at, chal_a.expires_at - 1)
                .unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );

        // 3b. Replaying the old callback URL after the login's expiry: even if the server
        // records the signature again (the used mark was dropped at expires_at), completing
        // with the original expires_at is refused as expired, and completing with a newer
        // expires_at derives a different k1 so it never succeeds.
        let after_exp = chal_a.expires_at + 10;
        assert_eq!(
            store.record_approval_at(chal_a.k1, "pk-admin".to_string(), after_exp),
            Ok(())
        );
        assert_eq!(
            store
                .complete_at(&tok_a, chal_a.expires_at, after_exp)
                .unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );
        assert_eq!(
            store
                .complete_at(&tok_a, after_exp + LOGIN_TTL_SECS, after_exp)
                .unwrap(),
            CompleteLoginOutcome::Pending
        );

        // 4. A callback for a k1 this server never issued cannot be completed by any token
        // and expires after 5 minutes.
        let foreign_k1 = [0x99; 32];
        assert_eq!(
            store.record_approval_at(foreign_k1, "pk-admin".to_string(), after_exp),
            Ok(())
        );
        assert_eq!(
            store
                .complete_at(&never_issued_tok, after_exp + LOGIN_TTL_SECS, after_exp)
                .unwrap(),
            CompleteLoginOutcome::Pending
        );
        // After 5 minutes from approval, the foreign k1 entry is swept.
        assert_eq!(
            store.record_approval_at(
                foreign_k1,
                "pk-admin".to_string(),
                after_exp + LOGIN_TTL_SECS,
            ),
            Ok(())
        );

        // 5. Completing after a restart (new secret) cannot succeed, even if the old
        // callback URL is replayed against the restarted server.
        let restarted = LoginApprovalStore::new(secret2, 10, LOGIN_TTL_SECS);
        let chal_c = store.start_challenge_at(&tok_b, t0 + 20).unwrap();
        assert_eq!(
            restarted
                .complete_at(&tok_b, chal_c.expires_at, t0 + 25)
                .unwrap(),
            CompleteLoginOutcome::Pending
        );
        assert_eq!(
            restarted.record_approval_at(chal_c.k1, "pk-admin".to_string(), t0 + 25),
            Ok(())
        );
        assert_eq!(
            restarted
                .complete_at(&tok_b, chal_c.expires_at, t0 + 26)
                .unwrap(),
            CompleteLoginOutcome::Pending
        );
    }

    #[test]
    fn login_approval_map_enforces_cap_and_drops_expired_entries() {
        let store = LoginApprovalStore::new([0x33; 32], 2, LOGIN_TTL_SECS);
        let t0: i64 = 1_731_628_800;

        let tok1 = [0x01; 32];
        let chal1 = store.start_challenge_at(&tok1, t0).unwrap();
        let k1_2 = [0x02; 32];
        let k1_3 = [0x03; 32];

        // Fill up to cap = 2.
        assert_eq!(
            store.record_approval_at(chal1.k1, "pk-admin".to_string(), t0),
            Ok(())
        );
        assert_eq!(
            store.record_approval_at(k1_2, "pk-admin".to_string(), t0 + 10),
            Ok(())
        );
        // Third approval refused while full.
        assert_eq!(
            store.record_approval_at(k1_3, "pk-admin".to_string(), t0 + 20),
            Err(RecordApprovalError::CapacityReached)
        );

        // Completing login 1 turns its slot into Used (still bounded until chal1.expires_at).
        assert_eq!(
            store.complete_at(&tok1, chal1.expires_at, t0 + 20).unwrap(),
            CompleteLoginOutcome::Approved {
                pubkey: "pk-admin".to_string()
            }
        );
        assert_eq!(
            store.record_approval_at(k1_3, "pk-admin".to_string(), chal1.expires_at - 1),
            Err(RecordApprovalError::CapacityReached)
        );

        // At chal1.expires_at (= t0 + 300), the Used entry is dropped and a slot frees up,
        // while k1_2 (approved at t0 + 10) is still live until t0 + 310.
        assert_eq!(
            store.record_approval_at(k1_3, "pk-admin".to_string(), chal1.expires_at),
            Ok(())
        );
        assert_eq!(
            store.record_approval_at(k1_2, "pk-admin".to_string(), t0 + LOGIN_TTL_SECS + 9),
            Err(RecordApprovalError::AlreadyUsedOrApproved)
        );
        // At t0 + 10 + 300, k1_2 expires and is dropped from the map.
        assert_eq!(
            store.record_approval_at(k1_2, "pk-admin".to_string(), t0 + 10 + LOGIN_TTL_SECS),
            Ok(())
        );
    }
}
