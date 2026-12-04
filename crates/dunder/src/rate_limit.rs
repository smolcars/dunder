use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Maximum number of tracked keys in an in-memory IP or pubkey rate-limit table.
pub const MAX_RATE_LIMIT_ENTRIES: usize = 100_000;

/// Fixed rate-limit window duration (60 seconds).
pub const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// Maximum number of digests kept in the signed-request replay table.
pub const MAX_REPLAY_ENTRIES: usize = 100_000;

/// Retention duration for a consumed signed-request digest:
/// 30 s ahead + 30 s behind + 2 s rounding margin = 62 s.
pub const REPLAY_RETENTION: Duration = Duration::from_secs(62);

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
    Replayed,
    TableFull,
}

/// Bounded in-memory replay cache with atomic check-and-insert.
///
/// When full after dropping expired entries, fails closed by refusing the
/// request and never clears unexpired digests.
pub struct ReplayCache {
    retention: Duration,
    max_entries: usize,
    entries: Mutex<HashMap<[u8; 32], Instant>>,
}

impl ReplayCache {
    pub fn new(retention: Duration, max_entries: usize) -> Self {
        Self {
            retention,
            max_entries,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Atomically checks whether `digest` was already consumed and records it if not.
    pub fn check_and_insert(&self, digest: [u8; 32]) -> Result<(), ReplayError> {
        self.check_and_insert_at(digest, Instant::now())
    }

    pub fn check_and_insert_at(&self, digest: [u8; 32], now: Instant) -> Result<(), ReplayError> {
        let mut map = self.entries.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned replay-cache mutex");
            poisoned.into_inner()
        });

        if let Some(&expires_at) = map.get(&digest) {
            if expires_at > now {
                return Err(ReplayError::Replayed);
            }
            map.insert(digest, now + self.retention);
            return Ok(());
        }

        if map.len() >= self.max_entries {
            map.retain(|_, &mut expires_at| expires_at > now);
            if map.len() >= self.max_entries {
                return Err(ReplayError::TableFull);
            }
        }

        map.insert(digest, now + self.retention);
        Ok(())
    }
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
        let cache = ReplayCache::new(Duration::from_secs(62), 2);
        let t0 = Instant::now();
        let d1 = [1u8; 32];
        let d2 = [2u8; 32];
        let d3 = [3u8; 32];

        assert_eq!(cache.check_and_insert_at(d1, t0), Ok(()));
        assert_eq!(
            cache.check_and_insert_at(d1, t0 + Duration::from_secs(1)),
            Err(ReplayError::Replayed)
        );
        assert_eq!(
            cache.check_and_insert_at(d2, t0 + Duration::from_secs(1)),
            Ok(())
        );
        // Full of active digests: fail closed, and never drop d1/d2.
        assert_eq!(
            cache.check_and_insert_at(d3, t0 + Duration::from_secs(2)),
            Err(ReplayError::TableFull)
        );
        assert_eq!(
            cache.check_and_insert_at(d1, t0 + Duration::from_secs(61)),
            Err(ReplayError::Replayed)
        );

        // After 62 s, d1 expires and d3 can be inserted.
        assert_eq!(
            cache.check_and_insert_at(d3, t0 + Duration::from_secs(62)),
            Ok(())
        );
    }
}
