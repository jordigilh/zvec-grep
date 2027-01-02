//! The scip-java admission policy queue (DD R8): debounce with a hard cap,
//! latest-wins pending slot per worktree, memory-gated concurrency, and
//! shutdown/drain + panic repair with the daemon scheduler's proven
//! invariants (DD D1). Durations and the memory probe are injectable
//! (R#F9); tests run on tokio's paused clock.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::ScipError;

/// Host memory availability, injectable for tests (R#F9).
pub trait MemoryProbe: Send + Sync {
    fn available_bytes(&self) -> u64;
}

/// Production probe via sysinfo (already a workspace dependency).
pub struct SysinfoMemoryProbe;

impl MemoryProbe for SysinfoMemoryProbe {
    fn available_bytes(&self) -> u64 {
        let mut system = sysinfo::System::new();
        system.refresh_memory();
        system.available_memory()
    }
}

/// The adopted memory gate (DD R8): ≥ `high_memory_bytes` free grants
/// `max_concurrent` slots, ≥ `low_memory_bytes` grants 1, below that 0
/// (jobs defer, never drop).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdmissionConfig {
    pub max_concurrent: usize,
    pub low_memory_bytes: u64,
    pub high_memory_bytes: u64,
    /// Re-check interval while jobs are deferred for memory (R#F3).
    pub gate_recheck: Duration,
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 2,
            low_memory_bytes: 4 * 1024 * 1024 * 1024,
            high_memory_bytes: 8 * 1024 * 1024 * 1024,
            gate_recheck: Duration::from_secs(30),
        }
    }
}

/// The queue policy (adopted staleness policy, DD R8).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueueConfig {
    /// Quiet window coalescing refresh requests per worktree.
    pub debounce: Duration,
    /// Hard cap on the debounce window from the first buffered request.
    pub debounce_max_wait: Duration,
    pub admission: AdmissionConfig,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_secs(15),
            debounce_max_wait: Duration::from_secs(60),
            admission: AdmissionConfig::default(),
        }
    }
}

/// One job request, handed to the executor with its cancellation token.
#[derive(Debug)]
pub struct ScipJob {
    pub root: PathBuf,
    pub cancellation: CancellationToken,
}

/// Outcome of one executed job.
#[derive(Debug)]
pub enum JobOutcome {
    Succeeded,
    Failed(ScipError),
    Cancelled,
}

/// Executes one scip-java indexing job. Production runs the whole pipeline
/// (install → run → checks → convert → swap); test doubles script
/// outcomes — genuine second implementations (DD D1).
#[async_trait]
pub trait ScipJobExecutor: Send + Sync {
    async fn execute(&self, job: &ScipJob) -> JobOutcome;
}

struct DebounceWindow {
    first: tokio::time::Instant,
    last: tokio::time::Instant,
}

struct JobEntry {
    root: PathBuf,
    job: ScipJob,
    finished: AtomicBool,
}

struct QueueState {
    windows: HashMap<PathBuf, DebounceWindow>,
    /// Latest-wins pending slot per root (R8): present in both the map and
    /// the FIFO; dead entries are swept at dispatch time.
    pending_by_root: HashMap<PathBuf, Arc<JobEntry>>,
    waiters: VecDeque<Arc<JobEntry>>,
    active_by_root: HashMap<PathBuf, Arc<JobEntry>>,
    dispatcher_started: bool,
}

struct QueueInner {
    executor: Arc<dyn ScipJobExecutor>,
    memory: Arc<dyn MemoryProbe>,
    config: QueueConfig,
    state: Mutex<QueueState>,
    grants: Notify,
    closed: AtomicBool,
    running: AtomicUsize,
    drained: Notify,
}

/// The admission policy queue.
#[derive(Clone)]
pub struct ScipJobQueue {
    inner: Arc<QueueInner>,
}

impl ScipJobQueue {
    /// # Panics
    ///
    /// Panics when `config.admission.max_concurrent` is zero (the memory
    /// gate already models 0 slots; the configured ceiling must be ≥ 1).
    pub fn new(
        executor: Arc<dyn ScipJobExecutor>,
        memory: Arc<dyn MemoryProbe>,
        config: QueueConfig,
    ) -> Self {
        assert!(
            config.admission.max_concurrent >= 1,
            "max_concurrent must be at least 1"
        );
        Self {
            inner: Arc::new(QueueInner {
                executor,
                memory,
                config,
                state: Mutex::new(QueueState {
                    windows: HashMap::new(),
                    pending_by_root: HashMap::new(),
                    waiters: VecDeque::new(),
                    active_by_root: HashMap::new(),
                    dispatcher_started: false,
                }),
                grants: Notify::new(),
                closed: AtomicBool::new(false),
                running: AtomicUsize::new(0),
                drained: Notify::new(),
            }),
        }
    }

    /// Opens or extends this root's debounce window. At most one pending
    /// job per worktree exists when the window closes (latest-wins, R8).
    ///
    /// # Errors
    ///
    /// [`ScipError::QueueClosed`] when the queue is shut down.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime context: the debounce task is
    /// `tokio::spawn`ed. Call from
    /// within the runtime that owns the runner.
    ///
    /// The root must be canonical (the runner canonicalizes before
    /// queueing): distinct spellings of one worktree serialize
    /// independently.
    pub fn request_refresh(&self, root: PathBuf) -> Result<(), ScipError> {
        self.submit(root, false)
    }

    /// Submits only when no debounce window, pending job, or running job
    /// exists for the root — the lookup path's idempotent arm: polling
    /// during a regeneration must not schedule a second full build
    /// (OCR r2 on runner.rs). Explicit [`request_refresh`] stays
    /// unconditional so freshness events always enqueue follow-up work;
    /// once the in-flight job ends (success or failure) the next lookup
    /// finds the root idle and submits again.
    ///
    /// # Errors
    ///
    /// [`ScipError::QueueClosed`] when the queue is shut down.
    pub fn request_refresh_if_idle(&self, root: PathBuf) -> Result<(), ScipError> {
        self.submit(root, true)
    }

    /// Shared submission path. `only_if_idle` skips the submission when
    /// any work (window, pending, or running) exists for the root; the
    /// closed flag is checked BOTH before and under the state lock,
    /// exactly like the public surface, so a submission racing `close()`
    /// can never insert a window after the shutdown cleanup pass.
    fn submit(&self, root: PathBuf, only_if_idle: bool) -> Result<(), ScipError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(ScipError::QueueClosed("the scip queue is shut down".into()));
        }
        let now = tokio::time::Instant::now();
        let mut state = lock(&self.inner.state);
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(ScipError::QueueClosed("the scip queue is shut down".into()));
        }
        if only_if_idle
            && (state.windows.contains_key(&root)
                || state.pending_by_root.contains_key(&root)
                || state.active_by_root.contains_key(&root))
        {
            return Ok(());
        }
        ensure_dispatcher(&self.inner, &mut state);
        if let Some(window) = state.windows.get_mut(&root) {
            window.last = now;
        } else {
            state.windows.insert(
                root.clone(),
                DebounceWindow {
                    first: now,
                    last: now,
                },
            );
            let inner = Arc::clone(&self.inner);
            tokio::spawn(debounce_window(inner, root));
        }
        Ok(())
    }

    /// Whether a debounce window, pending job, or running job exists for
    /// this root.
    #[must_use]
    pub fn is_active(&self, root: &Path) -> bool {
        let state = lock(&self.inner.state);
        state.active_by_root.contains_key(root)
            || state.pending_by_root.contains_key(root)
            || state.windows.contains_key(root)
    }

    /// Cancels a root's debounce window and pending job (eviction support).
    /// A running job observes its token and stops.
    pub fn cancel_root(&self, root: &Path) {
        let mut state = lock(&self.inner.state);
        state.windows.remove(root);
        if let Some(pending) = state.pending_by_root.remove(root) {
            pending.job.cancellation.cancel();
        }
        if let Some(active) = state.active_by_root.get(root) {
            active.job.cancellation.cancel();
        }
    }

    /// Cancels pending jobs, lets running jobs observe their cancellation
    /// tokens, rejects new submissions, and waits for slots to drain (the
    /// daemon scheduler's `shutdown` invariant, DD D1 / R#F4).
    pub async fn close(&self) {
        if !self.inner.closed.swap(true, Ordering::AcqRel) {
            {
                let mut state = lock(&self.inner.state);
                state.windows.clear();
                let stranded = std::mem::take(&mut state.waiters);
                state.pending_by_root.clear();
                for entry in stranded {
                    entry.job.cancellation.cancel();
                }
                for entry in state.active_by_root.values() {
                    entry.job.cancellation.cancel();
                }
            }
            self.inner.grants.notify_waiters();
        }
        loop {
            let notified = self.inner.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.running.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

async fn debounce_window(inner: Arc<QueueInner>, root: PathBuf) {
    let config = inner.config;
    loop {
        let (first, last) = {
            let state = lock(&inner.state);
            let Some(window) = state.windows.get(&root) else {
                return;
            };
            (window.first, window.last)
        };
        let now = tokio::time::Instant::now();
        let quiet_elapsed = now.saturating_duration_since(last);
        let window_elapsed = now.saturating_duration_since(first);
        if quiet_elapsed >= config.debounce || window_elapsed >= config.debounce_max_wait {
            promote(&inner, &root);
            return;
        }
        // wake when the quiet window can have elapsed, or at the hard cap
        let until_quiet = config
            .debounce
            .checked_sub(quiet_elapsed)
            .unwrap_or(Duration::ZERO);
        let until_cap = config
            .debounce_max_wait
            .checked_sub(window_elapsed)
            .unwrap_or(Duration::ZERO);
        tokio::time::sleep(until_quiet.min(until_cap)).await;
    }
}

/// Closes the root's debounce window and installs the latest-wins pending
/// job (R8): an existing pending entry is cancelled and replaced; a
/// running job for the same root keeps its slot and the new job waits.
/// A request landing between the debounce loop's window read and this
/// lock is subsumed — the job runs the current repo state regardless, so
/// only up to one quiet-window quantum of delay can be lost.
fn promote(inner: &Arc<QueueInner>, root: &Path) {
    let mut state = lock(&inner.state);
    // The window must still exist: cancel_root (or close) may have removed
    // it between the debounce loop's read and this lock — promoting then
    // would start one extra indexing run after cancellation.
    if state.windows.remove(root).is_none() {
        return;
    }
    if inner.closed.load(Ordering::Acquire) {
        return;
    }
    if let Some(previous) = state.pending_by_root.remove(root) {
        previous.job.cancellation.cancel();
    }
    let entry = Arc::new(JobEntry {
        root: root.to_owned(),
        job: ScipJob {
            root: root.to_owned(),
            cancellation: CancellationToken::new(),
        },
        finished: AtomicBool::new(false),
    });
    state
        .pending_by_root
        .insert(root.to_owned(), Arc::clone(&entry));
    state.waiters.push_back(entry);
    drop(state);
    inner.grants.notify_waiters();
}

fn ensure_dispatcher(inner: &Arc<QueueInner>, state: &mut QueueState) {
    if state.dispatcher_started {
        return;
    }
    state.dispatcher_started = true;
    tokio::spawn(dispatch_loop(Arc::clone(inner)));
}

/// Grants free running slots to queued jobs, re-checking the memory gate on
/// every wake and on the periodic tick so deferred jobs resume when memory
/// recovers (R#F3). The dispatcher is the only remover of the waiter deque;
/// entries whose root is running are skipped, not blocked on.
async fn dispatch_loop(inner: Arc<QueueInner>) {
    let mut tick = tokio::time::interval(inner.config.admission.gate_recheck);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let notified = inner.grants.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        loop {
            // The gate is evaluated on every dispatch attempt (R#F3),
            // OUTSIDE the state lock: the production memory probe is
            // syscall-heavy and must not block refreshes and lookups
            // waiting on the lock.
            let allowed = allowed_slots(&inner);
            let mut state = lock(&inner.state);
            if inner.closed.load(Ordering::Acquire) {
                let stranded = std::mem::take(&mut state.waiters);
                state.pending_by_root.clear();
                for entry in stranded {
                    entry.job.cancellation.cancel();
                }
                return;
            }
            sweep_dead_waiters(&mut state);
            if inner.running.load(Ordering::Acquire) >= allowed {
                break;
            }
            let Some(index) = next_grantable(&state) else {
                break;
            };
            let entry = state.waiters.remove(index).expect("index just found");
            if entry.finished.load(Ordering::Acquire) || entry.job.cancellation.is_cancelled() {
                // Drop the pending-map entry too: a granted-but-dead
                // waiter must not leave its Arc in pending_by_root
                // finding on queue.rs:375).
                drop_pending(&mut state, &entry);
                continue;
            }
            drop_pending(&mut state, &entry);
            state
                .active_by_root
                .insert(entry.root.clone(), Arc::clone(&entry));
            drop(state);
            // Outside the state lock: close() may observe running == 0 in
            // the gap before this fetch_add and return early. Benign by
            // construction — close's cancel pass covered this entry under
            // the lock, and run_job re-checks the token before executing —
            // so the entry cannot escape cancellation.
            inner.running.fetch_add(1, Ordering::AcqRel);
            inner.grants.notify_waiters();
            tokio::spawn(run_job(Arc::clone(&inner), entry));
        }
        tokio::select! {
            () = notified => {},
            _ = tick.tick() => {},
        }
    }
}

/// The memory gate (DD R8): evaluated fresh on every call.
fn allowed_slots(inner: &QueueInner) -> usize {
    let available = inner.memory.available_bytes();
    let admission = &inner.config.admission;
    if available >= admission.high_memory_bytes {
        admission.max_concurrent
    } else {
        usize::from(available >= admission.low_memory_bytes)
    }
}

/// Index of the first live waiter whose root is not running (per-root
/// serialization without head-of-line blocking across roots).
fn next_grantable(state: &QueueState) -> Option<usize> {
    state.waiters.iter().position(|entry| {
        !entry.finished.load(Ordering::Acquire)
            && !entry.job.cancellation.is_cancelled()
            && !state.active_by_root.contains_key(&entry.root)
    })
}

fn sweep_dead_waiters(state: &mut QueueState) {
    let mut index = 0;
    while index < state.waiters.len() {
        let entry = state.waiters[index].clone();
        if entry.finished.load(Ordering::Acquire) {
            state.waiters.remove(index);
            continue;
        }
        if entry.job.cancellation.is_cancelled() {
            state.waiters.remove(index);
            drop_pending(state, &entry);
            entry.finished.store(true, Ordering::Release);
            continue;
        }
        index += 1;
    }
}

/// Removes the root's pending-map entry only when it is `entry` itself: a
/// cancelled stale entry must not unlink a newer latest-wins replacement.
fn drop_pending(state: &mut QueueState, entry: &Arc<JobEntry>) {
    if state
        .pending_by_root
        .get(&entry.root)
        .is_some_and(|pending| Arc::ptr_eq(pending, entry))
    {
        state.pending_by_root.remove(&entry.root);
    }
}

async fn run_job(inner: Arc<QueueInner>, entry: Arc<JobEntry>) {
    // Drop repair (the daemon's FinishOnDrop invariant, R#F4): a panic or
    // dropped strand still releases the slot and the root.
    let _guard = FinishOnDrop {
        inner: Arc::clone(&inner),
        root: entry.root.clone(),
        finished: &entry.finished,
    };
    if entry.job.cancellation.is_cancelled() {
        return;
    }
    let outcome = inner.executor.execute(&entry.job).await;
    if let JobOutcome::Failed(error) = outcome {
        tracing::warn!(
            root = %entry.root.display(),
            error = %error,
            "scip-java indexing job failed"
        );
    }
}

/// Releases a running slot and the root when the strand ends without an
/// explicit finish — panic, abort, or an early return path. Per-root
/// serialization guarantees only this strand's entry is the root's active
/// entry, so removal by root is safe.
struct FinishOnDrop<'a> {
    inner: Arc<QueueInner>,
    root: PathBuf,
    finished: &'a AtomicBool,
}

impl Drop for FinishOnDrop<'_> {
    fn drop(&mut self) {
        self.finished.store(true, Ordering::Release);
        self.inner.running.fetch_sub(1, Ordering::AcqRel);
        lock(&self.inner.state).active_by_root.remove(&self.root);
        self.inner.grants.notify_waiters();
        self.inner.drained.notify_waiters();
    }
}

fn lock(state: &Mutex<QueueState>) -> std::sync::MutexGuard<'_, QueueState> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// Configured memory probe for tests.
    struct FakeMemory(StdMutex<u64>);

    impl MemoryProbe for FakeMemory {
        fn available_bytes(&self) -> u64 {
            *self.0.lock().expect("memory lock")
        }
    }

    /// Executor that records each execution root and whether its token was
    /// cancelled, then parks until the test releases it (or the token is
    /// cancelled, mirroring how the production pipeline parks on the
    /// external process).
    struct RecordingExecutor {
        executions: StdMutex<Vec<String>>,
        release_gate: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<()>>,
    }

    impl RecordingExecutor {
        fn new() -> (Arc<Self>, tokio::sync::mpsc::Sender<()>) {
            let (release, receiver) = tokio::sync::mpsc::channel(32);
            let executor = Self {
                executions: StdMutex::new(Vec::new()),
                release_gate: tokio::sync::Mutex::new(receiver),
            };
            (Arc::new(executor), release)
        }

        fn roots(&self) -> Vec<String> {
            self.executions.lock().expect("executions lock").clone()
        }
    }

    #[async_trait]
    impl ScipJobExecutor for RecordingExecutor {
        async fn execute(&self, job: &ScipJob) -> JobOutcome {
            self.executions
                .lock()
                .expect("executions lock")
                .push(job.root.to_string_lossy().into_owned());
            let mut gate = self.release_gate.lock().await;
            tokio::select! {
                permit = gate.recv() => {
                    assert!(permit.is_some(), "release channel closed");
                }
                () = job.cancellation.cancelled() => {}
            }
            if job.cancellation.is_cancelled() {
                JobOutcome::Cancelled
            } else {
                JobOutcome::Succeeded
            }
        }
    }

    fn fast_config() -> QueueConfig {
        QueueConfig {
            debounce: Duration::from_millis(50),
            debounce_max_wait: Duration::from_millis(150),
            admission: AdmissionConfig {
                max_concurrent: 2,
                low_memory_bytes: 4,
                high_memory_bytes: 8,
                gate_recheck: Duration::from_millis(10),
            },
        }
    }

    fn paused() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("runtime")
    }

    #[test]
    fn runner_latest_wins_single_pending() {
        let runtime = paused();
        runtime.block_on(async move {
            let (executor, release) = RecordingExecutor::new();
            let memory = Arc::new(FakeMemory(StdMutex::new(u64::MAX)));
            let dyn_executor: Arc<dyn ScipJobExecutor> = executor.clone();
            let queue = ScipJobQueue::new(dyn_executor, memory, fast_config());

            let root = PathBuf::from("/wt");
            // three requests inside one debounce window coalesce into one
            // job (latest-wins: never a stack of pending jobs)
            for _ in 0..3 {
                queue.request_refresh(root.clone()).expect("submit");
                tokio::time::advance(Duration::from_millis(10)).await;
            }
            tokio::time::advance(Duration::from_millis(80)).await;
            release.send(()).await.expect("release");
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_millis(10)).await;
            // The discriminating observable: exactly one execution ran —
            // a debounce that never fires also leaves (0, 0).
            assert_eq!(executor.roots(), vec!["/wt".to_owned()]);
            assert_eq!(
                queue_stats(&queue),
                (0, 0),
                "one execution, no leftover pending or active entries"
            );

            // The cancel-and-replace arm of promote: with jobs deferred by
            // the memory gate, a second promote must cancel the first
            // pending entry, leaving exactly one waiter (a promote that
            // pushes without cancelling leaves two waiters here).
            let memory = Arc::new(FakeMemory(StdMutex::new(0)));
            let (executor_deferred, _release) = RecordingExecutor::new();
            let dyn_deferred: Arc<dyn ScipJobExecutor> = executor_deferred.clone();
            let queue = ScipJobQueue::new(dyn_deferred, memory, fast_config());
            queue.request_refresh(root.clone()).expect("submit");
            tokio::time::advance(Duration::from_millis(80)).await;
            // pending entry 1 sits deferred at 0 slots
            assert_eq!(queue_stats(&queue).0, 1);
            queue.request_refresh(root.clone()).expect("submit");
            tokio::time::advance(Duration::from_millis(80)).await;
            tokio::task::yield_now().await;
            assert_eq!(
                queue_stats(&queue).0,
                1,
                "the first pending entry was cancelled and swept; only the newest remains"
            );
        });
    }

    fn queue_stats(queue: &ScipJobQueue) -> (usize, usize) {
        let state = lock(&queue.inner.state);
        (state.waiters.len(), state.active_by_root.len())
    }

    #[test]
    fn debounce_fires_once_and_reopens_after_completion() {
        let runtime = paused();
        runtime.block_on(async move {
            let (executor, release) = RecordingExecutor::new();
            let memory = Arc::new(FakeMemory(StdMutex::new(u64::MAX)));
            let dyn_executor: Arc<dyn ScipJobExecutor> = executor.clone();
            let queue = ScipJobQueue::new(dyn_executor, memory, fast_config());
            let root = PathBuf::from("/wt");
            queue.request_refresh(root.clone()).expect("submit");
            tokio::time::advance(Duration::from_millis(80)).await;
            release.send(()).await.expect("release");
            assert_eq!(executor.roots().len(), 1);

            // a further request starts a fresh window: refresh while the
            // previous job is done
            tokio::time::advance(Duration::from_millis(80)).await;
            queue.request_refresh(root).expect("submit");
            tokio::time::advance(Duration::from_millis(80)).await;
            release.send(()).await.expect("release");
            assert_eq!(executor.roots().len(), 2);
        });
    }

    #[test]
    fn runner_debounce_and_max_wait() {
        let runtime = paused();
        runtime.block_on(async move {
            let (executor, release) = RecordingExecutor::new();
            let memory = Arc::new(FakeMemory(StdMutex::new(u64::MAX)));
            let queue = ScipJobQueue::new(executor, memory, fast_config());
            let root = PathBuf::from("/wt");
            // continuous stream: the quiet window never elapses, the 150ms
            // hard cap must fire the promotion
            for _ in 0..8 {
                queue.request_refresh(root.clone()).expect("submit");
                tokio::time::advance(Duration::from_millis(25)).await;
            }
            release.send(()).await.expect("release");
            assert_eq!(
                queue_stats(&queue),
                (0, 1),
                "the capped-out job started exactly once"
            );
        });
    }

    #[test]
    fn runner_memory_gate_slots() {
        let runtime = paused();
        runtime.block_on(async move {
            let (executor, release) = RecordingExecutor::new();
            let memory = Arc::new(FakeMemory(StdMutex::new(0)));
            let dyn_executor: Arc<dyn ScipJobExecutor> = executor.clone();
            let queue = ScipJobQueue::new(
                dyn_executor,
                Arc::clone(&memory) as Arc<dyn MemoryProbe>,
                fast_config(),
            );
            let a = PathBuf::from("/wt-a");
            let b = PathBuf::from("/wt-b");
            queue.request_refresh(a).expect("submit");
            queue.request_refresh(b).expect("submit");
            tokio::time::advance(Duration::from_millis(200)).await;
            // below the low gate: 0 slots, nothing runs; jobs defer
            assert!(executor.roots().is_empty());

            // memory recovers to the low gate: exactly one slot
            *memory.0.lock().expect("memory lock") = 4;
            for _ in 0..200 {
                if !executor.roots().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(executor.roots().len(), 1);

            // past the high gate: the second root runs too
            *memory.0.lock().expect("memory lock") = 8;
            for _ in 0..200 {
                if executor.roots().len() == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(executor.roots().len(), 2);

            release.send(()).await.expect("release");
            release.send(()).await.expect("release");
        });
    }

    #[test]
    fn runner_shutdown_cancels_and_drains() {
        let runtime = paused();
        runtime.block_on(async move {
            let (executor, release) = RecordingExecutor::new();
            let memory = Arc::new(FakeMemory(StdMutex::new(u64::MAX)));
            let queue = ScipJobQueue::new(executor, memory, fast_config());
            let root = PathBuf::from("/wt");
            queue.request_refresh(root.clone()).expect("submit");
            tokio::time::advance(Duration::from_millis(80)).await;
            // one job running, parked; a second request opened a window
            queue.request_refresh(root.clone()).expect("submit");
            // close: drains once the running job observes its token
            tokio::time::timeout(Duration::from_secs(60), queue.close())
                .await
                .expect("close drains");
            // new submissions are rejected
            assert!(matches!(
                queue.request_refresh(root),
                Err(ScipError::QueueClosed(_))
            ));
            drop(release);
        });
    }

    #[test]
    fn runner_panic_finalizes_job() {
        let runtime = paused();
        runtime.block_on(async move {
            struct PanickingExecutor;
            #[async_trait]
            impl ScipJobExecutor for PanickingExecutor {
                async fn execute(&self, _job: &ScipJob) -> JobOutcome {
                    panic!("executor exploded");
                }
            }
            let memory = Arc::new(FakeMemory(StdMutex::new(u64::MAX)));
            let queue = ScipJobQueue::new(
                Arc::new(PanickingExecutor) as Arc<dyn ScipJobExecutor>,
                memory,
                fast_config(),
            );
            let root = PathBuf::from("/wt");
            queue.request_refresh(root.clone()).expect("submit");
            tokio::time::advance(Duration::from_millis(80)).await;
            // the panicking strand ran and its drop guard released the slot;
            // a second job must start (no wedged slot) and close must drain
            queue.request_refresh(root).expect("submit");
            tokio::time::advance(Duration::from_millis(120)).await;
            tokio::time::timeout(Duration::from_secs(5), queue.close())
                .await
                .expect("close drains");
        });
    }

    #[test]
    fn cancel_root_cancels_pending() {
        let runtime = paused();
        runtime.block_on(async move {
            let (executor, _release) = RecordingExecutor::new();
            let memory = Arc::new(FakeMemory(StdMutex::new(0)));
            let dyn_executor: Arc<dyn ScipJobExecutor> = executor.clone();
            let queue = ScipJobQueue::new(
                dyn_executor,
                Arc::clone(&memory) as Arc<dyn MemoryProbe>,
                fast_config(),
            );
            let root = PathBuf::from("/wt");
            queue.request_refresh(root.clone()).expect("submit");
            tokio::time::advance(Duration::from_millis(80)).await;
            // memory is 0: the job is deferred; cancelling the root drops it
            queue.cancel_root(&root);
            *memory.0.lock().expect("memory lock") = 8;
            tokio::time::advance(Duration::from_millis(200)).await;
            assert!(
                lock(&queue.inner.state).waiters.is_empty(),
                "the cancelled entry must not linger"
            );
            // The discriminating observables: a no-op cancel_root would
            // let the dispatcher grant the entry once memory recovered —
            // the empty-waiters assertion alone cannot tell those apart
            //.
            assert!(
                executor.roots().is_empty(),
                "the cancelled entry must never execute"
            );
            assert!(!queue.is_active(&root));
        });
    }

    #[test]
    fn request_during_close_drain_is_rejected() {
        // A refresh arriving WHILE close() is parked in its drain loop —
        // the running job was cancelled but has not finished dying —
        // must be rejected with QueueClosed: the closed flag swaps
        // BEFORE the drain loop starts, so a late request can neither
        // open a window nor strand a job past shutdown. The rejection
        // must not disturb the drain itself.
        struct LingeringOnCancel;
        #[async_trait]
        impl ScipJobExecutor for LingeringOnCancel {
            async fn execute(&self, job: &ScipJob) -> JobOutcome {
                // park until cancelled; then take a moment to die (the
                // production pipeline parks on an external process)
                job.cancellation.cancelled().await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                JobOutcome::Cancelled
            }
        }
        let runtime = paused();
        runtime.block_on(async move {
            let memory = Arc::new(FakeMemory(StdMutex::new(u64::MAX)));
            let queue = ScipJobQueue::new(
                Arc::new(LingeringOnCancel) as Arc<dyn ScipJobExecutor>,
                memory,
                fast_config(),
            );
            let root = PathBuf::from("/wt");
            queue.request_refresh(root.clone()).expect("submit");
            // wait until the job is RUNNING (parked on its token), so
            // close() has an occupied slot to drain
            for _ in 0..1_000 {
                if lock(&queue.inner.state).active_by_root.contains_key(&root) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(
                lock(&queue.inner.state).active_by_root.contains_key(&root),
                "the job must be running before close"
            );

            let closer_queue = queue.clone();
            let closer = tokio::spawn(async move { closer_queue.close().await });
            // wait until close() has begun: the closed flag swaps before
            // the drain loop parks
            for _ in 0..1_000 {
                if queue.inner.closed.load(Ordering::Acquire) {
                    break;
                }
                tokio::task::yield_now().await;
            }
            // close is parked in its drain loop right now (the job
            // lingers 200ms after its cancellation)
            assert!(
                lock(&queue.inner.state).active_by_root.contains_key(&root),
                "the drain is still in progress at the request"
            );
            match queue.request_refresh(PathBuf::from("/late")) {
                Err(ScipError::QueueClosed(_)) => {}
                other => panic!("expected QueueClosed during the drain, got {other:?}"),
            }
            // the rejected request must not open a window or enqueue
            assert!(!queue.is_active(Path::new("/late")));

            // the drain completes once the lingering job dies; close
            // returns
            for _ in 0..1_000 {
                if closer.is_finished() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(closer.is_finished(), "close must return after the drain");
            let _ = closer.await;
            // post-close: still rejected, nothing active
            assert!(matches!(
                queue.request_refresh(root),
                Err(ScipError::QueueClosed(_))
            ));
            assert!(!queue.is_active(Path::new("/wt")));
        });
    }
}
