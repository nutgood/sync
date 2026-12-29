//! Signing keys of one identity provider, as cached by the Sync server and
//! by Drive (server.md S-13.3). Both follow the same rules for a rotated
//! key, a slow provider and an outage. Only the lifetime of a set differs.
use std::{
    fmt::Display,
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::{
    sync::watch,
    time::{Instant, timeout_at},
};

/// Cached keys no longer count this long after they were fetched. Bounds how
/// long a key is accepted if the provider withdrew it during an outage.
pub const STALE_MAX: Duration = Duration::from_secs(6 * 3600);
/// A key missing from a current set can refresh it this often.
pub const ROTATION: Duration = Duration::from_secs(60);
/// After a failed refresh, tokens are checked without another one this long.
pub const RETRY: Duration = Duration::from_secs(10);
/// A token whose key is known waits this long for a newer set.
pub const GRACE: Duration = Duration::from_secs(1);

/// Why there is no key for a token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Miss {
    /// The provider did not deliver its keys. The token may be fine.
    Unavailable,
    /// The provider's current set does not have the key.
    Unknown,
}

pub struct KeyCache<T> {
    issuer: String,
    ttl: Duration,
    state: Arc<Mutex<State<T>>>,
}

struct State<T> {
    set: Option<(Instant, Arc<T>)>,
    /// When a refresh failed. Cleared once one succeeds.
    failed: Option<Instant>,
    /// When an unknown key last led to a new set.
    rotated: Option<Instant>,
    running: Option<Refresh>,
}

/// A request to the provider in its own task. It records the result even if
/// everyone who waited for it has gone. Then its sender is dropped.
#[derive(Clone)]
struct Refresh {
    started: Instant,
    done: watch::Receiver<()>,
}

impl Refresh {
    async fn finished(mut self) {
        while self.done.changed().await.is_ok() {}
    }
}

fn within(at: Option<Instant>, limit: Duration) -> bool {
    at.is_some_and(|at| at.elapsed() < limit)
}

fn lock<T>(state: &Mutex<State<T>>) -> MutexGuard<'_, State<T>> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<T: Send + Sync + 'static> KeyCache<T> {
    /// Sets are refreshed on demand once they are older than `ttl`. The
    /// issuer only labels log messages.
    pub fn new(issuer: String, ttl: Duration) -> Self {
        Self {
            issuer,
            ttl,
            state: Arc::new(Mutex::new(State {
                set: None,
                failed: None,
                rotated: None,
                running: None,
            })),
        }
    }

    /// A set within its lifetime, for steps that need the provider anyway.
    /// Callers share a running request and its failure. The next call after
    /// a failure asks again at once.
    pub async fn current<F, E>(&self, fetch: impl FnOnce() -> F) -> Option<Arc<T>>
    where
        F: Future<Output = Result<T, E>> + Send + 'static,
        E: Display,
    {
        let refresh = {
            let mut state = lock(&self.state);
            if let Some(set) = self.fresh(&state) {
                return Some(set);
            }
            match state.running() {
                Some(refresh) => refresh,
                None => self.start(&mut state, fetch()),
            }
        };
        refresh.finished().await;
        self.fresh(&lock(&self.state))
    }

    /// What `pick` finds for one token. It returns `None` if the set lacks
    /// the token's key.
    pub async fn find<K, F, E>(
        &self,
        pick: impl Fn(&Arc<T>) -> Option<K>,
        fetch: impl Fn() -> F,
    ) -> Result<K, Miss>
    where
        F: Future<Output = Result<T, E>> + Send + 'static,
        E: Display,
    {
        let (mut asked, mut waited) = (false, false);
        loop {
            let seen = lock(&self.state).set.clone();
            let at = seen.as_ref().map(|(at, _)| *at);
            let fresh = within(at, self.ttl);
            let key = seen
                .as_ref()
                .filter(|_| within(at, STALE_MAX))
                .and_then(|(_, set)| pick(set));
            let key = match key {
                Some(key) if fresh => return Ok(key),
                key => key,
            };
            let refresh = {
                let mut state = lock(&self.state);
                if state.set.as_ref().map(|(at, _)| *at) != at {
                    continue; // Somebody else just stored another set.
                }
                let running = state.running();
                // One request answers this call, unless it was made before
                // the call and succeeded without the token's key.
                if asked
                    || (waited && state.failed.is_some())
                    || (running.is_none() && within(state.failed, RETRY))
                {
                    let unknown = fresh && state.failed.is_none();
                    return key.ok_or(if unknown {
                        Miss::Unknown
                    } else {
                        Miss::Unavailable
                    });
                }
                match running {
                    Some(refresh) => refresh,
                    None if fresh && within(state.rotated, ROTATION) => {
                        return Err(Miss::Unknown);
                    }
                    None => {
                        asked = true;
                        self.start(&mut state, fetch())
                    }
                }
            };
            waited = true;
            match key {
                // The provider is slow. Do not hold up a token we can check.
                Some(key) => {
                    if timeout_at(refresh.started + GRACE, refresh.finished())
                        .await
                        .is_err()
                    {
                        return Ok(key);
                    }
                }
                None => refresh.finished().await,
            }
        }
    }

    fn fresh(&self, state: &State<T>) -> Option<Arc<T>> {
        let (at, set) = state.set.as_ref()?;
        (at.elapsed() < self.ttl).then(|| set.clone())
    }

    fn start<F, E>(&self, state: &mut State<T>, fetch: F) -> Refresh
    where
        F: Future<Output = Result<T, E>> + Send + 'static,
        E: Display,
    {
        let (sender, done) = watch::channel(());
        let refresh = Refresh {
            started: Instant::now(),
            done,
        };
        state.running = Some(refresh.clone());
        // An expired set is due for a refresh in any case.
        let rotation = self.fresh(state).is_some();
        let (shared, issuer) = (self.state.clone(), self.issuer.clone());
        tokio::spawn(async move {
            let _done = sender;
            let result = fetch.await.map_err(|error| error.to_string());
            let now = Instant::now();
            let mut state = lock(&shared);
            match result {
                Ok(set) => {
                    state.set = Some((now, Arc::new(set)));
                    state.failed = None;
                    if rotation {
                        state.rotated = Some(now);
                    }
                }
                Err(error) => {
                    tracing::warn!(issuer, "cannot refresh the provider's keys: {error}");
                    state.failed = Some(now);
                }
            }
        });
        refresh
    }
}

impl<T> State<T> {
    fn running(&self) -> Option<Refresh> {
        self.running
            .clone()
            .filter(|refresh| refresh.done.has_changed().is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
    use tokio::time::{advance, sleep};

    const TTL: Duration = Duration::from_secs(300);
    const MS: Duration = Duration::from_millis(1);

    /// A provider that publishes one key and answers after `delay`.
    #[derive(Default)]
    struct Source {
        key: AtomicUsize,
        down: AtomicBool,
        delay_ms: AtomicU64,
        asked: AtomicUsize,
    }

    struct Fixture {
        cache: KeyCache<usize>,
        source: Arc<Source>,
    }

    impl Fixture {
        /// Holds a set with key 0 that was just fetched.
        async fn new() -> Arc<Self> {
            let fixture = Arc::new(Self {
                cache: KeyCache::new("https://id.example".into(), TTL),
                source: Arc::default(),
            });
            assert_eq!(fixture.find(0).await, Ok(0));
            fixture
        }

        fn fetch(&self) -> impl Future<Output = Result<usize, &'static str>> + Send + use<> {
            let source = self.source.clone();
            source.asked.fetch_add(1, SeqCst);
            async move {
                sleep(Duration::from_millis(source.delay_ms.load(SeqCst))).await;
                if source.down.load(SeqCst) {
                    return Err("down");
                }
                Ok(source.key.load(SeqCst))
            }
        }

        async fn find(&self, key: usize) -> Result<usize, Miss> {
            self.cache
                .find(|set| (**set == key).then_some(key), || self.fetch())
                .await
        }

        async fn current(&self) -> Option<usize> {
            self.cache.current(|| self.fetch()).await.map(|set| *set)
        }

        fn set(&self, key: usize, down: bool, delay_ms: u64) {
            self.source.key.store(key, SeqCst);
            self.source.down.store(down, SeqCst);
            self.source.delay_ms.store(delay_ms, SeqCst);
        }

        fn asked(&self) -> usize {
            self.source.asked.load(SeqCst)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_outage_keeps_known_keys_for_a_limited_time() {
        let f = Fixture::new().await;
        f.set(0, true, 0);
        advance(TTL).await;
        assert_eq!(f.find(0).await, Ok(0));
        assert_eq!(f.asked(), 2);
        // The failure also answers those who come soon after it.
        advance(RETRY - MS).await;
        assert_eq!(f.find(0).await, Ok(0));
        assert_eq!(f.find(1).await, Err(Miss::Unavailable));
        assert_eq!(f.asked(), 2);
        advance(MS).await;
        assert_eq!(f.find(0).await, Ok(0));
        assert_eq!(f.asked(), 3);
        // Steps that need the provider do not use an old set.
        assert_eq!(f.current().await, None);
        advance(STALE_MAX - TTL - RETRY).await;
        assert_eq!(f.find(0).await, Err(Miss::Unavailable));
        f.set(0, false, 0);
        advance(RETRY).await;
        assert_eq!(f.find(0).await, Ok(0));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_key_is_only_final_after_a_successful_refresh() {
        let f = Fixture::new().await;
        f.set(1, true, 0);
        for _ in 0..2 {
            assert_eq!(f.find(1).await, Err(Miss::Unavailable));
        }
        assert_eq!(f.asked(), 2);
        // The current set is not lost.
        assert_eq!(f.find(0).await, Ok(0));
        f.set(1, false, 0);
        advance(RETRY).await;
        assert_eq!(f.find(1).await, Ok(1));
        assert_eq!(f.asked(), 3);
        // A withdrawn or made-up key cannot repeat the request.
        for key in [0, 2, 3] {
            assert_eq!(f.find(key).await, Err(Miss::Unknown));
        }
        assert_eq!(f.asked(), 3);
        advance(ROTATION).await;
        assert_eq!(f.find(2).await, Err(Miss::Unknown));
        assert_eq!(f.asked(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_withdrawn_key_ends_with_the_next_set() {
        let f = Fixture::new().await;
        f.set(1, false, 500);
        advance(TTL).await;
        assert_ne!(f.find(0).await, Ok(0));
        assert_eq!(f.find(1).await, Ok(1));
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_callers_share_one_request_and_its_result() {
        let f = Fixture::new().await;
        for (key, down, expected) in [(1, true, Err(Miss::Unavailable)), (1, false, Ok(1))] {
            f.set(key, down, 5000);
            let before = f.asked();
            let (a, b, c) = tokio::join!(f.find(1), f.find(1), f.find(1));
            assert_eq!([a, b, c], [expected; 3]);
            assert_eq!(f.asked(), before + 1);
            advance(RETRY).await;
        }
        f.set(1, true, 5000);
        advance(TTL).await;
        let before = f.asked();
        assert_eq!(tokio::join!(f.current(), f.current()), (None, None));
        assert_eq!(f.asked(), before + 1);
        f.set(1, false, 0);
        assert_eq!(f.current().await, Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_provider_does_not_hold_up_a_known_key() {
        let f = Fixture::new().await;
        f.set(0, false, 20_000);
        advance(TTL).await;
        let start = Instant::now();
        assert_eq!(f.find(0).await, Ok(0));
        assert!(start.elapsed() <= GRACE + MS * 2);
        // The wait counts from the request, not for each caller.
        let start = Instant::now();
        assert_eq!(f.find(0).await, Ok(0));
        assert!(start.elapsed() <= MS * 2);
        assert_eq!(f.asked(), 2);
        // Nobody waits for the request, but its result counts.
        sleep(Duration::from_secs(20)).await;
        assert_eq!(f.find(0).await, Ok(0));
        assert_eq!(f.current().await, Some(0));
        assert_eq!(f.asked(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_caller_does_not_lose_the_result() {
        for down in [false, true] {
            let f = Fixture::new().await;
            f.set(1, down, 5000);
            let first = tokio::spawn({
                let f = f.clone();
                async move { f.find(1).await }
            });
            sleep(Duration::from_secs(1)).await;
            first.abort();
            assert!(first.await.unwrap_err().is_cancelled());
            let expected = if down { Err(Miss::Unavailable) } else { Ok(1) };
            assert_eq!(f.find(1).await, expected);
            assert_eq!(f.find(1).await, expected);
            assert_eq!(f.asked(), 2);
        }
    }
}
