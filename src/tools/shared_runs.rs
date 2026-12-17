//! Runs shared by key. A caller asking for a key whose run is going on waits for that
//! run instead of starting another; a success is kept for a while ([`SharedRuns::new`]'s
//! `keep`) and given at once to the callers asking for the same key meanwhile. A failure
//! goes to the callers that waited for that run, never kept: the next caller runs again.
//!
//! A run lasts as long as a caller waits for it: once all of them are gone, it is
//! dropped (a process it started is stopped) and the next caller starts it again. In
//! memory: a kept result is dropped `keep` after its run ended, and at most `capacity`
//! results are kept (the oldest goes first). A result is dropped after the lock is
//! released (dropping one can remove files).

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures::future::{BoxFuture, FutureExt, Shared, WeakShared};
use tokio::time::Instant;

/// A key for what `value` holds (a request, a credential), without keeping it: the
/// SHA-256 of its JSON.
pub fn key_of(value: &impl serde::Serialize) -> String {
    use sha2::{Digest, Sha256};
    let json = serde_json::to_vec(value).unwrap_or_default();
    format!("{:x}", Sha256::digest(&json))
}

type RunFuture<T, E> = BoxFuture<'static, Result<T, E>>;

enum State<T, E> {
    Running(WeakShared<RunFuture<T, E>>),
    Done { value: T, ended: Instant },
}

struct Entry<T, E> {
    /// Tells this run from a later one of the same key.
    id: u64,
    state: State<T, E>,
}

impl<T, E> Entry<T, E> {
    /// A run someone still waits for, or a result still kept.
    fn alive(&self, now: Instant, keep: Duration) -> bool {
        match &self.state {
            State::Running(run) => run.upgrade().is_some(),
            State::Done { ended, .. } => now.duration_since(*ended) < keep,
        }
    }
}

type Entries<K, T, E> = Arc<Mutex<HashMap<K, Entry<T, E>>>>;

pub struct SharedRuns<K, T, E> {
    keep: Duration,
    capacity: usize,
    entries: Entries<K, T, E>,
    next_id: AtomicU64,
}

impl<K, T, E> SharedRuns<K, T, E>
where
    K: Eq + Hash + Clone + Send + 'static,
    T: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
{
    /// Results kept `keep` after their run ended, at most `capacity` of them.
    pub fn new(keep: Duration, capacity: usize) -> Self {
        Self {
            keep,
            capacity,
            entries: Default::default(),
            next_id: AtomicU64::new(0),
        }
    }

    fn lock(
        entries: &Mutex<HashMap<K, Entry<T, E>>>,
    ) -> std::sync::MutexGuard<'_, HashMap<K, Entry<T, E>>> {
        entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for the run of `key` going on, if there is one; never starts any.
    pub async fn wait(&self, key: &K) {
        let run = match Self::lock(&self.entries).get(key).map(|entry| &entry.state) {
            Some(State::Running(run)) => run.upgrade(),
            _ => None,
        };
        if let Some(run) = run {
            run.await.ok();
        }
    }

    /// Whether a run of `key` is going on or its result kept.
    pub fn has(&self, key: &K) -> bool {
        let now = Instant::now();
        Self::lock(&self.entries)
            .get(key)
            .is_some_and(|entry| entry.alive(now, self.keep))
    }

    /// Removes the runs nobody waits for and the results no longer kept: what to drop
    /// once the lock is released.
    fn take_dead(&self, entries: &mut HashMap<K, Entry<T, E>>) -> Vec<Entry<T, E>> {
        let now = Instant::now();
        let dead: Vec<K> = entries
            .iter()
            .filter(|(_, entry)| !entry.alive(now, self.keep))
            .map(|(key, _)| key.clone())
            .collect();
        dead.iter().filter_map(|key| entries.remove(key)).collect()
    }

    /// The result of the run of `key`: kept, the one going on, else the run `start`
    /// makes (called only then).
    pub async fn run<F, Fut>(&self, key: K, start: F) -> Result<T, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
    {
        // Dropped once the lock is released.
        let mut removed = vec![];
        let (id, run) = {
            let mut entries = Self::lock(&self.entries);
            removed.extend(self.take_dead(&mut entries));
            let existing = entries.get(&key).and_then(|entry| match &entry.state {
                State::Done { value, .. } => Some(Err(value.clone())),
                State::Running(run) => run.upgrade().map(|run| Ok((entry.id, run))),
            });
            match existing {
                Some(Err(value)) => return Ok(value),
                Some(Ok(running)) => running,
                None => {
                    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    let run: Shared<RunFuture<T, E>> = start().boxed().shared();
                    if let Some(weak) = run.downgrade() {
                        entries.insert(
                            key.clone(),
                            Entry {
                                id,
                                state: State::Running(weak),
                            },
                        );
                        removed.extend(self.trim(&mut entries));
                    }
                    (id, run)
                }
            }
        };
        drop(removed);
        let result = run.await;
        let mut removed = vec![];
        {
            let mut entries = Self::lock(&self.entries);
            let current = entries
                .get_mut(&key)
                .filter(|entry| entry.id == id && matches!(entry.state, State::Running(_)));
            if let Some(entry) = current {
                match &result {
                    Ok(value) => {
                        entry.state = State::Done {
                            value: value.clone(),
                            ended: Instant::now(),
                        };
                        removed.extend(self.trim(&mut entries));
                        self.forget_later(key, id);
                    }
                    Err(_) => {
                        removed.extend(entries.remove(&key));
                    }
                }
            }
        }
        drop(removed);
        result
    }

    /// At most `capacity` results kept: the oldest go first. Runs going on stay. What
    /// to drop once the lock is released.
    fn trim(&self, entries: &mut HashMap<K, Entry<T, E>>) -> Vec<Entry<T, E>> {
        let mut removed = vec![];
        while entries.len() > self.capacity {
            let oldest = entries
                .iter()
                .filter_map(|(key, entry)| match entry.state {
                    State::Done { ended, .. } => Some((ended, key)),
                    State::Running(_) => None,
                })
                .min_by_key(|(ended, _)| *ended)
                .map(|(_, key)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            removed.extend(entries.remove(&oldest));
        }
        removed
    }

    /// Drops the result of this run `keep` from now (its files go with it).
    fn forget_later(&self, key: K, id: u64) {
        let (entries, keep) = (Arc::clone(&self.entries), self.keep);
        tokio::spawn(async move {
            tokio::time::sleep(keep).await;
            let removed = {
                let mut entries = Self::lock(&entries);
                if entries.get(&key).is_some_and(|entry| entry.id == id) {
                    entries.remove(&key)
                } else {
                    None
                }
            };
            drop(removed);
        });
    }

    /// How many runs and results are held.
    #[cfg(test)]
    fn len(&self) -> usize {
        Self::lock(&self.entries).len()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    type Runs = SharedRuns<&'static str, usize, String>;

    /// A run that counts its starts, waits `wait`, then answers `answer`.
    fn counted(
        starts: &Arc<AtomicUsize>,
        wait: Duration,
        answer: Result<usize, String>,
    ) -> impl FnOnce() -> BoxFuture<'static, Result<usize, String>> {
        let starts = Arc::clone(starts);
        move || {
            let start = starts.fetch_add(1, Ordering::SeqCst);
            async move {
                tokio::time::sleep(wait).await;
                answer.map(|value| value + start * 100)
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_run_then_its_result_is_kept() {
        let runs = Runs::new(Duration::from_secs(60), 8);
        let starts = Arc::new(AtomicUsize::new(0));
        let wait = Duration::from_millis(50);
        let (a, b) = tokio::join!(
            runs.run("a", counted(&starts, wait, Ok(1))),
            runs.run("a", counted(&starts, wait, Ok(2))),
        );
        assert_eq!((a, b), (Ok(1), Ok(1)));
        // Kept: given at once, no new run.
        assert_eq!(runs.run("a", counted(&starts, wait, Ok(3))).await, Ok(1));
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        // Another key runs on its own.
        assert_eq!(runs.run("b", counted(&starts, wait, Ok(4))).await, Ok(104));
    }

    #[tokio::test]
    async fn waiting_never_starts_a_run() {
        let runs = Runs::new(Duration::ZERO, 8);
        let starts = Arc::new(AtomicUsize::new(0));
        runs.wait(&"a").await;
        assert_eq!(runs.len(), 0);
        let over = AtomicUsize::new(0);
        let run = async {
            let wait = Duration::from_millis(50);
            runs.run("a", counted(&starts, wait, Ok(1))).await.unwrap();
            over.fetch_add(1, Ordering::SeqCst);
        };
        let wait = async {
            runs.wait(&"a").await;
            starts.load(Ordering::SeqCst)
        };
        // The run starts first (joined in order), then is waited for.
        let started = std::time::Instant::now();
        let (_, waited) = tokio::join!(run, wait);
        assert_eq!((waited, over.load(Ordering::SeqCst)), (1, 1));
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    #[tokio::test]
    async fn a_failure_goes_to_its_waiters_only() {
        let runs = Runs::new(Duration::from_secs(60), 8);
        let starts = Arc::new(AtomicUsize::new(0));
        let wait = Duration::from_millis(50);
        let (a, b) = tokio::join!(
            runs.run("a", counted(&starts, wait, Err("429".into()))),
            runs.run("a", counted(&starts, wait, Ok(2))),
        );
        assert_eq!((a, b), (Err("429".into()), Err("429".into())));
        assert_eq!(runs.len(), 0);
        // Not kept: the next caller runs again.
        assert_eq!(runs.run("a", counted(&starts, wait, Ok(3))).await, Ok(103));
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_result_is_dropped_after_its_time() {
        let runs = Runs::new(Duration::from_millis(30), 8);
        let starts = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            runs.run("a", counted(&starts, Duration::ZERO, Ok(1))).await,
            Ok(1)
        );
        assert_eq!(runs.len(), 1);
        tokio::time::sleep(Duration::from_millis(80)).await;
        // Forgotten without another call (its files with it).
        assert_eq!(runs.len(), 0);
        assert_eq!(
            runs.run("a", counted(&starts, Duration::ZERO, Ok(2))).await,
            Ok(102)
        );
    }

    #[tokio::test]
    async fn a_run_nobody_waits_for_is_dropped() {
        let runs = Runs::new(Duration::from_secs(60), 8);
        let starts = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        struct OnDrop(Arc<AtomicUsize>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let guard = OnDrop(Arc::clone(&dropped));
        let waited = tokio::time::timeout(
            Duration::from_millis(20),
            runs.run("a", move || async move {
                let _guard = guard;
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok::<usize, String>(1)
            }),
        )
        .await;
        assert!(waited.is_err());
        // Its caller gone, the run went with it (its process stopped).
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(
            runs.run("a", counted(&starts, Duration::ZERO, Ok(2))).await,
            Ok(2)
        );
    }

    #[tokio::test]
    async fn results_of_runs_going_on_together_are_trimmed_once_done() {
        let runs = Runs::new(Duration::from_secs(60), 2);
        let starts = Arc::new(AtomicUsize::new(0));
        let wait = Duration::from_millis(20);
        let (a, b, c) = tokio::join!(
            runs.run("a", counted(&starts, wait, Ok(0))),
            runs.run("b", counted(&starts, wait * 2, Ok(0))),
            runs.run("c", counted(&starts, wait * 3, Ok(0))),
        );
        assert!(a.is_ok() && b.is_ok() && c.is_ok());
        // Three ran together; once done, only `capacity` results stay, the oldest gone.
        assert_eq!(runs.len(), 2);
        assert!(!runs.has(&"a"));
        assert!(runs.has(&"b") && runs.has(&"c"));
    }

    #[tokio::test]
    async fn a_result_is_dropped_outside_the_lock() {
        type Held = Arc<Mutex<HashMap<&'static str, Entry<Probe, String>>>>;
        /// Counts its drops made while the lock is held (removing files under it would
        /// hold every caller).
        struct OnDrop(Held, Arc<AtomicUsize>, Arc<AtomicUsize>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.1.fetch_add(1, Ordering::SeqCst);
                if self.0.try_lock().is_err() {
                    self.2.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        #[derive(Clone)]
        struct Probe(#[allow(dead_code)] Arc<OnDrop>);
        let runs: SharedRuns<&'static str, Probe, String> =
            SharedRuns::new(Duration::from_millis(10), 1);
        let (dropped, locked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let probe = {
            let (entries, dropped, locked) = (
                Arc::clone(&runs.entries),
                Arc::clone(&dropped),
                Arc::clone(&locked),
            );
            move || {
                let value = Probe(Arc::new(OnDrop(entries, dropped, locked)));
                async move { Ok(value) }
            }
        };
        // "a" trimmed by "b" (capacity 1), "b" forgotten after its time.
        drop(runs.run("a", probe.clone()).await);
        drop(runs.run("b", probe.clone()).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(runs.run("c", probe).await);
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
        assert_eq!(locked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn at_most_capacity_results_are_kept() {
        let runs = Runs::new(Duration::from_secs(60), 2);
        let starts = Arc::new(AtomicUsize::new(0));
        for key in ["a", "b", "c"] {
            runs.run(key, counted(&starts, Duration::ZERO, Ok(0)))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(runs.len(), 2);
        // The oldest went first.
        runs.run("a", counted(&starts, Duration::ZERO, Ok(0)))
            .await
            .unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 4);
    }
}
