use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

struct CacheInner<K, T, E> {
    next_id: u64,
    slots: HashMap<K, Slot<T, E>>,
}

enum Slot<T, E> {
    Ready {
        result: Result<T, E>,
        expires_at: Instant,
    },
    InFlight {
        id: u64,
        rx: watch::Receiver<Option<Result<T, E>>>,
    },
}

/// TTL cache with single-flight coalescing for concurrent callers.
///
/// While a load is in flight for key `K`, concurrent callers wait on the same
/// future instead of issuing duplicate backend RPCs. `Ok` results are cached for
/// `success_ttl` and `Err` results (used for lnd failures / degraded responses)
/// are cached for the shorter `error_ttl` so a failing backend is not hammered
/// while still recovering quickly.
pub struct SingleFlightCache<K, T, E> {
    success_ttl: Duration,
    error_ttl: Duration,
    inner: Arc<Mutex<CacheInner<K, T, E>>>,
}

impl<K, T, E> Clone for SingleFlightCache<K, T, E> {
    fn clone(&self) -> Self {
        Self {
            success_ttl: self.success_ttl,
            error_ttl: self.error_ttl,
            inner: Arc::clone(&self.inner),
        }
    }
}

struct InFlightGuard<K: Eq + Hash, T, E> {
    inner: Arc<Mutex<CacheInner<K, T, E>>>,
    key: Option<K>,
    id: u64,
}

impl<K: Eq + Hash, T, E> InFlightGuard<K, T, E> {
    fn disarm(&mut self) {
        self.key = None;
    }
}

impl<K: Eq + Hash, T, E> Drop for InFlightGuard<K, T, E> {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        let mut guard = self.inner.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned single-flight cache mutex");
            poisoned.into_inner()
        });
        if matches!(guard.slots.get(&key), Some(Slot::InFlight { id, .. }) if *id == self.id) {
            guard.slots.remove(&key);
        }
    }
}

impl<K, T, E> SingleFlightCache<K, T, E>
where
    K: Eq + Hash + Clone,
    T: Clone,
    E: Clone,
{
    pub fn new(success_ttl: Duration, error_ttl: Duration) -> Self {
        Self {
            success_ttl,
            error_ttl,
            inner: Arc::new(Mutex::new(CacheInner {
                next_id: 0,
                slots: HashMap::new(),
            })),
        }
    }

    /// Drops all cached entries (and detaches any in-flight load from caching its stale
    /// result) so subsequent callers observe updated state immediately.
    pub fn invalidate(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned single-flight cache mutex");
            poisoned.into_inner()
        });
        guard.slots.clear();
    }

    /// Drops the finished `Ok` entry for `key` if `is_stale` says so. A load under way for
    /// `key`, and every other key, is left alone: a caller that found an entry stale can
    /// call this and load again without cancelling a load another caller has just begun.
    pub fn evict_if(&self, key: &K, is_stale: impl FnOnce(&T) -> bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned single-flight cache mutex");
            poisoned.into_inner()
        });
        if let Some(Slot::Ready {
            result: Ok(value), ..
        }) = guard.slots.get(key)
            && is_stale(value)
        {
            guard.slots.remove(key);
        }
    }

    pub async fn get_or_load<F, Fut>(&self, key: K, loader: F) -> Result<T, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        loop {
            let role = {
                let now = Instant::now();
                let mut guard = self.inner.lock().unwrap_or_else(|poisoned| {
                    log::warn!("recovering from poisoned single-flight cache mutex");
                    poisoned.into_inner()
                });

                match guard.slots.get(&key) {
                    Some(Slot::Ready { result, expires_at }) if *expires_at > now => {
                        return result.clone();
                    }
                    Some(Slot::InFlight { rx, .. }) => Role::Wait(rx.clone()),
                    _ => {
                        let id = guard.next_id;
                        guard.next_id = guard.next_id.wrapping_add(1);
                        let (tx, rx) = watch::channel(None);
                        guard.slots.insert(key.clone(), Slot::InFlight { id, rx });
                        Role::Lead { id, tx }
                    }
                }
            };

            match role {
                Role::Wait(mut rx) => {
                    if rx.wait_for(|v| v.is_some()).await.is_ok()
                        && let Some(result) = rx.borrow().clone()
                    {
                        return result;
                    }
                    // The leader was cancelled before producing a result; loop and retry.
                }
                Role::Lead { id, tx } => {
                    let mut cleanup = InFlightGuard {
                        inner: Arc::clone(&self.inner),
                        key: Some(key.clone()),
                        id,
                    };

                    let result = loader().await;

                    {
                        let mut guard = self.inner.lock().unwrap_or_else(|poisoned| {
                            log::warn!("recovering from poisoned single-flight cache mutex");
                            poisoned.into_inner()
                        });
                        if matches!(
                            guard.slots.get(&key),
                            Some(Slot::InFlight { id: cur_id, .. }) if *cur_id == id
                        ) {
                            let ttl = if result.is_ok() {
                                self.success_ttl
                            } else {
                                self.error_ttl
                            };
                            guard.slots.insert(
                                key,
                                Slot::Ready {
                                    result: result.clone(),
                                    expires_at: Instant::now() + ttl,
                                },
                            );
                        }
                    }

                    cleanup.disarm();
                    let _ = tx.send(Some(result.clone()));
                    return result;
                }
            }
        }
    }
}

enum Role<T, E> {
    Wait(watch::Receiver<Option<Result<T, E>>>),
    Lead {
        id: u64,
        tx: watch::Sender<Option<Result<T, E>>>,
    },
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn coalesces_concurrent_callers_and_respects_success_and_error_ttls() {
        let success_ttl = Duration::from_millis(120);
        let error_ttl = Duration::from_millis(35);
        let cache: SingleFlightCache<u32, u64, &'static str> =
            SingleFlightCache::new(success_ttl, error_ttl);
        let calls = Arc::new(AtomicUsize::new(0));

        // 1. Concurrent callers on a failing load coalesce into a single call.
        let mut err_handles = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let calls = Arc::clone(&calls);
            err_handles.push(tokio::spawn(async move {
                cache
                    .get_or_load(1, || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        Err("lnd down")
                    })
                    .await
            }));
        }
        for h in err_handles {
            assert_eq!(h.await.unwrap(), Err("lnd down"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Within error_ttl, another caller receives the cached error without calling lnd again.
        let cached_err = cache
            .get_or_load(1, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(42)
            })
            .await;
        assert_eq!(cached_err, Err("lnd down"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // After error_ttl expires (well before success_ttl), the loader runs again and recovers.
        tokio::time::sleep(Duration::from_millis(45)).await;
        let mut ok_handles = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let calls = Arc::clone(&calls);
            ok_handles.push(tokio::spawn(async move {
                cache
                    .get_or_load(1, || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        Ok(42)
                    })
                    .await
            }));
        }
        for h in ok_handles {
            assert_eq!(h.await.unwrap(), Ok(42));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // After more than error_ttl (45 ms) but less than success_ttl (120 ms), Ok is still cached.
        tokio::time::sleep(Duration::from_millis(45)).await;
        let still_cached = cache
            .get_or_load(1, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(99)
            })
            .await;
        assert_eq!(still_cached, Ok(42));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // After success_ttl expires, the loader runs again.
        tokio::time::sleep(Duration::from_millis(90)).await;
        let refreshed = cache
            .get_or_load(1, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(99)
            })
            .await;
        assert_eq!(refreshed, Ok(99));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Invalidate drops cached value immediately.
        cache.invalidate();
        let after_invalidate = cache
            .get_or_load(1, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(123)
            })
            .await;
        assert_eq!(after_invalidate, Ok(123));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn evict_if_removes_only_the_stale_finished_entry() {
        let cache: SingleFlightCache<u32, u64, ()> =
            SingleFlightCache::new(Duration::from_secs(60), Duration::ZERO);
        let load = |key: u32, value: u64| {
            let cache = cache.clone();
            async move { cache.get_or_load(key, || async move { Ok(value) }).await }
        };
        assert_eq!(load(7, 1).await, Ok(1));
        assert_eq!(load(30, 1).await, Ok(1));

        // Not stale: kept, so the next caller still gets the cached value.
        cache.evict_if(&7, |value| *value != 1);
        assert_eq!(load(7, 2).await, Ok(1));

        // Stale: removed for that key only.
        cache.evict_if(&7, |value| *value == 1);
        assert_eq!(load(7, 2).await, Ok(2));
        assert_eq!(load(30, 2).await, Ok(1));

        // A load under way is not cancelled: the second caller waits for it.
        cache.evict_if(&7, |_| true);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<()>();
        let leader = {
            let cache = cache.clone();
            tokio::spawn(async move {
                cache
                    .get_or_load(7, || async move {
                        started_tx.send(()).unwrap();
                        finish_rx.await.unwrap();
                        Ok(3)
                    })
                    .await
            })
        };
        started_rx.await.unwrap();
        cache.evict_if(&7, |_| true);
        let follower = tokio::spawn(load(7, 4));
        tokio::task::yield_now().await;
        finish_tx.send(()).unwrap();
        assert_eq!(leader.await.unwrap(), Ok(3));
        assert_eq!(follower.await.unwrap(), Ok(3));
    }
}
