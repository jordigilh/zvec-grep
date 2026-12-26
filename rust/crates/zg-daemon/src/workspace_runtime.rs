//! Resident workspace runtimes and native watcher orchestration.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use thiserror::Error;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use zg_engine::{
    EngineError, ErrorSite, ZvecGrep,
    api::{
        context::{ContextOptions, ContextResult, options::RefreshPolicy},
        index::{
            IndexOptions, IndexResult,
            options::{ScanRulesUpdate, WorkspaceChange as IndexChange, WorkspaceDeltaProbe},
        },
        info::{
            InfoOptions, InfoResult,
            result::{IndexStatus, IndexStatusSnapshot},
        },
    },
};
use zg_host_native::{
    AllowAllPaths, HostError, HostErrorSite, RootSpec, TaskControl, WatchRequest, WorkspaceChange,
    WorkspaceWatchSessionPort, WorkspaceWatcherFactoryPort,
};

use crate::job_scheduler::{
    IndexExecutor, IndexJobCompletion, IndexJobScheduler, IndexJobSnapshot, JobReason, JobState,
    SchedulerConfig, SchedulerError, SchedulerSnapshot,
};
mod lifecycle;
use lifecycle::{RuntimeActivity, RuntimeLifecycle};
use zg_transport_mcp::{
    IndexOperationError, IndexOperationProvider, IndexOperationResult, IndexOperationState,
    IndexRuntimeSnapshot,
};

mod freshness;
use freshness::{CapturedDrain, DirtySet, Freshness};

#[derive(Clone)]
pub(crate) struct WorkspaceRuntimeManager {
    inner: Arc<RuntimeManagerInner>,
}

struct RuntimeManagerInner {
    executor: Arc<dyn IndexExecutor>,
    scheduler: IndexJobScheduler,
    watcher_factory: Arc<dyn WorkspaceWatcherFactoryPort>,
    runtimes: Mutex<HashMap<PathBuf, Arc<WorkspaceRuntime>>>,
    shutdown: CancellationToken,
    closed: AtomicBool,
    idle_ttl: Option<std::time::Duration>,
    maintenance: Mutex<Option<JoinHandle<()>>>,
}

struct WorkspaceRuntime {
    lifecycle: Mutex<RuntimeLifecycle>,
    canonical_root: PathBuf,
    index_template: Mutex<IndexOptions>,
    pending_watcher_configuration: Mutex<Option<(uuid::Uuid, IndexOptions)>>,
    index_status: Mutex<CachedIndexStatus>,
    watcher: tokio::sync::Mutex<Option<WatcherHandle>>,
    watcher_active: AtomicBool,
    dirty_revision: AtomicU64,
    indexed_revision: AtomicU64,
    /// Watcher batches that marked the workspace dirty, with a summary in the
    /// logs — the observability the #157 incident lacked.
    watcher_batches: AtomicU64,
    /// The watcher's dirty set (issue #168): the paths marked dirty since the
    /// last draining job, drained into would-be-full index submits so
    /// per-job cost is O(edits) with a bounded periodic full scan.
    dirty_changes: Mutex<DirtySet>,
    /// One seed may record at a time (issue #171): concurrent repair paths
    /// probing the same cold root must not both push their delta into the
    /// set, or a mid-size delta double-counts toward the cap and silently
    /// degrades to a full scan. Contention skips the second seed; the
    /// first caller's entries carry the delta.
    seeding: AtomicBool,
    freshness: Mutex<Freshness>,
    refresh: tokio::sync::Mutex<()>,
}

/// The epoch prevents a scan started before a mutation from restoring an invalidated snapshot.
#[derive(Default)]
struct CachedIndexStatus {
    epoch: u64,
    snapshot: Option<IndexStatusSnapshot>,
    /// Running jobs may use these counts after the public status is invalidated.
    completion_baseline: Option<IndexStatusSnapshot>,
    job: Option<(uuid::Uuid, JobState)>,
}

impl CachedIndexStatus {
    fn invalidate(&mut self) -> u64 {
        self.epoch = self.epoch.wrapping_add(1);
        if let Some(snapshot) = self.snapshot.take() {
            self.completion_baseline = Some(snapshot);
        }
        self.epoch
    }

    fn record(
        &mut self,
        epoch: u64,
        info: &InfoResult,
        job: Option<(uuid::Uuid, JobState)>,
    ) -> bool {
        if self.epoch != epoch {
            return false;
        }
        self.job = job;
        let snapshot = IndexStatusSnapshot {
            status: info.index_status(),
            stats: info.status.clone(),
            checked_epoch_ms: u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            )
            .unwrap_or(u64::MAX),
        };
        self.completion_baseline = Some(snapshot.clone());
        self.snapshot = Some(snapshot);
        true
    }
}

impl WorkspaceRuntime {
    fn invalidate_status(&self) {
        lock(&self.index_status).invalidate();
    }
}

struct WatcherHandle {
    configured_job: Option<uuid::Uuid>,
    barrier: mpsc::Sender<oneshot::Sender<()>>,
    cancellation: CancellationToken,
    session: Arc<dyn WorkspaceWatchSessionPort>,
    task: JoinHandle<()>,
}

#[derive(Clone, Debug)]
pub(crate) struct RuntimeIndexSubmission {
    pub job: IndexJobSnapshot,
    pub reused: bool,
    pub result: Option<IndexResult>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct RuntimeManagerSnapshot {
    pub active_runtimes: usize,
    pub jobs: SchedulerSnapshot,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct WorkspaceRuntimeSnapshot {
    pub watcher_active: bool,
    pub dirty_revision: u64,
    pub indexed_revision: u64,
    /// Watcher batches that marked the workspace dirty since runtime creation.
    pub watcher_batches: u64,
}

#[derive(Debug, Error)]
pub(crate) enum WorkspaceRuntimeError {
    #[error(transparent)]
    Scheduler(#[from] SchedulerError),
    #[error("workspace watcher failed: {0}")]
    Watcher(#[from] HostError),
    #[error(transparent)]
    Engine(#[from] EngineError),
}

impl WorkspaceRuntimeError {
    pub(crate) fn into_engine_error(self) -> EngineError {
        match self {
            Self::Scheduler(SchedulerError::Closed) => {
                EngineError::resource_closed("daemon index scheduler has been closed")
            }
            Self::Scheduler(SchedulerError::QueueFull) => {
                EngineError::resource_busy("daemon index queue is full")
            }
            Self::Scheduler(SchedulerError::UnknownJob(id)) => {
                EngineError::internal(format!("daemon index job {id} disappeared"))
            }
            Self::Watcher(error) => map_host_error(error),
            Self::Engine(error) => error,
        }
    }
}

struct ZvecGrepIndexExecutor {
    engine: Arc<ZvecGrep>,
}

#[async_trait::async_trait]
impl IndexExecutor for ZvecGrepIndexExecutor {
    async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let signal = options.signal.clone().unwrap_or_default();
        loop {
            let result = self.engine.index(options.clone()).await;
            if !result
                .as_ref()
                .is_err_and(|error| error.code() == EngineError::RESOURCE_BUSY)
                || tokio::time::Instant::now() >= deadline
            {
                return result;
            }
            // Resident reads may briefly own the lock. Retry only lock contention,
            // retaining cancellation and the original one-operation request.
            tokio::select! {
                () = signal.cancelled() => return Err(EngineError::cancelled("index request was cancelled")),
                () = tokio::time::sleep_until((tokio::time::Instant::now()
                    + std::time::Duration::from_millis(50)).min(deadline)) => {}
            }
        }
    }

    async fn probe_freshness(
        &self,
        root: &Path,
        signal: Option<CancellationToken>,
        lock_timeout_ms: Option<u64>,
    ) -> Result<Option<WorkspaceDeltaProbe>, EngineError> {
        // Rebuild-required manifests surface as the engine's hard error
        // here, preserving the info probe's ensure_compatible semantics.
        let probe = self
            .engine
            .probe_workspace_delta(Some(root), signal, lock_timeout_ms)
            .await?;
        Ok(Some(probe))
    }

    async fn drop_index(&self, options: InfoOptions) -> Result<bool, EngineError> {
        self.engine.drop_index(options).await
    }
}

struct EngineWatcherFactory {
    engine: Arc<ZvecGrep>,
}

#[async_trait::async_trait]
impl WorkspaceWatcherFactoryPort for EngineWatcherFactory {
    async fn watch(
        &self,
        request: &WatchRequest,
        control: &TaskControl,
    ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
        self.engine
            .watch_workspace(&request.root.path, control)
            .await
            .map_err(|error| HostError::storage_failure("engine-file-selection", error.to_string()))
    }
}

impl WorkspaceRuntimeManager {
    #[cfg(test)]
    pub(crate) fn native(engine: Arc<ZvecGrep>) -> Self {
        Self::native_with_idle_ttl(engine, Some(Self::DEFAULT_IDLE_TTL))
    }

    pub(crate) fn native_with_idle_ttl(
        engine: Arc<ZvecGrep>,
        idle_ttl: Option<std::time::Duration>,
    ) -> Self {
        Self::new_with_idle_ttl(
            Arc::new(ZvecGrepIndexExecutor {
                engine: Arc::clone(&engine),
            }),
            Arc::new(EngineWatcherFactory { engine }),
            SchedulerConfig::production(),
            idle_ttl,
        )
    }

    #[cfg(test)]
    pub(crate) fn new(
        executor: Arc<dyn IndexExecutor>,
        watcher_factory: Arc<dyn WorkspaceWatcherFactoryPort>,
        scheduler_config: SchedulerConfig,
    ) -> Self {
        Self::new_with_idle_ttl(
            executor,
            watcher_factory,
            scheduler_config,
            Some(Self::DEFAULT_IDLE_TTL),
        )
    }

    pub(crate) fn new_with_idle_ttl(
        executor: Arc<dyn IndexExecutor>,
        watcher_factory: Arc<dyn WorkspaceWatcherFactoryPort>,
        scheduler_config: SchedulerConfig,
        idle_ttl: Option<std::time::Duration>,
    ) -> Self {
        Self {
            inner: Arc::new(RuntimeManagerInner {
                scheduler: IndexJobScheduler::new(Arc::clone(&executor), scheduler_config),
                executor,
                watcher_factory,
                runtimes: Mutex::new(HashMap::new()),
                shutdown: CancellationToken::new(),
                closed: AtomicBool::new(false),
                idle_ttl,
                maintenance: Mutex::new(None),
            }),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "strict admission, dirty-set drain, and wait reconciliation stay linear"
    )]
    pub(crate) async fn submit_index(
        &self,
        mut options: IndexOptions,
        wait: bool,
    ) -> Result<RuntimeIndexSubmission, WorkspaceRuntimeError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(WorkspaceRuntimeError::Scheduler(SchedulerError::Closed));
        }
        let reporter = options.on_progress.take();
        if options
            .signal
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(WorkspaceRuntimeError::Engine(EngineError::cancelled(
                "index request was cancelled",
            )));
        }
        if !wait {
            // A submitted background job outlives the request that created it.
            options.signal = None;
        }
        let canonical_root = canonical_root(options.root.as_deref())?;
        options.root = Some(canonical_root.clone());
        let runtime = self.runtime(canonical_root.clone(), &options)?;
        let reconfigure = options.reset_paths || options.scan != ScanRulesUpdate::default();
        let template = index_template(&options);
        // An implicit refresh with no explicit scope on a watched, debt-free
        // root drains the watcher's dirty set instead of rescanning the tree
        // (issue #168): per-job cost O(edits), with the bounded periodic full
        // scan still owed by the dirty-set accounting. A request that keeps
        // the runtime's index template unchanged (no rule, rebuild, or
        // selection change) also keeps the reconciliation state intact: the
        // job either covers the watcher-accounted delta (narrow) or scans
        // the whole tree (full), both strictly stronger than the probe it
        // replaces. Explicit-change, rebuild, and selection requests keep
        // today's full-scan semantics and reconciliation debt.
        let implicit = is_implicit_index(&options);
        let template_matches =
            *lock(&runtime.index_template) == template && !carries_embedding_override(&options);
        // Cold-start seed (issue #171); see `seed_cold_start_delta`. The
        // seed is opportunistic: it never waits on the workspace lock, so
        // the caller's lock budget belongs solely to the job's admission.
        if implicit && template_matches {
            self.seed_cold_start_delta(&runtime, &canonical_root, options.signal.clone())
                .await;
        }
        let captured = (implicit && template_matches)
            .then(|| runtime.plan_implicit_drain(&mut options))
            .flatten();
        // A drained scope always reaches a job (merge, followup, or new arm)
        // and claims the CAPTURED drain revision — never the later live
        // load: a batch received after the drain keeps a higher revision
        // for its entries and no job of this submit. A non-drained scope
        // claims the submit-time revision only when the scheduler carried
        // it; a dropped scope must not advance indexed_revision at all
        // (issue #168, rounds 3-4).
        let drained_revision = captured.as_ref().map(|captured| captured.revision);
        if !(implicit && template_matches) {
            runtime.require_reconciliation();
        }
        let target_revision = runtime.dirty_revision.load(Ordering::Acquire);
        // A failed submit must not lose the drained delta (issue #168): the
        // queue rejection already armed the repair debt; the restored
        // entries let the next flush or submit carry them again. The same
        // clone restores the scope if the scheduler drops it into a job
        // that cannot carry it (carried=false).
        let drained_changes = captured.is_some().then(|| options.changes.clone());
        let submitted = match runtime.submit_tracked(
            &self.inner.scheduler,
            options,
            JobReason::Manual,
            false,
            captured,
        ) {
            Ok(submitted) => submitted,
            Err(error) => {
                if let Some(changes) = drained_changes
                    && !changes.is_empty()
                {
                    runtime.restore_dirty(changes);
                }
                return Err(error.into());
            }
        };
        let scope_carried = submitted.carried || !submitted.reused;
        let claimed_revision = match drained_revision {
            // A drained scope that reached no job must not advance
            // indexed_revision: put its entries back so the next flush
            // retries them (issue #168, OCR round 3).
            Some(revision) if scope_carried => Some(revision),
            Some(_) => {
                if let Some(changes) = drained_changes
                    && !changes.is_empty()
                {
                    runtime.restore_dirty(changes);
                }
                None
            }
            None => scope_carried.then_some(target_revision),
        };
        {
            let manager = self.clone();
            let job_id = submitted.job.id;
            let template = template.clone();
            let activity = runtime.continuation();
            tokio::spawn(async move {
                let Ok(completed) = manager.inner.scheduler.wait(job_id).await else {
                    activity.forget_job_proof(job_id);
                    return;
                };
                activity.complete_job(&completed);
                if completed.job.state == JobState::Succeeded {
                    let _ = manager
                        .on_index_succeeded(
                            Arc::clone(&activity),
                            completed.job,
                            claimed_revision,
                            template,
                            reconfigure,
                        )
                        .await;
                }
            });
        }
        if !wait {
            return Ok(RuntimeIndexSubmission {
                job: submitted.job,
                reused: submitted.reused,
                result: None,
            });
        }

        let completed = self
            .inner
            .scheduler
            .wait_with_progress(submitted.job.id, reporter)
            .await?;
        runtime.complete_job(&completed);
        if completed.job.state == JobState::Succeeded
            && let Err(error) = self
                .on_index_succeeded(
                    Arc::clone(&runtime),
                    completed.job.clone(),
                    claimed_revision,
                    template,
                    reconfigure,
                )
                .await
        {
            warn!(%error, root = %completed.job.canonical_root.display(), "index succeeded but watcher activation failed");
        }
        if completed.job.state == JobState::Succeeded {
            // Policy installation acknowledges its reconciliation before returning.
            // A caller waiting for indexing must not race that followup writer.
            self.inner
                .scheduler
                .wait_for_root_idle(&runtime.canonical_root)
                .await;
            if let Err(error) = self.ensure_watching(Arc::clone(&runtime)).await {
                warn!(%error, "index completed with pending watcher configuration");
            }
            self.inner
                .scheduler
                .wait_for_root_idle(&runtime.canonical_root)
                .await;
        }
        Ok(submission(completed, submitted.reused))
    }

    /// Cold-start seed for an implicit index request (issue #171): a fresh
    /// runtime's empty dirty set would turn the gateway's dominant implicit
    /// request into an O(repo) re-baseline; the manifest delta seeds the set
    /// so the request pays O(edits) through the #169 drain. Best effort by
    /// contract: every failure (probe, watcher, barrier) degrades to today's
    /// full-scan submit. A watcher is only started once the first probe
    /// proves the root seedable — a failed first index must not leave a
    /// watcher behind — and the second probe, after activation, keeps the
    /// delta exact: a change landing between the first scan and watcher
    /// activation is captured by the second, never lost.
    async fn seed_cold_start_delta(
        &self,
        runtime: &Arc<WorkspaceRuntime>,
        canonical_root: &Path,
        signal: Option<CancellationToken>,
    ) {
        // The gate and its epoch are captured atomically (issue #171): a
        // debt bump between gate and probe must reject the seed, never be
        // absorbed by it. An overflowed set reports empty entries but owes
        // a full scan — never a seed.
        let (probe_required, _) = runtime.freshness_gate();
        let peek = runtime.peek_dirty();
        if !probe_required
            || !peek.changes.is_empty()
            || peek.full_scan_owed()
            // A job already active on this root makes seeding pointless: the
            // probe would degrade against the job's own write lock, and the
            // job's completion re-arms the debt anyway.
            || self.inner.scheduler.has_active_root(&runtime.canonical_root)
        {
            return;
        }
        let seedable = match self
            .inner
            .executor
            .probe_freshness(canonical_root, signal.clone(), Some(0))
            .await
        {
            // Both seed probes are non-blocking admission checks (issue
            // #171): the seed is opportunistic, a busy workspace lock skips
            // it — the caller's job reconciles — and the caller's lock
            // budget belongs solely to the job's admission, never to the
            // seed.
            Ok(Some(WorkspaceDeltaProbe::Stale { changes, root })) => {
                // A parent-resolved delta must never seed into a
                // child-rooted job (issue #171): only a delta for the
                // requested root itself is seedable.
                root == canonical_root && !changes.is_empty()
            }
            Ok(_) => false,
            Err(error) => {
                if error.code() == EngineError::RESOURCE_BUSY {
                    debug!(
                        root = %runtime.canonical_root.display(),
                        "cold-start seed skipped a busy workspace lock"
                    );
                } else {
                    warn!(
                        %error,
                        root = %runtime.canonical_root.display(),
                        "cold-start seed probe failed; falling back to a full scan"
                    );
                }
                false
            }
        };
        if !seedable {
            return;
        }
        if let Err(error) = self.ensure_watching(Arc::clone(runtime)).await {
            warn!(
                %error,
                root = %runtime.canonical_root.display(),
                "cold-start seed watcher activation failed; falling back to a full scan"
            );
            return;
        }
        if let Err(error) = self.flush_watcher(runtime).await {
            warn!(
                %error,
                root = %runtime.canonical_root.display(),
                "cold-start seed barrier flush failed; falling back to a full scan"
            );
            return;
        }
        // The seed covers exactly the second probe's post-barrier scan, so
        // the epoch is captured here — after watcher activation, which
        // legitimately arms fresh-watcher debt (configure_watcher), not
        // before the first probe (issue #171).
        let (_, expected_epoch) = runtime.freshness_gate();
        match self
            .inner
            .executor
            .probe_freshness(canonical_root, signal, Some(0))
            .await
        {
            Ok(Some(WorkspaceDeltaProbe::Stale { changes, root }))
                if root == canonical_root
                    && seed_admissible(
                        runtime.watcher_active.load(Ordering::Acquire),
                        &changes,
                    ) =>
            {
                // The active-job guard sits immediately before the seed:
                // the awaits above (activation, barrier, re-probe) are
                // seconds-wide windows in which a watch flush could submit
                // a job, and a seed landing beside it would look covered at
                // the next strict join (issue #171).
                if !self
                    .inner
                    .scheduler
                    .has_active_root(&runtime.canonical_root)
                    && runtime.seed_manifest_delta(&changes, expected_epoch)
                {
                    debug!(
                        root = %runtime.canonical_root.display(),
                        changes = changes.len(),
                        "implicit index seeded the cold-start manifest delta"
                    );
                }
            }
            Ok(_) => {}
            Err(error) => {
                if error.code() == EngineError::RESOURCE_BUSY {
                    debug!(
                        root = %runtime.canonical_root.display(),
                        "cold-start seed skipped a busy workspace lock"
                    );
                } else {
                    warn!(
                        %error,
                        root = %runtime.canonical_root.display(),
                        "cold-start seed re-probe failed; falling back to a full scan"
                    );
                }
            }
        }
    }

    /// Returns whether refresh work was scheduled or is already in flight.
    #[expect(
        clippy::too_many_lines,
        reason = "strict admission, proof, and bounded writer coordination stay linear"
    )]
    async fn refresh_index(
        &self,
        mut options: IndexOptions,
        wait: bool,
    ) -> Result<bool, EngineError> {
        let root = canonical_root(options.root.as_deref())
            .map_err(WorkspaceRuntimeError::into_engine_error)?;
        let runtime = self.runtime(root.clone(), &options)?;
        let reporter = options.on_progress.take();
        if !wait {
            // A submitted background job outlives the request that created it.
            options.signal = None;
        }
        let mut scheduled = false;
        loop {
            let _refresh = if wait {
                runtime.refresh.lock().await
            } else {
                let Ok(refresh) = runtime.refresh.try_lock() else {
                    return Ok(true);
                };
                refresh
            };
            let busy = self
                .job_for_root(&root)
                .is_some_and(|job| matches!(job.state, JobState::Queued | JobState::Running));
            if !wait && busy {
                return Ok(true);
            }
            self.ensure_watching(Arc::clone(&runtime))
                .await
                .map_err(WorkspaceRuntimeError::into_engine_error)?;
            self.flush_watcher(&runtime).await?;
            if !wait
                && self
                    .job_for_root(&root)
                    .is_some_and(|job| matches!(job.state, JobState::Queued | JobState::Running))
            {
                return Ok(true);
            }
            // Apply proofs ourselves as well: completion callbacks can be scheduled
            // after scheduler waiters, and must not cause a duplicate reconciliation.
            if !runtime.settle_completed_jobs(&self.inner.scheduler)
                || self.inner.scheduler.has_active_root(&root)
            {
                if !wait {
                    return Ok(true);
                }
                // The refresh mutex serializes strict callers. Wait for the
                // generation that was already active when this caller acquired
                // the coordinator, then return. Changes delivered while that
                // generation is running belong to the next watcher refresh;
                // they must not make this request chase an unbounded successor
                // chain.
                let Some(active) = self.job_for_root(&root) else {
                    tokio::task::yield_now().await;
                    continue;
                };
                // A strict caller joining its own root's active job must not
                // inherit that job's background priority: promote a queued
                // job so it takes the next free slot, and fail fast if even
                // priority cannot start it within the budget (both running
                // slots held by long jobs). A running job keeps the pinned
                // wait-behind-running semantics.
                // The active snapshot may be stale by one interleaving: a
                // job that started Running between the snapshot and
                // promote_strict makes the gate skip the start wait (safe:
                // running jobs keep the pinned wait-behind-running
                // semantics), and one that finished makes wait_until_running
                // resolve immediately. Both degrade to correct behavior, so
                // the stale read is deliberate.
                if self.inner.scheduler.promote_strict(active.id)
                    && active.state == JobState::Queued
                {
                    let start_budget = self.inner.scheduler.strict_start_budget().min(
                        std::time::Duration::from_millis(options.lock_timeout_ms.unwrap_or(30_000)),
                    );
                    if !self
                        .inner
                        .scheduler
                        .wait_until_running(active.id, start_budget)
                        .await
                    {
                        let snapshot = self.inner.scheduler.snapshot();
                        warn!(
                            root = %runtime.canonical_root.display(),
                            job = %active.id,
                            queued = snapshot.queued,
                            running = snapshot.running,
                            projected_wait_ms = self.inner.scheduler.drain_hint()
                                .map(|hint| u64::try_from(hint.as_millis()).unwrap_or(u64::MAX)),
                            "strict search joined a queued job that could not start within its budget; failing fast"
                        );
                        return Err(EngineError::resource_busy(
                            "timed out waiting for search refresh admission",
                        ));
                    }
                }
                let captured_generation = runtime.job_has_full_reconciliation_proof(active.id)
                    || (active.reason == JobReason::Watch
                        && !runtime.needs_reconciliation_probe()
                        // A Watch job submitted before the last seed cannot
                        // cover the seeded delta — joining it would serve
                        // stale results (issue #171).
                        && runtime.job_covers_last_seed(active.id));
                let completed = self
                    .inner
                    .scheduler
                    .wait_with_progress(active.id, reporter.clone())
                    .await
                    .map_err(|error| WorkspaceRuntimeError::from(error).into_engine_error())?;
                runtime.complete_job(&completed);
                ensure_refresh_succeeded(&completed.job)?;
                if completed
                    .result
                    .as_ref()
                    .is_none_or(|result| result.files_failed != 0)
                {
                    return Err(EngineError::storage_failure(
                        "index refresh left failed files",
                    ));
                }
                if captured_generation {
                    return Ok(scheduled);
                }
                if let Some(proven) = self
                    .prove_clean_reconciliation(
                        &root,
                        &runtime,
                        options.signal.clone(),
                        options.lock_timeout_ms,
                    )
                    .await?
                    && proven
                {
                    return Ok(scheduled);
                }
                if runtime.is_reconciled() {
                    return Ok(scheduled);
                }
                continue;
            }
            // A watched, debt-free root whose dirty set explains the staleness
            // skips the O(repo) probe and the full rescan (issue #168): the
            // narrow job drains the set at a captured revision. The request
            // must keep the runtime's index template — a foreign template
            // cannot reconcile the corpus with a narrow delta. The gate is
            // blind to scan/rebuild/reset differences by construction:
            // `index_template` normalizes both sides, and `submit_tracked`
            // recomputes `full` from the RAW options, so such a request
            // still runs as a full job with no covered epoch. Every other
            // shape keeps today's probe-then-Rescan flow. The set is only
            // PEEKED here: a probe-then-Rescan flow (or an aborted caller)
            // never removes entries, so nothing can be lost before a narrow
            // job actually takes them (issue #168, CodeRabbit round 1).
            let peek = runtime.peek_dirty();
            let mut narrow = *lock(&runtime.index_template) == index_template(&options)
                && !carries_embedding_override(&options)
                && peek.narrow_eligible();
            let mut drained_changes = None;
            let mut captured: Option<CapturedDrain> = None;
            if narrow {
                let drain = runtime.drain_dirty();
                if drain.changes.is_empty() {
                    // A racing submit drained the set between peek and
                    // drain: that job carries the entries, so fall back to
                    // the probe path instead of submitting an empty scope
                    // that submit_tracked would treat as a full scan
                    // (CodeRabbit round 2).
                    narrow = false;
                } else {
                    captured = Some(drain.captured(true));
                    drained_changes = Some(drain.changes.clone());
                    runtime.invalidate_status();
                    options.changes = drain.changes;
                    debug!(
                        root = %runtime.canonical_root.display(),
                        changes = options.changes.len(),
                        "strict refresh submits the watcher dirty set"
                    );
                }
            }
            if !narrow {
                // Cold-start seed (issue #171): with repair debt outstanding,
                // one probe either reconciles the root (Ready) or seeds the
                // manifest delta into the dirty set so the loop re-enters the
                // narrow gate instead of re-baselining the whole tree. The
                // seed gate (probe debt) guarantees every cycle either
                // submits a job or returns — a spent gate keeps today's
                // probe-then-Rescan flow.
                // The gate and its epoch are captured atomically (issue
                // #171): a debt bump between gate and probe must reject the
                // seed, never be absorbed by it.
                let (probe_required, expected_epoch) = runtime.freshness_gate();
                if probe_required {
                    let probe = self
                        .inner
                        .executor
                        .probe_freshness(&root, options.signal.clone(), options.lock_timeout_ms)
                        .await?;
                    // The seed mutates state, so it runs in the arm body —
                    // never in a match guard, where a false guard would
                    // leave the mutation without the arm's continuation
                    // (issue #171).
                    let mut seeded = false;
                    match probe {
                        Some(WorkspaceDeltaProbe::Stale {
                            changes,
                            root: resolved,
                        }) => {
                            // A parent-resolved delta must never seed into a
                            // child-rooted job (issue #171), and neither
                            // must a seed land while a job is already
                            // active on the root: a queued pre-seed Watch
                            // job would look like it covers the seeded
                            // revision at the next strict join, serving
                            // stale results. Overflow need not be checked
                            // here: the seed rejects it atomically under
                            // its own lock hold.
                            if resolved == root
                                && !self.inner.scheduler.has_active_root(&root)
                                && seed_admissible(
                                    runtime.watcher_active.load(Ordering::Acquire),
                                    &changes,
                                )
                                && runtime.seed_manifest_delta(&changes, expected_epoch)
                            {
                                debug!(
                                    root = %runtime.canonical_root.display(),
                                    changes = changes.len(),
                                    "strict refresh seeded the cold-start manifest delta"
                                );
                                seeded = true;
                            } else if runtime.peek_dirty().changes.is_empty() {
                                // Only re-arm the debt when nothing was
                                // recorded: a concurrent seed holding the
                                // recorder slot skipped this caller, and
                                // its entries will drain through the next
                                // narrow gate (issue #171).
                                runtime.require_reconciliation();
                            }
                        }
                        Some(WorkspaceDeltaProbe::Ready) => {
                            // Today's clean-probe flow, without a second
                            // scan: the status scan and the watcher barrier
                            // form one proof — but only if no debt landed
                            // after the scan started (issue #171): a watcher
                            // restart in that window bumps the epoch and
                            // its unwatched-interval edits are invisible to
                            // this scan. The epoch is verified inside the
                            // completion, under the same lock that clears
                            // the debt, so a bump racing this call can
                            // never be cleared.
                            self.flush_watcher(&runtime).await?;
                            let observed_revision = runtime.dirty_revision.load(Ordering::Acquire);
                            if runtime
                                .complete_reconciliation_probe(observed_revision, expected_epoch)
                                && runtime.is_reconciled()
                            {
                                return Ok(scheduled);
                            }
                        }
                        Some(WorkspaceDeltaProbe::NotSeedable) => {
                            // A resident watcher can miss an external
                            // notification; never let the in-memory revision
                            // proof turn a persisted stale status into a
                            // false clean result.
                            runtime.require_reconciliation();
                        }
                        None => {}
                    }
                    if seeded {
                        continue;
                    }
                } else {
                    let proven = self
                        .prove_clean_reconciliation(
                            &root,
                            &runtime,
                            options.signal.clone(),
                            options.lock_timeout_ms,
                        )
                        .await?;
                    if proven.is_some_and(|proven| proven) {
                        return Ok(scheduled);
                    }
                }
                // A watcher event raced the read-only probe. Reconcile the
                // captured disk state once instead of retrying the probe in a
                // tight loop while the workspace is changing.
                if runtime.is_reconciled() {
                    return Ok(scheduled);
                }
                runtime.invalidate_status();
                options.changes = vec![IndexChange::Rescan];
                captured = Some(CapturedDrain {
                    revision: peek.revision,
                    covered_epoch: None,
                });
            }
            let captured = captured.expect("either branch captures the drain revision");
            // A waiting strict search outranks queued background reindexing
            // across roots: its job takes the next free running slot.
            let submitted = match runtime.submit_tracked(
                &self.inner.scheduler,
                options.clone(),
                JobReason::Watch,
                wait,
                Some(captured),
            ) {
                Ok(submitted) => submitted,
                Err(error) => {
                    if let Some(changes) = drained_changes.take()
                        && !changes.is_empty()
                    {
                        runtime.restore_dirty(changes);
                    }
                    return Err(WorkspaceRuntimeError::from(error).into_engine_error());
                }
            };
            // Defense-in-depth: a scheduler arm that drops the scope without
            // carrying it (carried=false) must give the entries back — the
            // loop below re-probes and the next flush retries them instead
            // of losing the delta (issue #168).
            if submitted.reused
                && !submitted.carried
                && let Some(changes) = drained_changes.take()
                && !changes.is_empty()
            {
                runtime.restore_dirty(changes);
            }
            let captured_generation = runtime.job_has_full_reconciliation_proof(submitted.job.id)
                || (submitted.job.reason == JobReason::Watch
                    && !runtime.needs_reconciliation_probe()
                    // A concurrent caller's seed can land after this job
                    // was submitted; its delta is not in this job's scope,
                    // so the proof must cover the seed's revision
                    // (issue #171).
                    && runtime.job_covers_last_seed(submitted.job.id));
            scheduled = true;
            {
                let manager = self.clone();
                let runtime = runtime.continuation();
                let job_id = submitted.job.id;
                tokio::spawn(async move {
                    let Ok(completed) = manager.inner.scheduler.wait(job_id).await else {
                        runtime.forget_job_proof(job_id);
                        return;
                    };
                    runtime.complete_job(&completed);
                    if completed.job.state == JobState::Succeeded
                        && let Err(error) = manager.ensure_watching(Arc::clone(&runtime)).await
                    {
                        warn!(%error, "search refresh watcher activation failed");
                    }
                });
            }
            if !wait {
                return Ok(true);
            }
            // Load-aware fail-fast: a strict refresh job outranks every
            // queued background job, so it only stays queued while both
            // running slots are occupied. Rather than burning the caller's
            // whole admission budget behind those jobs, fail fast with the
            // same bounded error once the start budget elapses. The queued
            // job keeps its strict priority and completes as background
            // repair behind the continuation spawned above.
            let start_budget =
                self.inner
                    .scheduler
                    .strict_start_budget()
                    .min(std::time::Duration::from_millis(
                        options.lock_timeout_ms.unwrap_or(30_000),
                    ));
            if !self
                .inner
                .scheduler
                .wait_until_running(submitted.job.id, start_budget)
                .await
            {
                let snapshot = self.inner.scheduler.snapshot();
                warn!(
                    root = %runtime.canonical_root.display(),
                    queued = snapshot.queued,
                    running = snapshot.running,
                    projected_wait_ms = self.inner.scheduler.drain_hint()
                        .map(|hint| u64::try_from(hint.as_millis()).unwrap_or(u64::MAX)),
                    "strict search refresh could not start within its budget; failing fast"
                );
                return Err(EngineError::resource_busy(
                    "timed out waiting for search refresh admission",
                ));
            }
            let completed = self
                .inner
                .scheduler
                .wait_with_progress(submitted.job.id, reporter.clone())
                .await
                .map_err(|error| WorkspaceRuntimeError::from(error).into_engine_error())?;
            runtime.complete_job(&completed);
            ensure_refresh_succeeded(&completed.job)?;
            if completed
                .result
                .as_ref()
                .is_none_or(|result| result.files_failed != 0)
            {
                return Err(EngineError::storage_failure(
                    "index refresh left failed files",
                ));
            }
            // This request is fresh for the captured generation. Events that
            // arrived while the job ran are intentionally left to the watcher
            // successor and the next serialized strict caller.
            if captured_generation {
                return Ok(scheduled);
            }
        }
    }

    /// Runs the synchronous search refresh, tolerating a backend-identity
    /// mismatch when the waiting request never embeds query vectors. This
    /// mirrors the engine's automatic-refresh tolerance: FTS-only retrieval
    /// can serve the stored full-text results of a generation recorded by a
    /// foreign runtime, while vector requests keep the hard refusal because
    /// they cannot mix embeddings across runtimes.
    ///
    /// Returns whether the refresh failed and was tolerated, so the caller
    /// reports the stored generation instead of a fresh one.
    async fn refresh_for_search(
        &self,
        options: IndexOptions,
        fts_only: bool,
    ) -> Result<bool, EngineError> {
        if let Err(error) = self.refresh_index(options, true).await {
            if !is_swallowable_wait_refresh_error(fts_only, &error) {
                return Err(error);
            }
            warn!(
                code = error.code(),
                "serving stored full-text results after a failed wait refresh: {}",
                error.message()
            );
            return Ok(true);
        }
        Ok(false)
    }

    async fn prove_clean_reconciliation(
        &self,
        root: &Path,
        runtime: &WorkspaceRuntime,
        signal: Option<CancellationToken>,
        lock_timeout_ms: Option<u64>,
    ) -> Result<Option<bool>, EngineError> {
        // Stale and NotSeedable probes both mean "not ready": the pending
        // delta (issue #171) is handled by the seeding path, never trusted
        // as clean here. The epoch is captured before the probe so a debt
        // bump racing the scan cannot be cleared by the completion.
        let (_, expected_epoch) = runtime.freshness_gate();
        let ready = match self
            .inner
            .executor
            .probe_freshness(root, signal, lock_timeout_ms)
            .await?
        {
            None => return Ok(None),
            Some(WorkspaceDeltaProbe::Ready) => true,
            Some(WorkspaceDeltaProbe::Stale { .. } | WorkspaceDeltaProbe::NotSeedable) => false,
        };
        if !ready {
            // A resident watcher can miss an external notification (for
            // example, a host-side edit through a container bind mount). Do
            // not let the in-memory revision proof turn that persisted stale
            // status into a false clean result.
            runtime.require_reconciliation();
            return Ok(Some(false));
        }
        // The status scan and the watcher barrier form one proof: no event may
        // have arrived between the disk observation and the indexed revision.
        self.flush_watcher(runtime).await?;
        let observed_revision = runtime.dirty_revision.load(Ordering::Acquire);
        Ok(Some(
            runtime.complete_reconciliation_probe(observed_revision, expected_epoch)
                && runtime.is_reconciled(),
        ))
    }

    async fn flush_watcher(&self, runtime: &WorkspaceRuntime) -> Result<(), EngineError> {
        let watcher = runtime.watcher.lock().await;
        let Some(handle) = watcher.as_ref() else {
            return Err(EngineError::resource_closed(
                "workspace watcher is not active",
            ));
        };
        handle
            .session
            .flush_pending()
            .await
            .map_err(map_host_error)?;
        let (sender, receiver) = oneshot::channel();
        handle
            .barrier
            .send(sender)
            .await
            .map_err(|_| EngineError::resource_closed("workspace watcher has stopped"))?;
        receiver
            .await
            .map_err(|_| EngineError::resource_closed("workspace watcher barrier was interrupted"))
    }

    /// Explicit inspection always reads disk. The runtime keeps the observation for cheap
    /// runtime snapshots, never as permission to skip a later freshness check.
    pub(crate) async fn info(
        &self,
        engine: &ZvecGrep,
        options: InfoOptions,
    ) -> Result<InfoResult, EngineError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(EngineError::resource_closed(
                "workspace runtimes have been closed",
            ));
        }
        let _activity = self.existing_activity(options.root.as_deref())?;
        if !options.include_status {
            return engine.info(options).await;
        }
        // Resolve a subdirectory to the owning workspace before taking a cache epoch.
        let metadata = engine
            .info(InfoOptions {
                root: options.root.clone(),
                include_status: false,
            })
            .await?;
        let runtime = self.runtime(
            metadata.root.clone(),
            &IndexOptions {
                root: Some(metadata.root.clone()),
                ..IndexOptions::default()
            },
        )?;
        let epoch = lock(&runtime.index_status).invalidate();
        let observed_job = self
            .job_for_root(&runtime.canonical_root)
            .map(|job| (job.id, job.state));
        let mut info = engine
            .info(InfoOptions {
                root: Some(metadata.root),
                include_status: true,
            })
            .await?;
        let current_job = self.job_for_root(&info.root).map(|job| (job.id, job.state));
        let busy = current_job
            .is_some_and(|(_, state)| matches!(state, JobState::Queued | JobState::Running));
        // Never restore ready after a watcher notification, job submission or concurrent scan.
        if busy
            || current_job != observed_job
            || !lock(&runtime.index_status).record(epoch, &info, current_job)
        {
            info.status = None;
        }
        Ok(info)
    }

    fn invalidate_status(&self, root: &Path) {
        if let Some(runtime) = lock(&self.inner.runtimes).get(root) {
            runtime.invalidate_status();
        }
    }

    pub(crate) fn snapshot(&self) -> RuntimeManagerSnapshot {
        RuntimeManagerSnapshot {
            active_runtimes: lock(&self.inner.runtimes).len(),
            jobs: self.inner.scheduler.snapshot(),
        }
    }

    pub(crate) fn runtime_snapshot(&self, canonical_root: &Path) -> WorkspaceRuntimeSnapshot {
        lock(&self.inner.runtimes).get(canonical_root).map_or_else(
            WorkspaceRuntimeSnapshot::default,
            |runtime| WorkspaceRuntimeSnapshot {
                watcher_active: runtime.watcher_active.load(Ordering::Acquire),
                dirty_revision: runtime.dirty_revision.load(Ordering::Acquire),
                indexed_revision: runtime.indexed_revision.load(Ordering::Acquire),
                watcher_batches: runtime.watcher_batches.load(Ordering::Acquire),
            },
        )
    }

    pub(crate) fn job_for_root(&self, canonical_root: &Path) -> Option<IndexJobSnapshot> {
        self.inner
            .scheduler
            .get_by_root(&canonical_root.to_path_buf())
    }

    pub(crate) async fn drop_index(
        &self,
        mut options: InfoOptions,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let canonical_root = canonical_root(options.root.as_deref())?;
        options.root = Some(canonical_root.clone());
        let _activity = self.existing_activity(Some(&canonical_root))?;
        self.invalidate_status(&canonical_root);
        self.stop_watching(&canonical_root).await?;
        self.inner.scheduler.cancel_root(&canonical_root);
        self.inner
            .scheduler
            .wait_for_root_idle(&canonical_root)
            .await;
        let removed = self.inner.executor.drop_index(options).await?;
        let retired = {
            let mut runtimes = lock(&self.inner.runtimes);
            let runtime = runtimes.remove(&canonical_root);
            if let Some(runtime) = &runtime {
                runtime.retire();
            }
            self.inner.scheduler.forget_root(&canonical_root);
            runtime
        };
        if let Some(runtime) = retired {
            Self::close_watcher(&runtime).await?;
        }
        Ok(removed)
    }

    pub(crate) async fn shutdown_all(&self) -> Result<(), WorkspaceRuntimeError> {
        self.inner.closed.store(true, Ordering::Release);
        self.inner.shutdown.cancel();
        let maintenance = lock(&self.inner.maintenance).take();
        if let Some(maintenance) = maintenance {
            let _ = maintenance.await;
        }
        let roots = lock(&self.inner.runtimes)
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut first_error = None;
        for root in roots {
            if let Err(error) = self.stop_watching(&root).await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        self.inner.scheduler.shutdown().await;
        lock(&self.inner.runtimes).clear();
        if let Some(error) = first_error {
            Err(error)
        } else {
            Ok(())
        }
    }

    fn runtime(
        &self,
        canonical_root: PathBuf,
        options: &IndexOptions,
    ) -> Result<RuntimeActivity, EngineError> {
        let mut runtimes = lock(&self.inner.runtimes);
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(EngineError::resource_closed(
                "workspace runtimes have been closed",
            ));
        }
        let runtime = runtimes.entry(canonical_root.clone()).or_insert_with(|| {
            let template = index_template(options);
            Arc::new(WorkspaceRuntime {
                lifecycle: Mutex::new(RuntimeLifecycle::default()),
                canonical_root,
                index_template: Mutex::new(template),
                pending_watcher_configuration: Mutex::new(None),
                index_status: Mutex::new(CachedIndexStatus::default()),
                watcher: tokio::sync::Mutex::new(None),
                watcher_active: AtomicBool::new(false),
                dirty_revision: AtomicU64::new(1),
                indexed_revision: AtomicU64::new(0),
                watcher_batches: AtomicU64::new(0),
                dirty_changes: Mutex::new(DirtySet::default()),
                seeding: AtomicBool::new(false),
                freshness: Mutex::new(Freshness::default()),
                refresh: tokio::sync::Mutex::new(()),
            })
        });
        let activity = RuntimeActivity::begin(runtime, true)
            .ok_or_else(|| EngineError::resource_busy("workspace runtime is retiring"))?;
        drop(runtimes);
        self.start_maintenance();
        Ok(activity)
    }

    fn existing_activity(
        &self,
        root: Option<&Path>,
    ) -> Result<Option<RuntimeActivity>, EngineError> {
        let root = canonical_root(root).map_err(WorkspaceRuntimeError::into_engine_error)?;
        let runtimes = lock(&self.inner.runtimes);
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(EngineError::resource_closed(
                "workspace runtimes have been closed",
            ));
        }
        // Queries may name a subdirectory or a symlink to an active workspace.
        Ok(runtimes
            .iter()
            .filter(|(candidate, _)| root.starts_with(candidate))
            .max_by_key(|(candidate, _)| candidate.components().count())
            .and_then(|(_, runtime)| RuntimeActivity::begin(runtime, true)))
    }

    async fn on_index_succeeded(
        &self,
        runtime: Arc<WorkspaceRuntime>,
        job: IndexJobSnapshot,
        // The dirty revision this submit's scope covers, or `None` when the
        // scheduler dropped the request into a narrower active job: the
        // reused job's own proof drives `indexed_revision` then, and a
        // dropped scope must not advance it (issue #168, round-3 blocker).
        revision: Option<u64>,
        template: IndexOptions,
        reconfigure: bool,
    ) -> Result<(), WorkspaceRuntimeError> {
        let Some(_activity) = RuntimeActivity::begin(&runtime, false) else {
            return Ok(());
        };
        if let Some(revision) = revision {
            runtime
                .indexed_revision
                .fetch_max(revision, Ordering::AcqRel);
        }
        let result = if reconfigure {
            self.configure_watcher(Arc::clone(&runtime), Some((job.id, template)))
                .await
        } else {
            *lock(&runtime.index_template) = template;
            self.ensure_watching(Arc::clone(&runtime)).await
        };
        if result.is_err() {
            // A successor may already hold the workspace write lock. Keep the old
            // session alive and retry the pending policy after the writer drains.
            let manager = self.clone();
            tokio::spawn(async move {
                manager
                    .inner
                    .scheduler
                    .wait_for_root_idle(&runtime.canonical_root)
                    .await;
                if let Err(error) = manager.ensure_watching(Arc::clone(&runtime)).await {
                    warn!(%error, "pending watcher configuration could not be activated");
                }
            });
        }
        result
    }

    fn ensure_watching(
        &self,
        runtime: Arc<WorkspaceRuntime>,
    ) -> futures::future::BoxFuture<'_, Result<(), WorkspaceRuntimeError>> {
        // Watch completion may trigger replacement of its own session; erase the
        // future type to break the configure -> watch loop -> configure type cycle.
        Box::pin(self.configure_watcher(runtime, None))
    }

    async fn configure_watcher(
        &self,
        runtime: Arc<WorkspaceRuntime>,
        completed: Option<(uuid::Uuid, IndexOptions)>,
    ) -> Result<(), WorkspaceRuntimeError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(_activity) = RuntimeActivity::begin(&runtime, false) else {
            return Ok(());
        };
        let mut watcher = runtime.watcher.lock().await;
        if runtime.is_retired() || self.inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(completed) = completed {
            *lock(&runtime.pending_watcher_configuration) = Some(completed);
        }
        let pending = lock(&runtime.pending_watcher_configuration).clone();
        let configured_job = pending.as_ref().map(|(id, _)| *id);
        if let Some(handle) = watcher.as_ref()
            && !handle.task.is_finished()
            && (configured_job.is_none() || handle.configured_job == configured_job)
        {
            lock(&runtime.pending_watcher_configuration).take();
            return Ok(());
        }
        runtime.require_reconciliation();
        let cancellation = self.inner.shutdown.child_token();
        let session = self
            .inner
            .watcher_factory
            .watch(
                &WatchRequest {
                    // The native factory resolves saved engine policy; test factories
                    // can still use this request solely as a root identifier.
                    root: RootSpec::new(runtime.canonical_root.clone(), Arc::new(AllowAllPaths)),
                },
                &TaskControl::new(cancellation.clone()),
            )
            .await?;
        if runtime.is_retired() || self.inner.closed.load(Ordering::Acquire) {
            cancellation.cancel();
            session.close().await?;
            return Ok(());
        }
        // Prepare the new policy before retiring the current session. A failed
        // initialization leaves the previous watcher running.
        if let Some(previous) = watcher.take() {
            previous.cancellation.cancel();
            if let Err(error) = previous.session.close().await {
                warn!(%error, "previous watcher close failed during replacement");
            }
            if let Err(error) = previous.task.await {
                warn!(%error, "previous watcher task failed during replacement");
            }
        }
        if let Some((_, template)) = pending {
            *lock(&runtime.index_template) = template;
            lock(&runtime.pending_watcher_configuration).take();
        }
        runtime.watcher_active.store(true, Ordering::Release);
        let weak_inner = Arc::downgrade(&self.inner);
        let weak_runtime = Arc::downgrade(&runtime);
        let task_session = Arc::clone(&session);
        let task_cancellation = cancellation.clone();
        let (barrier, barriers) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            watch_loop(
                weak_inner,
                weak_runtime,
                task_session,
                task_cancellation,
                barriers,
            )
            .await;
        });
        *watcher = Some(WatcherHandle {
            configured_job,
            barrier,
            cancellation,
            session,
            task,
        });
        // Cover the interval between indexing and installing a watcher, including
        // first activation. The strict refresh barrier performs the persisted
        // snapshot probe; this pending-only barrier must not manufacture a full
        // workspace rescan on every daemon restart.
        if let Some(handle) = watcher.as_ref() {
            handle.session.flush_pending().await?;
            let (acknowledge, acknowledged) = oneshot::channel();
            handle
                .barrier
                .send(acknowledge)
                .await
                .map_err(|_| EngineError::resource_closed("workspace watcher has stopped"))?;
            acknowledged.await.map_err(|_| {
                EngineError::resource_closed("workspace watcher barrier was interrupted")
            })?;
        }
        Ok(())
    }

    async fn stop_watching(&self, canonical_root: &Path) -> Result<(), WorkspaceRuntimeError> {
        let runtime = lock(&self.inner.runtimes).get(canonical_root).cloned();
        let Some(runtime) = runtime else {
            return Ok(());
        };
        Self::close_watcher(&runtime).await
    }

    async fn close_watcher(runtime: &WorkspaceRuntime) -> Result<(), WorkspaceRuntimeError> {
        let handle = runtime.watcher.lock().await.take();
        let Some(handle) = handle else {
            return Ok(());
        };
        handle.cancellation.cancel();
        let close_result = handle.session.close().await;
        let join_result = handle.task.await;
        runtime.watcher_active.store(false, Ordering::Release);
        close_result?;
        join_result.map_err(|error| {
            WorkspaceRuntimeError::Watcher(HostError::internal(format!(
                "workspace watcher orchestration failed: {error}"
            )))
        })?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl IndexOperationProvider for WorkspaceRuntimeManager {
    async fn submit_index(
        &self,
        options: IndexOptions,
        wait: bool,
    ) -> Result<IndexOperationResult, EngineError> {
        let submitted = WorkspaceRuntimeManager::submit_index(self, options, wait)
            .await
            .map_err(WorkspaceRuntimeError::into_engine_error)?;
        Ok(IndexOperationResult {
            root: submitted.job.canonical_root,
            job_id: submitted.job.id.to_string(),
            state: operation_state(submitted.job.state),
            reused: submitted.reused,
            error: submitted.job.error.map(|error| IndexOperationError {
                report: error.report,
                retryable: error.retryable,
            }),
            result: submitted.result,
        })
    }

    async fn info(
        &self,
        engine: &ZvecGrep,
        options: InfoOptions,
    ) -> Result<InfoResult, EngineError> {
        WorkspaceRuntimeManager::info(self, engine, options).await
    }

    async fn search(
        &self,
        engine: &ZvecGrep,
        mut request: ContextOptions,
    ) -> Result<ContextResult, EngineError> {
        // In-process callers without a request token must still be interruptible at shutdown.
        if request.signal.is_none() {
            request.signal = Some(self.inner.shutdown.child_token());
        }
        if request.rg {
            return engine.context(request).await;
        }
        let existing_activity = self.existing_activity(request.root.as_deref())?;
        let runtime_present = existing_activity.is_some();
        let policy = request.refresh.unwrap_or(if request.auto_update {
            RefreshPolicy::Background
        } else {
            RefreshPolicy::Off
        });
        request.auto_update = false;
        request.refresh = Some(policy);
        if policy == RefreshPolicy::Off {
            let mut reply = engine.context(request).await?;
            reply.freshness = Some("served_from_current_index".to_owned());
            reply.background_refresh = Some("off".to_owned());
            return Ok(reply);
        }
        let options = IndexOptions {
            root: request.root.clone(),
            // A missing index is rebuilt like a first search: a configured
            // local model acts as the fallback, and otherwise the repository
            // is profiled rather than adopting a remote environment default.
            implicit: true,
            on_progress: request.on_progress.clone(),
            signal: request.signal.clone(),
            allow_remote: request.allow_remote,
            authorized_remote: request.authorized_remote.clone(),
            api_key: request.api_key.clone(),
            endpoint: request.endpoint.clone(),
            embedding_concurrency: request.embedding_concurrency,
            lock_timeout_ms: request.lock_timeout_ms,
            runtime_device: request.device,
            model_cache: request.model_cache.clone(),
            ..IndexOptions::default()
        };
        if policy == RefreshPolicy::Background {
            // Query first so our own refresh cannot lock out the current-index read.
            // A successful query also proves that this operation is not creating an index.
            let mut reply = engine.context(request).await?;
            let mut options = options;
            options.root = Some(reply.root.clone());
            reply.freshness = Some("served_from_current_index".to_owned());
            reply.background_refresh = Some(match self.refresh_index(options, false).await {
                Ok(true) => "scheduled".to_owned(),
                Ok(false) => "idle".to_owned(),
                Err(error) => {
                    warn!(%error, "search background refresh could not be scheduled");
                    "failed".to_owned()
                }
            });
            return Ok(reply);
        }
        let requested_root = canonical_root(request.root.as_deref())
            .map_err(WorkspaceRuntimeError::into_engine_error)?;
        let root = lock(&self.inner.runtimes)
            .keys()
            .filter(|root| requested_root.starts_with(root))
            .max_by_key(|root| root.components().count())
            .cloned()
            .unwrap_or(requested_root);
        // The inherent runtime_snapshot (raw scheduler counters) is intended
        // here, not the IndexOperationProvider trait method of the same
        // name, which derives reported revisions for untracked runtimes.
        let known_runtime = runtime_present
            && (self.runtime_snapshot(&root).watcher_active || self.job_for_root(&root).is_some());
        // FTS-only retrieval never embeds, so a generation whose backend
        // identity no longer matches this runtime can still serve its stored
        // full-text results after a failed refresh. An unusable request
        // normalizes as vector-capable, so the refresh failure propagates.
        let fts_only = wait_search_fts_only(&request);
        let served_despite_failed_refresh = Box::pin(wait_for_search_refresh(&request, async {
            wait_for_search_admission(&request, async {
                if known_runtime {
                    // A resident workspace already has its coordinator and
                    // index identity. Enter it before metadata admission so a
                    // concurrent strict request waits behind the caller that
                    // is already refreshing, rather than independently
                    // starting a second admission cycle.
                    let mut options = options.clone();
                    options.root = Some(root.clone());
                    return self.refresh_for_search(options, fts_only).await;
                }
                self.inner
                    .scheduler
                    .wait_for_root_idle_with_progress(&root, request.on_progress.clone())
                    .await;
                // Metadata admission also waits on writers outside this daemon.
                let info = engine
                    .info(InfoOptions {
                        root: request.root.clone(),
                        include_status: false,
                    })
                    .await?;
                info.compatibility.ensure_compatible()?;
                if info.indexed {
                    let mut options = options;
                    options.root = Some(info.root);
                    return self.refresh_for_search(options, fts_only).await;
                }
                // Preserve the engine's missing-index error without silently creating one.
                Ok(false)
            })
            .await
        }))
        .await?;
        // Resident Wait reconciles delivered watcher events. OS notifications
        // still in flight belong to a later refresh, not a second disk scan.
        let reply = engine.context_after_refresh(request).await?;
        Ok(wait_search_reply(reply, served_despite_failed_refresh))
    }

    async fn drop_index(&self, options: InfoOptions) -> Result<bool, EngineError> {
        WorkspaceRuntimeManager::drop_index(self, options)
            .await
            .map_err(WorkspaceRuntimeError::into_engine_error)
    }

    /// Reports the persisted status snapshot a preceding `info` call
    /// recorded for this root. Callers must invoke `info` (a disk scan)
    /// first: without a fresh observation the cached snapshot — and the
    /// revisions derived from it for untracked runtimes — may be arbitrarily
    /// old, because nothing invalidates it while no watcher is active.
    fn runtime_snapshot(&self, root: &Path) -> Option<IndexRuntimeSnapshot> {
        let canonical_root = std::fs::canonicalize(root).ok()?;
        let runtime = lock(&self.inner.runtimes).get(&canonical_root).cloned()?;
        let snapshot = WorkspaceRuntimeManager::runtime_snapshot(self, &canonical_root);
        let job = self.job_for_root(&canonical_root);
        let active = job
            .as_ref()
            .is_some_and(|job| matches!(job.state, JobState::Queued | JobState::Running));
        let index_status = if active {
            None
        } else {
            let cache = lock(&runtime.index_status);
            let current_job = job.as_ref().map(|job| (job.id, job.state));
            (cache.job == current_job)
                .then(|| cache.snapshot.clone())
                .flatten()
        };
        // A runtime this daemon is not tracking never observed the
        // out-of-band writes that published the current index, so its raw
        // counters would contradict the status snapshot in this response.
        // Derive the reported pair from that same snapshot; the scheduler
        // atomics are never written, so freshness proofs and the watcher
        // lifecycle keep reading the raw counters.
        let (dirty_revision, indexed_revision) = if active || snapshot.watcher_active {
            (snapshot.dirty_revision, snapshot.indexed_revision)
        } else {
            untracked_revisions(
                index_status.as_ref(),
                snapshot.dirty_revision,
                snapshot.indexed_revision,
            )
        };
        Some(IndexRuntimeSnapshot {
            index_status,
            completion_baseline: active
                .then(|| lock(&runtime.index_status).completion_baseline.clone())
                .flatten(),
            watcher_active: snapshot.watcher_active,
            dirty_revision,
            indexed_revision,
            active_job_id: job.as_ref().map(|job| job.id.to_string()),
            job_state: job.as_ref().map(|job| operation_state(job.state)),
            progress: job.as_ref().and_then(|job| job.progress.clone()),
            error: job.and_then(|job| {
                job.error.map(|error| IndexOperationError {
                    report: error.report,
                    retryable: error.retryable,
                })
            }),
        })
    }
}

/// Stamps a Wait-policy reply with its freshness outcome. A tolerated
/// refresh failure serves the stored generation: report it as such instead
/// of claiming freshness the failed refresh never made.
fn wait_search_reply(
    mut reply: ContextResult,
    served_despite_failed_refresh: bool,
) -> ContextResult {
    reply.freshness = Some(
        if served_despite_failed_refresh {
            "served_from_current_index"
        } else {
            "fresh"
        }
        .to_owned(),
    );
    reply.background_refresh = Some(
        if served_despite_failed_refresh {
            "failed"
        } else {
            "idle"
        }
        .to_owned(),
    );
    reply
}

/// Whether a wait-for-fresh search request never embeds query vectors, so a
/// tolerated refresh failure can still serve its stored full-text results.
/// An unusable request normalizes as vector-capable, so its refresh failure
/// propagates instead of being served.
fn wait_search_fts_only(request: &ContextOptions) -> bool {
    match zg_engine::api::context::uses_vectors(request) {
        Ok(uses_vectors) => !uses_vectors,
        Err(error) => {
            debug!(
                code = error.code(),
                "wait search request failed normalization: {}",
                error.message()
            );
            false
        }
    }
}

/// Reported revision pair for a runtime this daemon is not tracking.
///
/// The counters are scheduler state: they count watcher events this daemon
/// observed and the jobs it ran. A runtime without an active watcher never
/// observed the out-of-band writes that published the current index — a
/// direct-mode rebuild, a seeded worktree index, or a second daemon
/// instance — so its initial 1/0 pair would report pending work while the
/// engine's disk-observed status is ready. Derive the reported pair from
/// the status snapshot reported in the same response, so the two can never
/// disagree within one reply:
///
/// - `Ready`: the published index matches disk; nothing is pending.
/// - `Stale` | `Failed` | `RebuildRequired`: an existing index may be
///   stale; report one pending revision.
/// - `Unknown`: the index exists but its stats could not be read; keep the
///   conservative "may be stale" label instead of reading as clean.
/// - `Missing` | `Uninitialized`: no index exists to be stale against.
/// - `Disabled` or no validated snapshot: keep the raw scheduler pair.
///
/// The pair is a point-in-time observation of the snapshot, like the
/// status field itself; a write landing after the scan belongs to the next
/// response. This must only be called with the snapshot validated for the
/// current job identity by the trait [`runtime_snapshot`]
/// ([`IndexOperationProvider::runtime_snapshot`]) implementation.
fn untracked_revisions(
    status: Option<&IndexStatusSnapshot>,
    dirty: u64,
    indexed: u64,
) -> (u64, u64) {
    let Some(status) = status else {
        return (dirty, indexed);
    };
    match status.status {
        IndexStatus::Ready => {
            let base = dirty.max(indexed);
            (base, base)
        }
        IndexStatus::Stale
        | IndexStatus::Failed
        | IndexStatus::Unknown
        | IndexStatus::RebuildRequired => (dirty.max(indexed + 1), indexed),
        IndexStatus::Missing | IndexStatus::Uninitialized => (0, 0),
        IndexStatus::Disabled => (dirty, indexed),
    }
}

async fn wait_for_search_refresh<T>(
    request: &ContextOptions,
    work: impl std::future::Future<Output = Result<T, EngineError>>,
) -> Result<T, EngineError> {
    let cancelled = async {
        match &request.signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        () = cancelled => Err(EngineError::cancelled("search refresh wait was cancelled")),
        result = work => result,
    }
}

async fn wait_for_search_admission<T>(
    request: &ContextOptions,
    work: impl std::future::Future<Output = Result<T, EngineError>>,
) -> Result<T, EngineError> {
    let timeout = std::time::Duration::from_millis(request.lock_timeout_ms.unwrap_or(30_000));
    let deadline = tokio::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| EngineError::invalid_argument("workspace lock timeout is too large"))?;
    tokio::time::timeout_at(deadline, work)
        .await
        .map_err(|_| EngineError::resource_busy("timed out waiting for search refresh admission"))?
}

fn ensure_refresh_succeeded(job: &IndexJobSnapshot) -> Result<(), EngineError> {
    if job.state == JobState::Succeeded {
        Ok(())
    } else {
        Err(job.error.as_ref().map_or_else(
            || EngineError::cancelled("index refresh did not complete successfully"),
            |error| EngineError::from_report(error.report.clone()),
        ))
    }
}

/// Whether a failed synchronous search refresh may be downgraded to a warning
/// so the stored full-text results are still served. Only the backend-mismatch
/// error code is swallowable — mirroring the engine's automatic-refresh
/// condition — and only for FTS-only requests; every other failure must reach
/// the caller.
fn is_swallowable_wait_refresh_error(fts_only: bool, error: &EngineError) -> bool {
    fts_only && error.code() == EngineError::INDEX_BACKEND_MISMATCH
}

impl Drop for RuntimeManagerInner {
    fn drop(&mut self) {
        self.shutdown.cancel();
        // The dispatcher task holds scheduler Arcs until it observes closed;
        // without this, a manager dropped without shutdown_all would keep
        // the executor and engine alive forever.
        self.scheduler.detach();
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "the debounce window, barrier flush, and batch accounting read as one linear loop"
)]
async fn watch_loop(
    weak_inner: Weak<RuntimeManagerInner>,
    weak_runtime: Weak<WorkspaceRuntime>,
    session: Arc<dyn WorkspaceWatchSessionPort>,
    cancellation: CancellationToken,
    mut barriers: mpsc::Receiver<oneshot::Sender<()>>,
) {
    let control = TaskControl::new(cancellation);
    // Watcher batches debounce per root: the workspace is marked dirty at
    // receipt (so freshness proofs never miss buffered changes), while the
    // scheduler submission waits out the quiet window so continuous edits
    // enqueue one job, not one job per save. Tests run with a zero window,
    // preserving one-job-per-batch behavior.
    let (debounce, max_delay) = match weak_inner.upgrade() {
        Some(inner) => (
            inner.scheduler.watch_debounce(),
            inner.scheduler.watch_debounce_max_delay(),
        ),
        None => (std::time::Duration::ZERO, std::time::Duration::ZERO),
    };
    let mut pending: Vec<IndexChange> = Vec::new();
    let mut activity: Option<RuntimeActivity> = None;
    let mut window_started: Option<tokio::time::Instant> = None;
    let mut quiet_deadline: Option<tokio::time::Instant> = None;
    loop {
        // The sleep owns a copy of the deadline: when no window is open it
        // parks far in the future and the arm's precondition disables it.
        let flush_deadline = quiet_deadline.unwrap_or_else(|| {
            // A year out: the arm's precondition disables it when no window
            // is open, so the sleep only parks. Spelled in seconds like
            // DAEMON_LOG_MAX_AGE; `Duration::from_days` is not const-stable.
            #[allow(clippy::duration_suboptimal_units)]
            let far_future = std::time::Duration::from_secs(86_400 * 365);
            tokio::time::Instant::now() + far_future
        });
        let flush = tokio::time::sleep_until(flush_deadline);
        tokio::pin!(flush);
        let changes = tokio::select! {
            biased;
            () = &mut flush, if quiet_deadline.is_some() => {
                // Polled first so the window cap is enforced even while
                // watcher batches are continuously ready.
                let (Some(inner), Some(runtime)) =
                    (weak_inner.upgrade(), weak_runtime.upgrade())
                else {
                    break;
                };
                if inner.closed.load(Ordering::Acquire) {
                    break;
                }
                submit_watch_batch(
                    &inner,
                    &runtime,
                    &pending,
                    activity.take(),
                );
                pending.clear();
                quiet_deadline = None;
                window_started = None;
                continue;
            }
            batch = session.next_changes(&control) => batch,
            acknowledge = barriers.recv() => {
                let Some(acknowledge) = acknowledge else {
                    // Every flush sender is gone; buffered batches were
                    // already accounted and the exit path forces
                    // reconciliation. Never spin on a closed channel.
                    break;
                };
                // A flushing caller must never wait behind the debounce
                // window: submit the buffered batch before acknowledging.
                let (Some(inner), Some(runtime)) =
                    (weak_inner.upgrade(), weak_runtime.upgrade())
                else {
                    break;
                };
                if inner.closed.load(Ordering::Acquire) {
                    break;
                }
                if !pending.is_empty() {
                    submit_watch_batch(
                        &inner,
                        &runtime,
                        &pending,
                        activity.take(),
                    );
                    pending.clear();
                }
                quiet_deadline = None;
                window_started = None;
                let _ = acknowledge.send(());
                continue;
            }
        };
        let batch = match changes {
            Ok(batch) => batch,
            Err(HostError::Cancelled { .. } | HostError::ResourceClosed { .. }) => break,
            Err(error) => {
                warn!(%error, "workspace watcher session stopped");
                break;
            }
        };
        if batch.changes.is_empty() {
            continue;
        }
        let (Some(inner), Some(runtime)) = (weak_inner.upgrade(), weak_runtime.upgrade()) else {
            break;
        };
        if inner.closed.load(Ordering::Acquire) {
            break;
        }
        if activity.is_none() {
            let Some(admitted) = RuntimeActivity::begin(&runtime, false) else {
                break;
            };
            activity = Some(admitted);
        }
        // Dirty accounting happens at receipt, before the debounce window:
        // a strict search's clean-reconciliation probe can never prove
        // fresh over changes still sitting in the buffer. The revision and
        // the dirty set advance under one lock (issue #168): a draining
        // submit sees both or neither.
        runtime.invalidate_status();
        let mapped: Vec<IndexChange> = batch.changes.iter().cloned().map(map_change).collect();
        let dirty_revision = runtime.record_watcher_batch(&mapped);
        let batches = runtime.watcher_batches.fetch_add(1, Ordering::Relaxed) + 1;
        debug!(
            root = %runtime.canonical_root.display(),
            changes = batch.changes.len(),
            first = ?batch.changes.first(),
            batches,
            pending_before = pending.len(),
            dirty_revision,
            "watcher batch marked the workspace dirty"
        );
        pending.extend(mapped);
        if pending.contains(&IndexChange::Rescan) {
            runtime.require_reconciliation();
        }
        let now = tokio::time::Instant::now();
        window_started.get_or_insert(now);
        let quiet = now + debounce;
        let cap = window_started.expect("window started") + max_delay;
        quiet_deadline = Some(quiet.min(cap));
    }
    // Buffered batches were already accounted in dirty_revision; dropping
    // them only defers the work, and the reconciliation flag forces a full
    // repair on the next refresh.
    if let Some(runtime) = weak_runtime.upgrade() {
        runtime.require_reconciliation();
        runtime.watcher_active.store(false, Ordering::Release);
    }
}

/// Submits one coalesced watcher batch as a background refresh job and
/// keeps the runtime alive until the job's completion is settled.
fn submit_watch_batch(
    inner: &Arc<RuntimeManagerInner>,
    runtime: &Arc<WorkspaceRuntime>,
    changes: &[IndexChange],
    activity: Option<RuntimeActivity>,
) {
    // The debounce invariant is quiet_deadline Some => pending non-empty,
    // so every flush arrives with changes. The set may still be empty when a
    // racing strict or implicit submit already drained these receipts into
    // its own job — that submit's continuation keeps the runtime alive, so
    // this flush can return without submitting or holding the activity guard.
    debug_assert!(
        !changes.is_empty(),
        "a debounced flush must carry at least one buffered change"
    );
    if changes.is_empty() {
        return;
    }
    let mut options = lock(&runtime.index_template).clone();
    // One-operation consent must never authorize later watcher jobs.
    options.allow_remote = false;
    options.authorized_remote.clear();
    options.name = None;
    options.signal = None;
    options.on_progress = None;
    options.root = Some(runtime.canonical_root.clone());
    options.rebuild = false;
    // The debounced buffer and the runtime dirty set hold the same receipts;
    // the set is the drain of record (issue #168), so a strict refresh
    // racing this flush can neither double-submit nor lose an entry. A
    // racing drain that already took the entries leaves this flush with
    // nothing to submit.
    let drain = runtime.drain_dirty();
    let full_scan_owed = drain.full_scan_owed();
    if full_scan_owed {
        options.changes = vec![IndexChange::Rescan];
    } else if drain.changes.is_empty() {
        return;
    } else {
        options.changes.clone_from(&drain.changes);
    }
    let captured = drain.captured(!full_scan_owed);
    // A rejected flush must not lose the receipts either (issue #168): the
    // repair debt is armed, and the restored entries let the next flush
    // retry them. Only the path entries are restored — a Rescan escalation
    // is a scope, not an entry.
    let drained_changes = (!drain.changes.is_empty()).then(|| drain.changes.clone());
    let Ok(submitted) = runtime.submit_tracked(
        &inner.scheduler,
        options,
        JobReason::Watch,
        false,
        Some(captured),
    ) else {
        if let Some(changes) = drained_changes
            && !changes.is_empty()
        {
            runtime.restore_dirty(changes);
        }
        return;
    };
    // Defense-in-depth: a scheduler arm that drops the scope without
    // carrying it (carried=false) must give the entries back — the next
    // flush retries them instead of losing the delta (issue #168).
    if submitted.reused
        && !submitted.carried
        && let Some(changes) = drained_changes
        && !changes.is_empty()
    {
        runtime.restore_dirty(changes);
    }
    let scheduler = inner.scheduler.clone();
    let manager = WorkspaceRuntimeManager {
        inner: Arc::clone(inner),
    };
    tokio::spawn(async move {
        // The activity guard taken at batch receipt keeps the runtime alive
        // through completion, exactly like the pre-debounce watcher loop.
        let Some(runtime) = activity else {
            return;
        };
        let Ok(completed) = scheduler.wait(submitted.job.id).await else {
            runtime.forget_job_proof(submitted.job.id);
            return;
        };
        runtime.complete_job(&completed);
        if completed.job.state != JobState::Succeeded {
            return;
        }
        if let Err(error) = manager.ensure_watching(Arc::clone(&runtime)).await {
            warn!(%error, "watch successor could not activate pending configuration");
        }
    });
}

fn submission(completed: IndexJobCompletion, reused: bool) -> RuntimeIndexSubmission {
    RuntimeIndexSubmission {
        job: completed.job,
        reused,
        result: completed.result,
    }
}

fn canonical_root(root: Option<&Path>) -> Result<PathBuf, WorkspaceRuntimeError> {
    let requested = root.unwrap_or_else(|| Path::new("."));
    std::fs::canonicalize(requested).map_err(|error| {
        let message = format!(
            "failed to resolve workspace root {}: {error}",
            requested.display()
        );
        let error = match error.kind() {
            std::io::ErrorKind::NotFound => EngineError::not_found(message),
            std::io::ErrorKind::PermissionDenied => EngineError::permission_denied(message),
            std::io::ErrorKind::WouldBlock => EngineError::resource_busy(message),
            std::io::ErrorKind::TimedOut => EngineError::deadline_exceeded(message),
            _ => EngineError::storage_failure(message),
        };
        WorkspaceRuntimeError::Engine(error)
    })
}

fn index_template(options: &IndexOptions) -> IndexOptions {
    let mut template = options.clone();
    // Saved workspace settings are authoritative for subsequent watch jobs.
    // Configuration patches and one-operation controls must never be replayed.
    template.name = None;
    template.signal = None;
    template.lock_timeout_ms = None;
    template.on_progress = None;
    template.allow_remote = false;
    template.authorized_remote.clear();
    template.runtime_device = None;
    template.rebuild = false;
    template.reset_paths = false;
    template.changes.clear();
    template.scan = ScanRulesUpdate::default();
    template.embedding = None;
    template
}

/// The seed's trust condition (issue #171): the manifest delta may only
/// replace the rescan when a watcher is active — it accounts for every
/// change after the probe's scan. A watcher that died mid-refresh leaves
/// that window unaccounted, so the seed falls to today's not-ready flow
/// and the rescan's full proof reconciles. Shared by both seed paths.
fn seed_admissible(watcher_active: bool, changes: &[IndexChange]) -> bool {
    watcher_active && !changes.is_empty()
}

/// An implicit index request (issue #168): no explicit change scope, no
/// rebuild, no selection update — the gateway's dominant call shape, where
/// the watcher's dirty set can replace the O(repo) discovery scan.
fn is_implicit_index(options: &IndexOptions) -> bool {
    options.changes.is_empty()
        && !options.rebuild
        && !options.reset_paths
        && options.scan == ScanRulesUpdate::default()
}

/// A one-operation embedding override can never append to the live
/// generation as a narrow job: the engine's per-batch identity enforcement
/// would fail it (`index_template` deliberately clears `embedding`, so the
/// template gate alone is blind to it). Narrow gates refuse such requests
/// (issue #168).
fn carries_embedding_override(options: &IndexOptions) -> bool {
    options.embedding.is_some()
}
fn map_change(change: WorkspaceChange) -> IndexChange {
    match change {
        WorkspaceChange::Upsert(path) => IndexChange::Upsert(path),
        WorkspaceChange::Delete(path) => IndexChange::Delete(path),
        WorkspaceChange::RescanDirectory(path) => IndexChange::RescanDirectory(path),
        WorkspaceChange::DeletePrefix(path) => IndexChange::DeletePrefix(path),
        WorkspaceChange::Rescan => IndexChange::Rescan,
    }
}

fn map_host_error(error: HostError) -> EngineError {
    match error {
        HostError::InvalidArgument { message, origin } => {
            host_engine_error(EngineError::invalid_argument(message), origin)
        }
        HostError::StorageFailure {
            component,
            message,
            origin,
        } => host_engine_error(
            EngineError::storage_failure(format!("{component} failed: {message}")),
            origin,
        ),
        HostError::Cancelled { message, origin } => {
            host_engine_error(EngineError::cancelled(message), origin)
        }
        HostError::DeadlineExceeded { message, origin } => {
            host_engine_error(EngineError::deadline_exceeded(message), origin)
        }
        HostError::ResourceClosed { message, origin } => {
            host_engine_error(EngineError::resource_closed(message), origin)
        }
        HostError::Internal { message, origin } => {
            host_engine_error(EngineError::internal(message), origin)
        }
    }
}

fn host_engine_error(error: EngineError, origin: HostErrorSite) -> EngineError {
    error.with_origin(ErrorSite::new(
        origin.file(),
        origin.line(),
        origin.column(),
    ))
}

const fn operation_state(state: JobState) -> IndexOperationState {
    match state {
        JobState::Queued => IndexOperationState::Queued,
        JobState::Running => IndexOperationState::Running,
        JobState::Succeeded => IndexOperationState::Succeeded,
        JobState::Failed => IndexOperationState::Failed,
        JobState::Cancelled => IndexOperationState::Cancelled,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::{
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use async_trait::async_trait;
    use tempfile::tempdir;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use zg_engine::{
        EngineError,
        api::index::{
            IndexOptions, IndexResult, options::WorkspaceChange as IndexChange,
            options::WorkspaceDeltaProbe,
        },
        api::info::InfoOptions,
    };
    use zg_host_native::{
        HostError, TaskControl, WatchRequest, WorkspaceChange, WorkspaceChangeBatch,
        WorkspaceWatchSessionPort, WorkspaceWatcherFactoryPort,
    };

    use crate::job_scheduler::{IndexExecutor, SchedulerConfig};

    use super::WorkspaceRuntimeManager;

    #[derive(Default)]
    struct RecordingExecutor {
        calls: Mutex<Vec<IndexOptions>>,
        drops: AtomicUsize,
        fail: AtomicBool,
        probe: Mutex<Option<WorkspaceDeltaProbe>>,
        /// One-shot probe reply (issue #171): returned by the SECOND probe
        /// call and cleared, so cells can discriminate the two probes of the
        /// implicit cold-start seed.
        next_probe: Mutex<Option<WorkspaceDeltaProbe>>,
        /// Probe call counter backing `next_probe`'s second-call semantics.
        probe_calls: AtomicUsize,
        /// Probe failure switch: pins that strict refreshes propagate probe
        /// errors instead of swallowing them.
        fail_probe: AtomicBool,
        /// Lock budgets the probe received, in call order (issue #171):
        /// pins that the caller's admission budget reaches the probe.
        probe_budgets: Mutex<Vec<Option<u64>>>,
    }

    struct FailingExecutor;

    #[async_trait]
    impl IndexExecutor for FailingExecutor {
        async fn index(&self, _options: IndexOptions) -> Result<IndexResult, EngineError> {
            Err(EngineError::internal("fixture index failed"))
        }
    }

    #[async_trait]
    impl IndexExecutor for RecordingExecutor {
        async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
            self.calls
                .lock()
                .expect("calls should be writable")
                .push(options);
            if self.fail.load(Ordering::Acquire) {
                return Err(EngineError::internal("fixture index failed"));
            }
            Ok(IndexResult::default())
        }

        async fn probe_freshness(
            &self,
            root: &std::path::Path,
            _signal: Option<CancellationToken>,
            lock_timeout_ms: Option<u64>,
        ) -> Result<Option<WorkspaceDeltaProbe>, EngineError> {
            if self.fail_probe.load(Ordering::Acquire) {
                return Err(EngineError::internal("fixture probe failed"));
            }
            self.probe_budgets
                .lock()
                .expect("probe budgets should be writable")
                .push(lock_timeout_ms);
            // First call answers from the static field; the one-shot reply is
            // reserved for the SECOND call (the post-activation re-probe of
            // the cold-start seed), matching the production call order.
            let mut probe = if self.probe_calls.fetch_add(1, Ordering::AcqRel) >= 1 {
                let mut next = self
                    .next_probe
                    .lock()
                    .expect("next probe should be writable");
                if next.is_some() {
                    next.take()
                } else {
                    self.probe.lock().expect("probe should be readable").clone()
                }
            } else {
                self.probe.lock().expect("probe should be readable").clone()
            };
            // An empty Stale root means "the probed root" (same_root_stale).
            if let Some(WorkspaceDeltaProbe::Stale {
                root: probe_root, ..
            }) = probe.as_mut()
                && probe_root.as_os_str().is_empty()
            {
                *probe_root = root.to_path_buf();
            }
            Ok(probe)
        }

        async fn drop_index(&self, _options: InfoOptions) -> Result<bool, EngineError> {
            self.drops.fetch_add(1, Ordering::AcqRel);
            Ok(true)
        }
    }

    struct ManualWatcherFactory {
        receiver: Arc<tokio::sync::Mutex<mpsc::Receiver<WorkspaceChangeBatch>>>,
        watches: Mutex<Vec<WatchRequest>>,
        closes: Arc<AtomicUsize>,
    }

    struct ManualWatchSession {
        receiver: Arc<tokio::sync::Mutex<mpsc::Receiver<WorkspaceChangeBatch>>>,
        closes: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl WorkspaceWatcherFactoryPort for ManualWatcherFactory {
        async fn watch(
            &self,
            request: &WatchRequest,
            _control: &TaskControl,
        ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
            self.watches
                .lock()
                .expect("watches should be writable")
                .push(request.clone());
            Ok(Arc::new(ManualWatchSession {
                receiver: Arc::clone(&self.receiver),
                closes: Arc::clone(&self.closes),
            }))
        }
    }

    #[async_trait]
    impl WorkspaceWatchSessionPort for ManualWatchSession {
        async fn next_changes(
            &self,
            control: &TaskControl,
        ) -> Result<WorkspaceChangeBatch, HostError> {
            let mut receiver = self.receiver.lock().await;
            tokio::select! {
                () = control.cancellation.cancelled() => Err(HostError::cancelled(
                    "workspace watcher operation was cancelled",
                )),
                batch = receiver.recv() => batch.ok_or_else(|| HostError::resource_closed(
                    "workspace watcher change stream has been closed",
                )),
            }
        }

        async fn close(&self) -> Result<(), HostError> {
            self.closes.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    struct BusyWatcherFactory {
        inner: ManualWatcherFactory,
        busy: AtomicBool,
        blocked: tokio::sync::Notify,
    }

    #[async_trait]
    impl WorkspaceWatcherFactoryPort for BusyWatcherFactory {
        async fn watch(
            &self,
            request: &WatchRequest,
            control: &TaskControl,
        ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
            if self.busy.load(Ordering::Acquire) {
                self.blocked.notify_one();
                return Err(HostError::storage_failure(
                    "engine-file-selection",
                    "workspace is locked by successor",
                ));
            }
            self.inner.watch(request, control).await
        }
    }

    struct GatedExecutor {
        started: mpsc::UnboundedSender<IndexOptions>,
        release: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl IndexExecutor for GatedExecutor {
        async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
            self.started.send(options).expect("job should be observed");
            self.release
                .acquire()
                .await
                .expect("gate should stay open")
                .forget();
            Ok(IndexResult::default())
        }
    }

    fn inspected_info() -> zg_engine::api::info::InfoResult {
        use zg_engine::api::info::result::{
            IndexCompatibility, IndexStats, InfoSource, WorkspaceIndexPolicy,
        };
        zg_engine::api::info::InfoResult {
            root: "/workspace".into(),
            indexed: true,
            compatibility: IndexCompatibility::Compatible { version: 2 },
            index_policy: WorkspaceIndexPolicy::Enabled,
            home: "/workspace/.zvec-grep".into(),
            index_path: "/workspace/.zvec-grep/storage".into(),
            source: InfoSource::Index,
            workspace_index: None,
            status: Some(IndexStats::default()),
            suggestion: None,
        }
    }

    #[test]
    fn invalidating_status_keeps_only_the_completion_baseline() {
        let mut cached = super::CachedIndexStatus::default();
        let mut info = inspected_info();
        let stats = info.status.as_mut().expect("index status");
        stats.files_scanned = 1001;
        stats.files_unchanged = 1000;
        let epoch = cached.invalidate();
        assert!(cached.record(epoch, &info, None));
        cached.invalidate();
        assert!(cached.snapshot.is_none());
        let stats = cached
            .completion_baseline
            .as_ref()
            .and_then(|baseline| baseline.stats.as_ref())
            .expect("completion baseline");
        assert_eq!((stats.files_unchanged, stats.files_scanned), (1000, 1001));
    }

    #[test]
    fn invalidation_rejects_a_scan_that_started_before_a_change() {
        use zg_engine::api::info::result::IndexStatus;
        let mut cache = super::CachedIndexStatus::default();
        assert!(cache.snapshot.is_none());
        let scan = cache.invalidate();
        cache.invalidate(); // A watcher notification or write arrives while scanning.
        assert!(!cache.record(scan, &inspected_info(), None));
        assert!(cache.snapshot.is_none());
        let new_scan = cache.invalidate();
        assert!(cache.record(new_scan, &inspected_info(), None));
        let snapshot = cache.snapshot.as_ref().expect("fresh inspection");
        assert_eq!(snapshot.status, IndexStatus::Ready);
        assert!(snapshot.checked_epoch_ms > 0);
        assert!(snapshot.stats.is_some());
        cache.invalidate();
        assert!(cache.snapshot.is_none());
    }

    #[tokio::test]
    async fn inspection_populates_runtime_memory_and_drop_removes_it() {
        use zg_engine::api::info::result::IndexStatus;
        use zg_transport_mcp::IndexOperationProvider;
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let engine = zg_engine::ZvecGrep::new();
        let manager = WorkspaceRuntimeManager::native(Arc::new(zg_engine::ZvecGrep::new()));
        let options = InfoOptions {
            root: Some(root.clone()),
            include_status: true,
        };
        assert!(IndexOperationProvider::runtime_snapshot(&manager, &root).is_none());
        let reply = manager
            .info(&engine, options.clone())
            .await
            .expect("inspection");
        assert_eq!(reply.index_status(), IndexStatus::Uninitialized);
        let snapshot = IndexOperationProvider::runtime_snapshot(&manager, &root).expect("runtime");
        assert_eq!(
            snapshot.index_status.expect("inspection").status,
            IndexStatus::Uninitialized
        );
        assert!(!snapshot.watcher_active);
        assert!(
            !root.join(".zvec-grep").exists(),
            "inspection must not create storage"
        );
        manager.drop_index(options).await.expect("drop");
        assert!(IndexOperationProvider::runtime_snapshot(&manager, &root).is_none());
        manager.shutdown_all().await.expect("shutdown");
        engine.close();
    }

    fn observed_status(
        status: zg_engine::api::info::result::IndexStatus,
    ) -> super::IndexStatusSnapshot {
        super::IndexStatusSnapshot {
            status,
            stats: None,
            checked_epoch_ms: 1,
        }
    }

    #[test]
    fn untracked_revisions_match_a_ready_published_index() {
        use zg_engine::api::info::result::IndexStatus;
        // An out-of-band rebuild (or a seeded worktree index) leaves the
        // scheduler counters at their initial values while the published
        // index matches disk: the reported pair must not claim pending
        // work the daemon never observed (issue #104).
        assert_eq!(
            super::untracked_revisions(Some(&observed_status(IndexStatus::Ready)), 1, 0),
            (1, 1)
        );
        // A runtime that indexed earlier keeps its adopted history.
        assert_eq!(
            super::untracked_revisions(Some(&observed_status(IndexStatus::Ready)), 5, 3),
            (5, 5)
        );
    }

    #[test]
    fn untracked_revisions_label_untracked_edits_as_pending() {
        use zg_engine::api::info::result::IndexStatus;
        // Edits the daemon never observed keep the may-be-stale signal.
        assert_eq!(
            super::untracked_revisions(Some(&observed_status(IndexStatus::Stale)), 1, 0),
            (1, 0)
        );
        // Equal scheduler revisions must still report one pending
        // revision once disk observes changes.
        assert_eq!(
            super::untracked_revisions(Some(&observed_status(IndexStatus::Stale)), 5, 5),
            (6, 5)
        );
    }

    #[test]
    fn untracked_revisions_label_unknown_and_failed_as_pending() {
        use zg_engine::api::info::result::IndexStatus;
        // Unavailable stats and failed files must not read as clean.
        for status in [
            IndexStatus::Failed,
            IndexStatus::Unknown,
            IndexStatus::RebuildRequired,
        ] {
            assert_eq!(
                super::untracked_revisions(Some(&observed_status(status)), 2, 2),
                (3, 2),
                "{status:?}"
            );
        }
    }

    #[test]
    fn untracked_revisions_do_not_claim_an_index_when_none_exists() {
        use zg_engine::api::info::result::IndexStatus;
        assert_eq!(
            super::untracked_revisions(Some(&observed_status(IndexStatus::Missing)), 1, 0),
            (0, 0)
        );
        assert_eq!(
            super::untracked_revisions(Some(&observed_status(IndexStatus::Uninitialized)), 3, 3),
            (0, 0)
        );
    }

    #[test]
    fn untracked_revisions_keep_raw_counters_without_a_validated_observation() {
        use zg_engine::api::info::result::IndexStatus;
        // A disabled policy and a missing snapshot have no disk truth to
        // reconcile against: the raw scheduler pair is reported unchanged.
        assert_eq!(
            super::untracked_revisions(Some(&observed_status(IndexStatus::Disabled)), 1, 0),
            (1, 0)
        );
        assert_eq!(super::untracked_revisions(None, 7, 4), (7, 4));
    }

    #[tokio::test]
    async fn snapshot_revisions_follow_watcher_ownership() {
        use zg_transport_mcp::IndexOperationProvider;

        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (_sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(FailingExecutor),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        let runtime = manager
            .runtime(root.clone(), &IndexOptions::default())
            .expect("runtime");
        let epoch = super::lock(&runtime.index_status).invalidate();
        assert!(super::lock(&runtime.index_status).record(epoch, &inspected_info(), None));
        runtime.dirty_revision.store(5, Ordering::Release);
        runtime.indexed_revision.store(3, Ordering::Release);
        // An owned runtime (watcher active) reports raw scheduler state.
        runtime.watcher_active.store(true, Ordering::Release);
        let tracked =
            IndexOperationProvider::runtime_snapshot(&manager, &root).expect("tracked runtime");
        assert_eq!((tracked.dirty_revision, tracked.indexed_revision), (5, 3));
        // A runtime without a watcher (for example after retirement, once a
        // later inspection re-records the snapshot) reconciles the same
        // counters against the recorded ready snapshot. Real retirement
        // runs require_reconciliation first, so the pair only becomes
        // derivable after that reinspection.
        runtime.watcher_active.store(false, Ordering::Release);
        let retired =
            IndexOperationProvider::runtime_snapshot(&manager, &root).expect("retired runtime");
        assert_eq!((retired.dirty_revision, retired.indexed_revision), (5, 5));
        // Without a validated snapshot there is no disk truth to derive
        // from: the raw pair is reported unchanged.
        super::lock(&runtime.index_status).invalidate();
        let unobserved =
            IndexOperationProvider::runtime_snapshot(&manager, &root).expect("runtime");
        assert_eq!(
            (unobserved.dirty_revision, unobserved.indexed_revision),
            (5, 3)
        );
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn out_of_band_index_publishes_reconciled_status_revisions() {
        use zg_engine::api::{
            index::options::{Device, EmbeddingModelSpec},
            info::result::IndexStatus,
        };
        use zg_transport_mcp::IndexOperationProvider;

        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        std::fs::write(root.join("a.py"), "def out_of_band():\n    return 1\n").expect("source");
        let engine = Arc::new(zg_engine::ZvecGrep::new());
        // A direct-mode build never goes through the daemon: it publishes
        // a generation the runtime below never observed (issue #104).
        engine
            .index(IndexOptions {
                root: Some(root.clone()),
                name: Some(format!("out-of-band-{}", uuid::Uuid::new_v4())),
                embedding: Some(EmbeddingModelSpec {
                    reference: "local/potion-code-16m-v2".into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: None,
                    device: Device::Cpu,
                }),
                ..IndexOptions::default()
            })
            .await
            .expect("out-of-band index");
        let manager = WorkspaceRuntimeManager::native(Arc::clone(&engine));
        let options = InfoOptions {
            root: Some(root.clone()),
            include_status: true,
        };
        // A read-only status inspection creates the runtime; the reported
        // revisions must match the published index instead of the initial
        // 1/0 pair, and agree with the status in the same response.
        let info = manager
            .info(&engine, options.clone())
            .await
            .expect("inspection");
        assert_eq!(info.index_status(), IndexStatus::Ready);
        let snapshot = IndexOperationProvider::runtime_snapshot(&manager, &root).expect("runtime");
        assert!(!snapshot.watcher_active);
        assert_eq!(
            snapshot.index_status.expect("status").status,
            IndexStatus::Ready
        );
        assert_eq!(snapshot.dirty_revision, snapshot.indexed_revision);
        assert!(snapshot.indexed_revision >= 1);
        // Untracked edits must keep the may-be-stale signal.
        std::fs::write(root.join("b.py"), "def untracked():\n    return 2\n").expect("edit");
        manager.info(&engine, options).await.expect("reinspection");
        let stale = IndexOperationProvider::runtime_snapshot(&manager, &root).expect("runtime");
        assert!(!stale.watcher_active);
        assert_eq!(
            stale.index_status.expect("status").status,
            IndexStatus::Stale
        );
        assert!(stale.dirty_revision > stale.indexed_revision);
        manager.shutdown_all().await.expect("shutdown");
        engine.close();
    }

    #[tokio::test]
    async fn failed_rebuild_invalidates_the_previous_status() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (_sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(FailingExecutor),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        let runtime = manager
            .runtime(root.clone(), &IndexOptions::default())
            .expect("runtime");
        let epoch = super::lock(&runtime.index_status).invalidate();
        assert!(super::lock(&runtime.index_status).record(epoch, &inspected_info(), None));
        let submitted = manager
            .submit_index(
                IndexOptions {
                    root: Some(root),
                    rebuild: true,
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("job result");
        assert_eq!(submitted.job.state, crate::job_scheduler::JobState::Failed);
        assert!(super::lock(&runtime.index_status).snapshot.is_none());
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn wait_refresh_propagates_job_failure() {
        let workspace = tempdir().expect("workspace");
        let (_sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(FailingExecutor),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        let error = manager
            .refresh_index(
                IndexOptions {
                    root: Some(workspace.path().to_path_buf()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect_err("failed refresh cannot report freshness");
        assert_eq!(error.code(), EngineError::INTERNAL);
        assert_eq!(error.message(), "fixture index failed");
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn search_refresh_execution_can_exceed_lock_timeout() {
        let request = zg_engine::api::context::ContextOptions {
            lock_timeout_ms: Some(1),
            ..Default::default()
        };
        super::wait_for_search_refresh(&request, async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(())
        })
        .await
        .expect("admitted work is not bounded by the lock timeout");
    }

    #[tokio::test]
    async fn search_refresh_can_cancel_non_resolving_work() {
        let signal = tokio_util::sync::CancellationToken::new();
        let request = zg_engine::api::context::ContextOptions {
            signal: Some(signal.clone()),
            ..Default::default()
        };
        let waiter = tokio::spawn(async move {
            super::wait_for_search_refresh::<()>(&request, std::future::pending()).await
        });
        tokio::task::yield_now().await;
        signal.cancel();
        let error = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("cancel stuck work")
            .expect("waiter")
            .expect_err("cancelled");
        assert_eq!(error.code(), EngineError::CANCELLED);
    }

    #[tokio::test]
    async fn waiting_search_bounds_external_workspace_lock_admission() {
        use zg_engine::{
            ZvecGrep,
            api::context::{ContextOptions, options::RefreshPolicy},
        };
        use zg_transport_mcp::IndexOperationProvider;
        let workspace = tempdir().expect("workspace");
        let home = workspace.path().join(".zvec-grep");
        std::fs::create_dir_all(home.join("locks")).expect("lock directory");
        std::fs::write(home.join("manifest.json"), "{}").expect("manifest marker");
        let writer = std::fs::File::create(home.join("locks/home")).expect("writer lock");
        writer.lock().expect("exclusive workspace lock");
        let engine = Arc::new(ZvecGrep::new());
        let manager = WorkspaceRuntimeManager::native(engine.clone());
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            manager.search(
                &engine,
                ContextOptions {
                    root: Some(workspace.path().to_path_buf()),
                    refresh: Some(RefreshPolicy::Wait),
                    lock_timeout_ms: Some(25),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("request timeout must cover the external file lock");
        assert_eq!(
            result.expect_err("writer is still active").code(),
            EngineError::RESOURCE_BUSY
        );
        drop(writer);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn background_refresh_returns_before_indexing_finishes() {
        let workspace = tempdir().expect("workspace");
        let (started, mut jobs) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        tokio::time::timeout(
            Duration::from_secs(2),
            manager.refresh_index(
                IndexOptions {
                    root: Some(workspace.path().to_path_buf()),
                    ..IndexOptions::default()
                },
                false,
            ),
        )
        .await
        .expect("background must return without a permit")
        .expect("scheduled");
        jobs.recv().await.expect("refresh should start");
        assert_eq!(manager.snapshot().jobs.running, 1);
        executor.release.add_permits(1);
        manager
            .inner
            .scheduler
            .wait_for_root_idle(&workspace.path().canonicalize().expect("root"))
            .await;
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn waiting_search_can_cancel_or_time_out_behind_a_running_job() {
        use zg_engine::{
            ZvecGrep,
            api::context::{ContextOptions, options::RefreshPolicy},
        };
        use zg_transport_mcp::IndexOperationProvider;
        let workspace = tempdir().expect("workspace");
        let (started, mut jobs) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        let root = workspace.path().canonicalize().expect("root");
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("submit writer");
        let running = jobs.recv().await.expect("writer running");
        let (progress, mut updates) = mpsc::unbounded_channel();
        let reporter = zg_engine::api::index::progress::IndexProgressReporter::new(move |event| {
            let _ = progress.send(event);
        });
        let signal = tokio_util::sync::CancellationToken::new();
        let request = ContextOptions {
            root: Some(root.clone()),
            refresh: Some(RefreshPolicy::Wait),
            signal: Some(signal.clone()),
            on_progress: Some(reporter),
            ..ContextOptions::default()
        };
        let waiting = tokio::spawn({
            let manager = manager.clone();
            async move { manager.search(&ZvecGrep::new(), request).await }
        });
        running.on_progress.expect("scheduler reporter").report(
            zg_engine::api::index::progress::IndexProgress {
                phase: zg_engine::api::index::progress::IndexProgressPhase::Indexing,
                files_total: Some(7),
                files_indexed: Some(2),
                files_failed: Some(0),
                detail: None,
                embedding: None,
            },
        );
        let event = tokio::time::timeout(Duration::from_secs(2), updates.recv())
            .await
            .expect("public Wait receives live progress")
            .expect("progress event");
        assert_eq!(event.files_total, Some(7));
        signal.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("cancel promptly")
            .expect("search task")
            .expect_err("cancelled search");
        assert_eq!(error.code(), EngineError::CANCELLED);
        let error = manager
            .search(
                &ZvecGrep::new(),
                ContextOptions {
                    root: Some(root.clone()),
                    refresh: Some(RefreshPolicy::Wait),
                    lock_timeout_ms: Some(10),
                    ..ContextOptions::default()
                },
            )
            .await
            .expect_err("bounded wait");
        assert_eq!(error.code(), EngineError::RESOURCE_BUSY);
        assert_eq!(
            manager.snapshot().jobs.running,
            1,
            "other callers' job remains active"
        );
        executor.release.add_permits(1);
        manager.inner.scheduler.wait_for_root_idle(&root).await;
        manager.shutdown_all().await.expect("shutdown");
    }

    /// Regression for jordigilh/zvec-grep#157: a churning watcher must never
    /// let a strict search hang without a bounded, distinguishable failure, and
    /// empty batches must never mark the workspace dirty.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn churning_watcher_bounds_search_admission_with_a_distinguishable_error() {
        use zg_engine::{
            ZvecGrep,
            api::context::{ContextOptions, options::RefreshPolicy},
        };
        use zg_transport_mcp::IndexOperationProvider;
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (started, mut jobs) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (sender, receiver) = mpsc::channel(64);
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        // Seed the runtime and its watch session with a gated background job
        // so the workspace stays permanently un-reconciled, like the incident.
        manager
            .refresh_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("background refresh schedules the gated writer");
        let _running = jobs.recv().await.expect("writer running");

        // Empty batches must never increment the dirty revision. A non-empty
        // batch follows the empty one through the same ordered channel, so
        // waiting for its dirty increment proves the empty batch was consumed
        // first; if it had contributed, the revision would jump by two.
        let before = manager.runtime_snapshot(&root);
        sender
            .send(WorkspaceChangeBatch {
                changes: Vec::new(),
            })
            .await
            .expect("empty batch delivered");
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert(PathBuf::from("src/lib.rs"))],
            })
            .await
            .expect("marking batch delivered");
        let settled = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager.runtime_snapshot(&root);
                if snapshot.dirty_revision > before.dirty_revision {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("marking batch must settle within the test window");
        assert_eq!(
            settled.dirty_revision,
            before.dirty_revision + 1,
            "empty watcher batches must not mark the workspace dirty"
        );
        assert!(
            settled.watcher_batches > before.watcher_batches,
            "dirty batches must be observable in the watcher_batches counter"
        );

        // Flood genuine batches, mimicking a self-triggering watcher.
        let flooder = {
            let sender = sender.clone();
            tokio::spawn(async move {
                for _ in 0..200 {
                    let _ = sender
                        .send(WorkspaceChangeBatch {
                            changes: vec![WorkspaceChange::Upsert(PathBuf::from("src/lib.rs"))],
                        })
                        .await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
        };

        // The strict search must fail fast with the pinned bounded error.
        let started_at = std::time::Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            manager.search(
                &ZvecGrep::new(),
                ContextOptions {
                    root: Some(root.clone()),
                    refresh: Some(RefreshPolicy::Wait),
                    lock_timeout_ms: Some(50),
                    ..ContextOptions::default()
                },
            ),
        )
        .await
        .expect("admission failure must be bounded in time")
        .expect_err("churning watcher starves strict admission");
        assert_eq!(error.code(), EngineError::RESOURCE_BUSY);
        assert_eq!(
            error.message(),
            "timed out waiting for search refresh admission"
        );
        assert!(
            started_at.elapsed() < Duration::from_secs(1),
            "the admission failure must resolve at the lock timeout, not the test window"
        );
        flooder.abort();
        // The flood queued gated watch jobs; release all of them so the root
        // can drain, otherwise wait_for_root_idle would block forever.
        executor.release.add_permits(1_000);
        let drained = tokio::time::timeout(
            Duration::from_secs(5),
            manager.inner.scheduler.wait_for_root_idle(&root),
        )
        .await;
        assert!(
            drained.is_ok(),
            "releasing the gate must drain the queued watch jobs"
        );
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn wait_refresh_returns_after_its_generation_and_leaves_successors_queued() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (started, mut jobs) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        let options = IndexOptions {
            root: Some(root.clone()),
            ..IndexOptions::default()
        };
        manager
            .submit_index(options.clone(), false)
            .await
            .expect("initial job");
        jobs.recv().await.expect("initial job started");
        let waiting_manager = manager.clone();
        let waiting =
            tokio::spawn(async move { waiting_manager.refresh_index(options, true).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !manager.runtime_snapshot(&root).watcher_active {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("refresh waits for the running job after flushing its watcher");
        assert!(!waiting.is_finished());
        executor.release.add_permits(1);
        let refresh = jobs.recv().await.expect("refresh started");
        assert_eq!(refresh.changes, [IndexChange::Rescan]);
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert(PathBuf::from("late.rs"))],
            })
            .await
            .expect("watcher event");
        tokio::time::timeout(Duration::from_secs(2), async {
            while manager.snapshot().jobs.queued == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watcher successor should queue");
        executor.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("wait finishes after its captured generation")
            .expect("task")
            .expect("fresh");
        assert!(
            manager.snapshot().jobs.running + manager.snapshot().jobs.queued > 0,
            "watcher successor remains for the next serialized refresh"
        );
        executor.release.add_permits(1);
        manager.inner.scheduler.wait_for_root_idle(&root).await;
        assert_eq!(manager.snapshot().jobs.running, 0);
        assert_eq!(manager.snapshot().jobs.queued, 0);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn successful_index_starts_one_watcher_and_changes_submit_a_narrow_job() {
        let workspace = tempdir().expect("workspace should be created");
        let canonical_root = std::fs::canonicalize(workspace.path()).expect("root should resolve");
        let executor = Arc::new(RecordingExecutor::default());
        let (sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig::default(),
        );

        let indexed = manager
            .submit_index(
                IndexOptions {
                    root: Some(workspace.path().to_path_buf()),
                    name: Some("explicit-workspace-name".into()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("index should complete");
        assert_eq!(indexed.job.canonical_root, canonical_root);
        assert_eq!(manager.snapshot().active_runtimes, 1);
        assert!(manager.runtime_snapshot(&canonical_root).watcher_active);
        let runtime = manager
            .runtime(canonical_root.clone(), &IndexOptions::default())
            .expect("runtime");
        assert!(super::lock(&runtime.index_template).name.is_none());
        assert_eq!(
            watchers
                .watches
                .lock()
                .expect("watches should be readable")
                .len(),
            1
        );

        let epoch = super::lock(&runtime.index_status).invalidate();
        assert!(super::lock(&runtime.index_status).record(epoch, &inspected_info(), None));

        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert(PathBuf::from("src/lib.rs"))],
            })
            .await
            .expect("watch change should be delivered");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if executor
                    .calls
                    .lock()
                    .expect("calls should be readable")
                    .len()
                    == 2
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watch index should run");
        assert!(super::lock(&runtime.index_status).snapshot.is_none());
        {
            let calls = executor.calls.lock().expect("calls should be readable");
            assert_eq!(calls[0].name.as_deref(), Some("explicit-workspace-name"));
            assert!(calls[1].name.is_none());
            assert_eq!(
                calls[1].changes,
                [IndexChange::Upsert(PathBuf::from("src/lib.rs"))]
            );
        }

        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Rescan],
            })
            .await
            .expect("reconcile should be delivered");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if executor
                    .calls
                    .lock()
                    .expect("calls should be readable")
                    .len()
                    == 3
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reconcile index should run");
        assert_eq!(
            executor.calls.lock().expect("calls should be readable")[2].changes,
            [IndexChange::Rescan]
        );
    }

    async fn assert_nested_index_after_parent_query(rebuild: bool) {
        use zg_engine::{
            ZvecGrep,
            api::{
                context::{
                    ContextOptions,
                    options::{ContextRoute, ContextRouteMode, RefreshPolicy},
                },
                index::options::{Device, EmbeddingModelSpec, ScanRulesUpdate},
            },
        };
        use zg_transport_mcp::IndexOperationProvider;

        let directory = tempdir().expect("nested workspaces");
        let root = std::fs::canonicalize(directory.path()).expect("parent root");
        let child = root.join("sub");
        std::fs::create_dir(root.join("docs")).expect("parent sources");
        std::fs::create_dir_all(child.join("src")).expect("child sources");
        let engine = Arc::new(ZvecGrep::new());
        let mut options = IndexOptions {
            root: Some(root.clone()),
            name: Some(format!("nested-parent-{}", uuid::Uuid::new_v4())),
            embedding: Some(EmbeddingModelSpec {
                reference: "local/potion-retrieval-32m".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Cpu,
            }),
            scan: ScanRulesUpdate {
                globs: Some(vec!["docs/**".into()]),
                ..ScanRulesUpdate::default()
            },
            ..IndexOptions::default()
        };
        engine.index(options.clone()).await.expect("parent index");
        let manager = WorkspaceRuntimeManager::native(Arc::clone(&engine));
        let result = IndexOperationProvider::search(
            &manager,
            &engine,
            ContextOptions {
                root: Some(child.clone()),
                routes: vec![ContextRoute {
                    mode: ContextRouteMode::Fts,
                    query: "needle".into(),
                }],
                refresh: Some(RefreshPolicy::Wait),
                auto_update: false,
                ..ContextOptions::default()
            },
        )
        .await
        .expect("query discovers and refreshes parent index");
        assert_eq!(result.root, root);
        assert_eq!(manager.snapshot().active_runtimes, 1);
        let parent_manifest = root.join(".zvec-grep/manifest.json");
        let before = std::fs::read(&parent_manifest).expect("parent manifest");

        options.root = Some(child.clone());
        options.name = Some(format!("nested-child-{}", uuid::Uuid::new_v4()));
        options.embedding.as_mut().expect("child model").reference =
            "local/potion-code-16m-v2".into();
        options.scan.globs = Some(vec!["src/**".into()]);
        options.rebuild = rebuild;
        let indexed = manager
            .submit_index(options, true)
            .await
            .expect("child submission");
        assert_eq!(
            indexed.job.state,
            super::JobState::Succeeded,
            "{:?}",
            indexed.job.error
        );
        assert_eq!(indexed.job.canonical_root, child);
        assert!(child.join(".zvec-grep/manifest.json").is_file());
        assert_eq!(
            std::fs::read(parent_manifest).expect("parent manifest unchanged"),
            before
        );
        assert_eq!(
            engine
                .info(InfoOptions {
                    root: Some(child.clone()),
                    include_status: false
                })
                .await
                .expect("child info")
                .root,
            child
        );
        assert_eq!(manager.snapshot().active_runtimes, 2);
        manager.shutdown_all().await.expect("runtime shutdown");
        engine.close();
    }

    #[tokio::test]
    async fn nested_index_after_parent_query_uses_child_root() {
        assert_nested_index_after_parent_query(false).await;
    }

    #[tokio::test]
    async fn nested_index_rebuild_after_parent_query_keeps_parent() {
        assert_nested_index_after_parent_query(true).await;
    }

    #[tokio::test]
    async fn failed_index_keeps_the_runtime_visible_without_starting_a_watcher() {
        let workspace = tempdir().expect("workspace should be created");
        let (_sender, receiver) = mpsc::channel(1);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(FailingExecutor),
            watchers.clone(),
            SchedulerConfig::default(),
        );

        let failed = manager
            .submit_index(
                IndexOptions {
                    root: Some(workspace.path().to_path_buf()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("failed job should remain inspectable");

        assert_eq!(failed.job.state, crate::job_scheduler::JobState::Failed);
        assert_eq!(manager.snapshot().active_runtimes, 1);
        assert!(
            watchers
                .watches
                .lock()
                .expect("watches should be readable")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn drop_stops_the_watcher_releases_the_runtime_and_then_drops_storage() {
        let workspace = tempdir().expect("workspace should be created");
        let executor = Arc::new(RecordingExecutor::default());
        let (_sender, receiver) = mpsc::channel(1);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig::default(),
        );
        let indexed = manager
            .submit_index(
                IndexOptions {
                    root: Some(workspace.path().to_path_buf()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("index should activate the runtime");

        let removed = manager
            .drop_index(InfoOptions {
                root: Some(workspace.path().to_path_buf()),
                include_status: false,
            })
            .await
            .expect("drop should complete");

        assert!(removed);
        assert_eq!(watchers.closes.load(Ordering::Acquire), 1);
        assert_eq!(executor.drops.load(Ordering::Acquire), 1);
        assert_eq!(manager.snapshot().active_runtimes, 0);
        assert!(manager.job_for_root(&indexed.job.canonical_root).is_none());
        assert!(matches!(
            manager.inner.scheduler.wait(indexed.job.id).await,
            Err(crate::job_scheduler::SchedulerError::UnknownJob(_))
        ));
    }

    #[tokio::test]
    async fn shutdown_closes_all_watchers_and_rejects_later_jobs() {
        let workspace = tempdir().expect("workspace should be created");
        let executor = Arc::new(RecordingExecutor::default());
        let (_sender, receiver) = mpsc::channel(1);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager =
            WorkspaceRuntimeManager::new(executor, watchers.clone(), SchedulerConfig::default());
        let options = IndexOptions {
            root: Some(workspace.path().to_path_buf()),
            ..IndexOptions::default()
        };
        manager
            .submit_index(options.clone(), true)
            .await
            .expect("index should activate a watcher");

        manager.shutdown_all().await.expect("shutdown should drain");

        assert_eq!(watchers.closes.load(Ordering::Acquire), 1);
        assert_eq!(manager.snapshot().active_runtimes, 0);
        assert!(manager.submit_index(options, false).await.is_err());
    }
    #[tokio::test]
    async fn manual_updates_replace_the_watcher_once_without_replaying_configuration() {
        use zg_engine::api::index::options::ScanRulesUpdate;
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let executor = Arc::new(RecordingExecutor::default());
        let (sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig::default(),
        );
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("initial index");
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    rebuild: true,
                    reset_paths: true,
                    allow_remote: true,
                    authorized_remote: vec![zg_engine::authorization::IndexAuthorization {
                        root: root.clone(),
                        workspace_roots: vec![root.clone()],
                        model: "qwen/text-embedding-v4".into(),
                        endpoint: "https://once.example.test/embedding".into(),
                        endpoint_host: "once.example.test".into(),
                    }],
                    scan: ScanRulesUpdate {
                        globs: Some(vec!["*.rs".into()]),
                        hidden: Some(false),
                        max_depth: Some(None),
                        ..ScanRulesUpdate::default()
                    },
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("manual reconfiguration");
        assert_eq!(watchers.watches.lock().expect("watches").len(), 2);
        assert_eq!(watchers.closes.load(Ordering::Acquire), 1);
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert("changed.rs".into())],
            })
            .await
            .expect("watch change");
        tokio::time::timeout(Duration::from_secs(2), async {
            while executor.calls.lock().expect("calls").len() < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watch job starts");
        manager.inner.scheduler.wait_for_root_idle(&root).await;
        {
            let calls = executor.calls.lock().expect("calls");
            let watched = &calls[2];
            assert_eq!(watched.scan, ScanRulesUpdate::default());
            assert!(!watched.rebuild);
            assert!(!watched.reset_paths);
            assert!(!watched.allow_remote);
            assert!(watched.authorized_remote.is_empty());
            assert_eq!(
                watched.changes,
                vec![IndexChange::Upsert("changed.rs".into())]
            );
        }
        assert_eq!(
            watchers.watches.lock().expect("watches").len(),
            2,
            "watch completion must not restart its own session"
        );
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn pending_policy_retries_after_a_busy_successor_without_losing_the_old_watcher() {
        use zg_engine::api::index::options::ScanRulesUpdate;
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (started, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(BusyWatcherFactory {
            inner: ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            },
            busy: AtomicBool::new(false),
            blocked: tokio::sync::Notify::new(),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig::default(),
        );
        let runtime = manager
            .runtime(root.clone(), &IndexOptions::default())
            .expect("runtime");
        manager
            .ensure_watching(Arc::clone(&runtime))
            .await
            .expect("old watcher");
        watchers.busy.store(true, Ordering::Release);
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    embedding_concurrency: Some(5),
                    scan: ScanRulesUpdate {
                        hidden: Some(true),
                        ..ScanRulesUpdate::default()
                    },
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("manual reconfiguration");
        calls.recv().await.expect("manual writer starts");
        let successor = manager
            .inner
            .scheduler
            .submit(
                root.clone(),
                IndexOptions {
                    root: Some(root.clone()),
                    changes: vec![IndexChange::Rescan],
                    ..IndexOptions::default()
                },
                crate::job_scheduler::JobReason::Watch,
            )
            .expect("watch successor");
        executor.release.add_permits(1);
        calls.recv().await.expect("successor starts");
        tokio::time::timeout(Duration::from_secs(2), watchers.blocked.notified())
            .await
            .expect("policy refresh observes busy writer");
        assert_eq!(watchers.inner.closes.load(Ordering::Acquire), 0);
        assert!(super::lock(&runtime.pending_watcher_configuration).is_some());
        watchers.busy.store(false, Ordering::Release);
        executor.release.add_permits(1);
        manager
            .inner
            .scheduler
            .wait(successor.job.id)
            .await
            .expect("successor completes");
        tokio::time::timeout(Duration::from_secs(2), async {
            while watchers.inner.watches.lock().expect("watches").len() < 2
                || super::lock(&runtime.pending_watcher_configuration).is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pending policy is retried after idle");
        assert_eq!(watchers.inner.closes.load(Ordering::Acquire), 1);
        assert_eq!(
            super::lock(&runtime.index_template).embedding_concurrency,
            Some(5)
        );
        assert!(super::lock(&runtime.pending_watcher_configuration).is_none());
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn failed_manual_update_preserves_the_live_watcher_and_execution_template() {
        use zg_engine::api::index::options::ScanRulesUpdate;
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let executor = Arc::new(RecordingExecutor::default());
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig::default(),
        );
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    embedding_concurrency: Some(2),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("initial index");
        executor.fail.store(true, Ordering::Release);
        let failed = manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    embedding_concurrency: Some(99),
                    scan: ScanRulesUpdate {
                        hidden: Some(true),
                        ..ScanRulesUpdate::default()
                    },
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("failed result");
        assert_eq!(failed.job.state, crate::job_scheduler::JobState::Failed);
        assert_eq!(watchers.watches.lock().expect("watches").len(), 1);
        assert_eq!(watchers.closes.load(Ordering::Acquire), 0);
        let runtime = manager
            .runtime(root.clone(), &IndexOptions::default())
            .expect("runtime");
        assert_eq!(
            super::lock(&runtime.index_template).embedding_concurrency,
            Some(2)
        );
        assert!(manager.runtime_snapshot(&root).watcher_active);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn fts_only_wait_search_survives_an_incompatible_refresh() {
        use zg_engine::{
            ZvecGrep,
            api::{
                context::{
                    ContextOptions,
                    options::{ContextRoute, ContextRouteMode, RefreshPolicy},
                },
                index::options::{Device, EmbeddingModelSpec},
            },
        };
        use zg_transport_mcp::IndexOperationProvider;

        let directory = tempdir().expect("workspace");
        let root = std::fs::canonicalize(directory.path()).expect("root");
        std::fs::write(root.join("notes.txt"), "orchard vines and orchard rows").expect("source");
        let engine = Arc::new(ZvecGrep::new());
        engine
            .index(IndexOptions {
                root: Some(root.clone()),
                embedding: Some(EmbeddingModelSpec {
                    reference: "local/potion-code-16m-v2".into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: None,
                    device: Device::Cpu,
                }),
                ..IndexOptions::default()
            })
            .await
            .expect("index");
        // Simulate a generation recorded by a foreign embedding runtime.
        rewrite_manifest_field(&root, "embeddings.0.backend", "onnx-cpu");
        rewrite_manifest_field(&root, "embeddings.0.dtype", "q8");
        // A changed workspace makes a wait-for-fresh request attempt an
        // incremental refresh of the incompatible generation.
        std::fs::write(root.join("extra.txt"), "orchard rows extended").expect("changed source");
        let manager = WorkspaceRuntimeManager::native(Arc::clone(&engine));
        let wait_search = |mode: ContextRouteMode| {
            IndexOperationProvider::search(
                &manager,
                &engine,
                ContextOptions {
                    root: Some(root.clone()),
                    routes: vec![ContextRoute {
                        mode,
                        query: "orchard".into(),
                    }],
                    refresh: Some(RefreshPolicy::Wait),
                    auto_update: false,
                    ..ContextOptions::default()
                },
            )
        };
        // FTS-only retrieval survives the failed refresh and serves the stored
        // full-text results instead of failing the wait-for-fresh query, and
        // the reply reports the stored generation rather than freshness.
        let result = wait_search(ContextRouteMode::Fts)
            .await
            .expect("fts-only wait serves stored results despite the incompatible generation");
        assert!(!result.items.is_empty());
        assert_eq!(
            result.freshness.as_deref(),
            Some("served_from_current_index")
        );
        assert_eq!(result.background_refresh.as_deref(), Some("failed"));
        // The first wait search activated the resident watcher, so the calls
        // below deterministically take the known-runtime arm.
        assert!(
            manager.runtime_snapshot(&root).watcher_active,
            "the first wait search activates the resident watcher"
        );
        // Vector requests keep the hard refusal: they cannot mix embeddings
        // across runtimes, even when a fresh refresh is requested.
        let error = wait_search(ContextRouteMode::Vector)
            .await
            .expect_err("vector wait query must still refuse");
        assert_eq!(error.code(), EngineError::INDEX_BACKEND_MISMATCH);
        // The resident arm (known runtime, watcher active) must swallow the
        // same mismatch for a later FTS-only wait query after more changes.
        // The vector refusal above proves the dirty state still triggers a
        // refresh attempt, so the FTS call below exercises a real swallow.
        std::fs::write(root.join("more.txt"), "orchard rows again").expect("changed source");
        let error = wait_search(ContextRouteMode::Vector)
            .await
            .expect_err("resident vector wait query must still refuse");
        assert_eq!(error.code(), EngineError::INDEX_BACKEND_MISMATCH);
        let result = wait_search(ContextRouteMode::Fts)
            .await
            .expect("resident fts-only wait serves stored results");
        assert!(!result.items.is_empty());
        assert_eq!(
            result.freshness.as_deref(),
            Some("served_from_current_index")
        );
        assert_eq!(result.background_refresh.as_deref(), Some("failed"));
        manager.shutdown_all().await.expect("shutdown");
        engine.close();
    }

    #[tokio::test]
    async fn fts_only_wait_search_still_fails_on_other_refresh_errors() {
        use zg_engine::{
            ZvecGrep,
            api::{
                context::{
                    ContextOptions,
                    options::{ContextRoute, ContextRouteMode, RefreshPolicy},
                },
                index::options::{Device, EmbeddingModelSpec},
            },
        };
        use zg_transport_mcp::IndexOperationProvider;

        let directory = tempdir().expect("workspace");
        let root = std::fs::canonicalize(directory.path()).expect("root");
        std::fs::write(root.join("notes.txt"), "orchard vines and orchard rows").expect("source");
        let engine = Arc::new(ZvecGrep::new());
        engine
            .index(IndexOptions {
                root: Some(root.clone()),
                embedding: Some(EmbeddingModelSpec {
                    reference: "local/potion-code-16m-v2".into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: None,
                    device: Device::Cpu,
                }),
                ..IndexOptions::default()
            })
            .await
            .expect("index");
        // A changed workspace makes a wait-for-fresh request attempt an
        // incremental refresh. Rewriting the stored model to a reference the
        // catalog cannot resolve makes that refresh fail with an error that is
        // not the terminal backend mismatch, so it must propagate even for an
        // FTS-only request: only the identity mismatch is swallowable.
        rewrite_manifest_field(&root, "embeddings.0.model.name", "does-not-exist");
        rewrite_manifest_field(&root, "embeddingRoutes.text", "local/does-not-exist");
        std::fs::write(root.join("extra.txt"), "orchard rows extended").expect("changed source");
        let manager = WorkspaceRuntimeManager::native(Arc::clone(&engine));
        let error = IndexOperationProvider::search(
            &manager,
            &engine,
            ContextOptions {
                root: Some(root.clone()),
                routes: vec![ContextRoute {
                    mode: ContextRouteMode::Fts,
                    query: "orchard".into(),
                }],
                refresh: Some(RefreshPolicy::Wait),
                auto_update: false,
                ..ContextOptions::default()
            },
        )
        .await
        .expect_err("other refresh errors must fail the wait query");
        assert_ne!(error.code(), EngineError::INDEX_BACKEND_MISMATCH);
        assert!(
            error.message().contains("does-not-exist"),
            "{}",
            error.message()
        );
        manager.shutdown_all().await.expect("shutdown");
        engine.close();
    }

    /// Simulates a generation recorded by another runtime, or a corrupt model
    /// reference, by rewriting one manifest field on disk. The field is a
    /// dotted JSON path relative to the manifest root; a path segment named
    /// `embeddings` must be followed by the array index to rewrite.
    fn rewrite_manifest_field(root: &std::path::Path, field: &str, value: &str) {
        let path = root.join(".zvec-grep/manifest.json");
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("manifest"))
                .expect("manifest json");
        let mut steps = field.split('.');
        let mut target = &mut json;
        while let Some(step) = steps.next() {
            target = if step == "embeddings" {
                let index: usize = steps
                    .next()
                    .expect("embeddings index")
                    .parse()
                    .expect("index");
                target
                    .get_mut("embeddings")
                    .expect("embeddings array")
                    .get_mut(index)
                    .expect("embedding entry")
            } else {
                target
                    .get_mut(step)
                    .unwrap_or_else(|| panic!("manifest field {field} is missing"))
            };
        }
        *target = serde_json::Value::String(value.to_owned());
        std::fs::write(&path, json.to_string()).expect("rewrite manifest");
    }

    mod freshness;
    mod lifecycle;

    mod wait_refresh_fts {
        use super::super::is_swallowable_wait_refresh_error;

        #[test]
        fn only_an_fts_only_backend_mismatch_is_swallowable() {
            let mismatch = zg_engine::EngineError::index_backend_mismatch("foreign runtime");
            let other = zg_engine::EngineError::internal("fixture index failed");
            assert!(is_swallowable_wait_refresh_error(true, &mismatch));
            assert!(!is_swallowable_wait_refresh_error(false, &mismatch));
            assert!(!is_swallowable_wait_refresh_error(true, &other));
            assert!(!is_swallowable_wait_refresh_error(false, &other));
        }
    }
}
