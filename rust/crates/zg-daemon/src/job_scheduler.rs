//! Bounded resident index-job scheduling with per-root writer serialization.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zg_engine::{
    EngineError, ErrorReport,
    api::index::{
        IndexOptions, IndexResult, options::ScanRulesUpdate, options::WorkspaceDeltaProbe,
    },
    api::info::InfoOptions,
};

const MAX_PERSISTED_ERROR_CHARS: usize = 512;
const REDACTED: &str = "[redacted]";
// Finished jobs remain available for late waiters without growing resident history forever.
const MAX_RETAINED_FINISHED_JOBS: usize = 256;

#[async_trait]
pub(crate) trait IndexExecutor: Send + Sync {
    async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError>;

    /// Inspect persisted file snapshots without acquiring the embedding writer.
    ///
    /// `Some(Ready)` proves that the current workspace matches its manifest,
    /// `Some(Stale(paths))` reports the pending manifest delta as
    /// workspace-relative changes (issue #171), and `Some(NotSeedable)` means
    /// no seedable manifest exists so a refresh is required. Test and
    /// alternate executors may return `None` when they do not expose a probe;
    /// the daemon then retains its conservative full-reconciliation behavior.
    /// The signal cancels the lock wait and the status scan; the lock budget
    /// bounds the wait behind a busy workspace lock (a `Some(0)` budget is a
    /// non-blocking admission check).
    async fn probe_freshness(
        &self,
        _root: &Path,
        _signal: Option<CancellationToken>,
        _lock_timeout_ms: Option<u64>,
    ) -> Result<Option<WorkspaceDeltaProbe>, EngineError> {
        Ok(None)
    }

    async fn drop_index(&self, _options: InfoOptions) -> Result<bool, EngineError> {
        Ok(false)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum JobReason {
    Manual,
    Watch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum JobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JobError {
    pub report: ErrorReport,
    pub retryable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct IndexJobSnapshot {
    pub id: Uuid,
    pub canonical_root: PathBuf,
    pub reason: JobReason,
    pub state: JobState,
    pub progress: Option<zg_engine::api::index::progress::IndexProgress>,
    pub error: Option<JobError>,
}

#[derive(Clone, Debug)]
pub(crate) struct SubmitIndexJobResult {
    pub job: IndexJobSnapshot,
    pub reused: bool,
    /// Whether the reused job actually carries (or, for a full-scope
    /// request, covers) the submitted options: true for every merge and
    /// followup arm and for reuse of an already-full job; false only when
    /// the options were silently dropped into a narrower active job
    /// (issue #168: the freshness proof must not claim a revision no job
    /// will cover).
    pub carried: bool,
    /// Whether the reused job's executed scope is a whole-tree scan even
    /// though this submit's own options were narrow (the `queued_full_manual`
    /// skip): the proof must credit the periodic-debt reset a full scan
    /// earns.
    pub target_full: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct IndexJobCompletion {
    pub job: IndexJobSnapshot,
    pub result: Option<IndexResult>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SchedulerConfig {
    pub concurrency: usize,
    pub queue_capacity: usize,
    /// Quiet window that coalesces watcher batches per root before one
    /// scheduler job is submitted. Zero submits on the next poll, preserving
    /// the historical one-job-per-batch behavior.
    pub watch_debounce_ms: u64,
    /// Hard cap on the debounce window measured from the first buffered
    /// batch, so continuous edits still produce periodic jobs.
    pub watch_debounce_max_delay_ms: u64,
    /// How long a strict search-refresh job may wait for its first running
    /// slot before the strict caller fails fast. Clamped to the caller's
    /// lock timeout.
    pub strict_start_budget_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SchedulerSnapshot {
    pub queued: usize,
    pub running: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            concurrency: 2,
            queue_capacity: 64,
            watch_debounce_ms: 0,
            watch_debounce_max_delay_ms: 0,
            strict_start_budget_ms: 5_000,
        }
    }
}

/// Production scheduler tuning. Watcher batches debounce per root so
/// continuously edited worktrees submit one job per quiet window instead of
/// one job per save; strict searches keep the default fail-fast budget.
impl SchedulerConfig {
    pub(crate) fn production() -> Self {
        Self {
            watch_debounce_ms: 2_000,
            watch_debounce_max_delay_ms: 10_000,
            ..Self::default()
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum SchedulerError {
    #[error("the daemon job scheduler is shutting down")]
    Closed,
    #[error("the daemon index queue is full")]
    QueueFull,
    #[error("unknown daemon index job {0}")]
    UnknownJob(Uuid),
}

#[derive(Clone)]
pub(crate) struct IndexJobScheduler {
    inner: Arc<SchedulerInner>,
}

struct SchedulerInner {
    executor: Arc<dyn IndexExecutor>,
    state: Mutex<SchedulerState>,
    grants: Notify,
    outstanding: AtomicUsize,
    /// Outstanding jobs reserved by strict submissions. Bounded separately
    /// from background work so a strict flood cannot grow `outstanding`
    /// without limit, while background saturation never rejects searches.
    strict_outstanding: AtomicUsize,
    closed: AtomicBool,
    drained: Notify,
    config: SchedulerConfig,
}

#[derive(Default)]
struct SchedulerState {
    jobs: HashMap<Uuid, Arc<ScheduledJob>>,
    active_by_root: HashMap<PathBuf, Arc<ScheduledJob>>,
    followup_by_root: HashMap<PathBuf, Arc<ScheduledJob>>,
    latest_by_root: HashMap<PathBuf, Arc<ScheduledJob>>,
    /// Queued jobs waiting for a running slot, in submission order. The
    /// dispatcher is the only remover — it sweeps dead entries anywhere in
    /// the deque (slots full or free), grants live entries, and drains the
    /// registry wholesale on shutdown.
    waiters: VecDeque<Arc<ScheduledJob>>,
    running: usize,
    dispatcher_started: bool,
    /// Recent job run durations, oldest first, backing the drain hint.
    recent_durations_ms: VecDeque<u64>,
    finished_job_ids: VecDeque<Uuid>,
}

impl SchedulerState {
    fn remove_finished_job(&mut self, id: Uuid) {
        // Existing waiters own the job independently of these lookup tables.
        if let Some(job) = self.jobs.remove(&id)
            && self
                .latest_by_root
                .get(&job.canonical_root)
                .is_some_and(|latest| latest.id == id)
        {
            self.latest_by_root.remove(&job.canonical_root);
        }
    }
}

struct ScheduledJob {
    id: Uuid,
    canonical_root: PathBuf,
    snapshot: Mutex<IndexJobSnapshot>,
    options: Mutex<Option<IndexOptions>>,
    cancellation: CancellationToken,
    shared: AtomicBool,
    /// Strict search-refresh jobs outrank every queued background job for
    /// the next free running slot. Promotion is monotonic: once a queued
    /// job is reused by a strict submitter it stays strict.
    strict: AtomicBool,
    /// Set only for jobs created by `submit_strict`: their reservation is
    /// counted against the strict-outstanding bound. Promoted background
    /// jobs keep their original background reservation.
    strict_reserved: bool,
    granted: AtomicBool,
    grant: Notify,
    started: Mutex<Option<std::time::Instant>>,
    result: Mutex<Option<IndexResult>>,
    finished: AtomicBool,
    completed: Notify,
}

impl IndexJobScheduler {
    pub(crate) fn new(executor: Arc<dyn IndexExecutor>, config: SchedulerConfig) -> Self {
        let concurrency = config.concurrency.max(1);
        Self {
            inner: Arc::new(SchedulerInner {
                executor,
                state: Mutex::new(SchedulerState::default()),
                grants: Notify::new(),
                outstanding: AtomicUsize::new(0),
                strict_outstanding: AtomicUsize::new(0),
                closed: AtomicBool::new(false),
                drained: Notify::new(),
                config: SchedulerConfig {
                    concurrency,
                    ..config
                },
            }),
        }
    }

    /// Promotes a queued job to strict priority: it takes the next free
    /// running slot ahead of queued background jobs. Running or finished
    /// jobs are unaffected. Returns whether the job is strict now.
    pub(crate) fn promote_strict(&self, id: Uuid) -> bool {
        let Some(job) = lock(&self.inner.state).jobs.get(&id).cloned() else {
            return false;
        };
        if lock(&job.snapshot).state != JobState::Queued {
            return job.strict.load(Ordering::Acquire);
        }
        if !job.strict.swap(true, Ordering::AcqRel) {
            self.inner.grants.notify_waiters();
        }
        true
    }

    /// Watcher-batch debounce window for the resident watch loop.
    pub(crate) fn watch_debounce(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.inner.config.watch_debounce_ms)
    }

    /// Hard cap on the debounce window, measured from the first buffered
    /// batch of the current window. Never shorter than the quiet window.
    pub(crate) fn watch_debounce_max_delay(&self) -> std::time::Duration {
        let cap = std::time::Duration::from_millis(self.inner.config.watch_debounce_max_delay_ms);
        cap.max(self.watch_debounce())
    }

    /// Fail-fast budget for a strict search-refresh job to start running.
    pub(crate) fn strict_start_budget(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.inner.config.strict_start_budget_ms)
    }

    #[cfg(test)]
    pub(crate) fn waiters_len(&self) -> usize {
        lock(&self.inner.state).waiters.len()
    }

    /// Rough projected wait for a queued job, from the recent job durations
    /// and the current queue depth. Log-only advisory signal.
    pub(crate) fn drain_hint(&self) -> Option<std::time::Duration> {
        let state = lock(&self.inner.state);
        let queued = state.waiters.len();
        let running = state.running;
        let average = if state.recent_durations_ms.is_empty() {
            return None;
        } else {
            state.recent_durations_ms.iter().sum::<u64>() / state.recent_durations_ms.len() as u64
        };
        let slots = self.inner.config.concurrency.max(1);
        Some(std::time::Duration::from_millis(
            average.saturating_mul(queued as u64 + running as u64) / slots as u64,
        ))
    }

    pub(crate) fn submit(
        &self,
        canonical_root: PathBuf,
        options: IndexOptions,
        reason: JobReason,
    ) -> Result<SubmitIndexJobResult, SchedulerError> {
        self.submit_with(canonical_root, options, reason, false)
    }

    /// Submit a strict search-refresh job. It is granted the next free
    /// running slot ahead of queued background jobs, and is never rejected
    /// for background queue pressure.
    pub(crate) fn submit_strict(
        &self,
        canonical_root: PathBuf,
        options: IndexOptions,
        reason: JobReason,
    ) -> Result<SubmitIndexJobResult, SchedulerError> {
        self.submit_with(canonical_root, options, reason, true)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "reuse, followup, and strict promotion arms stay linear per submit path"
    )]
    fn submit_with(
        &self,
        canonical_root: PathBuf,
        mut options: IndexOptions,
        reason: JobReason,
        strict: bool,
    ) -> Result<SubmitIndexJobResult, SchedulerError> {
        // Naming is an explicit caller mutation, never a background refresh setting.
        if reason == JobReason::Watch {
            options.name = None;
        }
        // Changing the saved corpus can affect paths outside a narrow watcher batch.
        if has_selection_update(&options) {
            options.changes.clear();
        }
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(SchedulerError::Closed);
        }
        let mut state = lock(&self.inner.state);
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(SchedulerError::Closed);
        }
        ensure_dispatcher(&self.inner, &mut state);
        if let Some(active) = state.active_by_root.get(&canonical_root).cloned() {
            // Once another caller relies on a job, request cancellation must not stop it.
            active.shared.store(true, Ordering::Release);
            if strict {
                // A strict submitter reusing this root's job promotes it, so
                // its queued position cannot keep starving the search.
                let promoted = !active.strict.swap(true, Ordering::AcqRel);
                if promoted && lock(&active.snapshot).state == JobState::Queued {
                    self.inner.grants.notify_waiters();
                }
            }
            let active_snapshot = lock(&active.snapshot).clone();
            let needs_followup = reason == JobReason::Watch
                || active_snapshot.reason == JobReason::Watch
                || options.rebuild
                || options.name.is_some()
                || has_selection_update(&options)
                // A request carrying an explicit change scope (issue #168's
                // dirty-set drain, or a caller's explicit paths) must always
                // reach a job: dropping it into an active Manual job would
                // silently discard the delta it carries.
                || !options.changes.is_empty();
            if needs_followup && active_snapshot.state == JobState::Queued {
                // Skip only a Watch-path pure change scope landing on an
                // already-full queued Manual job: the executing full scan
                // covers those paths. Manual requests always merge so their
                // runtime options are never silently dropped, and a request
                // carrying rebuild, rename, or selection updates merges even
                // on the Watch path — the active job's older rules would
                // otherwise ignore them while `carried` claims coverage.
                let incoming_is_pure_scope =
                    !options.rebuild && options.name.is_none() && !has_selection_update(&options);
                let queued_full_manual = active_snapshot.reason == JobReason::Manual
                    && reason == JobReason::Watch
                    && incoming_is_pure_scope
                    && lock(&active.options)
                        .as_ref()
                        .is_some_and(|options| options.changes.is_empty());
                if !queued_full_manual {
                    merge_options(&mut lock(&active.options), options);
                }
                if reason == JobReason::Manual {
                    lock(&active.snapshot).reason = JobReason::Manual;
                }
                // Whether the executing job is a whole-tree scan AFTER the
                // merge/skip: a skip keeps the full job, and a narrow scope
                // merged into a full job is discarded by merge_options'
                // full_scan rule — both run a whole-tree scan the proof
                // must credit (issue #168).
                let target_full = lock(&active.options)
                    .as_ref()
                    .is_some_and(|options| options.changes.is_empty());
                return Ok(SubmitIndexJobResult {
                    job: lock(&active.snapshot).clone(),
                    reused: true,
                    // Merged into the queued job, or the skip left a full job
                    // that covers any pure submitted scope.
                    carried: true,
                    target_full,
                });
            }
            if needs_followup {
                if let Some(followup) = state.followup_by_root.get(&canonical_root) {
                    followup.shared.store(true, Ordering::Release);
                    if strict {
                        followup.strict.store(true, Ordering::Release);
                    }
                    merge_options(&mut lock(&followup.options), options);
                    if reason == JobReason::Manual {
                        lock(&followup.snapshot).reason = JobReason::Manual;
                    }
                    let followup_snapshot = lock(&followup.snapshot).clone();
                    return Ok(SubmitIndexJobResult {
                        job: followup_snapshot.clone(),
                        reused: true,
                        // A followup found in followup_by_root is always
                        // Queued (finish_job_locked removes it before its
                        // worker strand spawns), so the merge above always
                        // lands on live options and the scope is carried.
                        // The state check is defense-in-depth: a future
                        // followup that starts running while still mapped
                        // would have taken its options, making the merge a
                        // no-op — carried=false keeps the proof from
                        // claiming a scope no job will cover (issue #168).
                        carried: followup_snapshot.state == JobState::Queued,
                        target_full: lock(&followup.options)
                            .as_ref()
                            .is_some_and(|options| options.changes.is_empty()),
                    });
                }
                self.reserve_slot(strict)?;
                let followup = create_job(canonical_root.clone(), options, reason, strict);
                let snapshot = lock(&followup.snapshot).clone();
                state.jobs.insert(followup.id, Arc::clone(&followup));
                state.followup_by_root.insert(canonical_root, followup);
                return Ok(SubmitIndexJobResult {
                    job: snapshot,
                    reused: true,
                    carried: true,
                    target_full: false,
                });
            }
            // The options are dropped into an active Manual job. A
            // full-scope request is covered only when that job is itself
            // full-scope; a narrow active job carries no such coverage and
            // the caller's proof must not claim one (issue #168). A RUNNING
            // active job has already taken its options (`None` here), and
            // `is_some_and` on `None` yields false — carried=false,
            // conservative (issue #168).
            let dropped_into_full = lock(&active.options)
                .as_ref()
                .is_some_and(|active| active.changes.is_empty());
            return Ok(SubmitIndexJobResult {
                job: active_snapshot,
                reused: true,
                carried: dropped_into_full,
                target_full: dropped_into_full,
            });
        }

        self.reserve_slot(strict)?;
        let job = create_job(canonical_root.clone(), options, reason, strict);
        let snapshot = lock(&job.snapshot).clone();
        state.jobs.insert(job.id, Arc::clone(&job));
        state
            .active_by_root
            .insert(canonical_root, Arc::clone(&job));
        state
            .latest_by_root
            .insert(job.canonical_root.clone(), Arc::clone(&job));
        state.waiters.push_back(Arc::clone(&job));
        drop(state);
        register_job(Arc::clone(&self.inner), job);
        self.inner.grants.notify_waiters();

        Ok(SubmitIndexJobResult {
            job: snapshot,
            reused: false,
            carried: true,
            target_full: false,
        })
    }

    pub(crate) async fn wait(&self, id: Uuid) -> Result<IndexJobCompletion, SchedulerError> {
        self.wait_with_progress(id, None).await
    }

    pub(crate) async fn wait_with_progress(
        &self,
        id: Uuid,
        reporter: Option<zg_engine::api::index::progress::IndexProgressReporter>,
    ) -> Result<IndexJobCompletion, SchedulerError> {
        let job = lock(&self.inner.state)
            .jobs
            .get(&id)
            .cloned()
            .ok_or(SchedulerError::UnknownJob(id))?;
        Ok(wait_for_job(&job, reporter).await)
    }

    /// Wait until the job has left the queued state (started running or
    /// reached a terminal state). Returns `false` only when the budget
    /// elapsed while the job was still queued. An unknown id (a job
    /// finished and evicted before this call) resolves as started; the
    /// caller's completion wait then surfaces either the terminal state
    /// or, if 256 further jobs finished first and evicted the entry, an
    /// [`SchedulerError::UnknownJob`] error.
    pub(crate) async fn wait_until_running(&self, id: Uuid, budget: std::time::Duration) -> bool {
        let Some(job) = lock(&self.inner.state).jobs.get(&id).cloned() else {
            return true;
        };
        let deadline = tokio::time::Instant::now()
            .checked_add(budget)
            .unwrap_or(tokio::time::Instant::now());
        loop {
            let notified = job.grant.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if lock(&job.snapshot).state != JobState::Queued || job.finished.load(Ordering::Acquire)
            {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            let _ = tokio::time::timeout_at(deadline, notified).await;
        }
    }

    pub(crate) fn snapshot(&self) -> SchedulerSnapshot {
        let state = lock(&self.inner.state);
        let mut snapshot = SchedulerSnapshot::default();
        for job in state.jobs.values() {
            match lock(&job.snapshot).state {
                JobState::Queued => snapshot.queued += 1,
                JobState::Running => snapshot.running += 1,
                JobState::Succeeded | JobState::Failed | JobState::Cancelled => {}
            }
        }
        snapshot
    }

    pub(crate) fn get_by_root(&self, canonical_root: &PathBuf) -> Option<IndexJobSnapshot> {
        lock(&self.inner.state)
            .latest_by_root
            .get(canonical_root)
            .map(|job| lock(&job.snapshot).clone())
    }

    pub(crate) fn has_active_root(&self, canonical_root: &PathBuf) -> bool {
        let state = lock(&self.inner.state);
        state.active_by_root.contains_key(canonical_root)
            || state.followup_by_root.contains_key(canonical_root)
    }

    pub(crate) fn cancel_root(&self, canonical_root: &PathBuf) -> bool {
        let (active, followup) = {
            let mut state = lock(&self.inner.state);
            let active = state.active_by_root.get(canonical_root).cloned();
            let followup = state.followup_by_root.remove(canonical_root);
            if let Some(ref followup) = followup {
                followup.cancellation.cancel();
                finish_cancelled(followup, "indexing was cancelled");
                finish_job_locked(&self.inner, &mut state, followup);
            }
            (active, followup)
        };
        if let Some(active) = active {
            active.cancellation.cancel();
            true
        } else {
            followup.is_some()
        }
    }

    /// Cancel remaining work and release a root's retained history. Call after
    /// draining the root; otherwise active jobs enter retention when they finish.
    pub(crate) fn forget_root(&self, canonical_root: &PathBuf) {
        self.cancel_root(canonical_root);
        let mut state = lock(&self.inner.state);
        let forgotten = state
            .jobs
            .values()
            .filter(|job| {
                job.canonical_root == *canonical_root && job.finished.load(Ordering::Acquire)
            })
            .map(|job| job.id)
            .collect::<Vec<_>>();
        for id in forgotten {
            state.remove_finished_job(id);
        }
        let SchedulerState {
            jobs,
            finished_job_ids,
            ..
        } = &mut *state;
        finished_job_ids.retain(|id| jobs.contains_key(id));
    }

    pub(crate) async fn wait_for_root_idle(&self, canonical_root: &PathBuf) {
        self.wait_for_root_idle_with_progress(canonical_root, None)
            .await;
    }

    pub(crate) async fn wait_for_root_idle_with_progress(
        &self,
        canonical_root: &PathBuf,
        reporter: Option<zg_engine::api::index::progress::IndexProgressReporter>,
    ) {
        loop {
            let active = lock(&self.inner.state)
                .active_by_root
                .get(canonical_root)
                .cloned();
            let Some(active) = active else {
                return;
            };
            wait_for_job(&active, reporter.clone()).await;
        }
    }

    /// Synchronous close for owners that cannot await `shutdown`: marks the
    /// scheduler closed and wakes the dispatcher, which sweeps queued
    /// waiters as cancelled and exits. Running jobs finish on their own;
    /// nothing waits for them, so this cannot block or hang.
    pub(crate) fn detach(&self) {
        if !self.inner.closed.swap(true, Ordering::AcqRel) {
            self.inner.grants.notify_waiters();
        }
    }

    pub(crate) async fn shutdown(&self) {
        if !self.inner.closed.swap(true, Ordering::AcqRel) {
            {
                let mut state = lock(&self.inner.state);
                let followups = state
                    .followup_by_root
                    .drain()
                    .map(|(_, job)| job)
                    .collect::<Vec<_>>();
                for job in followups {
                    job.cancellation.cancel();
                    finish_cancelled(
                        &job,
                        "indexing was cancelled because the daemon is shutting down",
                    );
                    finish_job_locked(&self.inner, &mut state, &job);
                }
            }
            // The dispatcher sweeps every registered waiter as cancelled.
            self.inner.grants.notify_waiters();
            let active = lock(&self.inner.state)
                .active_by_root
                .values()
                .cloned()
                .collect::<Vec<_>>();
            for job in active {
                job.cancellation.cancel();
            }
        }
        loop {
            let notified = self.inner.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.outstanding.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    fn reserve_slot(&self, strict: bool) -> Result<(), SchedulerError> {
        // Strict search-refresh jobs are bounded by concurrent searches per
        // root (the runtime refresh mutex serializes same-root callers) and
        // by client-side request concurrency, not by background queue
        // pressure; a saturated background queue must not reject them.
        // Their retained work (including fail-fast leftovers kept alive by
        // continuations) still needs a daemon-wide bound so a strict flood
        // cannot grow `outstanding` without limit: past concurrency * 8
        // outstanding strict reservations, new strict submissions are
        // refused until the retained work drains.
        if strict {
            let maximum = self.inner.config.concurrency.saturating_mul(8).max(1);
            let previous = self.inner.strict_outstanding.fetch_add(1, Ordering::AcqRel);
            if previous >= maximum {
                self.inner.strict_outstanding.fetch_sub(1, Ordering::AcqRel);
                return Err(SchedulerError::QueueFull);
            }
            self.inner.outstanding.fetch_add(1, Ordering::AcqRel);
            return Ok(());
        }
        let maximum_outstanding = self
            .inner
            .config
            .concurrency
            .saturating_add(self.inner.config.queue_capacity);
        let previous = self.inner.outstanding.fetch_add(1, Ordering::AcqRel);
        if previous >= maximum_outstanding {
            self.inner.outstanding.fetch_sub(1, Ordering::AcqRel);
            return Err(SchedulerError::QueueFull);
        }
        Ok(())
    }
}

fn create_job(
    canonical_root: PathBuf,
    options: IndexOptions,
    reason: JobReason,
    strict: bool,
) -> Arc<ScheduledJob> {
    let id = Uuid::new_v4();
    Arc::new(ScheduledJob {
        id,
        canonical_root: canonical_root.clone(),
        snapshot: Mutex::new(IndexJobSnapshot {
            id,
            canonical_root,
            reason,
            state: JobState::Queued,
            progress: None,
            error: None,
        }),
        options: Mutex::new(Some(options)),
        cancellation: CancellationToken::new(),
        shared: AtomicBool::new(reason == JobReason::Watch),
        strict: AtomicBool::new(strict),
        strict_reserved: strict,
        granted: AtomicBool::new(false),
        grant: Notify::new(),
        started: Mutex::new(None),
        result: Mutex::new(None),
        finished: AtomicBool::new(false),
        completed: Notify::new(),
    })
}

/// Spawns the dispatcher exactly once. Callers must hold the scheduler
/// state lock; `submit_with` invokes this before registering a waiter, so
/// a queued job can never miss its grant.
fn ensure_dispatcher(inner: &Arc<SchedulerInner>, state: &mut SchedulerState) {
    if state.dispatcher_started {
        return;
    }
    state.dispatcher_started = true;
    tokio::spawn(dispatch_loop(Arc::clone(inner)));
}

/// Grants free running slots to queued jobs. Strict search-refresh jobs
/// outrank every queued background job; within a class, grants follow
/// submission order. Running jobs keep their slot to completion.
async fn dispatch_loop(inner: Arc<SchedulerInner>) {
    loop {
        let notified = inner.grants.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        loop {
            let mut state = lock(&inner.state);
            if inner.closed.load(Ordering::Acquire) {
                let stranded = state.waiters.drain(..).collect::<Vec<_>>();
                for job in stranded {
                    // finished-first, matching the sweep's guarantee: an
                    // entry its strand already finalized keeps that
                    // annotation; only unfinalized entries get the
                    // shutdown message.
                    if !job.finished.load(Ordering::Acquire) {
                        finish_cancelled(&job, "the daemon job scheduler closed");
                    }
                    finish_job_locked(&inner, &mut state, &job);
                }
                return;
            }
            if state.running >= inner.config.concurrency {
                // Slots full: still sweep dead entries anywhere in the deque
                // so the waiter registry and the drain hint stay accurate
                // even while no grants can happen. The closed branch above
                // drains the registry wholesale, so it needs no sweep.
                sweep_dead_waiters(&inner, &mut state);
                break;
            }
            match pick_next_waiter(&inner, &mut state) {
                Some(job) => {
                    // Grant under the state lock so submission merging and
                    // grant order can never interleave.
                    state.running += 1;
                    *lock(&job.started) = Some(std::time::Instant::now());
                    lock(&job.snapshot).state = JobState::Running;
                    job.granted.store(true, Ordering::Release);
                    job.grant.notify_waiters();
                }
                None => break,
            }
        }
        notified.await;
    }
}

/// Removes and returns the next job to run: the oldest strict waiter, else
/// the oldest waiter. Dead entries anywhere in the deque are finalized and
/// swept first; the dispatcher is the only remover of the waiter registry.
fn pick_next_waiter(
    inner: &Arc<SchedulerInner>,
    state: &mut SchedulerState,
) -> Option<Arc<ScheduledJob>> {
    sweep_dead_waiters(inner, state);
    while let Some(job) = state.waiters.front().cloned() {
        if job.finished.load(Ordering::Acquire) {
            state.waiters.pop_front();
            continue;
        }
        if job.cancellation.is_cancelled() {
            state.waiters.pop_front();
            finish_cancelled(&job, "indexing was cancelled");
            finish_job_locked(inner, state, &job);
            continue;
        }
        // Strict search-refresh jobs outrank every queued background job.
        // The sweep above already removed dead strict entries; this filter
        // additionally skips any that could appear between the sweep and
        // this scan (same lock, so none can) — defense in depth so a dead
        // entry can never be granted and leak a running slot. Dead entries
        // are removed by the sweep on a later pass, not here.
        let strict_position = state.waiters.iter().position(|candidate| {
            candidate.strict.load(Ordering::Acquire)
                && !candidate.finished.load(Ordering::Acquire)
                && !candidate.cancellation.is_cancelled()
        });
        let picked = match strict_position {
            Some(0) | None => state.waiters.pop_front(),
            Some(position) => state.waiters.remove(position),
        };
        return picked;
    }
    None
}

/// Finalizes and removes dead waiter entries anywhere in the deque,
/// independently of available running slots. `finished` is checked first
/// (under the same lock the strand used to finalize) so an already-finalized
/// entry is never re-annotated by `finish_cancelled`; a token-cancelled
/// entry is finalized here only when its strand has not done so yet.
/// Followups promoted by `finish_job_locked` land at the back of the deque
/// while the sweep holds the lock: they are always live (fresh token,
/// `finished == false`), so the re-checked length bound cannot mis-remove
/// them. Must be called with the scheduler state lock held.
fn sweep_dead_waiters(inner: &Arc<SchedulerInner>, state: &mut SchedulerState) {
    let mut index = 0;
    while index < state.waiters.len() {
        let job = state.waiters[index].clone();
        if job.finished.load(Ordering::Acquire) {
            state.waiters.remove(index);
            continue;
        }
        if job.cancellation.is_cancelled() {
            state.waiters.remove(index);
            finish_cancelled(&job, "indexing was cancelled");
            finish_job_locked(inner, state, &job);
            continue;
        }
        index += 1;
    }
}

fn register_job(inner: Arc<SchedulerInner>, job: Arc<ScheduledJob>) {
    if let Some(signal) = lock(&job.options)
        .as_ref()
        .and_then(|options| options.signal.clone())
    {
        let inner = Arc::clone(&inner);
        let job = Arc::clone(&job);
        tokio::spawn(async move {
            let completed = job.completed.notified();
            tokio::pin!(completed);
            completed.as_mut().enable();
            if job.finished.load(Ordering::Acquire) {
                return;
            }
            tokio::select! {
                () = completed => {},
                () = signal.cancelled() => {
                    let _state = lock(&inner.state);
                    if !job.shared.load(Ordering::Acquire) {
                        job.cancellation.cancel();
                    }
                }
            }
        });
    }
    tokio::spawn(async move {
        // Wait for a dispatcher grant or cancellation. A cancelled waiter
        // finishes itself; the dispatcher drops its registry entry later.
        loop {
            let notified = job.grant.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if job.granted.load(Ordering::Acquire) || job.finished.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                biased;
                () = job.cancellation.cancelled() => {
                    // Snapshot and finish under the state lock so a
                    // concurrent dispatcher grant cannot interleave.
                    let mut state = lock(&inner.state);
                    if !job.finished.load(Ordering::Acquire) {
                        finish_cancelled(&job, "indexing was cancelled");
                        finish_job_locked(&inner, &mut state, &job);
                    }
                    return;
                }
                () = notified => {},
            }
        }
        if job.finished.load(Ordering::Acquire) {
            return;
        }
        // A cancellation that raced the grant must not start the executor.
        if job.cancellation.is_cancelled() {
            let mut state = lock(&inner.state);
            if !job.finished.load(Ordering::Acquire) {
                finish_cancelled(&job, "indexing was cancelled");
                finish_job_locked(&inner, &mut state, &job);
            }
            return;
        }
        // If this strand panics or is dropped mid-run, the guard finishes
        // the job so waiters, slot accounting and shutdown cannot hang. It
        // must outlive finish_job: dropping it earlier would transiently
        // publish Failed before the real outcome is recorded. It is bound
        // before the options take so even that stretch is guarded.
        let _guard = FinishOnDrop {
            inner: Arc::clone(&inner),
            job: Arc::clone(&job),
        };
        // Grant happens under the scheduler state lock, and submit stops
        // merging options once a job is Running, so claiming here cannot
        // race a submitter.
        let mut options = lock(&job.options)
            .take()
            .expect("a granted daemon job must retain its index options");
        options.signal = Some(job.cancellation.clone());
        let weak_job = Arc::downgrade(&job);
        options.on_progress = Some(
            zg_engine::api::index::progress::IndexProgressReporter::new(move |progress| {
                if let Some(job) = weak_job.upgrade() {
                    lock(&job.snapshot).progress = Some(progress);
                }
            })
            .prioritize_model_progress(),
        );
        let outcome = inner.executor.index(options).await;
        match outcome {
            Ok(result) => {
                *lock(&job.result) = Some(result);
                lock(&job.snapshot).state = JobState::Succeeded;
            }
            Err(error) => {
                let state = if error.code() == EngineError::CANCELLED {
                    JobState::Cancelled
                } else {
                    JobState::Failed
                };
                let mut snapshot = lock(&job.snapshot);
                snapshot.state = state;
                snapshot.error = Some(job_error(error));
            }
        }
        finish_job(&inner, &job);
    });
}

/// Repair guard for a granted job's worker strand. On drop without a
/// completed finish (a panic mid-run, or a dropped task), the job is
/// finalized so `outstanding` accounting, waiters and shutdown all drain.
struct FinishOnDrop {
    inner: Arc<SchedulerInner>,
    job: Arc<ScheduledJob>,
}

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        if self.job.finished.load(Ordering::Acquire) {
            return;
        }
        let mut snapshot = lock(&self.job.snapshot);
        if snapshot.state != JobState::Running {
            return;
        }
        snapshot.state = JobState::Failed;
        snapshot.error = Some(job_error(EngineError::internal(
            "indexing worker terminated without completing",
        )));
        drop(snapshot);
        finish_job(&self.inner, &self.job);
    }
}

fn finish_job(inner: &Arc<SchedulerInner>, job: &Arc<ScheduledJob>) {
    let mut state = lock(&inner.state);
    finish_job_locked(inner, &mut state, job);
}

/// Single finisher for a job. Idempotent under the scheduler state lock:
/// the dispatcher, a cancelling waiter strand and shutdown can all observe
/// the same job without double-releasing its running slot.
fn finish_job_locked(inner: &Arc<SchedulerInner>, state: &mut SchedulerState, job: &ScheduledJob) {
    if job.finished.swap(true, Ordering::AcqRel) {
        return;
    }
    if job.strict_reserved {
        inner.strict_outstanding.fetch_sub(1, Ordering::AcqRel);
    }
    // Only a granted job holds a running slot and a start time.
    if job.granted.load(Ordering::Acquire) {
        state.running = state.running.saturating_sub(1);
        if let Some(started) = lock(&job.started).take() {
            let duration = started.elapsed();
            state
                .recent_durations_ms
                .push_back(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
            while state.recent_durations_ms.len() > 16 {
                state.recent_durations_ms.pop_front();
            }
        }
    }
    if state
        .active_by_root
        .get(&job.canonical_root)
        .is_some_and(|active| active.id == job.id)
    {
        state.active_by_root.remove(&job.canonical_root);
    }
    let followup = state.followup_by_root.remove(&job.canonical_root);
    if let Some(followup) = &followup {
        state
            .active_by_root
            .insert(job.canonical_root.clone(), Arc::clone(followup));
        state
            .latest_by_root
            .insert(job.canonical_root.clone(), Arc::clone(followup));
    }
    // Publish completion and retention before the root can be observed as idle.
    mark_finished(inner, state, job);
    if let Some(followup) = followup {
        if inner.closed.load(Ordering::Acquire) {
            finish_cancelled(&followup, "the daemon job scheduler closed");
            finish_job_locked(inner, state, &followup);
        } else {
            // Promoted followups wait in submission order like new jobs, and
            // get their worker strand here — nothing else ever spawns it.
            register_job(Arc::clone(inner), Arc::clone(&followup));
            state.waiters.push_back(followup);
        }
    }
    inner.grants.notify_waiters();
}

fn has_selection_update(options: &IndexOptions) -> bool {
    options.reset_paths || options.scan != ScanRulesUpdate::default()
}

fn merge_options(current: &mut Option<IndexOptions>, mut incoming: IndexOptions) {
    let Some(current) = current.as_mut() else {
        return;
    };
    let full_scan = current.changes.is_empty()
        || incoming.changes.is_empty()
        || has_selection_update(current)
        || has_selection_update(&incoming);
    // A later reset discards earlier pending selection changes. Otherwise every
    // explicitly supplied field wins, including false, empty lists and null limits.
    if incoming.reset_paths {
        current.scan = ScanRulesUpdate::default();
    }
    current.reset_paths |= incoming.reset_paths;
    current.rebuild |= incoming.rebuild;
    if incoming.scan.globs.is_some() {
        current.scan.sensitive_globs = None;
        current.scan.insensitive_globs = None;
    }
    merge_update(&mut current.scan.globs, incoming.scan.globs.take());
    merge_update(
        &mut current.scan.sensitive_globs,
        incoming.scan.sensitive_globs.take(),
    );
    merge_update(
        &mut current.scan.insensitive_globs,
        incoming.scan.insensitive_globs.take(),
    );
    merge_update(
        &mut current.scan.file_types,
        incoming.scan.file_types.take(),
    );
    merge_update(
        &mut current.scan.excluded_file_types,
        incoming.scan.excluded_file_types.take(),
    );
    merge_update(&mut current.scan.hidden, incoming.scan.hidden.take());
    merge_update(&mut current.scan.no_ignore, incoming.scan.no_ignore.take());
    merge_update(
        &mut current.scan.follow_symlinks,
        incoming.scan.follow_symlinks.take(),
    );
    merge_update(
        &mut current.scan.nested_git,
        incoming.scan.nested_git.take(),
    );
    merge_update(
        &mut current.scan.ignore_files,
        incoming.scan.ignore_files.take(),
    );
    merge_update(&mut current.scan.max_depth, incoming.scan.max_depth.take());
    merge_update(
        &mut current.scan.max_file_size_bytes,
        incoming.scan.max_file_size_bytes.take(),
    );
    merge_runtime_options(current, &mut incoming);
    // An omitted name leaves a pending explicit rename intact.
    merge_update(&mut current.name, incoming.name.take());
    if incoming.changes.is_empty() {
        current.changes.clear();
        return;
    }
    if full_scan {
        current.changes.clear();
        return;
    }
    if incoming.changes.iter().any(|change| {
        matches!(
            change,
            zg_engine::api::index::options::WorkspaceChange::Rescan
        )
    }) {
        current.changes = vec![zg_engine::api::index::options::WorkspaceChange::Rescan];
        return;
    }
    if current.changes.iter().any(|change| {
        matches!(
            change,
            zg_engine::api::index::options::WorkspaceChange::Rescan
        )
    }) {
        return;
    }
    for change in incoming.changes.drain(..) {
        if let Some(path) = change_path(&change) {
            current
                .changes
                .retain(|existing| change_path(existing) != Some(path));
        }
        current.changes.push(change);
    }
}

fn merge_runtime_options(current: &mut IndexOptions, incoming: &mut IndexOptions) {
    let destination_changed = incoming
        .embedding
        .as_ref()
        .is_some_and(|model| current.embedding.as_ref() != Some(model))
        || incoming
            .endpoint
            .as_ref()
            .is_some_and(|endpoint| current.endpoint.as_ref() != Some(endpoint));
    if destination_changed {
        current.allow_remote = incoming.allow_remote;
        current.authorized_remote.clear();
        current.api_key = None;
        current.endpoint = None;
    }
    // A manual submit is authoritative: once it merges into a queued implicit
    // rebuild, the merged job must honour configured and environment models.
    // A client that decided against its environment keeps that decision.
    current.implicit &= incoming.implicit;
    current.suppress_environment |= incoming.suppress_environment;
    // Runtime/model settings are explicit updates too. A filter-only request
    // must not erase the model or credentials of an already queued manual job.
    merge_update(&mut current.root, incoming.root.take());
    merge_update(&mut current.embedding, incoming.embedding.take());
    merge_update(&mut current.api_key, incoming.api_key.take());
    merge_update(&mut current.endpoint, incoming.endpoint.take());
    merge_update(&mut current.device, incoming.device.take());
    merge_update(&mut current.runtime_device, incoming.runtime_device.take());
    merge_update(&mut current.model_cache, incoming.model_cache.take());
    merge_update(
        &mut current.lock_timeout_ms,
        incoming.lock_timeout_ms.take(),
    );
    merge_update(
        &mut current.embedding_concurrency,
        incoming.embedding_concurrency.take(),
    );
    merge_update(&mut current.signal, incoming.signal.take());
    merge_update(&mut current.on_progress, incoming.on_progress.take());
    // Consent is scoped to this coalesced job. Runtime watch templates clear it.
    current.allow_remote |= incoming.allow_remote;
    for target in incoming.authorized_remote.drain(..) {
        if !current.authorized_remote.contains(&target) {
            current.authorized_remote.push(target);
        }
    }
}

fn merge_update<T>(current: &mut Option<T>, incoming: Option<T>) {
    if incoming.is_some() {
        *current = incoming;
    }
}

fn change_path(
    change: &zg_engine::api::index::options::WorkspaceChange,
) -> Option<&std::path::Path> {
    use zg_engine::api::index::options::WorkspaceChange;
    match change {
        WorkspaceChange::Upsert(path)
        | WorkspaceChange::Delete(path)
        | WorkspaceChange::RescanDirectory(path)
        | WorkspaceChange::DeletePrefix(path) => Some(path),
        WorkspaceChange::Rescan => None,
    }
}

#[track_caller]
fn finish_cancelled(job: &ScheduledJob, message: &str) {
    let mut snapshot = lock(&job.snapshot);
    snapshot.state = JobState::Cancelled;
    snapshot.error = Some(job_error(EngineError::cancelled(message)));
}

fn job_error(error: EngineError) -> JobError {
    let retryable = error.is_retryable();
    let mut report = error.into_report();
    report.message = redact_job_error_text(&report.message);
    report.help = report.help.map(|help| redact_job_error_text(&help));
    JobError { report, retryable }
}

fn redact_job_error_text(message: &str) -> String {
    let mut redacted = redact_url_userinfo(message);
    redacted = redact_assigned_value(&redacted, "authorization", true);
    for scheme in ["bearer", "basic"] {
        redacted = redact_auth_scheme(&redacted, scheme);
    }
    for name in [
        "access_token",
        "access-token",
        "access token",
        "accesstoken",
        "refresh_token",
        "refresh-token",
        "refresh token",
        "refreshtoken",
        "id_token",
        "id-token",
        "id token",
        "idtoken",
        "api_key",
        "api-key",
        "api key",
        "apikey",
        "password",
        "secret",
        "token",
    ] {
        redacted = redact_assigned_value(&redacted, name, false);
    }
    redacted = redact_openai_keys(&redacted);
    let mut truncated = redacted
        .chars()
        .take(MAX_PERSISTED_ERROR_CHARS)
        .collect::<String>();
    if redacted.chars().count() > MAX_PERSISTED_ERROR_CHARS {
        truncated.push('…');
    }
    truncated
}

fn redact_url_userinfo(message: &str) -> String {
    let mut output = message.to_owned();
    let mut cursor = 0;
    loop {
        let Some(relative_marker) = output[cursor..].find("://") else {
            return output;
        };
        let marker = cursor + relative_marker;
        let mut scheme_start = marker;
        while scheme_start > 0
            && (output.as_bytes()[scheme_start - 1].is_ascii_alphanumeric()
                || matches!(output.as_bytes()[scheme_start - 1], b'+' | b'.' | b'-'))
        {
            scheme_start -= 1;
        }
        let valid_scheme = scheme_start < marker
            && output.as_bytes()[scheme_start].is_ascii_alphabetic()
            && (scheme_start == 0
                || !matches!(
                    output.as_bytes()[scheme_start - 1],
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'+' | b'.' | b'-'
                ));
        let authority_start = marker + 3;
        let authority_end = output.as_bytes()[authority_start..]
            .iter()
            .position(|byte| byte.is_ascii_whitespace() || *byte == b'/')
            .map_or(output.len(), |offset| authority_start + offset);
        if valid_scheme && let Some(relative_at) = output[authority_start..authority_end].find('@')
        {
            let userinfo_end = authority_start + relative_at;
            output.replace_range(authority_start..userinfo_end, REDACTED);
            cursor = authority_start + REDACTED.len() + 1;
        } else {
            cursor = authority_start;
        }
    }
}

fn redact_auth_scheme(message: &str, scheme: &str) -> String {
    let mut output = message.to_owned();
    let mut cursor = 0;
    loop {
        let lowercase = output.to_ascii_lowercase();
        let Some(relative_start) = lowercase[cursor..].find(scheme) else {
            return output;
        };
        let marker_start = cursor + relative_start;
        let marker_end = marker_start + scheme.len();
        let before_is_word =
            marker_start > 0 && is_identifier_byte(lowercase.as_bytes()[marker_start - 1]);
        let after_is_space = lowercase
            .as_bytes()
            .get(marker_end)
            .is_some_and(u8::is_ascii_whitespace);
        if before_is_word || !after_is_space {
            cursor = marker_end;
            continue;
        }
        let value_start = skip_ascii_whitespace(output.as_bytes(), marker_end);
        let value_end = quoted_or_token_end(output.as_bytes(), value_start);
        if value_start == value_end {
            cursor = marker_end;
            continue;
        }
        output.replace_range(value_start..value_end, REDACTED);
        cursor = value_start + REDACTED.len();
    }
}

fn redact_assigned_value(message: &str, name: &str, allow_spaces: bool) -> String {
    let mut output = message.to_owned();
    let mut cursor = 0;
    loop {
        let lowercase = output.to_ascii_lowercase();
        let Some(relative_start) = lowercase[cursor..].find(name) else {
            return output;
        };
        let name_start = cursor + relative_start;
        let name_end = name_start + name.len();
        let before_is_word =
            name_start > 0 && is_identifier_byte(lowercase.as_bytes()[name_start - 1]);
        let after_is_word = lowercase
            .as_bytes()
            .get(name_end)
            .copied()
            .is_some_and(is_identifier_byte);
        if before_is_word || after_is_word {
            cursor = name_end;
            continue;
        }
        let mut separator = name_end;
        if output
            .as_bytes()
            .get(separator)
            .is_some_and(|byte| matches!(byte, b'\'' | b'"'))
        {
            separator += 1;
        }
        separator = skip_ascii_whitespace(output.as_bytes(), separator);
        if !output
            .as_bytes()
            .get(separator)
            .is_some_and(|byte| matches!(byte, b'=' | b':'))
        {
            cursor = name_end;
            continue;
        }
        let value_start = skip_ascii_whitespace(output.as_bytes(), separator + 1);
        let value_end = if allow_spaces {
            quoted_or_line_end(output.as_bytes(), value_start)
        } else {
            quoted_or_assigned_value_end(output.as_bytes(), value_start)
        };
        if value_start == value_end {
            cursor = name_end;
            continue;
        }
        output.replace_range(value_start..value_end, REDACTED);
        cursor = value_start + REDACTED.len();
    }
}

fn redact_openai_keys(message: &str) -> String {
    let mut output = message.to_owned();
    let mut cursor = 0;
    loop {
        let lowercase = output.to_ascii_lowercase();
        let Some(relative_start) = lowercase[cursor..].find("sk-") else {
            return output;
        };
        let start = cursor + relative_start;
        if start > 0 && is_identifier_byte(lowercase.as_bytes()[start - 1]) {
            cursor = start + 3;
            continue;
        }
        let mut end = start + 3;
        while output
            .as_bytes()
            .get(end)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            end += 1;
        }
        if end - (start + 3) < 8 {
            cursor = end;
            continue;
        }
        output.replace_range(start..end, "sk-[redacted]");
        cursor = start + "sk-[redacted]".len();
    }
}

fn skip_ascii_whitespace(bytes: &[u8], mut cursor: usize) -> usize {
    while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
        cursor += 1;
    }
    cursor
}

fn quoted_or_token_end(bytes: &[u8], cursor: usize) -> usize {
    quoted_end(bytes, cursor).unwrap_or_else(|| {
        let mut end = cursor;
        while bytes.get(end).is_some_and(|byte| {
            !byte.is_ascii_whitespace() && !matches!(byte, b'"' | b'\'' | b',' | b';' | b'&')
        }) {
            end += 1;
        }
        end
    })
}

fn quoted_or_assigned_value_end(bytes: &[u8], cursor: usize) -> usize {
    quoted_end(bytes, cursor).unwrap_or_else(|| {
        let mut end = cursor;
        while bytes
            .get(end)
            .is_some_and(|byte| !byte.is_ascii_whitespace() && *byte != b'&')
        {
            end += 1;
        }
        end
    })
}

fn quoted_or_line_end(bytes: &[u8], cursor: usize) -> usize {
    quoted_end(bytes, cursor).unwrap_or_else(|| {
        let mut end = cursor;
        while bytes
            .get(end)
            .is_some_and(|byte| !matches!(byte, b'\r' | b'\n'))
        {
            end += 1;
        }
        end
    })
}

fn quoted_end(bytes: &[u8], cursor: usize) -> Option<usize> {
    let quote @ (b'\'' | b'"') = *bytes.get(cursor)? else {
        return None;
    };
    let mut end = cursor + 1;
    while let Some(byte) = bytes.get(end) {
        if *byte == b'\\' {
            end = (end + 2).min(bytes.len());
        } else {
            end += 1;
            if *byte == quote {
                break;
            }
        }
    }
    Some(end)
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

async fn wait_for_job(
    job: &ScheduledJob,
    reporter: Option<zg_engine::api::index::progress::IndexProgressReporter>,
) -> IndexJobCompletion {
    let mut previous = None;
    loop {
        let notified = job.completed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // Observe completion before copying the snapshot so a terminal result can
        // never be returned with an earlier queued/running snapshot.
        let finished = job.finished.load(Ordering::Acquire);
        let snapshot = lock(&job.snapshot).clone();
        if let Some(reporter) = &reporter
            && snapshot.progress != previous
        {
            if let Some(progress) = &snapshot.progress {
                reporter.report(progress.clone());
            }
            previous.clone_from(&snapshot.progress);
        }
        if finished {
            return IndexJobCompletion {
                job: snapshot,
                result: lock(&job.result).clone(),
            };
        }
        tokio::select! {
            () = notified => {},
            () = tokio::time::sleep(std::time::Duration::from_millis(100)), if reporter.is_some() => {},
        }
    }
}

fn mark_finished(inner: &SchedulerInner, state: &mut SchedulerState, job: &ScheduledJob) {
    // Queued cancellations never pass their options to the executor. Release
    // credentials and caller callbacks instead of pinning them in job history.
    lock(&job.options).take();
    state.finished_job_ids.push_back(job.id);
    while state.finished_job_ids.len() > MAX_RETAINED_FINISHED_JOBS {
        if let Some(oldest) = state.finished_job_ids.pop_front() {
            state.remove_finished_job(oldest);
        }
    }
    job.finished.store(true, Ordering::Release);
    job.completed.notify_waiters();
    // Admission waiters (wait_until_running) re-check on this wake so a job
    // that finished while queued resolves their wait immediately instead of
    // at the budget deadline.
    job.grant.notify_waiters();
    if inner.outstanding.fetch_sub(1, Ordering::AcqRel) == 1 {
        inner.drained.notify_waiters();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::merge_runtime_options;

    #[test]
    fn a_merged_client_request_keeps_its_environment_decision() {
        let mut queued = IndexOptions {
            implicit: true,
            suppress_environment: false,
            ..IndexOptions::default()
        };
        let mut client = IndexOptions {
            implicit: true,
            suppress_environment: true,
            ..IndexOptions::default()
        };
        merge_runtime_options(&mut queued, &mut client);
        assert!(queued.implicit);
        assert!(
            queued.suppress_environment,
            "the client decision must survive the merge"
        );
    }

    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    use async_trait::async_trait;
    use tokio::sync::Notify;
    use zg_engine::{
        EngineError,
        api::index::{
            IndexOptions, IndexResult,
            options::{ScanRulesUpdate, WorkspaceChange},
        },
    };

    use super::{
        IndexExecutor, IndexJobScheduler, JobReason, JobState, SchedulerConfig, SchedulerError,
        redact_job_error_text,
    };

    struct GatedExecutor {
        started: Notify,
        release: Notify,
    }

    struct RecordingExecutor {
        calls: Mutex<Vec<IndexOptions>>,
        started: Notify,
        releases: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl IndexExecutor for RecordingExecutor {
        async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
            self.calls
                .lock()
                .expect("calls lock should be available")
                .push(options);
            self.started.notify_one();
            self.releases
                .acquire()
                .await
                .expect("release semaphore should remain open")
                .forget();
            Ok(IndexResult::default())
        }
    }

    #[async_trait]
    impl IndexExecutor for GatedExecutor {
        async fn index(&self, _options: IndexOptions) -> Result<IndexResult, EngineError> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(IndexResult {
                ..IndexResult::default()
            })
        }
    }

    struct ImmediateExecutor;

    #[async_trait]
    impl IndexExecutor for ImmediateExecutor {
        async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
            match options.name.as_deref() {
                Some("failed") => Err(EngineError::internal("fixture failure")),
                Some("cancelled") => Err(EngineError::cancelled("fixture cancellation")),
                _ => Ok(IndexResult::default()),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claiming_a_job_is_serialized_with_submission() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(executor.clone(), SchedulerConfig::default());
        let first = scheduler
            .submit(
                PathBuf::from("/claim-a"),
                IndexOptions::default(),
                JobReason::Watch,
            )
            .expect("first job");
        let second = scheduler
            .submit(
                PathBuf::from("/claim-b"),
                IndexOptions::default(),
                JobReason::Watch,
            )
            .expect("second job");
        // Await readiness by polling the recorded calls: Notify permits
        // collapse when two starts race a single waiter, so counting
        // notified() futures would hang by construction.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while executor.calls.lock().expect("calls").len() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("both running jobs started");
        let third = scheduler
            .submit(
                PathBuf::from("/claim-c"),
                IndexOptions::default(),
                JobReason::Watch,
            )
            .expect("queued job");
        {
            // The only free-running slot comes from finishing the first job,
            // and both the finisher and the dispatcher must take scheduler
            // state to grant it. While this lock is held, nothing can claim
            // the queued third job.
            let state = super::lock(&scheduler.inner.state);
            executor.releases.add_permits(1);
            std::thread::sleep(std::time::Duration::from_millis(50));
            let job = state.jobs.get(&third.job.id).expect("job");
            assert_eq!(
                super::lock(&job.snapshot).state,
                JobState::Queued,
                "a worker must not claim options while submit owns scheduler state"
            );
        }
        executor.releases.add_permits(3);
        for job in [&first, &second, &third] {
            let completed = scheduler.wait(job.job.id).await.expect("completion");
            assert_eq!(completed.job.state, JobState::Succeeded);
        }
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn strict_search_refresh_jobs_outrank_queued_background_jobs() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let busy = PathBuf::from("/busy");
        let background_one = PathBuf::from("/background-one");
        let background_two = PathBuf::from("/background-two");
        let strict = PathBuf::from("/strict");
        let busy_job = scheduler
            .submit(
                busy.clone(),
                IndexOptions {
                    root: Some(busy.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("running job");
        executor.started.notified().await;
        let background_one_job = scheduler
            .submit(
                background_one,
                IndexOptions {
                    root: Some(PathBuf::from("/background-one")),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("background one");
        let background_two_job = scheduler
            .submit(
                background_two,
                IndexOptions {
                    root: Some(PathBuf::from("/background-two")),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("background two");
        let strict_job = scheduler
            .submit_strict(
                strict.clone(),
                IndexOptions {
                    root: Some(strict.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("strict job");
        // Freeing the single slot must grant the strict job even though two
        // background jobs were queued first. Waiting on each job's handle
        // avoids Notify permit loss across the rapid grants.
        executor.releases.add_permits(4);
        for job in [
            &busy_job,
            &strict_job,
            &background_one_job,
            &background_two_job,
        ] {
            let completed = scheduler.wait(job.job.id).await.expect("completion");
            assert_eq!(completed.job.state, JobState::Succeeded);
        }
        let roots = lock_calls(&executor);
        assert_eq!(
            roots,
            [
                busy,
                strict,
                PathBuf::from("/background-one"),
                PathBuf::from("/background-two"),
            ],
            "the strict job must outrank earlier queued background jobs, which keep their order"
        );
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn strict_submission_promotes_a_queued_reused_job() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let busy = PathBuf::from("/busy");
        let background = PathBuf::from("/background");
        let root = PathBuf::from("/workspace");
        let busy_job = scheduler
            .submit(
                busy.clone(),
                IndexOptions {
                    root: Some(busy.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Manual,
            )
            .expect("running job");
        executor.started.notified().await;
        let background_job = scheduler
            .submit(
                background.clone(),
                IndexOptions {
                    root: Some(background.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("queued background job");
        let reused = scheduler
            .submit(
                root.clone(),
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("queued watch job");
        let promoted = scheduler
            .submit_strict(
                root.clone(),
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("strict reuse");
        assert!(
            promoted.reused,
            "a strict submit on a queued root job reuses it"
        );
        assert_eq!(promoted.job.id, reused.job.id);
        executor.releases.add_permits(3);
        for job in [&busy_job, &reused, &background_job] {
            let completed = scheduler.wait(job.job.id).await.expect("completion");
            assert_eq!(completed.job.state, JobState::Succeeded);
        }
        let roots = lock_calls(&executor);
        assert_eq!(
            roots,
            [busy, root, background,],
            "the reused job must be promoted ahead of the queued background job"
        );
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn wait_until_running_fails_fast_behind_occupied_slots() {
        let executor = Arc::new(GatedExecutor {
            started: Notify::new(),
            release: Notify::new(),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let busy = PathBuf::from("/busy");
        let strict = PathBuf::from("/strict");
        scheduler
            .submit(busy, IndexOptions::default(), JobReason::Manual)
            .expect("running job");
        executor.started.notified().await;
        let queued = scheduler
            .submit_strict(strict, IndexOptions::default(), JobReason::Watch)
            .expect("strict job");
        let started_at = std::time::Instant::now();
        assert!(
            !scheduler
                .wait_until_running(queued.job.id, std::time::Duration::from_millis(50))
                .await,
            "a strict job behind the only running slot must fail the start budget"
        );
        assert!(
            started_at.elapsed() < std::time::Duration::from_secs(1),
            "the start budget must bound the fail-fast wait"
        );
        assert_eq!(scheduler.snapshot().queued, 1);
        executor.release.notify_one();
        assert!(
            scheduler
                .wait_until_running(queued.job.id, std::time::Duration::from_secs(5))
                .await,
            "the strict job must start once a slot frees"
        );
        executor.release.notify_one();
        scheduler
            .wait(queued.job.id)
            .await
            .expect("strict completion");
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn a_cancelled_queued_strict_job_never_leaks_a_running_slot() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let busy = PathBuf::from("/busy");
        let background = PathBuf::from("/background");
        let strict_root = PathBuf::from("/strict");
        let busy_job = scheduler
            .submit(
                busy.clone(),
                IndexOptions {
                    root: Some(busy.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Manual,
            )
            .expect("running job");
        executor.started.notified().await;
        let background_job = scheduler
            .submit(
                background.clone(),
                IndexOptions {
                    root: Some(background.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("queued background job");
        let strict_job = scheduler
            .submit_strict(
                strict_root.clone(),
                IndexOptions {
                    root: Some(strict_root.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("queued strict job");
        // The strict root is cancelled while its job sits behind the
        // background waiter: its finished deque entry must never be granted.
        scheduler.cancel_root(&strict_root);
        let cancelled = scheduler
            .wait(strict_job.job.id)
            .await
            .expect("strict cancellation");
        assert_eq!(cancelled.job.state, JobState::Cancelled);
        executor.releases.add_permits(3);
        // The timeout converts a leaked-slot hang into a crisp failure: a
        // granted ghost entry would keep the background job queued forever.
        let completed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            scheduler.wait(background_job.job.id),
        )
        .await
        .expect("a granted ghost entry must not strand the background job")
        .expect("background completion");
        assert_eq!(completed.job.state, JobState::Succeeded);
        let roots = lock_calls(&executor);
        assert_eq!(
            roots,
            [busy, background],
            "the cancelled strict job must never run"
        );
        assert_eq!(
            scheduler.snapshot().running,
            0,
            "no running slot may leak to a granted ghost entry"
        );
        let finished = scheduler
            .wait(busy_job.job.id)
            .await
            .expect("busy completion");
        assert_eq!(finished.job.state, JobState::Succeeded);
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn promoting_a_queued_job_lifts_it_over_other_background_waiters() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let busy = PathBuf::from("/busy");
        let first_root = PathBuf::from("/first");
        let second_root = PathBuf::from("/second");
        scheduler
            .submit(
                busy.clone(),
                IndexOptions {
                    root: Some(busy.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Manual,
            )
            .expect("running job");
        executor.started.notified().await;
        let first = scheduler
            .submit(
                first_root.clone(),
                IndexOptions {
                    root: Some(first_root.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("first queued");
        scheduler
            .submit(
                second_root.clone(),
                IndexOptions {
                    root: Some(second_root.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("second queued");
        // A strict caller joining the first root's queued background job
        // promotes it ahead of the second root's earlier-queued job.
        assert!(scheduler.promote_strict(first.job.id));
        executor.releases.add_permits(3);
        for job in [&first] {
            let completed = scheduler.wait(job.job.id).await.expect("completion");
            assert_eq!(completed.job.state, JobState::Succeeded);
        }
        let roots = lock_calls(&executor);
        assert_eq!(
            roots,
            [busy, first_root, second_root],
            "the promoted job must run before the earlier-queued background job"
        );
        // Promoting a finished or unknown job is a no-op.
        assert!(!scheduler.promote_strict(uuid::Uuid::new_v4()));
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn strict_reservations_have_a_daemon_wide_bound() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let busy = PathBuf::from("/busy");
        scheduler
            .submit(
                busy.clone(),
                IndexOptions {
                    root: Some(busy),
                    ..IndexOptions::default()
                },
                JobReason::Manual,
            )
            .expect("running job");
        executor.started.notified().await;
        // concurrency * 8 = 8 strict reservations fit; the ninth is refused.
        for index in 0..8 {
            let root = PathBuf::from(format!("/strict-{index}"));
            scheduler
                .submit_strict(
                    root.clone(),
                    IndexOptions {
                        root: Some(root),
                        ..IndexOptions::default()
                    },
                    JobReason::Watch,
                )
                .expect("strict reservation fits the bound");
        }
        let refused = scheduler
            .submit_strict(
                PathBuf::from("/strict-overflow"),
                IndexOptions {
                    root: Some(PathBuf::from("/strict-overflow")),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect_err("the ninth strict reservation must be refused");
        assert!(matches!(refused, SchedulerError::QueueFull));
        // Draining the queue releases the reservations.
        executor.releases.add_permits(9);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let snapshot = scheduler.snapshot();
            if snapshot.queued == 0 && snapshot.running == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(scheduler.snapshot().queued, 0);
        assert_eq!(scheduler.snapshot().running, 0);
        scheduler
            .submit_strict(
                PathBuf::from("/strict-after-drain"),
                IndexOptions {
                    root: Some(PathBuf::from("/strict-after-drain")),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("strict reservations recover after draining");
        executor.releases.add_permits(2);
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn dead_waiters_are_swept_anywhere_while_slots_stay_full() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let busy = PathBuf::from("/busy");
        let background = PathBuf::from("/background");
        let cancelled_root = PathBuf::from("/cancelled");
        scheduler
            .submit(
                busy.clone(),
                IndexOptions {
                    root: Some(busy.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Manual,
            )
            .expect("running job");
        executor.started.notified().await;
        // The live background waiter sits in front of the doomed strict job.
        scheduler
            .submit(
                background.clone(),
                IndexOptions {
                    root: Some(background.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("live background waiter");
        let doomed = scheduler
            .submit_strict(
                cancelled_root.clone(),
                IndexOptions {
                    root: Some(cancelled_root.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("queued strict job behind the live waiter");
        assert_eq!(scheduler.waiters_len(), 2);
        scheduler.cancel_root(&cancelled_root);
        // While the single running slot stays occupied, the dead entry
        // behind the live waiter must leave the registry — not linger
        // until capacity frees. The two-hop chain (cancel token -> waiter
        // strand finalize -> grants notify -> dispatcher sweep) settles
        // within the bounded window.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while scheduler.waiters_len() > 1 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            scheduler.waiters_len(),
            1,
            "a dead entry behind a live waiter must be swept while slots stay full"
        );
        let cancelled = scheduler
            .wait(doomed.job.id)
            .await
            .expect("doomed finalization");
        assert_eq!(cancelled.job.state, JobState::Cancelled);
        // Free the slot: the live waiter runs, the concurrency limit holds
        // throughout the drain, and the cancelled job never executes.
        executor.releases.add_permits(2);
        let mut observed_running = 0;
        let mut background_done = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            observed_running = observed_running.max(scheduler.snapshot().running);
            if scheduler
                .get_by_root(&background)
                .is_some_and(|job| job.state == JobState::Succeeded)
            {
                background_done = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(background_done, "the live background waiter must drain");
        assert!(
            observed_running <= 1,
            "the sweep must not change the concurrency limit for starting jobs"
        );
        let completed = scheduler
            .wait(doomed.job.id)
            .await
            .expect("completion re-read");
        assert_eq!(completed.job.state, JobState::Cancelled);
        let roots = lock_calls(&executor);
        assert_eq!(
            roots,
            [busy, background],
            "the cancelled job must never run"
        );
        scheduler.shutdown().await;
    }

    fn lock_calls(executor: &Arc<RecordingExecutor>) -> Vec<PathBuf> {
        executor
            .calls
            .lock()
            .expect("calls lock should be available")
            .iter()
            .map(|options| options.root.clone().expect("recorded roots"))
            .collect()
    }

    #[tokio::test]
    async fn finished_history_evicts_oldest_jobs_and_their_root_records() {
        let scheduler =
            IndexJobScheduler::new(Arc::new(ImmediateExecutor), SchedulerConfig::default());
        let mut completed = Vec::new();
        for index in 0..300 {
            let root = PathBuf::from(format!("/workspace-{index}"));
            let (name, expected) = match index % 3 {
                0 => ("succeeded", JobState::Succeeded),
                1 => ("failed", JobState::Failed),
                _ => ("cancelled", JobState::Cancelled),
            };
            let job = scheduler
                .submit(
                    root.clone(),
                    IndexOptions {
                        name: Some(name.into()),
                        ..IndexOptions::default()
                    },
                    JobReason::Manual,
                )
                .expect("submit");
            assert_eq!(
                scheduler
                    .wait(job.job.id)
                    .await
                    .expect("completion")
                    .job
                    .state,
                expected
            );
            completed.push((root, job.job.id, expected));
        }
        assert_eq!(super::lock(&scheduler.inner.state).jobs.len(), 256);
        for (index, (root, id, expected)) in completed.into_iter().enumerate() {
            if index < 44 {
                assert!(matches!(
                    scheduler.wait(id).await,
                    Err(SchedulerError::UnknownJob(_))
                ));
                assert!(scheduler.get_by_root(&root).is_none());
            } else {
                assert_eq!(
                    scheduler.wait(id).await.expect("retained job").job.state,
                    expected
                );
                assert_eq!(scheduler.get_by_root(&root).expect("root job").id, id);
            }
        }
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn eviction_preserves_active_queued_followup_jobs_and_existing_waiters() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let root = PathBuf::from("/workspace");
        let first = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
            .expect("first job");
        executor.started.notified().await;
        let first_job = Arc::downgrade(&super::lock(&scheduler.inner.state).jobs[&first.job.id]);
        let waiter = scheduler.wait(first.job.id);
        tokio::pin!(waiter);
        tokio::select! {
            biased;
            _ = &mut waiter => panic!("job must still be running"),
            () = std::future::ready(()) => {},
        }
        executor.releases.add_permits(1);
        scheduler
            .wait(first.job.id)
            .await
            .expect("first completion");
        let active = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
            .expect("replacement job");
        executor.started.notified().await;
        let followup = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Watch)
            .expect("followup");
        let queued_root = PathBuf::from("/queued");
        let queued = scheduler
            .submit(
                queued_root.clone(),
                IndexOptions::default(),
                JobReason::Manual,
            )
            .expect("queued job");
        for index in 0..300 {
            let cancelled_root = PathBuf::from(format!("/cancelled-{index}"));
            let job = scheduler
                .submit(
                    cancelled_root.clone(),
                    IndexOptions::default(),
                    JobReason::Manual,
                )
                .expect("queued cancellation");
            scheduler.cancel_root(&cancelled_root);
            let cancelled = scheduler.wait(job.job.id).await.expect("cancelled");
            assert_eq!(cancelled.job.state, JobState::Cancelled);
            assert!(
                super::lock(&super::lock(&scheduler.inner.state).jobs[&job.job.id].options)
                    .is_none()
            );
        }
        assert!(matches!(
            scheduler.wait(first.job.id).await,
            Err(SchedulerError::UnknownJob(_))
        ));
        assert_eq!(super::lock(&scheduler.inner.state).jobs.len(), 259);
        assert_eq!(scheduler.snapshot().running, 1);
        assert_eq!(scheduler.snapshot().queued, 2);
        assert_eq!(
            scheduler.get_by_root(&root).expect("active root").id,
            active.job.id
        );
        assert_eq!(
            scheduler.get_by_root(&queued_root).expect("queued root").id,
            queued.job.id
        );
        let completed = waiter.await.expect("attached waiter survives eviction");
        assert_eq!(completed.job.state, JobState::Succeeded);
        assert!(completed.result.is_some());
        assert!(
            first_job.upgrade().is_none(),
            "evicted job must be released after its waiter completes"
        );
        executor.releases.add_permits(3);
        for id in [active.job.id, followup.job.id, queued.job.id] {
            assert_eq!(
                scheduler.wait(id).await.expect("preserved job").job.state,
                JobState::Succeeded
            );
        }
        assert_eq!(
            scheduler.get_by_root(&root).expect("latest followup").id,
            followup.job.id
        );
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn forget_root_removes_only_its_finished_history_and_allows_reuse() {
        let scheduler =
            IndexJobScheduler::new(Arc::new(ImmediateExecutor), SchedulerConfig::default());
        let root = PathBuf::from("/forgotten");
        let other = PathBuf::from("/retained");
        let mut forgotten = Vec::new();
        for index in 0..3 {
            let job = scheduler
                .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
                .expect("submit");
            scheduler.wait(job.job.id).await.expect("finish");
            forgotten.push(job.job.id);
            let retained = scheduler
                .submit(other.clone(), IndexOptions::default(), JobReason::Manual)
                .expect("other root");
            scheduler.wait(retained.job.id).await.expect("finish other");
            assert_eq!(
                super::lock(&scheduler.inner.state).finished_job_ids.len(),
                (index + 1) * 2
            );
        }
        scheduler.wait_for_root_idle(&root).await;
        scheduler.forget_root(&root);
        scheduler.forget_root(&root);
        assert!(scheduler.get_by_root(&root).is_none());
        assert!(scheduler.get_by_root(&other).is_some());
        assert_eq!(
            super::lock(&scheduler.inner.state).finished_job_ids.len(),
            3
        );
        for id in forgotten {
            assert!(matches!(
                scheduler.wait(id).await,
                Err(SchedulerError::UnknownJob(_))
            ));
        }
        let replacement = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
            .expect("reuse root");
        assert!(!replacement.reused);
        scheduler
            .wait(replacement.job.id)
            .await
            .expect("replacement finishes");
        assert_eq!(
            scheduler.get_by_root(&root).expect("replacement").id,
            replacement.job.id
        );
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn cancelled_followups_are_retained_and_shutdown_finishes_before_returning() {
        let executor = Arc::new(GatedExecutor {
            started: Notify::new(),
            release: Notify::new(),
        });
        let scheduler = IndexJobScheduler::new(executor.clone(), SchedulerConfig::default());
        let root = PathBuf::from("/workspace");
        let active = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
            .expect("running job");
        executor.started.notified().await;
        for _ in 0..300 {
            let followup = scheduler
                .submit(root.clone(), IndexOptions::default(), JobReason::Watch)
                .expect("followup");
            scheduler.cancel_root(&root);
            assert_eq!(
                scheduler
                    .wait(followup.job.id)
                    .await
                    .expect("cancelled followup")
                    .job
                    .state,
                JobState::Cancelled
            );
        }
        assert_eq!(
            super::lock(&scheduler.inner.state).finished_job_ids.len(),
            256
        );
        assert_eq!(super::lock(&scheduler.inner.state).jobs.len(), 257);
        assert_eq!(
            scheduler.get_by_root(&root).expect("running root").id,
            active.job.id
        );
        let followup = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Watch)
            .expect("shutdown followup");
        let shutting_down = scheduler.shutdown();
        tokio::pin!(shutting_down);
        tokio::select! {
            biased;
            () = &mut shutting_down => panic!("running executor has not finished"),
            () = std::future::ready(()) => {},
        }
        assert_eq!(
            scheduler
                .wait(followup.job.id)
                .await
                .expect("shutdown cancellation")
                .job
                .state,
            JobState::Cancelled
        );
        executor.release.notify_one();
        shutting_down.await;
        assert!(
            super::lock(&scheduler.inner.state)
                .active_by_root
                .is_empty()
        );
        assert_eq!(
            super::lock(&scheduler.inner.state).finished_job_ids.len(),
            256
        );
        assert_eq!(
            scheduler
                .wait(active.job.id)
                .await
                .expect("executor finished")
                .job
                .state,
            JobState::Succeeded
        );
        scheduler.forget_root(&root);
        assert!(super::lock(&scheduler.inner.state).jobs.is_empty());
        assert!(
            super::lock(&scheduler.inner.state)
                .finished_job_ids
                .is_empty()
        );
    }

    #[tokio::test]
    async fn forgetting_a_busy_root_keeps_active_work_and_attached_waiters_alive() {
        let executor = Arc::new(CancellationAwareExecutor {
            started: Notify::new(),
        });
        let scheduler = IndexJobScheduler::new(executor.clone(), SchedulerConfig::default());
        let root = PathBuf::from("/workspace");
        let active = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
            .expect("running job");
        executor.started.notified().await;
        let followup = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Watch)
            .expect("followup");
        let waiter = scheduler.wait(followup.job.id);
        tokio::pin!(waiter);
        tokio::select! {
            biased;
            _ = &mut waiter => panic!("followup is still queued"),
            () = std::future::ready(()) => {},
        }
        scheduler.forget_root(&root);
        assert_eq!(
            scheduler
                .get_by_root(&root)
                .expect("active job is preserved")
                .id,
            active.job.id
        );
        assert!(matches!(
            scheduler.wait(followup.job.id).await,
            Err(SchedulerError::UnknownJob(_))
        ));
        assert_eq!(
            waiter.await.expect("attached waiter").job.state,
            JobState::Cancelled
        );
        scheduler.wait_for_root_idle(&root).await;
        assert_eq!(
            scheduler
                .wait(active.job.id)
                .await
                .expect("cancelled active job")
                .job
                .state,
            JobState::Cancelled
        );
        scheduler.forget_root(&root);
        assert!(scheduler.get_by_root(&root).is_none());
        assert!(super::lock(&scheduler.inner.state).jobs.is_empty());
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn submit_returns_before_work_finishes_and_wait_returns_the_terminal_job() {
        let executor = Arc::new(GatedExecutor {
            started: Notify::new(),
            release: Notify::new(),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let submitted = scheduler
            .submit(
                PathBuf::from("/workspace"),
                IndexOptions {
                    root: Some(PathBuf::from("/workspace")),
                    ..IndexOptions::default()
                },
                JobReason::Manual,
            )
            .expect("job should be accepted");

        assert!(matches!(
            submitted.job.state,
            JobState::Queued | JobState::Running
        ));
        executor.started.notified().await;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                scheduler.wait(submitted.job.id)
            )
            .await
            .is_err()
        );

        executor.release.notify_waiters();
        let completed = scheduler
            .wait(submitted.job.id)
            .await
            .expect("job should exist");
        assert_eq!(completed.job.state, JobState::Succeeded);
        assert!(completed.result.is_some());
    }

    #[tokio::test]
    async fn concurrent_submissions_for_one_root_reuse_the_active_writer() {
        let executor = Arc::new(GatedExecutor {
            started: Notify::new(),
            release: Notify::new(),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 2,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let options = IndexOptions {
            root: Some(PathBuf::from("/workspace")),
            ..IndexOptions::default()
        };
        let first = scheduler
            .submit(
                PathBuf::from("/workspace"),
                options.clone(),
                JobReason::Manual,
            )
            .expect("first job should be accepted");
        executor.started.notified().await;
        let second = scheduler
            .submit(PathBuf::from("/workspace"), options, JobReason::Manual)
            .expect("duplicate job should be accepted");

        assert!(second.reused);
        assert_eq!(second.job.id, first.job.id);
        executor.release.notify_one();
        assert_eq!(
            scheduler
                .wait(first.job.id)
                .await
                .expect("job should complete")
                .job
                .state,
            JobState::Succeeded
        );
    }

    #[tokio::test]
    async fn watcher_changes_arriving_during_a_writer_run_as_one_followup_job() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 2,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let root = PathBuf::from("/workspace");
        let first = scheduler
            .submit(
                root.clone(),
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                JobReason::Manual,
            )
            .expect("manual job should be accepted");
        executor.started.notified().await;
        let followup = scheduler
            .submit(
                root.clone(),
                IndexOptions {
                    root: Some(root.clone()),
                    name: Some("stale-workspace-name".into()),
                    changes: vec![zg_engine::api::index::options::WorkspaceChange::Upsert(
                        PathBuf::from("src/lib.rs"),
                    )],
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("watcher followup should be accepted");
        let merged = scheduler
            .submit(
                root.clone(),
                IndexOptions {
                    root: Some(root.clone()),
                    name: Some("another-stale-name".into()),
                    changes: vec![zg_engine::api::index::options::WorkspaceChange::Delete(
                        PathBuf::from("src/lib.rs"),
                    )],
                    ..IndexOptions::default()
                },
                JobReason::Watch,
            )
            .expect("second watcher batch should merge");

        assert!(followup.reused);
        assert_ne!(followup.job.id, first.job.id);
        assert_eq!(merged.job.id, followup.job.id);
        executor.releases.add_permits(1);
        executor.started.notified().await;
        executor.releases.add_permits(1);
        let completed = scheduler
            .wait(followup.job.id)
            .await
            .expect("followup should complete");
        assert_eq!(completed.job.state, JobState::Succeeded);
        let calls = executor.calls.lock().expect("calls should be readable");
        assert_eq!(calls.len(), 2);
        assert!(calls[1].name.is_none());
        assert_eq!(
            calls[1].changes,
            [zg_engine::api::index::options::WorkspaceChange::Delete(
                PathBuf::from("src/lib.rs")
            )]
        );
    }

    #[tokio::test]
    async fn selection_updates_survive_queued_and_running_manual_jobs_and_watch_merges() {
        for queued in [false, true] {
            let executor = Arc::new(RecordingExecutor {
                calls: Mutex::new(Vec::new()),
                started: Notify::new(),
                releases: tokio::sync::Semaphore::new(0),
            });
            let scheduler = IndexJobScheduler::new(
                executor.clone(),
                SchedulerConfig {
                    concurrency: 1,
                    queue_capacity: 8,
                    ..SchedulerConfig::default()
                },
            );
            if queued {
                scheduler
                    .submit(
                        PathBuf::from("/blocker"),
                        IndexOptions::default(),
                        JobReason::Manual,
                    )
                    .expect("occupy worker");
                executor.started.notified().await;
            }
            let root = PathBuf::from("/workspace");
            let first = scheduler
                .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
                .expect("initial index");
            if !queued {
                executor.started.notified().await;
            }
            let patch = scheduler
                .submit(
                    root.clone(),
                    IndexOptions {
                        scan: ScanRulesUpdate {
                            globs: Some(vec!["*.rs".into()]),
                            hidden: Some(true),
                            follow_symlinks: Some(true),
                            max_depth: Some(Some(3)),
                            ..Default::default()
                        },
                        changes: vec![WorkspaceChange::Upsert("limited.rs".into())],
                        ..Default::default()
                    },
                    JobReason::Manual,
                )
                .expect("selection update");
            assert_eq!(patch.job.id == first.job.id, queued);
            let merged = scheduler
                .submit(
                    root.clone(),
                    IndexOptions {
                        scan: ScanRulesUpdate {
                            globs: Some(Vec::new()),
                            hidden: Some(false),
                            max_depth: Some(None),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    JobReason::Manual,
                )
                .expect("second update");
            assert_eq!(merged.job.id, patch.job.id);
            scheduler
                .submit(
                    root,
                    IndexOptions {
                        changes: vec![WorkspaceChange::Upsert("changed.rs".into())],
                        ..Default::default()
                    },
                    JobReason::Watch,
                )
                .expect("watch update");
            executor.releases.add_permits(1);
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                executor.started.notified(),
            )
            .await
            .expect("selection update reaches executor");
            executor.releases.add_permits(1);
            scheduler
                .wait(patch.job.id)
                .await
                .expect("selection update completes");
            {
                let calls = executor.calls.lock().expect("recorded calls");
                let applied = calls.last().expect("selection execution");
                assert_merged_selection(applied);
            }
            scheduler.shutdown().await;
        }
    }

    fn assert_merged_selection(applied: &IndexOptions) {
        assert_eq!(applied.scan.globs, Some(Vec::new()));
        assert_eq!(applied.scan.hidden, Some(false));
        assert_eq!(applied.scan.follow_symlinks, Some(true));
        assert_eq!(applied.scan.max_depth, Some(None));
        assert!(
            applied.changes.is_empty(),
            "selection changes require a full scan"
        );
    }

    #[test]
    fn nested_git_updates_keep_false_and_omission_until_reset() {
        let mut pending = Some(IndexOptions {
            scan: ScanRulesUpdate {
                nested_git: Some(true),
                ..ScanRulesUpdate::default()
            },
            ..IndexOptions::default()
        });
        super::merge_options(
            &mut pending,
            IndexOptions {
                scan: ScanRulesUpdate {
                    nested_git: Some(false),
                    ..ScanRulesUpdate::default()
                },
                ..IndexOptions::default()
            },
        );
        super::merge_options(&mut pending, IndexOptions::default());
        let update = pending.as_ref().expect("pending configuration");
        assert_eq!(update.scan.nested_git, Some(false));
        assert!(super::has_selection_update(update));
        super::merge_options(
            &mut pending,
            IndexOptions {
                reset_paths: true,
                ..IndexOptions::default()
            },
        );
        let reset = pending.expect("pending reset");
        assert!(reset.reset_paths);
        assert_eq!(reset.scan.nested_git, None);
    }

    #[test]
    fn merged_refresh_preserves_target_scoped_once_consent() {
        let target = zg_engine::authorization::IndexAuthorization {
            root: std::env::temp_dir(),
            workspace_roots: vec![std::env::temp_dir()],
            model: "qwen/text-embedding-v4".into(),
            endpoint: "https://a.test/embeddings".into(),
            endpoint_host: "a.test".into(),
        };
        let mut pending = Some(IndexOptions::default());
        super::merge_options(
            &mut pending,
            IndexOptions {
                authorized_remote: vec![target.clone()],
                ..IndexOptions::default()
            },
        );
        super::merge_options(
            &mut pending,
            IndexOptions {
                authorized_remote: vec![target.clone()],
                runtime_device: Some(zg_engine::api::index::options::Device::Cpu),
                ..IndexOptions::default()
            },
        );
        let merged = pending.as_ref().expect("merged");
        assert_eq!(merged.authorized_remote, [target]);
        assert!(!merged.allow_remote);
        assert!(merged.device.is_none());
        assert_eq!(
            merged.runtime_device,
            Some(zg_engine::api::index::options::Device::Cpu)
        );
        super::merge_options(
            &mut pending,
            IndexOptions {
                endpoint: Some("https://b.test/embeddings".into()),
                ..IndexOptions::default()
            },
        );
        assert!(
            pending
                .expect("new destination")
                .authorized_remote
                .is_empty()
        );
    }

    #[test]
    fn changing_remote_destination_does_not_inherit_pending_credentials_or_consent() {
        use zg_engine::api::index::options::{Device, EmbeddingModelSpec};
        for model_changed in [false, true] {
            let mut pending = Some(IndexOptions {
                api_key: Some("provider-a-key".into()),
                endpoint: Some("https://a.test".into()),
                allow_remote: true,
                ..IndexOptions::default()
            });
            let incoming = if model_changed {
                IndexOptions {
                    embedding: Some(EmbeddingModelSpec {
                        reference: "provider-b/model".into(),
                        revision: None,
                        cache_dir: None,
                        endpoint: None,
                        device: Device::Auto,
                    }),
                    ..IndexOptions::default()
                }
            } else {
                IndexOptions {
                    endpoint: Some("https://b.test".into()),
                    ..IndexOptions::default()
                }
            };
            super::merge_options(&mut pending, incoming);
            let merged = pending.expect("merged destination");
            assert!(!merged.allow_remote);
            assert!(merged.api_key.is_none());
            assert_eq!(
                merged.endpoint.as_deref(),
                if model_changed {
                    None
                } else {
                    Some("https://b.test")
                }
            );
        }
    }

    #[test]
    fn filter_updates_preserve_pending_model_runtime_settings_and_job_consent() {
        use zg_engine::api::index::options::{Device, EmbeddingModelSpec};
        let mut pending = Some(IndexOptions {
            rebuild: true,
            allow_remote: true,
            api_key: Some("test-key".into()),
            endpoint: Some("https://example.test/embeddings".into()),
            device: Some(Device::Cpu),
            model_cache: Some("/models".into()),
            lock_timeout_ms: Some(1_000),
            embedding_concurrency: Some(4),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/new-model".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Cpu,
            }),
            ..IndexOptions::default()
        });
        super::merge_options(
            &mut pending,
            IndexOptions {
                scan: ScanRulesUpdate {
                    globs: Some(Vec::new()),
                    ..ScanRulesUpdate::default()
                },
                embedding_concurrency: Some(8),
                lock_timeout_ms: Some(2_000),
                ..IndexOptions::default()
            },
        );
        let merged = pending.expect("merged request");
        assert!(merged.rebuild && merged.allow_remote);
        assert_eq!(
            merged.embedding.expect("explicit model").reference,
            "qwen/new-model"
        );
        assert_eq!(merged.api_key.as_deref(), Some("test-key"));
        assert_eq!(
            merged.endpoint.as_deref(),
            Some("https://example.test/embeddings")
        );
        assert_eq!(merged.device, Some(Device::Cpu));
        assert_eq!(merged.model_cache, Some("/models".into()));
        assert_eq!(merged.embedding_concurrency, Some(8));
        assert_eq!(merged.lock_timeout_ms, Some(2_000));
        assert_eq!(merged.scan.globs, Some(Vec::new()));
    }

    #[test]
    fn queued_glob_updates_keep_both_supplied_categories() {
        let mut pending = Some(IndexOptions {
            scan: ScanRulesUpdate {
                globs: Some(vec!["*.rs".into()]),
                ..Default::default()
            },
            ..Default::default()
        });
        super::merge_options(
            &mut pending,
            IndexOptions {
                scan: ScanRulesUpdate {
                    insensitive_globs: Some(vec![zg_engine::api::index::options::GlobRule {
                        pattern: "*.MD".into(),
                        case_insensitive: true,
                    }]),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let mut scan = zg_engine::api::index::options::ScanRules::default();
        pending.expect("merged request").scan.apply(&mut scan);
        assert_eq!(scan.globs.len(), 2);
        assert_eq!(scan.globs[0].pattern, "*.rs");
        assert_eq!(scan.globs[1].pattern, "*.MD");
        assert!(scan.globs[1].case_insensitive);
    }

    #[test]
    fn queued_complete_globs_discard_earlier_category_updates() {
        let mut pending = Some(IndexOptions {
            scan: ScanRulesUpdate {
                sensitive_globs: Some(vec!["old/**".into()]),
                insensitive_globs: Some(vec![zg_engine::api::index::options::GlobRule {
                    pattern: "!secret/**".into(),
                    case_insensitive: true,
                }]),
                ..Default::default()
            },
            ..Default::default()
        });
        super::merge_options(
            &mut pending,
            IndexOptions {
                scan: ScanRulesUpdate {
                    globs: Some(vec!["secret/**".into()]),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let mut scan = zg_engine::api::index::options::ScanRules::default();
        pending.expect("merged request").scan.apply(&mut scan);
        assert_eq!(
            scan.globs,
            vec![zg_engine::api::index::options::GlobRule::from("secret/**")]
        );
    }

    #[test]
    fn a_later_reset_discards_pending_selection_updates_but_remains_pending_for_later_patches() {
        use zg_engine::api::index::options::ScanRulesUpdate;

        let mut pending = Some(IndexOptions {
            scan: ScanRulesUpdate {
                globs: Some(vec!["old/**".into()]),
                hidden: Some(true),
                max_depth: Some(Some(3)),
                ..Default::default()
            },
            ..Default::default()
        });
        super::merge_options(
            &mut pending,
            IndexOptions {
                reset_paths: true,
                scan: ScanRulesUpdate {
                    follow_symlinks: Some(false),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let reset = pending.as_ref().expect("pending reset");
        assert!(reset.reset_paths);
        assert_eq!(reset.scan.globs, None);
        assert_eq!(reset.scan.hidden, None);
        assert_eq!(reset.scan.max_depth, None);
        super::merge_options(
            &mut pending,
            IndexOptions {
                scan: ScanRulesUpdate {
                    globs: Some(Vec::new()),
                    max_depth: Some(None),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let update = pending.expect("pending update");
        assert!(update.reset_paths);
        assert_eq!(update.scan.globs, Some(Vec::new()));
        assert_eq!(update.scan.follow_symlinks, Some(false));
        assert_eq!(update.scan.max_depth, Some(None));
    }

    #[tokio::test]
    async fn explicit_names_reach_the_executor_after_queued_or_running_manual_jobs() {
        for (queued, narrow) in [(false, false), (false, true), (true, false), (true, true)] {
            let executor = Arc::new(RecordingExecutor {
                calls: Mutex::new(Vec::new()),
                started: Notify::new(),
                releases: tokio::sync::Semaphore::new(0),
            });
            let scheduler = IndexJobScheduler::new(
                executor.clone(),
                SchedulerConfig {
                    concurrency: 1,
                    queue_capacity: 8,
                    ..SchedulerConfig::default()
                },
            );
            if queued {
                scheduler
                    .submit(
                        PathBuf::from("/blocker"),
                        IndexOptions::default(),
                        JobReason::Manual,
                    )
                    .expect("occupy the worker");
                executor.started.notified().await;
            }
            let root = PathBuf::from("/workspace");
            let first = scheduler
                .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
                .expect("initial manual index");
            if !queued {
                executor.started.notified().await;
            }
            let renamed = scheduler
                .submit(
                    root.clone(),
                    IndexOptions {
                        root: Some(root.clone()),
                        name: Some("renamed-workspace".into()),
                        changes: if narrow {
                            vec![WorkspaceChange::Upsert("file.rs".into())]
                        } else {
                            Vec::new()
                        },
                        ..IndexOptions::default()
                    },
                    JobReason::Manual,
                )
                .expect("explicit rename");
            assert_eq!(renamed.job.id == first.job.id, queued);
            let refresh = scheduler
                .submit(root, IndexOptions::default(), JobReason::Watch)
                .expect("full background refresh merges with the pending rename");
            assert_eq!(refresh.job.id, renamed.job.id);

            executor.releases.add_permits(1);
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                executor.started.notified(),
            )
            .await
            .expect("explicit rename must reach the executor");
            executor.releases.add_permits(1);
            let completed = scheduler
                .wait(renamed.job.id)
                .await
                .expect("rename completes");
            assert_eq!(completed.job.state, JobState::Succeeded);
            assert_eq!(
                executor
                    .calls
                    .lock()
                    .expect("recorded requests")
                    .last()
                    .expect("rename was executed")
                    .name
                    .as_deref(),
                Some("renamed-workspace")
            );
            scheduler.shutdown().await;
        }
    }

    #[tokio::test]
    async fn global_budget_queues_other_roots_and_reports_real_counts() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
                ..SchedulerConfig::default()
            },
        );
        let first = scheduler
            .submit(
                PathBuf::from("/first"),
                IndexOptions::default(),
                JobReason::Manual,
            )
            .expect("first job should be accepted");
        executor.started.notified().await;
        let second = scheduler
            .submit(
                PathBuf::from("/second"),
                IndexOptions::default(),
                JobReason::Manual,
            )
            .expect("second root should be queued");

        let snapshot = scheduler.snapshot();
        assert_eq!(snapshot.running, 1);
        assert_eq!(snapshot.queued, 1);
        executor.releases.add_permits(1);
        executor.started.notified().await;
        executor.releases.add_permits(1);
        assert_eq!(
            scheduler
                .wait(first.job.id)
                .await
                .expect("first job should finish")
                .job
                .state,
            JobState::Succeeded
        );
        assert_eq!(
            scheduler
                .wait(second.job.id)
                .await
                .expect("second job should finish")
                .job
                .state,
            JobState::Succeeded
        );
    }

    #[tokio::test]
    async fn queue_capacity_rejects_excess_jobs_without_unbounding_waiters() {
        let executor = Arc::new(RecordingExecutor {
            calls: Mutex::new(Vec::new()),
            started: Notify::new(),
            releases: tokio::sync::Semaphore::new(0),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 1,
                ..SchedulerConfig::default()
            },
        );
        let first = scheduler
            .submit(
                PathBuf::from("/first"),
                IndexOptions::default(),
                JobReason::Manual,
            )
            .expect("running job should be accepted");
        executor.started.notified().await;
        let second = scheduler
            .submit(
                PathBuf::from("/second"),
                IndexOptions::default(),
                JobReason::Manual,
            )
            .expect("one queued job should be accepted");
        assert!(matches!(
            scheduler.submit(
                PathBuf::from("/third"),
                IndexOptions::default(),
                JobReason::Manual,
            ),
            Err(SchedulerError::QueueFull)
        ));

        executor.releases.add_permits(1);
        executor.started.notified().await;
        executor.releases.add_permits(1);
        scheduler
            .wait(first.job.id)
            .await
            .expect("first should finish");
        scheduler
            .wait(second.job.id)
            .await
            .expect("second should finish");
    }

    struct CancellationAwareExecutor {
        started: Notify,
    }

    #[tokio::test]
    async fn request_cancellation_removes_a_queued_job_without_starting_the_executor() {
        let executor = Arc::new(CancellationAwareExecutor {
            started: Notify::new(),
        });
        let scheduler = IndexJobScheduler::new(
            executor.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 4,
                ..SchedulerConfig::default()
            },
        );
        let first_root = std::env::temp_dir().join("mcp-running");
        scheduler
            .submit(
                first_root.clone(),
                IndexOptions::default(),
                JobReason::Manual,
            )
            .expect("first job");
        executor.started.notified().await;
        let signal = tokio_util::sync::CancellationToken::new();
        let queued = scheduler
            .submit(
                std::env::temp_dir().join("mcp-queued"),
                IndexOptions {
                    signal: Some(signal.clone()),
                    ..Default::default()
                },
                JobReason::Manual,
            )
            .expect("queued job");
        signal.cancel();
        let completed = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            scheduler.wait(queued.job.id),
        )
        .await
        .expect("queued cancellation")
        .expect("completion");
        assert_eq!(completed.job.state, JobState::Cancelled);
        assert_eq!(scheduler.snapshot().running, 1);
        assert_eq!(scheduler.snapshot().queued, 0);
        scheduler.cancel_root(&first_root);
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn request_cancellation_stops_only_exclusive_jobs() {
        for reused in [false, true] {
            let executor = Arc::new(CancellationAwareExecutor {
                started: Notify::new(),
            });
            let scheduler = IndexJobScheduler::new(executor.clone(), SchedulerConfig::default());
            let root = std::env::temp_dir().join("mcp-cancellation");
            let signal = tokio_util::sync::CancellationToken::new();
            let submitted = scheduler
                .submit(
                    root.clone(),
                    IndexOptions {
                        signal: Some(signal.clone()),
                        ..Default::default()
                    },
                    JobReason::Manual,
                )
                .expect("submit");
            executor.started.notified().await;
            if reused {
                assert!(
                    scheduler
                        .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
                        .expect("reuse")
                        .reused
                );
            }
            signal.cancel();
            if reused {
                assert!(
                    tokio::time::timeout(
                        std::time::Duration::from_millis(30),
                        scheduler.wait(submitted.job.id)
                    )
                    .await
                    .is_err()
                );
                scheduler.cancel_root(&root);
            }
            let completed = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                scheduler.wait(submitted.job.id),
            )
            .await
            .expect("must stop")
            .expect("completion");
            assert_eq!(completed.job.state, JobState::Cancelled);
            scheduler.shutdown().await;
        }
    }

    #[async_trait]
    impl IndexExecutor for CancellationAwareExecutor {
        async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
            self.started.notify_one();
            options
                .signal
                .expect("scheduler should attach cancellation")
                .cancelled()
                .await;
            Err(EngineError::cancelled("indexing was cancelled"))
        }
    }

    struct ProgressExecutor;

    #[async_trait]
    impl IndexExecutor for ProgressExecutor {
        async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
            options
                .on_progress
                .expect("scheduler should attach progress")
                .report(zg_engine::api::index::progress::IndexProgress {
                    phase: zg_engine::api::index::progress::IndexProgressPhase::Indexing,
                    files_total: Some(10),
                    files_indexed: Some(4),
                    files_failed: Some(1),
                    detail: Some("embedding".to_owned()),
                    embedding: None,
                });
            Ok(IndexResult::default())
        }
    }

    struct SecretBearingErrorExecutor;

    #[async_trait]
    impl IndexExecutor for SecretBearingErrorExecutor {
        async fn index(&self, _options: IndexOptions) -> Result<IndexResult, EngineError> {
            Err(EngineError::internal(
                "authorization: Bearer super-secret api_key=also-secret token = third-secret",
            ))
        }
    }

    struct DownloadProgressExecutor {
        finish: Notify,
    }

    #[async_trait]
    impl IndexExecutor for DownloadProgressExecutor {
        async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
            use zg_engine::api::index::progress::{
                IndexEmbeddingProgress, IndexEmbeddingStage, IndexProgress, IndexProgressPhase,
            };
            let reporter = options.on_progress.expect("reporter");
            reporter.report(IndexProgress {
                phase: IndexProgressPhase::Indexing,
                files_total: Some(1),
                files_indexed: Some(0),
                files_failed: Some(0),
                detail: None,
                embedding: Some(IndexEmbeddingProgress {
                    stage: Some(IndexEmbeddingStage::Downloading),
                    downloaded_bytes: Some(128),
                    total_bytes: Some(256),
                    ..IndexEmbeddingProgress::default()
                }),
            });
            reporter.report(IndexProgress {
                phase: IndexProgressPhase::Indexing,
                files_total: Some(1),
                files_indexed: Some(0),
                files_failed: Some(0),
                detail: None,
                embedding: None,
            });
            self.finish.notified().await;
            Ok(IndexResult::default())
        }
    }

    #[tokio::test]
    async fn reused_job_streams_download_progress_before_completion() {
        use zg_engine::api::index::progress::IndexProgressReporter;
        let executor = Arc::new(DownloadProgressExecutor {
            finish: Notify::new(),
        });
        let scheduler = IndexJobScheduler::new(executor.clone(), SchedulerConfig::default());
        let root = std::env::temp_dir().join("progress-workspace");
        let original = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
            .expect("submit");
        let reused = scheduler
            .submit(root, IndexOptions::default(), JobReason::Manual)
            .expect("reuse");
        assert_eq!(original.job.id, reused.job.id);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let reporter = IndexProgressReporter::new(move |progress| {
            let _ = sender.send(progress);
        });
        let waiting = scheduler.clone();
        let task = tokio::spawn(async move {
            waiting
                .wait_with_progress(reused.job.id, Some(reporter))
                .await
        });
        let progress = tokio::time::timeout(std::time::Duration::from_secs(3), receiver.recv())
            .await
            .expect("live progress timeout")
            .expect("progress");
        assert_eq!(
            progress.embedding.expect("download").downloaded_bytes,
            Some(128)
        );
        assert!(!task.is_finished());
        executor.finish.notify_one();
        assert_eq!(
            task.await
                .expect("wait task")
                .expect("completion")
                .job
                .state,
            JobState::Succeeded
        );
    }

    #[test]
    fn persisted_error_redaction_matches_node_credential_forms() {
        let secret = "https://user:pass@example.test Basic basic-secret password='password secret' access-token=access-secret refresh_token=refresh-secret id token=id-secret secret=plain-secret sk-12345678";
        let redacted = redact_job_error_text(secret);

        for credential in [
            "user:pass",
            "basic-secret",
            "password secret",
            "access-secret",
            "refresh-secret",
            "id-secret",
            "plain-secret",
            "sk-12345678",
        ] {
            assert!(!redacted.contains(credential), "leaked {credential}");
        }
        assert_eq!(redacted.matches("[redacted]").count(), 8);
    }

    #[test]
    fn assigned_credentials_include_punctuation_until_whitespace_or_ampersand() {
        assert_eq!(
            redact_job_error_text(
                "password=abc,def;ghi status=401 api_key=jkl,mno;pqr&other=retained"
            ),
            "password=[redacted] status=401 api_key=[redacted]&other=retained"
        );
    }

    #[test]
    fn authorization_assignment_redacts_the_complete_line() {
        assert_eq!(
            redact_job_error_text("authorization: custom value with spaces\nvisible"),
            "authorization: [redacted]\nvisible"
        );
        assert_eq!(
            redact_job_error_text(r#"{"authorization": "Basic quoted secret", "safe": true}"#),
            r#"{"authorization": [redacted], "safe": true}"#
        );
    }

    #[tokio::test]
    async fn persisted_job_errors_redact_credentials() {
        let scheduler = IndexJobScheduler::new(
            Arc::new(SecretBearingErrorExecutor),
            SchedulerConfig::default(),
        );
        let submitted = scheduler
            .submit(
                PathBuf::from("/workspace"),
                IndexOptions::default(),
                JobReason::Manual,
            )
            .expect("job should be accepted");
        let completed = scheduler
            .wait(submitted.job.id)
            .await
            .expect("job should complete");
        let message = completed
            .job
            .error
            .expect("failed job should retain a safe error")
            .report
            .message;

        assert!(!message.contains("super-secret"));
        assert!(!message.contains("also-secret"));
        assert!(!message.contains("third-secret"));
        assert!(message.contains("[redacted]"));
    }

    #[tokio::test]
    async fn latest_progress_is_available_from_the_root_job_snapshot() {
        let scheduler =
            IndexJobScheduler::new(Arc::new(ProgressExecutor), SchedulerConfig::default());
        let root = PathBuf::from("/workspace");
        let submitted = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
            .expect("job should be accepted");
        scheduler
            .wait(submitted.job.id)
            .await
            .expect("job should complete");

        let progress = scheduler
            .get_by_root(&root)
            .and_then(|job| job.progress)
            .expect("progress should be retained");
        assert_eq!(progress.files_total, Some(10));
        assert_eq!(progress.files_indexed, Some(4));
        assert_eq!(progress.files_failed, Some(1));
    }

    #[tokio::test]
    async fn cancel_root_reaches_the_running_engine_and_shutdown_rejects_new_work() {
        let executor = Arc::new(CancellationAwareExecutor {
            started: Notify::new(),
        });
        let scheduler = IndexJobScheduler::new(executor.clone(), SchedulerConfig::default());
        let root = PathBuf::from("/workspace");
        let submitted = scheduler
            .submit(root.clone(), IndexOptions::default(), JobReason::Manual)
            .expect("job should be accepted");
        executor.started.notified().await;

        assert!(scheduler.cancel_root(&root));
        let completed = scheduler
            .wait(submitted.job.id)
            .await
            .expect("cancelled job should remain queryable");
        assert_eq!(completed.job.state, JobState::Cancelled);
        scheduler.shutdown().await;
        assert!(
            scheduler
                .submit(root, IndexOptions::default(), JobReason::Manual)
                .is_err()
        );
    }
}
