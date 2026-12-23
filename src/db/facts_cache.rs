//! A few seconds of cache for one expensive read, shared by concurrent callers.
//! A failed read is not stored, so the next caller tries again.

use std::future::Future;
use tokio::sync::Mutex;

/// How long a triage snapshot may be reused. Badge polls land inside this.
pub const TRIAGE_FACTS_TTL_MS: i64 = 5_000;

/// `value` plus the clock time when the load finished.
#[derive(Debug)]
pub struct Cached<T> {
    /// The loaded value.
    pub value: T,
    /// Clock time when the load finished, in milliseconds.
    pub read_at_ms: i64,
}

/// One slot. The mutex is held for the whole load, so overlapping callers
/// wait and then reuse the stored value instead of starting a second load.
pub struct FactsCache<T> {
    ttl_ms: i64,
    /// The value, when its load finished, and when it began.
    inner: Mutex<Option<(T, i64, i64)>>,
}

impl<T: Clone> FactsCache<T> {
    /// Empty cache. `ttl_ms` is how long a successful read may be reused.
    pub fn new(ttl_ms: i64) -> Self {
        Self { ttl_ms, inner: Mutex::new(None) }
    }

    /// Return the cached value, or run `load` and remember it.
    /// `clock` is read before the load (to decide freshness) and again after
    /// a successful load (that second reading is `read_at_ms`).
    pub async fn get<C, F, Fut, E>(&self, mut clock: C, load: F) -> Result<Cached<T>, E>
    where
        C: FnMut() -> i64,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        self.get_since(i64::MIN, &mut clock, load).await
    }

    /// Like [`Self::get`], but a cached value also has to come from a load
    /// that began at or after `since`, the moment a change was known. So a
    /// refresh for a new message never gets rows from before it, and every
    /// caller refreshing for the same change shares one load.
    pub async fn get_since<C, F, Fut, E>(&self, since: i64, mut clock: C, load: F) -> Result<Cached<T>, E>
    where
        C: FnMut() -> i64,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let mut guard = self.inner.lock().await;
        let start = clock();
        if let Some((value, read_at, began)) = guard.as_ref() {
            if start.saturating_sub(*read_at) < self.ttl_ms && *began >= since {
                return Ok(Cached { value: value.clone(), read_at_ms: *read_at });
            }
        }
        let value = load().await?;
        let read_at_ms = clock();
        *guard = Some((value.clone(), read_at_ms, start));
        Ok(Cached { value, read_at_ms })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn ttl_expiry_uses_the_clock_after_the_load() {
        let cache = FactsCache::<u32>::new(5_000);
        let now = AtomicI64::new(1_000);
        let calls = AtomicUsize::new(0);
        let clock = || now.load(Ordering::SeqCst);
        let first = cache
            .get(clock, || {
                calls.fetch_add(1, Ordering::SeqCst);
                now.store(1_040, Ordering::SeqCst);
                async { Ok::<_, String>(1) }
            })
            .await
            .unwrap();
        assert_eq!(first.value, 1);
        assert_eq!(first.read_at_ms, 1_040);
        now.store(6_039, Ordering::SeqCst);
        let hit = cache.get(|| now.load(Ordering::SeqCst), || async { Ok::<_, String>(9) }).await.unwrap();
        assert_eq!(hit.value, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        now.store(6_040, Ordering::SeqCst);
        let second = cache
            .get(
                || now.load(Ordering::SeqCst),
                || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    now.store(6_080, Ordering::SeqCst);
                    async { Ok::<_, String>(2) }
                },
            )
            .await
            .unwrap();
        assert_eq!(second.value, 2);
        assert_eq!(second.read_at_ms, 6_080);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_load() {
        let cache = Arc::new(FactsCache::<u32>::new(5_000));
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let cache_a = cache.clone();
        let calls_a = calls.clone();
        let entered_a = entered.clone();
        let release_a = release.clone();
        let first = tokio::spawn(async move {
            cache_a
                .get(
                    || 0,
                    move || {
                        let calls_a = calls_a.clone();
                        let entered_a = entered_a.clone();
                        let release_a = release_a.clone();
                        async move {
                            calls_a.fetch_add(1, Ordering::SeqCst);
                            entered_a.notify_one();
                            release_a.notified().await;
                            Ok::<_, String>(7)
                        }
                    },
                )
                .await
        });
        entered.notified().await;

        let cache_b = cache.clone();
        let calls_b = calls.clone();
        let second = tokio::spawn(async move {
            cache_b
                .get(
                    || 0,
                    move || {
                        let calls_b = calls_b.clone();
                        async move {
                            calls_b.fetch_add(1, Ordering::SeqCst);
                            Ok::<_, String>(9)
                        }
                    },
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        release.notify_one();
        let a = first.await.unwrap().unwrap();
        let b = second.await.unwrap().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(a.value, 7);
        assert_eq!(b.value, 7);
        assert_eq!(a.read_at_ms, 0);
        assert_eq!(b.read_at_ms, 0);
    }

    #[tokio::test]
    async fn a_known_change_only_accepts_a_load_that_began_after_it() {
        let cache = FactsCache::<u32>::new(5_000);
        cache.get(|| 100, || async { Ok::<_, String>(1) }).await.unwrap();
        // The change was seen at 101: the load that began at 100 may have missed it.
        let fresh = cache.get_since(101, || 200, || async { Ok::<_, String>(2) }).await.unwrap();
        assert_eq!(fresh.value, 2);
        // Another caller for the same change shares that load.
        let shared = cache.get_since(150, || 300, || async { Ok::<_, String>(3) }).await.unwrap();
        assert_eq!(shared.value, 2);
    }

    #[tokio::test]
    async fn errors_are_not_cached() {
        let cache = FactsCache::<u32>::new(5_000);
        let err = cache.get(|| 50, || async { Err::<u32, _>("down".to_string()) }).await;
        assert!(matches!(err, Err(message) if message == "down"));
        let ok = cache.get(|| 50, || async { Ok::<_, String>(4) }).await.unwrap();
        assert_eq!(ok.value, 4);
        assert_eq!(ok.read_at_ms, 50);
        let hit = cache.get(|| 50, || async { Ok::<_, String>(8) }).await.unwrap();
        assert_eq!(hit.value, 4);
    }
}
