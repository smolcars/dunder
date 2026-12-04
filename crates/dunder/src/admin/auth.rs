use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Instant;

use hyper::Method;
use hyper::header::{CONTENT_TYPE, HeaderMap, ORIGIN};
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::sign::Signer;

use crate::client_ip::TrustedProxies;
use crate::db::SESSION_ABSOLUTE_TIMEOUT_SECS;
use crate::hex;

/// Session cookie name using the `__Host-` prefix (`Path=/`, `Secure`, no `Domain`).
pub const SESSION_COOKIE_NAME: &str = "__Host-dunder_session";

/// Header required on every authenticated admin write request, naming the 66-character
/// lower-case hex public key of the admin the client believes it is acting as.
pub const ACTING_ADMIN_HEADER: &str = "dunder-acting-admin";

/// Lifetime of an LNURL-auth login challenge (5 minutes). A wallet approval and the mark left
/// by a completed login are kept until the challenge expires.
pub const LOGIN_TTL_SECS: u64 = 5 * 60;

/// Maximum number of active approval / used-challenge entries held in memory at once.
/// Only a valid admin wallet signature can add an entry.
pub const MAX_LOGIN_APPROVALS: usize = 1_000;

/// Maximum UTF-8 byte length of an admin's display name.
pub const MAX_ADMIN_NAME_BYTES: usize = 100;

/// Maximum UTF-8 byte length of an admin action note.
pub const MAX_ACTION_NOTE_BYTES: usize = 500;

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

/// Validates and trims a required admin action note (1 to 500 UTF-8 bytes, no control chars).
pub fn validate_action_note(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ACTION_NOTE_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    Some(trimmed)
}

/// Error returned when an optional admin action note fails validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidActionNote;

/// Validates and trims an optional admin action note. Empty or whitespace-only values with
/// no control characters become `Ok(None)`; control characters or lengths above 500 bytes
/// return `Err(InvalidActionNote)`.
pub fn validate_optional_action_note(raw: Option<&str>) -> Result<Option<&str>, InvalidActionNote> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.chars().any(char::is_control) {
        return Err(InvalidActionNote);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_ACTION_NOTE_BYTES {
        return Err(InvalidActionNote);
    }
    Ok(Some(trimmed))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActingAdminError {
    Required,
    Mismatch,
}

/// Checks the `Dunder-Acting-Admin` header on an authenticated admin write request against
/// the authenticated session's admin public key.
///
/// Missing, repeated, non-UTF-8, or non-66-char lower-case hex values return
/// [`ActingAdminError::Required`]. A well-formed value that differs from `session_pubkey`
/// returns [`ActingAdminError::Mismatch`].
///
/// Comparing once against the authenticated session's `pubkey` is enough: an `admin_session`
/// row's `pubkey` is set at creation and never changes (and removing the admin deletes its
/// sessions via `ON DELETE CASCADE`, which `with_authenticated_admin_tx` re-verifies inside
/// the write transaction).
pub fn check_acting_admin(
    headers: &HeaderMap,
    session_pubkey: &str,
) -> Result<(), ActingAdminError> {
    let mut values = headers.get_all(ACTING_ADMIN_HEADER).iter();
    let Some(first) = values.next() else {
        return Err(ActingAdminError::Required);
    };
    if values.next().is_some() {
        return Err(ActingAdminError::Required);
    }
    let Ok(val) = first.to_str() else {
        return Err(ActingAdminError::Required);
    };
    if !hex::is_lower_hex(val, 66) {
        return Err(ActingAdminError::Required);
    }
    if val != session_pubkey {
        return Err(ActingAdminError::Mismatch);
    }
    Ok(())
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

/// Bytes of a login `k1` that hold its expiry (seconds on the store's own clock, big-endian).
const K1_EXPIRY_LEN: usize = 8;

/// Random bytes in a login `k1`, so that two logins started in the same second differ.
pub const LOGIN_NONCE_LEN: usize = 8;

/// Bytes of a login `k1` that authenticate its expiry and nonce.
const K1_TAG_LEN: usize = 32 - K1_EXPIRY_LEN - LOGIN_NONCE_LEN;

// The two HMAC uses below share one secret. Their inputs cannot be confused: the labels
// differ before either ends, and each label is followed by input of a fixed length.
const LOGIN_K1_LABEL: &[u8] = b"dunder-admin-login-k1";
const LOGIN_TOKEN_LABEL: &[u8] = b"dunder-admin-login-token";

fn hmac_sha256(secret: &[u8; 32], parts: &[&[u8]]) -> Result<[u8; 32], openssl::error::ErrorStack> {
    let key = PKey::hmac(secret)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &key)?;
    for part in parts {
        signer.update(part)?;
    }
    let mut out = [0u8; 32];
    let written = signer.sign(&mut out)?;
    debug_assert_eq!(written, 32);
    Ok(out)
}

/// Builds `k1 = expires_at ‖ nonce ‖ HMAC-SHA256(secret, label ‖ expires_at ‖ nonce)[..16]`.
fn build_login_k1(
    secret: &[u8; 32],
    expires_at: u64,
    nonce: &[u8; LOGIN_NONCE_LEN],
) -> Result<[u8; 32], openssl::error::ErrorStack> {
    let expiry = expires_at.to_be_bytes();
    let mac = hmac_sha256(secret, &[LOGIN_K1_LABEL, &expiry, nonce])?;
    let mut k1 = [0u8; 32];
    k1[..K1_EXPIRY_LEN].copy_from_slice(&expiry);
    k1[K1_EXPIRY_LEN..K1_EXPIRY_LEN + LOGIN_NONCE_LEN].copy_from_slice(nonce);
    k1[K1_EXPIRY_LEN + LOGIN_NONCE_LEN..].copy_from_slice(&mac[..K1_TAG_LEN]);
    Ok(k1)
}

/// Returns the expiry `k1` carries if it was built with `secret`, and `None` otherwise.
fn issued_k1_expiry(
    secret: &[u8; 32],
    k1: &[u8; 32],
) -> Result<Option<u64>, openssl::error::ErrorStack> {
    let (expiry, rest) = k1.split_at(K1_EXPIRY_LEN);
    let (nonce, tag) = rest.split_at(LOGIN_NONCE_LEN);
    let mac = hmac_sha256(secret, &[LOGIN_K1_LABEL, expiry, nonce])?;
    if !openssl::memcmp::eq(&mac[..K1_TAG_LEN], tag) {
        return Ok(None);
    }
    let mut expiry_bytes = [0u8; K1_EXPIRY_LEN];
    expiry_bytes.copy_from_slice(expiry);
    Ok(Some(u64::from_be_bytes(expiry_bytes)))
}

/// The browser token that belongs to `k1`: `HMAC-SHA256(secret, label ‖ k1)`.
fn login_token_for_k1(
    secret: &[u8; 32],
    k1: &[u8; 32],
) -> Result<[u8; 32], openssl::error::ErrorStack> {
    hmac_sha256(secret, &[LOGIN_TOKEN_LABEL, k1])
}

/// What `login/start` hands out: `k1` goes into the QR code, `token` only to the browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginChallenge {
    pub k1: [u8; 32],
    pub token: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordApprovalOutcome {
    Recorded,
    /// `k1` was not issued by this process, or its expiry has passed.
    NotIssuedOrExpired,
    AlreadyUsedOrApproved,
    CapacityReached,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompleteLoginOutcome {
    Pending,
    Approved { pubkey: String },
    InvalidOrExpired,
}

enum K1State {
    /// Approved by an admin wallet, awaiting `/admin/api/login/complete`.
    Approved { pubkey: String },
    /// Already turned into a session. Kept so that neither a replayed callback nor a second
    /// `complete` can use `k1` again.
    Used,
}

/// An entry is kept until its `k1` expires. After that both the callback and `complete`
/// refuse the `k1` by its expiry alone, so nothing needs to be remembered.
struct K1Entry {
    expires_at: u64,
    state: K1State,
}

/// Login challenges that need no server state, and a bounded in-memory map of approvals.
///
/// A random 32-byte secret is made at startup and kept in memory only. Starting a login
/// stores nothing: `k1` carries its own expiry and a tag only this process can compute,
/// and the browser token is derived from `k1` with the same secret. The wallet callback
/// therefore refuses a `k1` that this process did not issue or that has expired, and only
/// a callback for a live `k1` with a valid signature from a configured admin adds an entry.
///
/// Times here are seconds since the store was created, read from a monotonic clock. The
/// secret does not outlive the process, so nothing needs wall-clock time, and setting the
/// system clock cannot bring an expired login back. (On Linux this clock stands still while
/// the host is suspended, so a login can outlive its lifetime by the length of a suspend.)
///
/// Whatever changes the map reads the clock after it holds the map's lock. The times that
/// the changes act on are then in the same order as the changes themselves, which is what
/// lets an entry be dropped at its expiry: no later change can still believe it is earlier.
pub struct LoginApprovalStore {
    secret: [u8; 32],
    max_entries: usize,
    ttl_secs: u64,
    created: Instant,
    entries: Mutex<HashMap<[u8; 32], K1Entry>>,
}

impl LoginApprovalStore {
    pub fn new(secret: [u8; 32], max_entries: usize, ttl_secs: u64) -> Self {
        Self {
            secret,
            max_entries,
            ttl_secs,
            created: Instant::now(),
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }

    fn now(&self) -> u64 {
        self.created.elapsed().as_secs()
    }

    /// Makes a login challenge from a fresh random `nonce`. Stores nothing.
    pub fn start_challenge(
        &self,
        nonce: &[u8; LOGIN_NONCE_LEN],
    ) -> Result<LoginChallenge, openssl::error::ErrorStack> {
        self.start_challenge_at(nonce, self.now())
    }

    fn start_challenge_at(
        &self,
        nonce: &[u8; LOGIN_NONCE_LEN],
        now: u64,
    ) -> Result<LoginChallenge, openssl::error::ErrorStack> {
        let k1 = build_login_k1(&self.secret, now.saturating_add(self.ttl_secs), nonce)?;
        let token = login_token_for_k1(&self.secret, &k1)?;
        Ok(LoginChallenge { k1, token })
    }

    /// Whether `k1` was issued by this process and has not expired. The wallet callback
    /// asks this before it spends anything on the signature or the database.
    pub fn is_live_challenge(&self, k1: &[u8; 32]) -> Result<bool, openssl::error::ErrorStack> {
        self.is_live_challenge_at(k1, self.now())
    }

    fn is_live_challenge_at(
        &self,
        k1: &[u8; 32],
        now: u64,
    ) -> Result<bool, openssl::error::ErrorStack> {
        Ok(issued_k1_expiry(&self.secret, k1)?.is_some_and(|expires_at| now < expires_at))
    }

    /// Records a verified admin wallet approval for `k1`.
    ///
    /// Refuses a `k1` that this process did not issue, that has expired, or that is already
    /// approved or used, and refuses when the approval map is full.
    pub fn record_approval(
        &self,
        k1: &[u8; 32],
        pubkey: String,
    ) -> Result<RecordApprovalOutcome, openssl::error::ErrorStack> {
        self.record_approval_at(k1, pubkey, &|| self.now())
    }

    fn record_approval_at(
        &self,
        k1: &[u8; 32],
        pubkey: String,
        clock: &dyn Fn() -> u64,
    ) -> Result<RecordApprovalOutcome, openssl::error::ErrorStack> {
        let Some(expires_at) = issued_k1_expiry(&self.secret, k1)? else {
            return Ok(RecordApprovalOutcome::NotIssuedOrExpired);
        };

        let mut entries = self.lock();
        let now = clock();
        if now >= expires_at {
            return Ok(RecordApprovalOutcome::NotIssuedOrExpired);
        }
        sweep_entries(&mut entries, now);

        if entries.contains_key(k1) {
            return Ok(RecordApprovalOutcome::AlreadyUsedOrApproved);
        }
        if entries.len() >= self.max_entries {
            return Ok(RecordApprovalOutcome::CapacityReached);
        }

        entries.insert(
            *k1,
            K1Entry {
                expires_at,
                state: K1State::Approved { pubkey },
            },
        );
        Ok(RecordApprovalOutcome::Recorded)
    }

    /// Turns an approved login into the approving admin's key, once.
    ///
    /// Refuses a `k1` that this process did not issue or that has expired, and a `token`
    /// that does not belong to `k1`. Otherwise:
    /// - no entry: [`CompleteLoginOutcome::Pending`];
    /// - approved: the entry becomes used and [`CompleteLoginOutcome::Approved`] is returned;
    /// - used: [`CompleteLoginOutcome::InvalidOrExpired`].
    pub fn complete(
        &self,
        token: &[u8; 32],
        k1: &[u8; 32],
    ) -> Result<CompleteLoginOutcome, openssl::error::ErrorStack> {
        self.complete_at(token, k1, &|| self.now())
    }

    fn complete_at(
        &self,
        token: &[u8; 32],
        k1: &[u8; 32],
        clock: &dyn Fn() -> u64,
    ) -> Result<CompleteLoginOutcome, openssl::error::ErrorStack> {
        let Some(expires_at) = issued_k1_expiry(&self.secret, k1)? else {
            return Ok(CompleteLoginOutcome::InvalidOrExpired);
        };
        let expected_token = login_token_for_k1(&self.secret, k1)?;
        if !openssl::memcmp::eq(&expected_token, token) {
            return Ok(CompleteLoginOutcome::InvalidOrExpired);
        }

        let mut entries = self.lock();
        let now = clock();
        if now >= expires_at {
            return Ok(CompleteLoginOutcome::InvalidOrExpired);
        }
        sweep_entries(&mut entries, now);

        let Some(entry) = entries.get_mut(k1) else {
            return Ok(CompleteLoginOutcome::Pending);
        };
        Ok(match std::mem::replace(&mut entry.state, K1State::Used) {
            K1State::Approved { pubkey } => CompleteLoginOutcome::Approved { pubkey },
            K1State::Used => CompleteLoginOutcome::InvalidOrExpired,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 32], K1Entry>> {
        self.entries.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned login-approval mutex");
            poisoned.into_inner()
        })
    }
}

fn sweep_entries(entries: &mut HashMap<[u8; 32], K1Entry>, now: u64) {
    entries.retain(|_, entry| now < entry.expires_at);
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

    fn approved(pubkey: &str) -> CompleteLoginOutcome {
        CompleteLoginOutcome::Approved {
            pubkey: pubkey.to_string(),
        }
    }

    #[test]
    fn login_needs_a_live_issued_k1_its_own_token_and_one_admin_approval() {
        let store = LoginApprovalStore::new([0x11; 32], 10, LOGIN_TTL_SECS);
        let t0: u64 = 1_000;
        let expiry = t0 + LOGIN_TTL_SECS;
        let admin = || "pk-admin".to_string();

        // Starting logins stores nothing.
        let a = store.start_challenge_at(&[0xaa; 8], t0).unwrap();
        let b = store.start_challenge_at(&[0xbb; 8], t0).unwrap();
        assert_ne!(a.k1, b.k1);
        assert_ne!(a.token, b.token);
        assert_ne!(a.k1, a.token);
        assert!(store.lock().is_empty());

        // Before the wallet approves, the login is pending.
        assert_eq!(
            store.complete_at(&a.token, &a.k1, &|| t0 + 5).unwrap(),
            CompleteLoginOutcome::Pending
        );

        // A k1 this process did not issue is refused by the callback and by complete,
        // whoever signed it: random bytes, and a real k1 with any one part changed.
        let mut changed_expiry = a.k1;
        changed_expiry[7] ^= 1;
        let mut changed_nonce = a.k1;
        changed_nonce[8] ^= 1;
        let mut changed_tag = a.k1;
        changed_tag[31] ^= 1;
        for foreign in [[0x99; 32], changed_expiry, changed_nonce, changed_tag] {
            assert!(!store.is_live_challenge_at(&foreign, t0 + 5).unwrap());
            assert_eq!(
                store
                    .record_approval_at(&foreign, admin(), &|| t0 + 5)
                    .unwrap(),
                RecordApprovalOutcome::NotIssuedOrExpired
            );
            assert_eq!(
                store.complete_at(&a.token, &foreign, &|| t0 + 5).unwrap(),
                CompleteLoginOutcome::InvalidOrExpired
            );
        }
        assert!(store.lock().is_empty());

        // The admin's wallet approves login A, once.
        assert!(store.is_live_challenge_at(&a.k1, t0 + 10).unwrap());
        assert_eq!(
            store
                .record_approval_at(&a.k1, admin(), &|| t0 + 10)
                .unwrap(),
            RecordApprovalOutcome::Recorded
        );
        assert_eq!(
            store
                .record_approval_at(&a.k1, admin(), &|| t0 + 11)
                .unwrap(),
            RecordApprovalOutcome::AlreadyUsedOrApproved
        );

        // Knowing k1 (the QR code) is not enough: a made-up token and another login's
        // token are refused and leave the approval in place. Login B stays pending.
        assert_eq!(
            store.complete_at(&[0xcc; 32], &a.k1, &|| t0 + 12).unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );
        assert_eq!(
            store.complete_at(&b.token, &a.k1, &|| t0 + 12).unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );
        assert_eq!(
            store.complete_at(&b.token, &b.k1, &|| t0 + 12).unwrap(),
            CompleteLoginOutcome::Pending
        );

        // The clock is read while the map is locked, so no other change to the map can
        // come between reading the time and acting on it.
        let entries = &store.entries;
        let locked_clock = |now: u64| {
            move || {
                assert!(entries.try_lock().is_err());
                now
            }
        };
        assert_eq!(
            store
                .record_approval_at(&b.k1, admin(), &locked_clock(expiry))
                .unwrap(),
            RecordApprovalOutcome::NotIssuedOrExpired
        );
        assert_eq!(
            store
                .complete_at(&b.token, &b.k1, &locked_clock(expiry))
                .unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );

        // Completing succeeds once. A second complete and a replayed callback are refused
        // up to the last second before the expiry.
        assert_eq!(
            store.complete_at(&a.token, &a.k1, &|| t0 + 15).unwrap(),
            approved("pk-admin")
        );
        assert_eq!(
            store.complete_at(&a.token, &a.k1, &|| t0 + 16).unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );
        assert_eq!(
            store
                .record_approval_at(&a.k1, admin(), &|| expiry - 1)
                .unwrap(),
            RecordApprovalOutcome::AlreadyUsedOrApproved
        );
        assert_eq!(
            store.complete_at(&a.token, &a.k1, &|| expiry - 1).unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );

        // From the expiry on nothing needs the used mark: the callback refuses the expired
        // k1 (so a replayed callback records nothing) and so does complete.
        for now in [expiry, expiry + 10, expiry + 10 * LOGIN_TTL_SECS] {
            assert!(!store.is_live_challenge_at(&a.k1, now).unwrap());
            assert_eq!(
                store.record_approval_at(&a.k1, admin(), &|| now).unwrap(),
                RecordApprovalOutcome::NotIssuedOrExpired
            );
            assert_eq!(
                store.complete_at(&a.token, &a.k1, &|| now).unwrap(),
                CompleteLoginOutcome::InvalidOrExpired
            );
        }

        // An approval that is never completed lasts until the login's expiry, not longer.
        let c = store.start_challenge_at(&[0xcc; 8], t0).unwrap();
        assert_eq!(
            store
                .record_approval_at(&c.k1, admin(), &|| expiry - 1)
                .unwrap(),
            RecordApprovalOutcome::Recorded
        );
        assert_eq!(
            store.complete_at(&c.token, &c.k1, &|| expiry).unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );

        // After a restart (new secret) the old k1 and token are worth nothing, even when
        // the old callback URL is replayed.
        let restarted = LoginApprovalStore::new([0x22; 32], 10, LOGIN_TTL_SECS);
        assert!(!restarted.is_live_challenge_at(&b.k1, 1).unwrap());
        assert_eq!(
            restarted.record_approval_at(&b.k1, admin(), &|| 1).unwrap(),
            RecordApprovalOutcome::NotIssuedOrExpired
        );
        assert_eq!(
            restarted.complete_at(&b.token, &b.k1, &|| 1).unwrap(),
            CompleteLoginOutcome::InvalidOrExpired
        );
    }

    #[test]
    fn login_approval_map_is_capped_and_frees_slots_at_expiry() {
        let store = LoginApprovalStore::new([0x33; 32], 2, LOGIN_TTL_SECS);
        let t0: u64 = 50;
        let admin = || "pk-admin".to_string();

        let first = store.start_challenge_at(&[1; 8], t0).unwrap();
        let second = store.start_challenge_at(&[2; 8], t0 + 10).unwrap();
        let third = store.start_challenge_at(&[3; 8], t0 + 20).unwrap();

        assert_eq!(
            store
                .record_approval_at(&first.k1, admin(), &|| t0 + 20)
                .unwrap(),
            RecordApprovalOutcome::Recorded
        );
        assert_eq!(
            store
                .record_approval_at(&second.k1, admin(), &|| t0 + 20)
                .unwrap(),
            RecordApprovalOutcome::Recorded
        );
        assert_eq!(
            store
                .record_approval_at(&third.k1, admin(), &|| t0 + 20)
                .unwrap(),
            RecordApprovalOutcome::CapacityReached
        );

        // A completed login keeps its slot (as a used mark) until its expiry.
        assert_eq!(
            store
                .complete_at(&first.token, &first.k1, &|| t0 + 21)
                .unwrap(),
            approved("pk-admin")
        );
        assert_eq!(
            store
                .record_approval_at(&third.k1, admin(), &|| t0 + LOGIN_TTL_SECS - 1)
                .unwrap(),
            RecordApprovalOutcome::CapacityReached
        );

        // At the first login's expiry its slot is free; the second one is still held.
        assert_eq!(
            store
                .record_approval_at(&third.k1, admin(), &|| t0 + LOGIN_TTL_SECS)
                .unwrap(),
            RecordApprovalOutcome::Recorded
        );
        assert_eq!(store.lock().len(), 2);
        assert_eq!(
            store
                .complete_at(&second.token, &second.k1, &|| t0 + LOGIN_TTL_SECS + 9)
                .unwrap(),
            approved("pk-admin")
        );
    }

    #[test]
    fn action_note_validation_trims_and_enforces_length_and_control_chars() {
        let max_note = "a".repeat(MAX_ACTION_NOTE_BYTES);
        let too_long = "a".repeat(MAX_ACTION_NOTE_BYTES + 1);

        assert_eq!(
            validate_action_note("  paid back txid  "),
            Some("paid back txid")
        );
        assert_eq!(validate_action_note(&max_note), Some(max_note.as_str()));
        assert_eq!(validate_action_note(""), None);
        assert_eq!(validate_action_note("   "), None);
        assert_eq!(validate_action_note(&too_long), None);
        assert_eq!(validate_action_note("line1\nline2"), None);
        assert_eq!(validate_action_note("has\x00nul"), None);

        assert_eq!(validate_optional_action_note(None), Ok(None));
        assert_eq!(validate_optional_action_note(Some("")), Ok(None));
        assert_eq!(validate_optional_action_note(Some("   ")), Ok(None));
        assert_eq!(
            validate_optional_action_note(Some("  incident #42  ")),
            Ok(Some("incident #42"))
        );
        assert_eq!(
            validate_optional_action_note(Some(&max_note)),
            Ok(Some(max_note.as_str()))
        );
        assert_eq!(
            validate_optional_action_note(Some(&too_long)),
            Err(InvalidActionNote)
        );
        assert_eq!(
            validate_optional_action_note(Some("a\nb")),
            Err(InvalidActionNote)
        );
        assert_eq!(
            validate_optional_action_note(Some("\t")),
            Err(InvalidActionNote)
        );
    }

    #[test]
    fn check_acting_admin_enforces_single_lowercase_hex_matching_session() {
        use hyper::header::{HeaderName, HeaderValue};

        let alice = format!("02{}", "a".repeat(64));
        let bob = format!("03{}", "b".repeat(64));
        let hdr = HeaderName::from_static(ACTING_ADMIN_HEADER);

        // Missing header -> Required
        assert_eq!(
            check_acting_admin(&HeaderMap::new(), &alice),
            Err(ActingAdminError::Required)
        );

        // Matching header -> Ok
        let mut ok_h = HeaderMap::new();
        ok_h.insert(hdr.clone(), HeaderValue::from_str(&alice).unwrap());
        assert_eq!(check_acting_admin(&ok_h, &alice), Ok(()));

        // Repeated header (even if identical) -> Required
        let mut dup_h = ok_h.clone();
        dup_h.append(hdr.clone(), HeaderValue::from_str(&alice).unwrap());
        assert_eq!(
            check_acting_admin(&dup_h, &alice),
            Err(ActingAdminError::Required)
        );

        // Invalid shapes (uppercase, short, padded, non-hex, non-UTF-8) -> Required
        for bad in [
            alice.to_ascii_uppercase(),
            format!(" {alice}"),
            format!("{alice} "),
            "02aa".to_string(),
            format!("02{}", "g".repeat(64)),
            String::new(),
        ] {
            let mut h = HeaderMap::new();
            h.insert(hdr.clone(), HeaderValue::from_str(&bad).unwrap());
            assert_eq!(
                check_acting_admin(&h, &alice),
                Err(ActingAdminError::Required),
                "expected {bad:?} to be refused as Required"
            );
        }
        let mut non_utf8 = HeaderMap::new();
        non_utf8.insert(hdr.clone(), HeaderValue::from_bytes(&[0xff; 66]).unwrap());
        assert_eq!(
            check_acting_admin(&non_utf8, &alice),
            Err(ActingAdminError::Required)
        );

        // Different valid 66-char lowercase hex pubkey -> Mismatch
        let mut mismatch_h = HeaderMap::new();
        mismatch_h.insert(hdr, HeaderValue::from_str(&bob).unwrap());
        assert_eq!(
            check_acting_admin(&mismatch_h, &alice),
            Err(ActingAdminError::Mismatch)
        );
    }
}
