use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Maximum number of tracked keys in an in-memory IP or pubkey rate-limit table.
///
/// Rough upper bound when completely full: ~50-65 MiB for the IP limiter
/// (`ClientKey` + `WindowEntry`) and ~130-160 MiB for the pubkey limiter
/// (66-byte heap `String` + `WindowEntry`).
pub const MAX_RATE_LIMIT_ENTRIES: usize = 1_000_000;

/// Fixed rate-limit window duration (60 seconds).
pub const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// Maximum number of digests kept in the signed-request replay table.
///
/// Rough upper bound when completely full: ~50-65 MiB (32-byte digest + 8-byte
/// expiry timestamp plus hash-table overhead). Together with the two rate-limit
/// tables, worst-case memory is bounded to roughly ~250-300 MiB.
pub const MAX_REPLAY_ENTRIES: usize = 1_000_000;

/// Safety margin kept past `timestamp + MAX_TIMESTAMP_SKEW_SECS` so a digest
/// never expires while its message could still pass the freshness check.
pub const REPLAY_EXPIRY_MARGIN_SECS: i64 = 2;

/// Worst-case retention duration in seconds for a message dated 30 s ahead
/// (`30 + 30 + 2`), used for `Retry-After` when the replay table is full.
pub const REPLAY_RETRY_AFTER_SECS: u64 = 62;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitExceeded {
    pub retry_after_secs: u64,
}

struct WindowEntry {
    window_start: Instant,
    count: u32,
}

/// Bounded fixed-window rate limiter.
///
/// When the table is full, expired windows are dropped first. If it is still
/// full of active windows, new keys are refused (fail closed) rather than
/// clearing the table and resetting active limits.
pub struct FixedWindowLimiter<K> {
    limit: u32,
    window: Duration,
    max_entries: usize,
    entries: Mutex<HashMap<K, WindowEntry>>,
}

impl<K: Eq + Hash> FixedWindowLimiter<K> {
    pub fn new(limit: u32, window: Duration, max_entries: usize) -> Self {
        Self {
            limit,
            window,
            max_entries,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, key: K) -> Result<(), RateLimitExceeded> {
        self.check_at(key, Instant::now())
    }

    pub fn check_at(&self, key: K, now: Instant) -> Result<(), RateLimitExceeded> {
        let mut map = self.entries.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned rate-limit mutex");
            poisoned.into_inner()
        });

        if let Some(entry) = map.get_mut(&key) {
            let elapsed = now.saturating_duration_since(entry.window_start);
            if elapsed >= self.window {
                entry.window_start = now;
                entry.count = 1;
                return Ok(());
            }
            if entry.count < self.limit {
                entry.count += 1;
                return Ok(());
            }
            let remaining = self.window.saturating_sub(elapsed);
            return Err(RateLimitExceeded {
                retry_after_secs: ceil_secs(remaining),
            });
        }

        if map.len() >= self.max_entries {
            map.retain(|_, entry| now.saturating_duration_since(entry.window_start) < self.window);
            if map.len() >= self.max_entries {
                return Err(RateLimitExceeded {
                    retry_after_secs: self.window.as_secs().max(1),
                });
            }
        }

        map.insert(
            key,
            WindowEntry {
                window_start: now,
                count: 1,
            },
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayError {
    TimestampOutOfRange,
    Replayed,
    TableFull,
}

/// Why [`ReplayCache::consume_if_admitted_at`] did not store a digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeError<E> {
    Replay(ReplayError),
    /// The caller's `admit` refused the request.
    NotAdmitted(E),
}

/// Bounded in-memory replay cache with atomic freshness check and digest insertion.
///
/// Each digest is retained until `message_timestamp + max_skew_secs + REPLAY_EXPIRY_MARGIN_SECS`
/// (in Unix seconds, matching the timestamp freshness clock), so a digest can never expire
/// while its signed message is still acceptable. When full after dropping expired entries,
/// fails closed by refusing the request and never clears unexpired digests.
pub struct ReplayCache {
    max_entries: usize,
    entries: Mutex<HashMap<[u8; 32], i64>>,
}

impl ReplayCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Checks freshness, refuses a replay, asks `admit` and stores `digest`, all in one
    /// step under the table's lock.
    ///
    /// `admit` is where the caller counts the request against a quota. It runs only for a
    /// message that is fresh, not a replay, and has room in the table, and the digest is
    /// stored only if it agrees. Doing it under the same lock means two copies of one
    /// message arriving together are counted once: the second sees the first one's digest.
    #[allow(clippy::too_many_arguments)]
    pub fn consume_if_admitted_at<E>(
        &self,
        digest: [u8; 32],
        message_timestamp_secs: i64,
        max_skew_secs: i64,
        min_timestamp_secs: i64,
        now_secs: i64,
        admit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), ConsumeError<E>> {
        let mut map = self.entries.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned replay-cache mutex");
            poisoned.into_inner()
        });
        consume_locked(
            &mut map,
            self.max_entries,
            digest,
            message_timestamp_secs,
            max_skew_secs,
            min_timestamp_secs,
            now_secs,
            admit,
        )
    }

    /// [`Self::consume_if_admitted_at`] with nothing to ask.
    #[cfg(test)]
    pub fn consume_at(
        &self,
        digest: [u8; 32],
        message_timestamp_secs: i64,
        max_skew_secs: i64,
        min_timestamp_secs: i64,
        now_secs: i64,
    ) -> Result<(), ReplayError> {
        self.consume_if_admitted_at(
            digest,
            message_timestamp_secs,
            max_skew_secs,
            min_timestamp_secs,
            now_secs,
            || Ok::<(), std::convert::Infallible>(()),
        )
        .map_err(|err| match err {
            ConsumeError::Replay(err) => err,
            ConsumeError::NotAdmitted(never) => match never {},
        })
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

#[allow(clippy::too_many_arguments)]
fn consume_locked<E>(
    map: &mut HashMap<[u8; 32], i64>,
    max_entries: usize,
    digest: [u8; 32],
    message_timestamp_secs: i64,
    max_skew_secs: i64,
    min_timestamp_secs: i64,
    now_secs: i64,
    admit: impl FnOnce() -> Result<(), E>,
) -> Result<(), ConsumeError<E>> {
    if message_timestamp_secs < min_timestamp_secs {
        return Err(ConsumeError::Replay(ReplayError::TimestampOutOfRange));
    }
    let skew = (i128::from(now_secs) - i128::from(message_timestamp_secs)).abs();
    if skew > i128::from(max_skew_secs) {
        return Err(ConsumeError::Replay(ReplayError::TimestampOutOfRange));
    }

    if map
        .get(&digest)
        .is_some_and(|&expires_at| expires_at > now_secs)
    {
        return Err(ConsumeError::Replay(ReplayError::Replayed));
    }

    // Room is made before `admit` runs, so a request refused for a full table is not
    // counted against the caller's quota. An expired entry for this digest is replaced.
    if !map.contains_key(&digest) && map.len() >= max_entries {
        map.retain(|_, &mut exp| exp > now_secs);
        if map.len() >= max_entries {
            return Err(ConsumeError::Replay(ReplayError::TableFull));
        }
    }

    admit().map_err(ConsumeError::NotAdmitted)?;

    let expires_at_secs = message_timestamp_secs
        .saturating_add(max_skew_secs)
        .saturating_add(REPLAY_EXPIRY_MARGIN_SECS);
    map.insert(digest, expires_at_secs);
    Ok(())
}

fn ceil_secs(dur: Duration) -> u64 {
    let secs = dur.as_secs();
    if dur.subsec_nanos() > 0 {
        secs.saturating_add(1)
    } else {
        secs.max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_window_enforces_limit_and_fails_closed_when_full() {
        let limiter = FixedWindowLimiter::new(2, Duration::from_secs(60), 2);
        let t0 = Instant::now();

        assert!(limiter.check_at("a", t0).is_ok());
        assert!(limiter.check_at("a", t0 + Duration::from_secs(10)).is_ok());
        let err = limiter
            .check_at("a", t0 + Duration::from_secs(10))
            .unwrap_err();
        assert_eq!(err.retry_after_secs, 50);

        // Fill table to capacity (2 keys: "a", "b").
        assert!(limiter.check_at("b", t0 + Duration::from_secs(10)).is_ok());
        // Third key is refused (fail closed) while both entries are active.
        assert!(limiter.check_at("c", t0 + Duration::from_secs(20)).is_err());
        // Existing active limit for "a" was NOT cleared.
        assert!(limiter.check_at("a", t0 + Duration::from_secs(20)).is_err());

        // Once "a"'s window expires, dropping expired windows makes room for "c".
        assert!(limiter.check_at("c", t0 + Duration::from_secs(60)).is_ok());
    }

    #[test]
    fn replay_cache_rejects_duplicates_and_fails_closed_when_full() {
        let cache = ReplayCache::new(2);
        let t0: i64 = 1_731_628_800;
        let min_ts: i64 = t0 - 100;
        let skew: i64 = 30;
        let d1 = [1u8; 32];
        let d2 = [2u8; 32];
        let d3 = [3u8; 32];

        // d1 has timestamp t0 -> retained until t0 + 32.
        assert_eq!(cache.consume_at(d1, t0, skew, min_ts, t0), Ok(()));
        assert_eq!(
            cache.consume_at(d1, t0, skew, min_ts, t0 + 1),
            Err(ReplayError::Replayed)
        );
        // d2 has timestamp t0 + 30 -> retained until t0 + 62.
        assert_eq!(cache.consume_at(d2, t0 + 30, skew, min_ts, t0 + 1), Ok(()));
        // Full of active digests: fail closed, and never drop d1/d2.
        assert_eq!(
            cache.consume_at(d3, t0 + 2, skew, min_ts, t0 + 2),
            Err(ReplayError::TableFull)
        );
        // At t0 + 30 (last acceptable second for d1), d1 is still rejected as Replayed.
        assert_eq!(
            cache.consume_at(d1, t0, skew, min_ts, t0 + 30),
            Err(ReplayError::Replayed)
        );
        // At t0 + 31, d1 is stale (outside skew window) -> TimestampOutOfRange.
        assert_eq!(
            cache.consume_at(d1, t0, skew, min_ts, t0 + 31),
            Err(ReplayError::TimestampOutOfRange)
        );
        // At t0 + 32, d1 has expired from the table and d3 can be inserted; d2 is still live.
        assert_eq!(cache.consume_at(d3, t0 + 32, skew, min_ts, t0 + 32), Ok(()));
        assert_eq!(
            cache.consume_at(d2, t0 + 30, skew, min_ts, t0 + 60),
            Err(ReplayError::Replayed)
        );
    }
}
