use std::fmt;
use std::time::Instant;

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::hex;
use crate::http::parse_json_object;
use crate::rate_limit::{
    ConsumeError, FixedWindowLimiter, RateLimitExceeded, ReplayCache, ReplayError,
};
use crate::time;

/// Maximum UTF-8 byte length of the signed `message` JSON string (4 KiB).
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024;
/// Maximum byte length of the zbase32 `signature` string (1 KiB).
pub const MAX_SIGNATURE_BYTES: usize = 1024;
/// Maximum allowed clock skew between `message.timestamp` and server time (30 seconds).
pub const MAX_TIMESTAMP_SKEW_SECS: i64 = 30;
/// Minimum length of `message.nonce` in bytes.
pub const MIN_NONCE_LEN: usize = 16;
/// Maximum length of `message.nonce` in bytes.
pub const MAX_NONCE_LEN: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignedRequestError {
    MalformedBody,
    MessageSize,
    SignatureFormat,
    InvalidPubkey,
    MalformedMessage,
    InvalidEndpoint,
    InvalidDomain,
    TimestampOutOfRange,
    InvalidNonce,
    InvalidData,
    SignatureMismatch,
    Replayed,
    ReplayCacheFull,
    PubkeyRateLimited(RateLimitExceeded),
}

impl fmt::Display for SignedRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedBody => {
                write!(f, "request body must be a valid signed request JSON object")
            }
            Self::MessageSize => write!(f, "signed message must be non-empty and at most 4 KiB"),
            Self::SignatureFormat => {
                write!(f, "signature must be non-empty printable ASCII up to 1 KiB")
            }
            Self::InvalidPubkey => write!(f, "pubkey must be 66 lower-case hexadecimal characters"),
            Self::MalformedMessage => write!(f, "signed message must be a valid JSON object"),
            Self::InvalidEndpoint => write!(f, "signed message is for a different endpoint"),
            Self::InvalidDomain => write!(f, "signed message is for a different domain"),
            Self::TimestampOutOfRange => {
                write!(
                    f,
                    "signed message timestamp is outside the allowed 30-second window"
                )
            }
            Self::InvalidNonce => {
                write!(
                    f,
                    "signed message nonce must be 16 to 128 printable ASCII characters"
                )
            }
            Self::InvalidData => write!(f, "signed message data is invalid for this endpoint"),
            Self::SignatureMismatch => {
                write!(f, "signature does not match the provided public key")
            }
            Self::Replayed => write!(f, "signed message has already been used"),
            Self::ReplayCacheFull => {
                write!(
                    f,
                    "server is temporarily unable to accept new signed requests"
                )
            }
            Self::PubkeyRateLimited(_) => write!(f, "too many signed requests for this wallet"),
        }
    }
}

impl std::error::Error for SignedRequestError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSignedBody {
    message: String,
    signature: String,
    pubkey: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSignedMessageHeader {
    endpoint: String,
    domain: String,
    timestamp: i64,
    nonce: String,
    #[allow(dead_code)]
    data: serde::de::IgnoredAny,
}

struct RequireJsonObject;

impl<'de> Deserialize<'de> for RequireJsonObject {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjVisitor;
        impl<'de> serde::de::Visitor<'de> for ObjVisitor {
            type Value = RequireJsonObject;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(RequireJsonObject)
            }
        }
        deserializer.deserialize_map(ObjVisitor)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSignedMessage<T> {
    #[allow(dead_code)]
    endpoint: String,
    #[allow(dead_code)]
    domain: String,
    #[allow(dead_code)]
    timestamp: i64,
    #[allow(dead_code)]
    nonce: String,
    data: T,
}

/// Signed request that has passed all cheap pre-lnd checks (steps 1-3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSignedRequest<T> {
    pub message: String,
    pub signature: String,
    pub pubkey: String,
    pub timestamp: i64,
    pub data: T,
}

/// Fully authenticated signed request (steps 1-6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSignedRequest<T> {
    pub pubkey: String,
    pub data: T,
}

/// Returns true if `timestamp` is not earlier than `process_started_at_secs` and is within
/// ±[`MAX_TIMESTAMP_SKEW_SECS`] of `now_secs`.
pub fn is_timestamp_acceptable(
    timestamp: i64,
    now_secs: i64,
    process_started_at_secs: i64,
) -> bool {
    if timestamp < process_started_at_secs {
        return false;
    }
    (i128::from(now_secs) - i128::from(timestamp)).abs() <= i128::from(MAX_TIMESTAMP_SKEW_SECS)
}

/// Parses and validates a signed request body before any lnd call (steps 1-3):
///
/// 1. Outer shape, unknown/duplicate fields, `message`/`signature` sizes, 66-hex `pubkey`.
/// 2. Inner message `endpoint`, `domain` (lower-case), `timestamp` (±30 s and not before
///    `process_started_at_secs`), `nonce` (16..=128 printable ASCII).
/// 3. Endpoint `data` deserialization (with `deny_unknown_fields` and duplicate-key rejection).
pub fn parse_signed_request<T: DeserializeOwned>(
    body: &[u8],
    expected_endpoint: &str,
    expected_domain: &str,
    now_secs: i64,
    process_started_at_secs: i64,
) -> Result<ParsedSignedRequest<T>, SignedRequestError> {
    // 1. Shape and sizes.
    let raw_body: RawSignedBody =
        parse_json_object(body).map_err(|()| SignedRequestError::MalformedBody)?;

    if raw_body.message.is_empty() || raw_body.message.len() > MAX_MESSAGE_BYTES {
        return Err(SignedRequestError::MessageSize);
    }
    if raw_body.signature.is_empty()
        || raw_body.signature.len() > MAX_SIGNATURE_BYTES
        || !raw_body
            .signature
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b))
    {
        return Err(SignedRequestError::SignatureFormat);
    }
    if !hex::is_lower_hex(&raw_body.pubkey, 66) {
        return Err(SignedRequestError::InvalidPubkey);
    }

    // 2. Endpoint, domain, timestamp, and nonce.
    let header: RawSignedMessageHeader = parse_json_object(raw_body.message.as_bytes())
        .map_err(|()| SignedRequestError::MalformedMessage)?;

    if header.endpoint != expected_endpoint {
        return Err(SignedRequestError::InvalidEndpoint);
    }
    if header.domain.to_ascii_lowercase() != expected_domain {
        return Err(SignedRequestError::InvalidDomain);
    }
    if !is_timestamp_acceptable(header.timestamp, now_secs, process_started_at_secs) {
        return Err(SignedRequestError::TimestampOutOfRange);
    }
    if header.nonce.len() < MIN_NONCE_LEN
        || header.nonce.len() > MAX_NONCE_LEN
        || !header.nonce.bytes().all(|b| (0x20..=0x7e).contains(&b))
    {
        return Err(SignedRequestError::InvalidNonce);
    }

    // 3. Endpoint data parsing (runs before any lnd call). Verify `data` is a JSON object
    // (not an array mapped by position onto struct fields) before deserializing into `T`.
    let _: RawSignedMessage<RequireJsonObject> = parse_json_object(raw_body.message.as_bytes())
        .map_err(|()| SignedRequestError::InvalidData)?;
    let parsed_msg: RawSignedMessage<T> = parse_json_object(raw_body.message.as_bytes())
        .map_err(|()| SignedRequestError::InvalidData)?;

    Ok(ParsedSignedRequest {
        message: raw_body.message,
        signature: raw_body.signature,
        pubkey: raw_body.pubkey,
        timestamp: header.timestamp,
        data: parsed_msg.data,
    })
}

/// Computes the replay-protection digest `sha256(pubkey || 0x00 || message)`.
pub fn replay_digest(pubkey: &str, message: &str) -> [u8; 32] {
    let mut hasher = openssl::sha::Sha256::new();
    hasher.update(pubkey.as_bytes());
    hasher.update(&[0x00]);
    hasher.update(message.as_bytes());
    hasher.finish()
}

/// Completes signed-request verification after lnd `VerifyMessage` returns `recovered_pubkey`
/// (steps 4b, 5, and 6):
///
/// 4b. The recovered pubkey must equal the claimed `pubkey` (lnd's `valid` flag is ignored).
/// 5. Enforces freshness and the per-pubkey rate limit before touching the replay table, so
///    a rate-limited wallet cannot consume replay slots.
/// 6. Atomically re-checks freshness against current wall-clock time and inserts the replay
///    digest (`sha256(pubkey || 0x00 || message)`) until `timestamp + 30 s + margin`.
pub fn complete_verification<T>(
    parsed: ParsedSignedRequest<T>,
    recovered_pubkey: &str,
    replay_cache: &ReplayCache,
    pubkey_limiter: &FixedWindowLimiter<String>,
    process_started_at_secs: i64,
) -> Result<VerifiedSignedRequest<T>, SignedRequestError> {
    complete_verification_at(
        parsed,
        recovered_pubkey,
        replay_cache,
        pubkey_limiter,
        Instant::now(),
        time::unix_now_secs(),
        process_started_at_secs,
    )
}

/// [`complete_verification`] with the clocks passed in, so tests run the same code.
pub fn complete_verification_at<T>(
    parsed: ParsedSignedRequest<T>,
    recovered_pubkey: &str,
    replay_cache: &ReplayCache,
    pubkey_limiter: &FixedWindowLimiter<String>,
    now_instant: Instant,
    now_secs: i64,
    process_started_at_secs: i64,
) -> Result<VerifiedSignedRequest<T>, SignedRequestError> {
    if recovered_pubkey.is_empty() || recovered_pubkey != parsed.pubkey {
        return Err(SignedRequestError::SignatureMismatch);
    }

    if !is_timestamp_acceptable(parsed.timestamp, now_secs, process_started_at_secs) {
        return Err(SignedRequestError::TimestampOutOfRange);
    }

    // One step under the replay table's lock: refuse a replay, count the request against
    // the wallet's quota, store the digest. A replay is refused before it is counted, so
    // someone holding a copy of a signed message cannot use up the wallet's quota with it.
    // A request over the quota stores no digest, so one key can hold at most its
    // per-minute limit of live digests.
    let digest = replay_digest(&parsed.pubkey, &parsed.message);
    replay_cache
        .consume_if_admitted_at(
            digest,
            parsed.timestamp,
            MAX_TIMESTAMP_SKEW_SECS,
            process_started_at_secs,
            now_secs,
            || pubkey_limiter.check_at(parsed.pubkey.clone(), now_instant),
        )
        .map_err(|err| match err {
            ConsumeError::Replay(ReplayError::TimestampOutOfRange) => {
                SignedRequestError::TimestampOutOfRange
            }
            ConsumeError::Replay(ReplayError::Replayed) => SignedRequestError::Replayed,
            ConsumeError::Replay(ReplayError::TableFull) => SignedRequestError::ReplayCacheFull,
            ConsumeError::NotAdmitted(exceeded) => SignedRequestError::PubkeyRateLimited(exceeded),
        })?;

    Ok(VerifiedSignedRequest {
        pubkey: parsed.pubkey,
        data: parsed.data,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde::Deserialize;

    use super::*;

    const TEST_DOMAIN: &str = "dunder.example.com";
    const TEST_ENDPOINT: &str = "/api/v1/register";
    const NOW: i64 = 1_731_628_800;
    const STARTED_AT: i64 = NOW - 100;

    fn sample_pubkey() -> String {
        format!("02{}", "a".repeat(64))
    }

    #[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct TestData {
        amount_sat: u64,
        #[serde(default)]
        description: Option<String>,
    }

    fn make_body(message: &str, signature: &str, pubkey: &str) -> Vec<u8> {
        serde_json::json!({
            "message": message,
            "signature": signature,
            "pubkey": pubkey,
        })
        .to_string()
        .into_bytes()
    }

    fn make_message(endpoint: &str, domain: &str, timestamp: i64, nonce: &str) -> String {
        serde_json::json!({
            "endpoint": endpoint,
            "domain": domain,
            "timestamp": timestamp,
            "nonce": nonce,
            "data": { "amountSat": 100_000 }
        })
        .to_string()
    }

    #[test]
    fn accepts_valid_message_at_timestamp_boundaries() {
        let pk = sample_pubkey();
        for ts in [NOW - 30, NOW, NOW + 30] {
            let msg = make_message(TEST_ENDPOINT, "Dunder.Example.COM", ts, "0123456789abcdef");
            let body = make_body(&msg, "zbase32signature", &pk);
            let parsed = parse_signed_request::<TestData>(
                &body,
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            )
            .unwrap();
            assert_eq!(parsed.pubkey, pk);
            assert_eq!(parsed.timestamp, ts);
            assert_eq!(parsed.data.amount_sat, 100_000);
        }
    }

    #[test]
    fn rejects_wrong_endpoint_domain_and_timestamp() {
        let pk = sample_pubkey();
        let nonce = "0123456789abcdef";

        let wrong_ep = make_body(
            &make_message("/api/v1/purchase", TEST_DOMAIN, NOW, nonce),
            "sig",
            &pk,
        );
        assert_eq!(
            parse_signed_request::<TestData>(
                &wrong_ep,
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT
            ),
            Err(SignedRequestError::InvalidEndpoint)
        );

        let wrong_domain = make_body(
            &make_message(TEST_ENDPOINT, "other.example.com", NOW, nonce),
            "sig",
            &pk,
        );
        assert_eq!(
            parse_signed_request::<TestData>(
                &wrong_domain,
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT
            ),
            Err(SignedRequestError::InvalidDomain)
        );

        // 31 s old and 31 s ahead are both rejected.
        for bad_ts in [NOW - 31, NOW + 31, i64::MIN, i64::MAX] {
            let stale = make_body(
                &make_message(TEST_ENDPOINT, TEST_DOMAIN, bad_ts, nonce),
                "sig",
                &pk,
            );
            assert_eq!(
                parse_signed_request::<TestData>(
                    &stale,
                    TEST_ENDPOINT,
                    TEST_DOMAIN,
                    NOW,
                    STARTED_AT
                ),
                Err(SignedRequestError::TimestampOutOfRange)
            );
        }

        // Short nonce (< 16) and control char in nonce are rejected.
        for bad_nonce in ["short", "0123456789abcde", "0123456789abcde\n"] {
            let body = make_body(
                &make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, bad_nonce),
                "sig",
                &pk,
            );
            assert_eq!(
                parse_signed_request::<TestData>(
                    &body,
                    TEST_ENDPOINT,
                    TEST_DOMAIN,
                    NOW,
                    STARTED_AT
                ),
                Err(SignedRequestError::InvalidNonce)
            );
        }
    }

    #[test]
    fn rejects_unknown_fields_duplicate_keys_and_oversize_message() {
        let pk = sample_pubkey();

        // Unknown field on outer body.
        let outer_extra = serde_json::json!({
            "message": make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "0123456789abcdef"),
            "signature": "sig",
            "pubkey": pk,
            "extra": true
        })
        .to_string();
        assert_eq!(
            parse_signed_request::<TestData>(
                outer_extra.as_bytes(),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::MalformedBody)
        );

        // Unknown field on inner message.
        let inner_extra = serde_json::json!({
            "endpoint": TEST_ENDPOINT,
            "domain": TEST_DOMAIN,
            "timestamp": NOW,
            "nonce": "0123456789abcdef",
            "data": { "amountSat": 100_000 },
            "extra": 1
        })
        .to_string();
        assert_eq!(
            parse_signed_request::<TestData>(
                &make_body(&inner_extra, "sig", &pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::MalformedMessage)
        );

        // Unknown field inside data.
        let data_extra = serde_json::json!({
            "endpoint": TEST_ENDPOINT,
            "domain": TEST_DOMAIN,
            "timestamp": NOW,
            "nonce": "0123456789abcdef",
            "data": { "amountSat": 100_000, "extra": 1 }
        })
        .to_string();
        assert_eq!(
            parse_signed_request::<TestData>(
                &make_body(&data_extra, "sig", &pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::InvalidData)
        );

        // Duplicate key in outer body.
        let valid_msg = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "0123456789abcdef");
        let escaped_msg = serde_json::to_string(&valid_msg).unwrap();
        let dup_outer = format!(
            r#"{{"message":{escaped_msg},"signature":"sig","pubkey":"{pk}","pubkey":"{pk}"}}"#
        );
        assert_eq!(
            parse_signed_request::<TestData>(
                dup_outer.as_bytes(),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::MalformedBody)
        );

        // Duplicate key in inner message.
        let dup_inner = format!(
            r#"{{"endpoint":"{TEST_ENDPOINT}","domain":"{TEST_DOMAIN}","timestamp":{NOW},"timestamp":{NOW},"nonce":"0123456789abcdef","data":{{"amountSat":100000}}}}"#
        );
        assert_eq!(
            parse_signed_request::<TestData>(
                &make_body(&dup_inner, "sig", &pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::MalformedMessage)
        );

        // Duplicate key in data (including optional field).
        let dup_data = format!(
            r#"{{"endpoint":"{TEST_ENDPOINT}","domain":"{TEST_DOMAIN}","timestamp":{NOW},"nonce":"0123456789abcdef","data":{{"amountSat":100000,"amountSat":200000}}}}"#
        );
        assert_eq!(
            parse_signed_request::<TestData>(
                &make_body(&dup_data, "sig", &pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::InvalidData)
        );
        let dup_opt_data = format!(
            r#"{{"endpoint":"{TEST_ENDPOINT}","domain":"{TEST_DOMAIN}","timestamp":{NOW},"nonce":"0123456789abcdef","data":{{"amountSat":100000,"description":"a","description":"b"}}}}"#
        );
        assert_eq!(
            parse_signed_request::<TestData>(
                &make_body(&dup_opt_data, "sig", &pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::InvalidData)
        );

        // JSON arrays in outer body, inner message, or data are rejected.
        let valid_msg = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "0123456789abcdef");
        let array_outer = serde_json::to_vec(&serde_json::json!([valid_msg, "sig", pk])).unwrap();
        assert_eq!(
            parse_signed_request::<TestData>(
                &array_outer,
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::MalformedBody)
        );
        let array_inner = serde_json::json!([
            TEST_ENDPOINT,
            TEST_DOMAIN,
            NOW,
            "0123456789abcdef",
            { "amountSat": 100_000 }
        ])
        .to_string();
        assert_eq!(
            parse_signed_request::<TestData>(
                &make_body(&array_inner, "sig", &pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::MalformedMessage)
        );
        let array_data = format!(
            r#"{{"endpoint":"{TEST_ENDPOINT}","domain":"{TEST_DOMAIN}","timestamp":{NOW},"nonce":"0123456789abcdef","data":[100000,null]}}"#
        );
        assert_eq!(
            parse_signed_request::<TestData>(
                &make_body(&array_data, "sig", &pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::InvalidData)
        );

        // Oversize message (> 4 KiB).
        let big_msg = "x".repeat(MAX_MESSAGE_BYTES + 1);
        assert_eq!(
            parse_signed_request::<TestData>(
                &make_body(&big_msg, "sig", &pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::MessageSize)
        );

        // Uppercase pubkey rejected.
        let upper_pk = format!("02{}", "A".repeat(64));
        assert_eq!(
            parse_signed_request::<TestData>(
                &make_body(&valid_msg, "sig", &upper_pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            ),
            Err(SignedRequestError::InvalidPubkey)
        );
    }

    #[test]
    fn rejects_mismatched_recovered_pubkey_replay_and_full_replay_table() {
        let pk = sample_pubkey();
        let other_pk = format!("03{}", "b".repeat(64));
        let replay = ReplayCache::new(1);
        let limiter = FixedWindowLimiter::new(30, Duration::from_secs(60), 100);
        let t0 = Instant::now();

        let msg1 = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "nonce-0000000001");
        let parsed1 = parse_signed_request::<TestData>(
            &make_body(&msg1, "sig1", &pk),
            TEST_ENDPOINT,
            TEST_DOMAIN,
            NOW,
            STARTED_AT,
        )
        .unwrap();

        // Recovered pubkey differs from claimed pubkey -> rejected (and NOT recorded in replay table).
        assert_eq!(
            complete_verification_at(
                parsed1.clone(),
                &other_pk,
                &replay,
                &limiter,
                t0,
                NOW,
                STARTED_AT
            ),
            Err(SignedRequestError::SignatureMismatch)
        );
        assert_eq!(replay.len(), 0);

        // Matching pubkey succeeds once.
        let verified =
            complete_verification_at(parsed1.clone(), &pk, &replay, &limiter, t0, NOW, STARTED_AT)
                .unwrap();
        assert_eq!(verified.pubkey, pk);

        // Exact same message replayed -> rejected.
        assert_eq!(
            complete_verification_at(
                parsed1,
                &pk,
                &replay,
                &limiter,
                t0 + Duration::from_secs(1),
                NOW + 1,
                STARTED_AT,
            ),
            Err(SignedRequestError::Replayed)
        );

        // Replay table has capacity 1 and is full with an unexpired digest -> refuses new message.
        let msg2 = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "nonce-0000000002");
        let parsed2 = parse_signed_request::<TestData>(
            &make_body(&msg2, "sig2", &pk),
            TEST_ENDPOINT,
            TEST_DOMAIN,
            NOW,
            STARTED_AT,
        )
        .unwrap();
        assert_eq!(
            complete_verification_at(
                parsed2,
                &pk,
                &replay,
                &limiter,
                t0 + Duration::from_secs(2),
                NOW + 2,
                STARTED_AT,
            ),
            Err(SignedRequestError::ReplayCacheFull)
        );
    }

    #[test]
    fn rejects_message_that_became_stale_before_consume() {
        let pk = sample_pubkey();
        let replay = ReplayCache::new(10);
        let limiter = FixedWindowLimiter::new(30, Duration::from_secs(60), 100);
        let t0 = Instant::now();

        let msg = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "nonce-slow-lnd-001");
        // Fresh when parsed at NOW.
        let parsed = parse_signed_request::<TestData>(
            &make_body(&msg, "sig", &pk),
            TEST_ENDPOINT,
            TEST_DOMAIN,
            NOW,
            STARTED_AT,
        )
        .unwrap();

        // By the time VerifyMessage returns (NOW + 31), the message is stale and must be refused
        // without consuming a replay slot.
        assert_eq!(
            complete_verification_at(
                parsed,
                &pk,
                &replay,
                &limiter,
                t0 + Duration::from_secs(31),
                NOW + 31,
                STARTED_AT,
            ),
            Err(SignedRequestError::TimestampOutOfRange)
        );
        assert_eq!(replay.len(), 0);
    }

    #[test]
    fn rejects_message_dated_before_process_start() {
        let pk = sample_pubkey();
        let replay = ReplayCache::new(10);
        let limiter = FixedWindowLimiter::new(30, Duration::from_secs(60), 100);
        let t0 = Instant::now();

        // Within ±30 s of NOW, but 1 s before the process started.
        let process_started = NOW - 5;
        let pre_start_ts = process_started - 1;
        let msg = make_message(
            TEST_ENDPOINT,
            TEST_DOMAIN,
            pre_start_ts,
            "nonce-pre-start-01",
        );
        let body = make_body(&msg, "sig", &pk);

        assert_eq!(
            parse_signed_request::<TestData>(
                &body,
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                process_started
            ),
            Err(SignedRequestError::TimestampOutOfRange)
        );

        // Even if parsed under an earlier start time, complete_verification also refuses it.
        let parsed =
            parse_signed_request::<TestData>(&body, TEST_ENDPOINT, TEST_DOMAIN, NOW, pre_start_ts)
                .unwrap();
        assert_eq!(
            complete_verification_at(parsed, &pk, &replay, &limiter, t0, NOW, process_started),
            Err(SignedRequestError::TimestampOutOfRange)
        );
        assert_eq!(replay.len(), 0);

        // Exactly at process_started is accepted.
        let at_start_msg = make_message(
            TEST_ENDPOINT,
            TEST_DOMAIN,
            process_started,
            "nonce-at-start-001",
        );
        assert!(
            parse_signed_request::<TestData>(
                &make_body(&at_start_msg, "sig", &pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                process_started,
            )
            .is_ok()
        );
    }

    #[test]
    fn pubkey_rate_limit_rejection_leaves_replay_table_unchanged() {
        let pk = sample_pubkey();
        let replay = ReplayCache::new(10);
        let limiter = FixedWindowLimiter::new(1, Duration::from_secs(60), 100);
        let t0 = Instant::now();

        let msg1 = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "nonce-rate-limit-1");
        let parsed1 = parse_signed_request::<TestData>(
            &make_body(&msg1, "sig1", &pk),
            TEST_ENDPOINT,
            TEST_DOMAIN,
            NOW,
            STARTED_AT,
        )
        .unwrap();
        assert!(
            complete_verification_at(parsed1, &pk, &replay, &limiter, t0, NOW, STARTED_AT).is_ok()
        );
        assert_eq!(replay.len(), 1);

        // Second request hits the per-pubkey limit (1/min) and must not insert into replay_cache.
        let msg2 = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "nonce-rate-limit-2");
        let parsed2 = parse_signed_request::<TestData>(
            &make_body(&msg2, "sig2", &pk),
            TEST_ENDPOINT,
            TEST_DOMAIN,
            NOW,
            STARTED_AT,
        )
        .unwrap();
        assert!(matches!(
            complete_verification_at(
                parsed2.clone(),
                &pk,
                &replay,
                &limiter,
                t0 + Duration::from_secs(1),
                NOW + 1,
                STARTED_AT,
            ),
            Err(SignedRequestError::PubkeyRateLimited(_))
        ));
        assert_eq!(replay.len(), 1);

        // Using a fresh limiter confirms msg2's digest was never stored in replay_cache.
        let fresh_limiter = FixedWindowLimiter::new(10, Duration::from_secs(60), 100);
        assert!(
            complete_verification_at(
                parsed2,
                &pk,
                &replay,
                &fresh_limiter,
                t0 + Duration::from_secs(2),
                NOW + 2,
                STARTED_AT,
            )
            .is_ok()
        );
        assert_eq!(replay.len(), 2);
    }
    #[test]
    fn replays_do_not_use_up_the_wallets_quota() {
        let pk = sample_pubkey();
        let replay = ReplayCache::new(10);
        // Two requests a minute: the original, then one more.
        let limiter = FixedWindowLimiter::new(2, Duration::from_secs(60), 100);
        let t0 = Instant::now();

        let captured = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "nonce-captured-0001");
        let parse = |msg: &str| {
            parse_signed_request::<TestData>(
                &make_body(msg, "sig", &pk),
                TEST_ENDPOINT,
                TEST_DOMAIN,
                NOW,
                STARTED_AT,
            )
            .unwrap()
        };
        assert!(
            complete_verification_at(
                parse(&captured),
                &pk,
                &replay,
                &limiter,
                t0,
                NOW,
                STARTED_AT
            )
            .is_ok()
        );

        // Someone holding a copy of that message sends it again and again.
        for _ in 0..5 {
            assert!(matches!(
                complete_verification_at(
                    parse(&captured),
                    &pk,
                    &replay,
                    &limiter,
                    t0,
                    NOW,
                    STARTED_AT
                ),
                Err(SignedRequestError::Replayed)
            ));
        }

        // Copies arriving at the same moment on other threads are counted once as well.
        let racing = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "nonce-racing-00001");
        let racing_limiter = FixedWindowLimiter::new(2, Duration::from_secs(60), 100);
        let accepted = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        complete_verification_at(
                            parse(&racing),
                            &pk,
                            &replay,
                            &racing_limiter,
                            t0,
                            NOW,
                            STARTED_AT,
                        )
                        .is_ok()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|ok| *ok)
                .count()
        });
        assert_eq!(accepted, 1);
        let after_race = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "nonce-after-race-01");
        assert!(
            complete_verification_at(
                parse(&after_race),
                &pk,
                &replay,
                &racing_limiter,
                t0,
                NOW,
                STARTED_AT
            )
            .is_ok(),
            "eight copies of one message must use one slot of a quota of two"
        );

        // The wallet's own next request still fits in its quota.
        let next = make_message(TEST_ENDPOINT, TEST_DOMAIN, NOW, "nonce-wallet-next-01");
        assert!(
            complete_verification_at(parse(&next), &pk, &replay, &limiter, t0, NOW, STARTED_AT)
                .is_ok()
        );
    }
}
