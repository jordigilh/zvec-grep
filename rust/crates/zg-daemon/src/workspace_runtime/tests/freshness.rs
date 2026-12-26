use super::*;
use crate::job_scheduler::{JobReason, JobState};
use crate::workspace_runtime::seed_admissible;
use zg_engine::api::index::options::WorkspaceDeltaProbe;

fn fixture(
    executor: Arc<dyn IndexExecutor>,
) -> (WorkspaceRuntimeManager, mpsc::Sender<WorkspaceChangeBatch>) {
    fixture_with(executor, SchedulerConfig::default())
}

fn fixture_with(
    executor: Arc<dyn IndexExecutor>,
    scheduler_config: SchedulerConfig,
) -> (WorkspaceRuntimeManager, mpsc::Sender<WorkspaceChangeBatch>) {
    let (sender, receiver) = mpsc::channel(8);
    (
        WorkspaceRuntimeManager::new(
            executor,
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            scheduler_config,
        ),
        sender,
    )
}

async fn deliver(
    manager: &WorkspaceRuntimeManager,
    sender: &mpsc::Sender<WorkspaceChangeBatch>,
    root: &std::path::Path,
    change: WorkspaceChange,
) {
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![change],
        })
        .await
        .expect("event");
    let runtime = manager
        .runtime(root.to_path_buf(), &IndexOptions::default())
        .expect("runtime");
    manager.flush_watcher(&runtime).await.expect("flush");
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
}

#[tokio::test]
async fn repeated_clean_refreshes_and_narrow_changes_do_not_rescan() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("first reconcile")
    );
    for wait in [true, false, true, false] {
        assert!(
            !manager
                .refresh_index(options.clone(), wait)
                .await
                .expect("clean")
        );
    }
    assert_eq!(executor.calls.lock().expect("calls").len(), 1);
    deliver(
        &manager,
        &sender,
        &root,
        WorkspaceChange::Upsert("changed.rs".into()),
    )
    .await;
    assert!(
        !manager
            .refresh_index(options.clone(), true)
            .await
            .expect("narrow change indexed")
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[1].changes,
        [IndexChange::Upsert("changed.rs".into())]
    );
    deliver(&manager, &sender, &root, WorkspaceChange::Rescan).await;
    assert!(
        !manager
            .refresh_index(options, true)
            .await
            .expect("watcher rescan is sufficient")
    );
    assert_eq!(executor.calls.lock().expect("calls").len(), 3);
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn a_clean_persisted_index_is_proven_without_submitting_a_rescan() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    *executor.probe.lock().expect("probe should be writable") = Some(WorkspaceDeltaProbe::Ready);
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root),
        ..IndexOptions::default()
    };

    assert!(
        !manager
            .refresh_index(options.clone(), true)
            .await
            .expect("clean probe")
    );
    assert!(executor.calls.lock().expect("calls").is_empty());
    assert!(
        !manager
            .refresh_index(options, true)
            .await
            .expect("clean proof reuse")
    );
    assert!(executor.calls.lock().expect("calls").is_empty());
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn a_stale_probe_submits_one_full_diff_refresh() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    *executor.probe.lock().expect("probe should be writable") =
        Some(WorkspaceDeltaProbe::NotSeedable);
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root),
        ..IndexOptions::default()
    };

    assert!(
        manager
            .refresh_index(options, true)
            .await
            .expect("stale probe refresh")
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[0].changes,
        [IndexChange::Rescan]
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn resident_refresh_rechecks_persisted_status_before_reusing_clean_proof() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    *executor.probe.lock().expect("probe should be writable") = Some(WorkspaceDeltaProbe::Ready);
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root),
        ..IndexOptions::default()
    };

    assert!(
        !manager
            .refresh_index(options.clone(), true)
            .await
            .expect("initial clean proof")
    );
    *executor.probe.lock().expect("probe should be writable") =
        Some(WorkspaceDeltaProbe::NotSeedable);
    assert!(
        manager
            .refresh_index(options, true)
            .await
            .expect("stale resident proof refresh")
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[0].changes,
        [IndexChange::Rescan]
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn strict_wait_refresh_is_not_starved_by_a_queued_background_refresh() {
    let workspace = tempdir().expect("workspace");
    let root_a = workspace.path().join("a");
    let root_b = workspace.path().join("b");
    let root_c = workspace.path().join("c");
    std::fs::create_dir_all(&root_a).expect("root a");
    std::fs::create_dir_all(&root_b).expect("root b");
    std::fs::create_dir_all(&root_c).expect("root c");
    let root_a = root_a.canonicalize().expect("root a");
    let root_b = root_b.canonicalize().expect("root b");
    let root_c = root_c.canonicalize().expect("root c");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture_with(
        executor.clone(),
        SchedulerConfig {
            concurrency: 1,
            queue_capacity: 8,
            ..SchedulerConfig::default()
        },
    );
    // A background refresh on root A occupies the single running slot.
    assert!(
        manager
            .refresh_index(
                IndexOptions {
                    root: Some(root_a.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("background a")
    );
    jobs.recv().await.expect("root a running");
    // A second background refresh queues behind it.
    assert!(
        manager
            .refresh_index(
                IndexOptions {
                    root: Some(root_b.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("background b")
    );
    // The strict wait refresh on root C is submitted last but must not
    // wait behind root B's queued job.
    let strict = tokio::spawn({
        let manager = manager.clone();
        let root_c = root_c.clone();
        async move {
            manager
                .refresh_index(
                    IndexOptions {
                        root: Some(root_c.clone()),
                        ..IndexOptions::default()
                    },
                    true,
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while manager
            .inner
            .scheduler
            .get_by_root(&root_c)
            .is_none_or(|job| job.state == JobState::Succeeded)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("strict job queued");
    executor.release.add_permits(1);
    let next = tokio::time::timeout(Duration::from_secs(2), jobs.recv())
        .await
        .expect("next job starts within the budget")
        .expect("job options");
    assert_eq!(
        next.root.as_deref(),
        Some(root_c.as_path()),
        "the strict refresh must start before the earlier queued background job"
    );
    executor.release.add_permits(2);
    assert!(strict.await.expect("strict task").expect("strict refresh"));
    let background = tokio::time::timeout(Duration::from_secs(2), jobs.recv())
        .await
        .expect("background b completes")
        .expect("job options");
    assert_eq!(
        background.root.as_deref(),
        Some(root_b.as_path()),
        "the queued background refresh must still run after the strict job"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test(start_paused = true)]
async fn watcher_batches_debounce_into_one_job_per_quiet_window() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, sender) = fixture_with(
        executor.clone(),
        SchedulerConfig {
            watch_debounce_ms: 250,
            watch_debounce_max_delay_ms: 1_000,
            ..SchedulerConfig::default()
        },
    );
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial refresh");
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let before = runtime.dirty_revision.load(Ordering::Acquire);
    for name in ["a.rs", "b.rs", "c.rs"] {
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert(name.into())],
            })
            .await
            .expect("event");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Dirty accounting happens at receipt, not at the debounced flush.
    assert_eq!(
        runtime.dirty_revision.load(Ordering::Acquire),
        before + 3,
        "every batch must mark the workspace dirty immediately"
    );
    assert_eq!(
        executor.calls.lock().expect("calls").len(),
        1,
        "no watch job may be submitted inside the quiet window"
    );
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert_eq!(
        executor.calls.lock().expect("calls").len(),
        2,
        "the debounced window must coalesce the three batches into one job"
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[1].changes,
        [
            IndexChange::Upsert("a.rs".into()),
            IndexChange::Upsert("b.rs".into()),
            IndexChange::Upsert("c.rs".into()),
        ]
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test(start_paused = true)]
async fn the_debounce_cap_flushes_during_continuous_churn() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    // A quiet window that continuous churn keeps pushing out (sends every
    // 100 ms against a 250 ms window), so only the 1 s cap can flush.
    let (manager, sender) = fixture_with(
        executor.clone(),
        SchedulerConfig {
            watch_debounce_ms: 250,
            watch_debounce_max_delay_ms: 1_000,
            ..SchedulerConfig::default()
        },
    );
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial refresh");
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let before = runtime.dirty_revision.load(Ordering::Acquire);
    for index in 0..12 {
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert(format!("churn-{index}.rs").into())],
            })
            .await
            .expect("event");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Twelve sends span 1.1 s: the quiet window never elapses between
    // sends, so the second job proves the cap (first batch at t=0, cap
    // deadline t=1 s) fired mid-stream.
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    {
        let calls = executor.calls.lock().expect("calls");
        assert_eq!(
            calls.len(),
            2,
            "the max-delay cap must flush the buffer while the quiet window is still being pushed out"
        );
        assert!(
            calls[1].changes.len() >= 9,
            "the cap flush must carry the batches accumulated up to the deadline"
        );
    }
    assert_eq!(
        runtime.dirty_revision.load(Ordering::Acquire),
        before + 12,
        "every churn batch must mark the workspace dirty at receipt"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test(start_paused = true)]
async fn flushing_a_watcher_submits_the_debounced_buffer_immediately() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, sender) = fixture_with(
        executor.clone(),
        SchedulerConfig {
            watch_debounce_ms: 5_000,
            watch_debounce_max_delay_ms: 30_000,
            ..SchedulerConfig::default()
        },
    );
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial refresh");
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("buffered.rs".into())],
        })
        .await
        .expect("event");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        executor.calls.lock().expect("calls").len(),
        1,
        "the batch is still buffered inside the window"
    );
    // A strict search's flush_watcher barrier must never wait behind the
    // window: the buffer is submitted before the barrier is acknowledged.
    manager.flush_watcher(&runtime).await.expect("flush");
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert_eq!(
        executor.calls.lock().expect("calls").len(),
        2,
        "the barrier must flush the debounce buffer immediately"
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[1].changes,
        [IndexChange::Upsert("buffered.rs".into())]
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[expect(
    clippy::too_many_lines,
    reason = "the fixture setup spans three roots; the scenario reads as one linear flow"
)]
#[tokio::test]
async fn a_strict_wait_joining_a_queued_root_job_is_promoted_and_fails_fast() {
    let workspace = tempdir().expect("workspace");
    let root_a = workspace.path().join("a");
    let root_b = workspace.path().join("b");
    let root_c = workspace.path().join("c");
    std::fs::create_dir_all(&root_a).expect("root a");
    std::fs::create_dir_all(&root_b).expect("root b");
    std::fs::create_dir_all(&root_c).expect("root c");
    let root_a = root_a.canonicalize().expect("root a");
    let root_b = root_b.canonicalize().expect("root b");
    let root_c = root_c.canonicalize().expect("root c");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture_with(
        executor.clone(),
        SchedulerConfig {
            concurrency: 1,
            queue_capacity: 8,
            ..SchedulerConfig::default()
        },
    );
    // Root A occupies the single running slot.
    assert!(
        manager
            .refresh_index(
                IndexOptions {
                    root: Some(root_a.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("background a")
    );
    jobs.recv().await.expect("root a running");
    // Root B's background refresh queues behind it.
    assert!(
        manager
            .refresh_index(
                IndexOptions {
                    root: Some(root_b.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("background b")
    );
    // A strict search on root B joins its own queued job; with the slot
    // held by root A's gated job it must fail fast within the start
    // budget, not hang to the caller's admission budget.
    let strict = tokio::spawn({
        let manager = manager.clone();
        let root_b = root_b.clone();
        async move {
            manager
                .refresh_index(
                    IndexOptions {
                        root: Some(root_b),
                        lock_timeout_ms: Some(100),
                        ..IndexOptions::default()
                    },
                    true,
                )
                .await
        }
    });
    let started_at = std::time::Instant::now();
    let error = strict
        .await
        .expect("strict task")
        .expect_err("fail fast behind the occupied slot");
    assert_eq!(error.code(), EngineError::RESOURCE_BUSY);
    assert_eq!(
        error.message(),
        "timed out waiting for search refresh admission"
    );
    assert!(
        started_at.elapsed() < std::time::Duration::from_secs(5),
        "the joined-job path must fail at the start budget, not the full budget"
    );
    // Once the slot frees, root B's promoted job must run before a
    // background job queued on root C behind it.
    assert!(
        manager
            .refresh_index(
                IndexOptions {
                    root: Some(root_c),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("background c")
    );
    executor.release.add_permits(3);
    let next = tokio::time::timeout(Duration::from_secs(2), jobs.recv())
        .await
        .expect("next job starts")
        .expect("job options");
    assert_eq!(
        next.root.as_deref(),
        Some(root_b.as_path()),
        "the promoted root B job must outrank the queued root C background job"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn concurrent_waits_share_a_refresh_and_background_does_not_wait_for_it() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root),
        ..IndexOptions::default()
    };
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("first refresh");
    let second = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            manager.refresh_index(options, false)
        )
        .await
        .expect("background returns")
        .expect("scheduled")
    );
    executor.release.add_permits(1);
    assert!(first.await.expect("task").expect("refreshed"));
    assert!(!second.await.expect("task").expect("reused proof"));
    assert!(jobs.try_recv().is_err());
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn a_new_recovery_epoch_is_left_for_the_next_serialized_refresh() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let waiting = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("first refresh");
    manager
        .runtime(root, &IndexOptions::default())
        .expect("runtime")
        .require_reconciliation();
    executor.release.add_permits(1);
    assert!(waiting.await.expect("task").expect("captured refresh"));
    let repair = tokio::spawn({
        let manager = manager.clone();
        async move { manager.refresh_index(options, true).await }
    });
    let second = jobs
        .recv()
        .await
        .expect("new recovery needs another refresh");
    assert_eq!(second.changes, [IndexChange::Rescan]);
    executor.release.add_permits(1);
    assert!(repair.await.expect("repair task").expect("fresh"));
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn a_successful_narrow_job_does_not_cover_an_earlier_failed_batch() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial refresh");
    executor.fail.store(true, Ordering::Release);
    deliver(
        &manager,
        &sender,
        &root,
        WorkspaceChange::Upsert("failed.rs".into()),
    )
    .await;
    executor.fail.store(false, Ordering::Release);
    deliver(
        &manager,
        &sender,
        &root,
        WorkspaceChange::Upsert("later.rs".into()),
    )
    .await;
    assert!(
        !manager
            .runtime(root, &options)
            .expect("runtime")
            .is_reconciled()
    );
    assert!(
        manager
            .refresh_index(options, true)
            .await
            .expect("repair lost batch")
    );
    assert_eq!(executor.calls.lock().expect("calls").len(), 4);
    assert_eq!(
        executor.calls.lock().expect("calls")[3].changes,
        [IndexChange::Rescan]
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn restarting_a_watcher_requires_a_new_reconciliation() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial refresh");
    manager.stop_watching(&root).await.expect("watcher stopped");
    assert!(
        manager
            .refresh_index(options, true)
            .await
            .expect("repair watcher gap")
    );
    assert_eq!(executor.calls.lock().expect("calls").len(), 2);
    manager.shutdown_all().await.expect("shutdown");
}

struct PartiallyFailingExecutor;
#[async_trait]
impl IndexExecutor for PartiallyFailingExecutor {
    async fn index(&self, _options: IndexOptions) -> Result<IndexResult, EngineError> {
        Ok(IndexResult {
            files_failed: 1,
            ..IndexResult::default()
        })
    }
}

#[tokio::test]
async fn partial_index_failure_is_not_cached_as_fresh_or_retried_forever() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (manager, _sender) = fixture(Arc::new(PartiallyFailingExecutor));
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        manager.refresh_index(options.clone(), true),
    )
    .await
    .expect("bounded failure")
    .expect_err("not fresh");
    assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
    assert!(
        !manager
            .runtime(root, &options)
            .expect("runtime")
            .is_reconciled()
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn cancelled_wait_releases_refresh_coordination_without_losing_the_job_proof() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root),
        ..IndexOptions::default()
    };
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("first refresh");
    first.abort();
    assert!(first.await.expect_err("cancelled").is_cancelled());
    executor.release.add_permits(1);
    assert!(
        !manager
            .refresh_index(options, true)
            .await
            .expect("finish existing work")
    );
    assert!(jobs.try_recv().is_err());
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn native_watcher_clean_refreshes_reuse_the_initial_reconciliation() {
    use zg_engine::api::index::options::EmbeddingModelSpec;
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = Arc::new(zg_engine::ZvecGrep::new());
    let manager = WorkspaceRuntimeManager::native(engine.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        embedding: Some(EmbeddingModelSpec {
            reference: "qwen/text-embedding-v4".into(),
            revision: None,
            cache_dir: None,
            endpoint: None,
            device: zg_engine::api::index::options::Device::Cpu,
        }),
        endpoint: Some("http://127.0.0.1:1/empty-index".into()),
        api_key: Some("fixture-key".into()),
        allow_remote: true,
        ..IndexOptions::default()
    };
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("empty index");
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial watcher reconciliation");
    let id = manager.job_for_root(&root).expect("initial job").id;
    for wait in [true, false, true] {
        assert!(
            !manager
                .refresh_index(options.clone(), wait)
                .await
                .expect("unchanged workspace")
        );
        assert_eq!(manager.job_for_root(&root).expect("same job").id, id);
    }
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[tokio::test]
async fn rejected_watcher_batches_require_full_repair_after_queue_pressure_ends() {
    let workspace = tempdir().expect("workspace");
    let other = tempdir().expect("other workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(1),
    });
    let (sender, receiver) = mpsc::channel(8);
    let manager = WorkspaceRuntimeManager::new(
        executor.clone(),
        Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        }),
        SchedulerConfig {
            concurrency: 1,
            queue_capacity: 0,
            ..SchedulerConfig::default()
        },
    );
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial refresh");
    jobs.recv().await.expect("initial scan");
    let blocker = manager
        .inner
        .scheduler
        .submit(
            other.path().to_path_buf(),
            IndexOptions::default(),
            JobReason::Manual,
        )
        .expect("other writer");
    jobs.recv().await.expect("other writer running");
    deliver(
        &manager,
        &sender,
        &root,
        WorkspaceChange::Upsert("lost.rs".into()),
    )
    .await;
    assert!(
        !manager
            .runtime(root, &options)
            .expect("runtime")
            .is_reconciled()
    );
    executor.release.add_permits(1);
    manager
        .inner
        .scheduler
        .wait(blocker.job.id)
        .await
        .expect("other writer finishes");
    executor.release.add_permits(1);
    assert!(
        manager
            .refresh_index(options, true)
            .await
            .expect("repair rejected change")
    );
    assert_eq!(
        jobs.recv().await.expect("repair job").changes,
        [IndexChange::Rescan]
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn background_refresh_accounts_for_late_watcher_notifications() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(1),
    });
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial reconciliation");
    jobs.recv().await.expect("initial job");
    assert!(
        !manager
            .refresh_index(options.clone(), false)
            .await
            .expect("idle without events")
    );

    // Native backends can deliver another notification after a fresh query returns.
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("fresh.txt".into())],
        })
        .await
        .expect("late notification");
    let runtime = manager.runtime(root, &options).expect("runtime");
    manager
        .flush_watcher(&runtime)
        .await
        .expect("notification delivered");
    let incremental = jobs.recv().await.expect("watcher job started");
    assert_eq!(
        incremental.changes,
        [IndexChange::Upsert("fresh.txt".into())]
    );
    let scheduled = tokio::time::timeout(
        Duration::from_secs(1),
        manager.refresh_index(options.clone(), false),
    )
    .await
    .expect("background does not wait for watcher job")
    .expect("background status");
    assert!(scheduled, "the late watcher job is still running");

    executor.release.add_permits(1);
    assert!(
        !manager
            .refresh_index(options.clone(), true)
            .await
            .expect("drain existing update")
    );
    assert!(
        !manager
            .refresh_index(options, false)
            .await
            .expect("idle again")
    );
    assert!(
        jobs.try_recv().is_err(),
        "no unnecessary full reconciliation"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn concurrent_waiters_serialize_and_reuse_completed_refresh() {
    let workspace = tempdir().expect("workspace");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(workspace.path().to_path_buf()),
        ..IndexOptions::default()
    };
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    let running = jobs.recv().await.expect("shared job");
    let second = tokio::spawn({
        let manager = manager.clone();
        async move { manager.refresh_index(options, true).await }
    });
    tokio::task::yield_now().await;
    assert!(!first.is_finished());
    assert!(!second.is_finished());
    assert_eq!(running.changes, [IndexChange::Rescan]);
    executor.release.add_permits(1);
    first.await.expect("first task").expect("first refresh");
    second.await.expect("second task").expect("second refresh");
    assert!(jobs.try_recv().is_err());
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn public_wait_reuses_reconciliation_without_engine_rescan() {
    use zg_engine::api::{
        context::options::{ContextRoute, ContextRouteMode, RefreshPolicy},
        index::options::EmbeddingModelSpec,
    };
    use zg_transport_mcp::IndexOperationProvider;
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = zg_engine::ZvecGrep::new();
    engine
        .index(IndexOptions {
            root: Some(root.clone()),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: zg_engine::api::index::options::Device::Cpu,
            }),
            endpoint: Some("http://127.0.0.1:1/empty-index".into()),
            api_key: Some("fixture-key".into()),
            allow_remote: true,
            ..IndexOptions::default()
        })
        .await
        .expect("empty index");
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender) = fixture(executor.clone());
    let request = zg_engine::api::context::ContextOptions {
        root: Some(root.clone()),
        refresh: Some(RefreshPolicy::Wait),
        routes: vec![ContextRoute {
            mode: ContextRouteMode::Fts,
            query: "probe".into(),
        }],
        ..Default::default()
    };
    manager
        .search(&engine, request.clone())
        .await
        .expect("initial reconciliation");
    // Keep the controlled watcher quiet. Resident Wait covers delivered events,
    // so an unreported file must not trigger another engine disk scan/index job.
    std::fs::write(root.join("probe.txt"), "probe").expect("scan probe");
    for _ in 0..2 {
        let reply = manager
            .search(&engine, request.clone())
            .await
            .expect("reuse daemon proof");
        assert_eq!(reply.freshness.as_deref(), Some("fresh"));
    }
    assert_eq!(executor.calls.lock().expect("calls").len(), 1);
    assert_eq!(
        engine
            .context(request)
            .await
            .expect_err("direct Wait checks disk")
            .code(),
        EngineError::PERMISSION_DENIED
    );
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

struct BufferedWatcher {
    session: ManualWatchSession,
    sender: mpsc::Sender<WorkspaceChangeBatch>,
    pending: AtomicBool,
    flushed: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl WorkspaceWatchSessionPort for BufferedWatcher {
    async fn next_changes(&self, control: &TaskControl) -> Result<WorkspaceChangeBatch, HostError> {
        self.session.next_changes(control).await
    }

    async fn flush_pending(&self) -> Result<(), HostError> {
        if self.pending.swap(false, Ordering::AcqRel) {
            self.sender
                .send(WorkspaceChangeBatch {
                    changes: vec![WorkspaceChange::Upsert("during-index.txt".into())],
                })
                .await
                .expect("buffered event");
        }
        let _ = self.flushed.send(());
        Ok(())
    }

    async fn close(&self) -> Result<(), HostError> {
        Ok(())
    }
}

struct BufferedWatcherFactory(Arc<BufferedWatcher>);

#[async_trait]
impl WorkspaceWatcherFactoryPort for BufferedWatcherFactory {
    async fn watch(
        &self,
        _request: &WatchRequest,
        _control: &TaskControl,
    ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn waiting_for_existing_job_defers_buffered_events_to_the_next_refresh() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(1),
    });
    let (sender, receiver) = mpsc::channel(8);
    let (flushed, mut barriers) = mpsc::unbounded_channel();
    let watcher = Arc::new(BufferedWatcher {
        session: ManualWatchSession {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            closes: Arc::new(AtomicUsize::new(0)),
        },
        sender,
        pending: AtomicBool::new(false),
        flushed,
    });
    let manager = WorkspaceRuntimeManager::new(
        executor.clone(),
        Arc::new(BufferedWatcherFactory(watcher.clone())),
        SchedulerConfig::default(),
    );
    let options = IndexOptions {
        root: Some(root.clone()),
        ..Default::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial reconcile");
    jobs.recv().await.expect("initial job");
    watcher
        .sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("before-index.txt".into())],
        })
        .await
        .expect("first event");
    jobs.recv().await.expect("existing job");
    while barriers.try_recv().is_ok() {}
    let waiting = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    barriers.recv().await.expect("pre-wait flush");
    watcher.pending.store(true, Ordering::Release);
    executor.release.add_permits(1);
    assert!(!waiting.await.expect("wait task").expect("captured refresh"));
    tokio::task::yield_now().await;
    assert!(
        jobs.try_recv().is_err(),
        "the captured refresh does not chase pending events"
    );
    let next = tokio::spawn({
        let manager = manager.clone();
        async move { manager.refresh_index(options, true).await }
    });
    let followup = tokio::time::timeout(Duration::from_secs(2), jobs.recv())
        .await
        .expect("next refresh flushes buffered event")
        .expect("followup");
    assert_eq!(
        followup.changes,
        [IndexChange::Upsert("during-index.txt".into())]
    );
    executor.release.add_permits(1);
    assert!(!next.await.expect("next refresh task").expect("fresh"));
    assert!(!watcher.pending.load(Ordering::Acquire));
    manager.shutdown_all().await.expect("shutdown");
}

struct ChurningWatcher {
    receiver: Arc<tokio::sync::Mutex<mpsc::Receiver<WorkspaceChangeBatch>>>,
    delivered: mpsc::UnboundedSender<()>,
    closes: Arc<AtomicUsize>,
}

#[async_trait]
impl WorkspaceWatchSessionPort for ChurningWatcher {
    async fn next_changes(&self, control: &TaskControl) -> Result<WorkspaceChangeBatch, HostError> {
        let mut receiver = self.receiver.lock().await;
        tokio::select! {
            () = control.cancellation.cancelled() => Err(HostError::cancelled(
                "workspace watcher operation was cancelled",
            )),
            batch = receiver.recv() => {
                let batch = batch.ok_or_else(|| HostError::resource_closed(
                    "workspace watcher change stream has been closed",
                ))?;
                self.delivered.send(()).map_err(|_| {
                    HostError::resource_closed("workspace watcher delivery channel is closed")
                })?;
                Ok(batch)
            },
        }
    }

    async fn flush_pending(&self) -> Result<(), HostError> {
        Ok(())
    }

    async fn close(&self) -> Result<(), HostError> {
        self.closes.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

struct ChurningWatcherFactory(Arc<ChurningWatcher>);

#[async_trait]
impl WorkspaceWatcherFactoryPort for ChurningWatcherFactory {
    async fn watch(
        &self,
        _request: &WatchRequest,
        _control: &TaskControl,
    ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn strict_wait_returns_after_the_captured_generation_during_watcher_churn() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (sender, receiver) = mpsc::channel(8);
    let (delivered, mut deliveries) = mpsc::unbounded_channel();
    let closes = Arc::new(AtomicUsize::new(0));
    let watcher = Arc::new(ChurningWatcher {
        receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
        delivered,
        closes: Arc::clone(&closes),
    });
    let manager = WorkspaceRuntimeManager::new(
        executor.clone(),
        Arc::new(ChurningWatcherFactory(watcher)),
        SchedulerConfig::default(),
    );
    let waiting = tokio::spawn({
        let manager = manager.clone();
        let root = root.clone();
        async move {
            manager
                .refresh_index(
                    IndexOptions {
                        root: Some(root),
                        ..IndexOptions::default()
                    },
                    true,
                )
                .await
        }
    });
    jobs.recv().await.expect("initial refresh");
    for _ in 0..3 {
        let previous_revision = manager.runtime_snapshot(&root).dirty_revision;
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Rescan],
            })
            .await
            .expect("churn event");
        deliveries.recv().await.expect("churn delivery");
        tokio::time::timeout(Duration::from_secs(1), async {
            while manager.runtime_snapshot(&root).dirty_revision <= previous_revision {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("churn invalidates the runtime");
    }
    executor.release.add_permits(1);
    let result = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("strict refresh must finish for its captured generation")
        .expect("strict refresh task");
    assert!(result.expect("captured generation should be fresh"));
    executor.release.add_permits(2);
    manager.shutdown_all().await.expect("shutdown");
    assert_eq!(closes.load(Ordering::Acquire), 1);
}

/// A runtime handle with the watcher active and the root reconciled, plus the
/// index options used to build it. Shared preamble for the dirty-set cells
/// (issue #168).
async fn reconciled_root(
    executor: Arc<dyn IndexExecutor>,
) -> (
    WorkspaceRuntimeManager,
    mpsc::Sender<WorkspaceChangeBatch>,
    std::path::PathBuf,
    IndexOptions,
    tempfile::TempDir,
) {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("initial full refresh")
    );
    // The initial refresh is a full scan (strict Rescan path); cells index
    // executor calls from there. Activate the watcher the way a real runtime
    // does: a watcher-observed change flushed into a narrow job.
    deliver(
        &manager,
        &sender,
        &root,
        WorkspaceChange::Upsert("watcher-activation.rs".into()),
    )
    .await;
    assert!(
        manager
            .runtime(root.clone(), &options)
            .expect("runtime")
            .watcher_active()
    );
    assert!(
        manager
            .runtime(root.clone(), &options)
            .expect("runtime")
            .is_reconciled(),
        "the narrow watch job reconciles the root"
    );
    (manager, sender, root, options, workspace)
}

#[tokio::test]
async fn implicit_manual_index_drains_the_watcher_dirty_set() {
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender, root, options, _workspace) = reconciled_root(executor.clone()).await;
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    // Watcher-observed receipts that no job has drained yet: an implicit
    // index (the gateway's dominant call shape) must pay O(edits), not an
    // O(repo) rescan.
    runtime.record_watcher_batch(&[
        IndexChange::Upsert("edited/a.rs".into()),
        IndexChange::Upsert("edited/b.rs".into()),
    ]);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("implicit index");
    assert_eq!(
        executor.calls.lock().expect("calls")[2].changes,
        [
            IndexChange::Upsert("edited/a.rs".into()),
            IndexChange::Upsert("edited/b.rs".into()),
        ],
        "the implicit job carries exactly the dirty set"
    );
    assert!(
        manager
            .runtime(root.clone(), &options)
            .expect("runtime")
            .is_reconciled(),
        "the covered narrow job reconciles without a full scan"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn explicit_manual_changes_are_never_drained_or_merged_with_the_dirty_set() {
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender, root, options, _workspace) = reconciled_root(executor.clone()).await;
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    runtime.record_watcher_batch(&[IndexChange::Upsert("watcher/a.rs".into())]);
    let mut explicit = options.clone();
    explicit.changes = vec![IndexChange::Upsert("explicit.rs".into())];
    manager
        .submit_index(explicit, true)
        .await
        .expect("explicit");
    assert_eq!(
        executor.calls.lock().expect("calls")[2].changes,
        [IndexChange::Upsert("explicit.rs".into())],
        "an explicit scope is passed through untouched, never widened"
    );
    // The dirty set was not consumed by the explicit request.
    let drained = runtime.drain_dirty();
    assert_eq!(
        drained.changes,
        [IndexChange::Upsert("watcher/a.rs".into())],
        "the watcher dirty set survives an explicit request"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn strict_refresh_drains_the_dirty_set_instead_of_a_full_rescan() {
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender, root, options, _workspace) = reconciled_root(executor.clone()).await;
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    runtime.record_watcher_batch(&[IndexChange::Upsert("raced/edit.rs".into())]);
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("strict refresh")
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[2].changes,
        [IndexChange::Upsert("raced/edit.rs".into())],
        "the strict refresh submits the dirty set, not a rescan"
    );
    assert!(
        manager
            .runtime(root.clone(), &options)
            .expect("runtime")
            .is_reconciled()
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn strict_refresh_rescans_when_the_watcher_missed_the_change() {
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender, _root, options, _workspace) = reconciled_root(executor.clone()).await;
    // The persisted status goes stale with an empty dirty set: a change the
    // watcher never observed. The trust boundary must hold — a full rescan,
    // never a narrow job or a clean serve.
    *executor.probe.lock().expect("probe should be writable") =
        Some(WorkspaceDeltaProbe::NotSeedable);
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("missed-change repair")
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[2].changes,
        [IndexChange::Rescan]
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// A restart-shaped runtime (issue #171): a fresh manager over a workspace
/// this daemon never indexed — the dirty set starts empty and the watcher
/// activates only through the request under test.
fn cold_root(
    executor: Arc<dyn IndexExecutor>,
) -> (
    WorkspaceRuntimeManager,
    mpsc::Sender<WorkspaceChangeBatch>,
    std::path::PathBuf,
    IndexOptions,
    tempfile::TempDir,
) {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (manager, sender) = fixture(executor);
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    (manager, sender, root, options, workspace)
}

fn stage_probe(executor: &RecordingExecutor, probe: WorkspaceDeltaProbe) {
    *executor.probe.lock().expect("probe should be writable") = Some(probe);
}

/// A Stale delta for the probed root itself: an empty root is substituted
/// with the probe's argument by the fake, matching the dominant same-root
/// production case. Cells pinning cross-root rejection stage an explicit
/// foreign root.
fn same_root_stale(changes: Vec<IndexChange>) -> WorkspaceDeltaProbe {
    WorkspaceDeltaProbe::Stale {
        changes,
        root: PathBuf::new(),
    }
}

/// The issue #171 defect cell: after a restart with a valid manifest and one
/// changed file, the first strict refresh must submit the manifest delta,
/// never a whole-tree re-baseline.
#[tokio::test]
async fn cold_seed_changed_files_submit_the_manifest_delta_not_a_rescan() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/edited.rs".into())]),
    );
    let (manager, _sender, root, options, _workspace) = cold_root(executor.clone());
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("cold refresh")
    );
    {
        let calls = executor.calls.lock().expect("calls");
        assert_eq!(calls.len(), 1, "one job serves the cold refresh");
        assert_eq!(
            calls[0].changes,
            [IndexChange::Upsert("gap/edited.rs".into())],
            "the seeded manifest delta replaces the O(repo) re-baseline"
        );
    }
    assert!(
        manager
            .runtime(root.clone(), &options)
            .expect("runtime")
            .is_reconciled(),
        "the seeded narrow job reconciles the cold root"
    );
    manager.shutdown_all().await.expect("shutdown");
}
/// A cold root whose manifest matches disk probes Ready: the refresh
/// reconciles without queueing any job (no fabricated work).
#[tokio::test]
async fn cold_seed_unchanged_files_submit_no_job() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(&executor, WorkspaceDeltaProbe::Ready);
    let (manager, _sender, _root, options, _workspace) = cold_root(executor.clone());
    let scheduled = manager
        .refresh_index(options.clone(), true)
        .await
        .expect("clean cold refresh");
    assert!(!scheduled, "a matching manifest schedules no job");
    assert!(
        executor.calls.lock().expect("calls").is_empty(),
        "a matching manifest queues no job"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// A missing or unbuilt manifest is not seedable: the first-index path keeps
/// today's full-scan semantics.
#[tokio::test]
async fn cold_seed_missing_manifest_falls_back_to_full_scan() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(&executor, WorkspaceDeltaProbe::NotSeedable);
    let (manager, _sender, _root, options, _workspace) = cold_root(executor.clone());
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("first-index refresh")
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[0].changes,
        [IndexChange::Rescan],
        "an unseedable manifest keeps the full-scan fallback"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// A delta past the dirty-set cap cannot be represented as paths: the set
/// overflows and the next submit degrades to a full scan. A delta at
/// exactly the cap stays narrow.
#[tokio::test]
async fn cold_seed_delta_overflows_to_a_full_scan() {
    let executor = Arc::new(RecordingExecutor::default());
    let storm: Vec<IndexChange> = (0..=1025)
        .map(|index| IndexChange::Upsert(format!("gap/file-{index}.rs").into()))
        .collect();
    stage_probe(&executor, same_root_stale(storm));
    let (manager, _sender, root, options, _workspace) = cold_root(executor.clone());
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("overflow refresh")
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[0].changes,
        [IndexChange::Rescan],
        "an unrepresentable delta degrades to a full scan"
    );
    // Direct pin on the no-marks invariant: a seed whose own delta
    // overflows records nothing it can mark — the set stays overflowed and
    // the debt stays armed (issue #171).
    let (probe_required, epoch) = runtime.freshness_gate();
    let _ = probe_required;
    let storm: Vec<IndexChange> = (0..=1025)
        .map(|index| IndexChange::Upsert(format!("again/file-{index}.rs").into()))
        .collect();
    assert!(
        !runtime.seed_manifest_delta(&storm, epoch),
        "a self-overflowing seed must not report success"
    );
    assert!(
        runtime.peek_dirty().full_scan_owed(),
        "a self-overflowing seed leaves the set overflowed: a full scan is owed, marks skipped"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// A delta at exactly the cap (1024 entries) stays representable: the
/// boundary is `> cap`, not `>= cap`.
#[tokio::test]
async fn cold_seed_delta_at_the_cap_stays_narrow() {
    let executor = Arc::new(RecordingExecutor::default());
    let exact: Vec<IndexChange> = (0..1024)
        .map(|index| IndexChange::Upsert(format!("gap/file-{index}.rs").into()))
        .collect();
    stage_probe(&executor, same_root_stale(exact.clone()));
    let (manager, _sender, _root, options, _workspace) = cold_root(executor.clone());
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("boundary refresh")
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[0].changes.len(),
        1024,
        "a delta at exactly the cap drains narrowly"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// The seeding guard (issue #171): a held flag must make the contended seed
/// skip and degrade to today's full-scan submit — never a second recording
/// of the same delta.
#[tokio::test]
async fn cold_seed_contended_seed_skips_instead_of_double_recording() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    let (manager, _sender, root, options, _workspace) = cold_root(executor.clone());
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    assert!(!runtime.hold_seeding_for_tests(), "the flag starts clear");
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("implicit index under contention");
    assert!(
        executor.calls.lock().expect("calls")[0].changes.is_empty(),
        "a contended seed degrades to today's full-scan scope"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// The load-bearing second probe (issue #171): a change landing between the
/// first scan and watcher activation must reach the seeded job — the seed
/// uses the post-activation delta, never the stale first scan.
#[tokio::test]
async fn cold_seed_implicit_window_changes_are_captured_by_the_second_probe() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    *executor.next_probe.lock().expect("next probe") = Some(same_root_stale(vec![
        IndexChange::Upsert("gap/a.rs".into()),
        IndexChange::Upsert("late/b.rs".into()),
    ]));
    let (manager, _sender, _root, options, _workspace) = cold_root(executor.clone());
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("implicit cold index");
    let changes = executor.calls.lock().expect("calls")[0].changes.clone();
    assert_eq!(
        changes,
        [
            IndexChange::Upsert("gap/a.rs".into()),
            IndexChange::Upsert("late/b.rs".into()),
        ],
        "the seeded job carries exactly the post-activation delta"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// Probe-first ordering (issue #171): an unseedable first probe must never
/// start a watcher, and the second probe must never run. The job is made
/// to fail so the only possible watcher would be the seed hook's — a
/// failed first index keeps today's no-watcher contract.
#[tokio::test]
async fn cold_seed_implicit_probe_first_never_starts_a_watcher() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(&executor, WorkspaceDeltaProbe::NotSeedable);
    *executor.next_probe.lock().expect("next probe") =
        Some(same_root_stale(vec![IndexChange::Upsert(
            "gap/a.rs".into(),
        )]));
    executor
        .fail
        .store(true, std::sync::atomic::Ordering::Release);
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (sender, receiver) = mpsc::channel(1);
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
    let options = IndexOptions {
        root: Some(root),
        ..IndexOptions::default()
    };
    let failed = manager
        .submit_index(options.clone(), true)
        .await
        .expect("failed job should remain inspectable");
    assert_eq!(
        failed.job.state,
        crate::job_scheduler::JobState::Failed,
        "the fixture job fails so no post-success watcher can start"
    );
    assert!(
        watchers.watches.lock().expect("watches").is_empty(),
        "an unseedable probe must not start a watcher"
    );
    assert!(
        executor.next_probe.lock().expect("next probe").is_some(),
        "the second probe must never run after an unseedable first probe"
    );
    assert!(
        executor.calls.lock().expect("calls")[0].changes.is_empty(),
        "the unseedable cold start keeps today's full-scan scope"
    );
    drop(sender);
    manager.shutdown_all().await.expect("shutdown");
}

/// A probe error on the strict path propagates: a failed engine probe must
/// fail the refresh, never degrade into a silent rescan (the implicit path
/// is the only best-effort seed).
#[tokio::test]
async fn cold_seed_strict_probe_error_propagates() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    executor
        .fail_probe
        .store(true, std::sync::atomic::Ordering::Release);
    let (manager, _sender, _root, options, _workspace) = cold_root(executor.clone());
    let error = manager
        .refresh_index(options.clone(), true)
        .await
        .expect_err("a failed probe must fail the strict refresh");
    assert_eq!(
        error.message(),
        "fixture probe failed",
        "the probe error reaches the caller verbatim"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// A probe error on the implicit path degrades: the submit still succeeds
/// with today's full-scan scope — only the strict path propagates.
#[tokio::test]
async fn cold_seed_implicit_probe_error_degrades_to_a_full_scan() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    executor
        .fail_probe
        .store(true, std::sync::atomic::Ordering::Release);
    let (manager, _sender, _root, options, _workspace) = cold_root(executor.clone());
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("implicit index degrades despite the probe error");
    assert!(
        executor.calls.lock().expect("calls")[0].changes.is_empty(),
        "the failed seed degrades to today's full-scan scope"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// A delta resolved to a PARENT workspace must never seed into a
/// child-rooted job (issue #171): the strict refresh falls back to today's
/// Rescan on the requested root.
#[tokio::test]
async fn cold_seed_parent_resolved_delta_never_seeds_a_child_job() {
    let executor = Arc::new(RecordingExecutor::default());
    let foreign_root = std::path::PathBuf::from("/definitely/another/workspace");
    stage_probe(
        &executor,
        WorkspaceDeltaProbe::Stale {
            changes: vec![IndexChange::Upsert("parent/a.rs".into())],
            root: foreign_root,
        },
    );
    let (manager, _sender, _root, options, _workspace) = cold_root(executor.clone());
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("cross-root refresh"),
        "the loop terminates with a submitted job"
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[0].changes,
        [IndexChange::Rescan],
        "a parent-resolved delta maps to today's Rescan, never a seed"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// A contended strict seed maps to today's not-ready flow: with the seeding
/// flag held, a Stale probe must arm the repair debt and submit the Rescan
/// the code would submit today — never a second recording, never a spin.
#[tokio::test]
async fn cold_seed_strict_contended_seed_maps_to_today_rescan() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    let (manager, _sender, root, options, _workspace) = cold_root(executor.clone());
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    assert!(!runtime.hold_seeding_for_tests());
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("contended strict refresh"),
        "the loop terminates with a submitted job"
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[0].changes,
        [IndexChange::Rescan],
        "a contended seed maps to today's Rescan, not a narrow job"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// The seed never waits on the workspace lock (issue #171): both implicit
/// seed probes are non-blocking regardless of the caller's wait mode, and
/// the caller's lock budget belongs solely to the job's admission. The
/// strict paths — synchronous callers who expect to spend their budget —
/// pass it through to their probes.
#[tokio::test]
async fn cold_seed_probe_receives_the_callers_lock_budget() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    let (manager, _sender, _root, mut options, _workspace) = cold_root(executor.clone());
    options.lock_timeout_ms = Some(123);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("wait=true implicit index");
    {
        let budgets = executor.probe_budgets.lock().expect("budgets");
        assert!(
            !budgets.is_empty(),
            "the implicit cold start must probe before its budget can be checked"
        );
        assert!(
            budgets.iter().all(|budget| *budget == Some(0)),
            "the opportunistic seed never waits, whatever the caller's budget: {budgets:?}"
        );
    }
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    let (manager, _sender, _root, mut options, _workspace) = cold_root(executor.clone());
    options.lock_timeout_ms = Some(123);
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("strict refresh"),
        "the strict loop terminates with a submitted job"
    );
    {
        let budgets = executor.probe_budgets.lock().expect("budgets");
        assert!(
            !budgets.is_empty(),
            "the strict refresh must probe before its budget can be checked"
        );
        assert!(
            budgets.contains(&Some(123)),
            "the strict probe carries the synchronous caller's budget: {budgets:?}"
        );
    }
    manager.shutdown_all().await.expect("shutdown");
}

/// A debt bump landing between the seed probe and the seed must reject it
/// (issue #171): nothing recorded, no marks, the flag released — and a
/// later seed at the fresh epoch still works.
#[tokio::test]
async fn cold_seed_rejects_a_seed_over_a_bumped_epoch() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    let (manager, _sender, root, options, _workspace) = cold_root(executor.clone());
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let (_, stale_epoch) = runtime.freshness_gate();
    // The debt bumps while the probe's scan is in flight.
    runtime.require_reconciliation();
    assert!(
        !runtime.seed_manifest_delta(&[IndexChange::Upsert("gap/a.rs".into())], stale_epoch),
        "a seed carrying the pre-bump epoch must be rejected"
    );
    assert!(
        runtime.peek_dirty().changes.is_empty(),
        "a rejected seed records nothing"
    );
    assert!(
        !runtime.hold_seeding_for_tests(),
        "the rejection released the seeding flag (this hold reports it was clear)"
    );
    let (probe_required, fresh_epoch) = runtime.freshness_gate();
    assert!(probe_required, "the bumped debt stays armed");
    assert!(fresh_epoch > stale_epoch);
    // The clean-reconciliation completion carries the same guard: an epoch
    // captured before the scan can never clear a bumped debt (issue #171).
    let observed_revision = runtime.dirty_revision.load(Ordering::Acquire);
    assert!(
        !runtime.complete_reconciliation_probe(observed_revision, stale_epoch),
        "a completion carrying the pre-bump epoch must be rejected"
    );
    let (probe_required, _) = runtime.freshness_gate();
    assert!(
        probe_required,
        "the rejected completion leaves the debt armed"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// The seed's trust condition, shared by both seed paths: a dead watcher or
/// an empty delta must both fall back to today's rescan (issue #171).
#[test]
fn cold_seed_seed_requires_an_active_watcher_and_a_non_empty_delta() {
    let delta = [IndexChange::Upsert("gap/a.rs".into())];
    assert!(
        seed_admissible(true, &delta),
        "an active watcher with a delta may seed"
    );
    assert!(
        !seed_admissible(false, &delta),
        "a dead watcher must not seed: the post-scan window is unaccounted"
    );
    assert!(!seed_admissible(true, &[]), "an empty delta seeds nothing");
}

/// The gateway's dominant cold-start shape: an implicit manual index on a
/// restart-shaped runtime must seed the delta and pay O(edits), not O(repo).
#[tokio::test]
async fn cold_seed_implicit_manual_index_seeds_and_stays_narrow() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    let (manager, _sender, root, options, _workspace) = cold_root(executor.clone());
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("implicit cold index");
    assert_eq!(
        executor.calls.lock().expect("calls")[0].changes,
        [IndexChange::Upsert("gap/a.rs".into())],
        "the implicit cold start seeds the manifest delta"
    );
    assert!(
        manager
            .runtime(root.clone(), &options)
            .expect("runtime")
            .watcher_active(),
        "the seed activates the watcher before the narrow drain"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// A watcher that cannot start must not fail the implicit cold index: the
/// seed is skipped and today's full-scan submit runs unchanged.
#[tokio::test]
async fn cold_seed_implicit_seed_degrades_when_the_watcher_cannot_start() {
    struct FailingWatcherFactory;
    #[async_trait]
    impl WorkspaceWatcherFactoryPort for FailingWatcherFactory {
        async fn watch(
            &self,
            _request: &WatchRequest,
            _control: &TaskControl,
        ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
            Err(HostError::storage_failure(
                "watcher-fixture",
                "the fixture refuses to watch".to_owned(),
            ))
        }
    }
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let manager = WorkspaceRuntimeManager::new(
        executor.clone(),
        Arc::new(FailingWatcherFactory),
        SchedulerConfig::default(),
    );
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("implicit index despite the failing watcher");
    assert!(
        executor.calls.lock().expect("calls")[0].changes.is_empty(),
        "the failed seed degrades to today's full-scan scope"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// Watcher receipts racing the seed union into one narrow job: the seed
/// never loses or duplicates an observed change — a path carried by both
/// the seeded delta and a watcher batch counts once toward the cap.
#[tokio::test]
async fn cold_seed_watcher_event_racing_the_seed_unions_into_one_job() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    let (manager, _sender, root, options, _workspace) = cold_root(executor.clone());
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    runtime.record_watcher_batch(&[IndexChange::Upsert("watch/b.rs".into())]);
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("raced refresh")
    );
    let changes = executor.calls.lock().expect("calls")[0].changes.clone();
    assert_eq!(
        changes.len(),
        2,
        "the seeded delta and the watcher receipt drain into one narrow job: {changes:?}"
    );
    assert!(
        changes.contains(&IndexChange::Upsert("gap/a.rs".into()))
            && changes.contains(&IndexChange::Upsert("watch/b.rs".into())),
        "both the seeded delta and the watcher receipt reach the job: {changes:?}"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// A duplicate receipt — the same path in the seeded delta and in a
/// watcher batch, or recorded twice — carries no delta information and
/// must count once toward the cap (issue #171).
#[tokio::test]
async fn cold_seed_duplicate_receipts_count_once() {
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    let (manager, _sender, root, options, _workspace) = cold_root(executor.clone());
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    // The watcher batch delivers the same path the delta will seed, twice.
    runtime.record_watcher_batch(&[
        IndexChange::Upsert("gap/a.rs".into()),
        IndexChange::Upsert("gap/a.rs".into()),
    ]);
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("dedup refresh")
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[0].changes,
        [IndexChange::Upsert("gap/a.rs".into())],
        "a duplicate receipt drains once, never double-counted"
    );
    manager.shutdown_all().await.expect("shutdown");
}

/// A template-mismatched strict refresh must terminate: the seed runs once,
/// the narrow gate stays closed, and the loop submits the full job instead
/// of spinning on the probe.
#[tokio::test]
async fn cold_seed_template_mismatched_strict_refresh_terminates() {
    use zg_engine::api::index::options::EmbeddingModelSpec;
    let executor = Arc::new(RecordingExecutor::default());
    stage_probe(
        &executor,
        same_root_stale(vec![IndexChange::Upsert("gap/a.rs".into())]),
    );
    let (manager, _sender, _root, options, _workspace) = cold_root(executor.clone());
    let mut foreign = options.clone();
    foreign.embedding = Some(EmbeddingModelSpec {
        reference: "local/other-model".into(),
        revision: None,
        cache_dir: None,
        endpoint: None,
        device: zg_engine::api::index::options::Device::Cpu,
    });
    assert!(
        manager
            .refresh_index(foreign, true)
            .await
            .expect("mismatched refresh"),
        "the loop terminates with a submitted job"
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[0].changes,
        [IndexChange::Rescan],
        "a foreign template keeps the full-scan path"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn dirty_set_overflow_degrades_to_a_full_scan_until_one_completes() {
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender, root, options, _workspace) = reconciled_root(executor.clone()).await;
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    // A delta past the cap cannot be represented as paths.
    let storm: Vec<IndexChange> = (0..=1025)
        .map(|index| IndexChange::Upsert(format!("storm/file-{index}.rs").into()))
        .collect();
    runtime.record_watcher_batch(&storm);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("overflow submit");
    assert!(
        executor.calls.lock().expect("calls")[2].changes.is_empty(),
        "an overflowed set degrades to a full scan (implicit empty changes)"
    );
    // After the full scan completes, the overflow debt is cleared and a later
    // delta is narrow again.
    runtime.record_watcher_batch(&[IndexChange::Upsert("after-storm.rs".into())]);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("post-overflow submit");
    assert_eq!(
        executor.calls.lock().expect("calls")[3].changes,
        [IndexChange::Upsert("after-storm.rs".into())]
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn periodic_full_scan_is_owed_after_k_narrow_jobs() {
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender, root, options, _workspace) = reconciled_root(executor.clone()).await;
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    runtime.set_full_scan_thresholds_for_tests(2, Duration::from_mins(15)); // The activation job already completed one narrow scan, so one more
    // narrow submit stays within the budget of two.
    runtime.record_watcher_batch(&[IndexChange::Upsert("narrow-0.rs".into())]);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("narrow submit");
    assert_eq!(
        executor.calls.lock().expect("calls")[2].changes,
        [IndexChange::Upsert("narrow-0.rs".into())]
    );
    // Two successful narrow jobs (activation plus this one) have drawn down
    // the budget: the next submit is a full scan even though the delta is
    // one file.
    runtime.record_watcher_batch(&[IndexChange::Upsert("verification.rs".into())]);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("verification submit");
    assert!(
        executor.calls.lock().expect("calls")[3].changes.is_empty(),
        "the K bound turns the third narrow submit into a full scan"
    );
    // The completed full scan clears the debt.
    runtime.record_watcher_batch(&[IndexChange::Upsert("narrow-again.rs".into())]);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("post-verification submit");
    assert_eq!(
        executor.calls.lock().expect("calls")[4].changes,
        [IndexChange::Upsert("narrow-again.rs".into())]
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn periodic_full_scan_is_owed_after_the_time_bound() {
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender, root, options, _workspace) = reconciled_root(executor.clone()).await;
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    // A zero max age makes the periodic full scan owed immediately.
    runtime.set_full_scan_thresholds_for_tests(25, Duration::ZERO);
    runtime.record_watcher_batch(&[IndexChange::Upsert("aged.rs".into())]);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("aged submit");
    assert!(
        executor.calls.lock().expect("calls")[2].changes.is_empty(),
        "the T bound turns the submit into a full scan"
    );
    runtime.set_full_scan_thresholds_for_tests(25, Duration::from_mins(15));
    runtime.record_watcher_batch(&[IndexChange::Upsert("fresh-window.rs".into())]);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("fresh-window submit");
    assert_eq!(
        executor.calls.lock().expect("calls")[3].changes,
        [IndexChange::Upsert("fresh-window.rs".into())]
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn watcher_restart_during_a_running_covered_job_keeps_the_probe_armed() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    // Initial full refresh, then watcher activation.
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("initial full refresh");
    executor.release.add_permits(1);
    assert!(first.await.expect("initial task").expect("initial refresh"));
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("activation.rs".into())],
        })
        .await
        .expect("activation event");
    manager.flush_watcher(&runtime).await.expect("flush");
    jobs.recv().await.expect("activation narrow job");
    executor.release.add_permits(1);
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert!(runtime.is_reconciled());
    // A covered narrow job runs; the watcher dies while it is running.
    runtime.record_watcher_batch(&[IndexChange::Upsert("covered.rs".into())]);
    let narrow = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.submit_index(options, true).await }
    });
    let running = jobs.recv().await.expect("covered narrow job");
    assert_eq!(running.changes, [IndexChange::Upsert("covered.rs".into())]);
    manager.stop_watching(&root).await.expect("watcher stopped");
    executor.release.add_permits(1);
    narrow.await.expect("narrow task").expect("narrow submit");
    assert!(
        !runtime.is_reconciled(),
        "restart debt disarms the covered proof: the probe stays armed"
    );
    // The repair must go through the full-scan branch, never a narrow drain.
    let repair = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    let rescan = tokio::time::timeout(Duration::from_secs(5), jobs.recv())
        .await
        .expect("the repair must run")
        .expect("repair job");
    assert!(
        rescan.changes.contains(&IndexChange::Rescan),
        "restart debt forces the full-scan branch"
    );
    executor.release.add_permits(1);
    repair.await.expect("repair task").expect("repair refresh");
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn implicit_drains_reach_a_followup_behind_a_running_manual_job() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("initial full refresh");
    executor.release.add_permits(1);
    assert!(first.await.expect("initial task").expect("initial refresh"));
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("activation.rs".into())],
        })
        .await
        .expect("activation event");
    manager.flush_watcher(&runtime).await.expect("flush");
    jobs.recv().await.expect("activation narrow job");
    executor.release.add_permits(1);
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert!(runtime.is_reconciled());
    // First implicit drain runs (gated); a second implicit drain arrives
    // behind it. Its entries must reach a followup job — silently dropping
    // them into the running Manual job would lose the delta and forge the
    // revision proof (round-2 finding B1).
    runtime.record_watcher_batch(&[IndexChange::Upsert("behind/a.rs".into())]);
    let second = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.submit_index(options, false).await }
    });
    let running = jobs.recv().await.expect("first implicit drain");
    assert_eq!(running.changes, [IndexChange::Upsert("behind/a.rs".into())]);
    runtime.record_watcher_batch(&[IndexChange::Upsert("behind/b.rs".into())]);
    let third = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.submit_index(options, false).await }
    });
    executor.release.add_permits(1);
    second.await.expect("second task").expect("second submit");
    let followup = tokio::time::timeout(Duration::from_secs(5), jobs.recv())
        .await
        .expect("the followup must carry the second drain")
        .expect("followup job");
    assert_eq!(
        followup.changes,
        [IndexChange::Upsert("behind/b.rs".into())]
    );
    executor.release.add_permits(1);
    third.await.expect("third task").expect("third submit");
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert!(
        runtime.is_reconciled(),
        "both drains are covered and the root reconciles"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn failed_batch_debt_forces_the_full_branch_and_keeps_the_set() {
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, sender, root, options, _workspace) = reconciled_root(executor.clone()).await;
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    // A failed watch batch leaves repair debt with the watcher still active.
    executor.fail.store(true, Ordering::Release);
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("failed.rs".into())],
        })
        .await
        .expect("failed event");
    manager.flush_watcher(&runtime).await.expect("flush");
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    executor.fail.store(false, Ordering::Release);
    // The debt must push the implicit submit off the narrow branch even
    // though the dirty set is non-empty, and the set must survive the
    // ineligible request.
    runtime.record_watcher_batch(&[IndexChange::Upsert("later.rs".into())]);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("debt submit");
    assert!(
        executor.calls.lock().expect("calls")[3].changes.is_empty(),
        "repair debt forces the full branch despite a non-empty dirty set"
    );
    // The restore half of this shape (entries kept while the full job runs)
    // is pinned by an_ineligible_full_submit_keeps_the_set_until_it_completes,
    // which can observe mid-flight; here the synchronous RecordingExecutor
    // would only re-observe the completion-time clearing.
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn an_ineligible_full_submit_keeps_the_set_until_it_completes() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("initial full refresh");
    executor.release.add_permits(1);
    assert!(first.await.expect("initial task").expect("initial refresh"));
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("activation.rs".into())],
        })
        .await
        .expect("activation event");
    manager.flush_watcher(&runtime).await.expect("flush");
    jobs.recv().await.expect("activation narrow job");
    executor.release.add_permits(1);
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert!(runtime.is_reconciled());
    // A zero K budget makes every implicit submit owe a full scan. While the
    // full job runs, the drained entries must sit in the set (restored, not
    // consumed) so a dropped submit cannot lose them; completion clears them.
    runtime.set_full_scan_thresholds_for_tests(0, Duration::from_mins(15));
    runtime.record_watcher_batch(&[IndexChange::Upsert("owed.rs".into())]);
    let submit = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.submit_index(options, true).await }
    });
    let full = jobs.recv().await.expect("owed full scan");
    assert!(
        full.changes.is_empty(),
        "the owed periodic full scan is a whole-tree job"
    );
    let midflight = runtime.drain_dirty();
    assert_eq!(
        midflight.changes,
        [IndexChange::Upsert("owed.rs".into())],
        "an ineligible request restores the dirty set while the full job runs"
    );
    // Put the entries back so the completion-time clear below is observable
    // rather than self-fulfilling.
    runtime.restore_dirty_for_tests(midflight.changes);
    executor.release.add_permits(1);
    submit.await.expect("submit task").expect("owed submit");
    let settled = runtime.drain_dirty();
    assert!(
        settled.changes.is_empty(),
        "the completed full scan covers the restored entries and clears the set"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn a_full_scope_submit_never_forges_a_full_proof_on_a_queued_narrow_job() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let other = tempdir().expect("other workspace");
    let other_root = other.path().canonicalize().expect("other root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    // One slot: a gated job on another root keeps our root's jobs QUEUED.
    let (manager, sender) = fixture_with(
        executor.clone(),
        SchedulerConfig {
            concurrency: 1,
            ..SchedulerConfig::default()
        },
    );
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    // Reconcile our root and activate its watcher while the slot is free.
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("initial full refresh");
    executor.release.add_permits(1);
    assert!(first.await.expect("initial task").expect("initial refresh"));
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("activation.rs".into())],
        })
        .await
        .expect("activation event");
    manager.flush_watcher(&runtime).await.expect("flush");
    jobs.recv().await.expect("activation narrow job");
    executor.release.add_permits(1);
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert!(runtime.is_reconciled());
    // Occupy the single slot with another root's refresh, then queue a
    // narrow implicit drain on our root.
    let blocker = tokio::spawn({
        let manager = manager.clone();
        let options = IndexOptions {
            root: Some(other_root.clone()),
            ..IndexOptions::default()
        };
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("blocking job");
    runtime.record_watcher_batch(&[IndexChange::Upsert("queued/a.rs".into())]);
    manager
        .submit_index(options.clone(), false)
        .await
        .expect("queued narrow submit");
    // A zero K budget makes the next implicit submit a full-scope request.
    // It reuses the QUEUED narrow job, and the reuse must NOT forge a full
    // proof: the queued job stays narrow, the restored entries stay in the
    // set, and the periodic full-scan debt survives (round-3 blocker).
    runtime.set_full_scan_thresholds_for_tests(0, Duration::from_mins(15));
    runtime.record_watcher_batch(&[IndexChange::Upsert("owed/b.rs".into())]);
    manager
        .submit_index(options.clone(), false)
        .await
        .expect("full-scope submit");
    executor.release.add_permits(1);
    blocker
        .await
        .expect("blocker task")
        .expect("blocker refresh");
    let narrow = jobs.recv().await.expect("the queued narrow job runs");
    assert_eq!(
        narrow.changes,
        [IndexChange::Upsert("queued/a.rs".into())],
        "the reused job stays narrow; the dropped full scope never upgrades it"
    );
    executor.release.add_permits(1);
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert!(
        !runtime.is_reconciled(),
        "the dropped full scope must not reconcile the root"
    );
    let drained = runtime.drain_dirty();
    assert_eq!(
        drained.changes,
        [IndexChange::Upsert("owed/b.rs".into())],
        "the restored entries survive; no full scan ever covered them"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn a_probe_path_refresh_never_consumes_the_dirty_set() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("initial full refresh");
    executor.release.add_permits(1);
    assert!(first.await.expect("initial task").expect("initial refresh"));
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("activation.rs".into())],
        })
        .await
        .expect("activation event");
    manager.flush_watcher(&runtime).await.expect("flush");
    jobs.recv().await.expect("activation narrow job");
    executor.release.add_permits(1);
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert!(runtime.is_reconciled());
    // Watcher-missed staleness with pending receipts under repair debt: the
    // probe-then-Rescan flow must PEEK, not consume — an aborted caller (or
    // a probe that errors) cannot lose entries it never submitted
    // (CodeRabbit round 1). The debt forces the non-narrow branch;
    // GatedExecutor's default probe reports "not proven", forcing the
    // Rescan submit.
    runtime.require_reconciliation();
    runtime.record_watcher_batch(&[IndexChange::Upsert("missed.rs".into())]);
    let refresh = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    let rescan = jobs.recv().await.expect("the missed-change rescan");
    assert!(rescan.changes.contains(&IndexChange::Rescan));
    let midflight = runtime.peek_dirty();
    assert_eq!(
        midflight.changes,
        [IndexChange::Upsert("missed.rs".into())],
        "the probe path leaves the dirty set intact mid-flight"
    );
    executor.release.add_permits(1);
    refresh.await.expect("refresh task").expect("missed repair");
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn receipts_under_overflow_keep_the_full_scan_debt_armed() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("initial full refresh");
    executor.release.add_permits(1);
    assert!(first.await.expect("initial task").expect("initial refresh"));
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("activation.rs".into())],
        })
        .await
        .expect("activation event");
    manager.flush_watcher(&runtime).await.expect("flush");
    jobs.recv().await.expect("activation narrow job");
    executor.release.add_permits(1);
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert!(runtime.is_reconciled());
    // An overflow forces a full scan; a receipt arriving while that scan
    // runs must keep the overflow armed — the scan's proof cannot cover it
    // (CodeRabbit round 1).
    let storm: Vec<IndexChange> = (0..=1025)
        .map(|index| IndexChange::Upsert(format!("storm/file-{index}.rs").into()))
        .collect();
    runtime.record_watcher_batch(&storm);
    let owed = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.submit_index(options, true).await }
    });
    jobs.recv().await.expect("the overflow full scan");
    runtime.record_watcher_batch(&[IndexChange::Upsert("mid-scan.rs".into())]);
    executor.release.add_permits(1);
    owed.await.expect("owed task").expect("overflow submit");
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert!(
        runtime.peek_dirty().overflow,
        "a mid-scan receipt keeps the full-scan debt armed"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn a_first_ever_implicit_index_never_drains() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    // No watcher, no reconciliation proof: receipts recorded white-box must
    // never narrow the first implicit submit.
    runtime.record_watcher_batch(&[IndexChange::Upsert("pre-watch.rs".into())]);
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("first implicit index");
    assert!(
        executor.calls.lock().expect("calls")[0].changes.is_empty(),
        "a never-reconciled root takes the full-scan branch"
    );
    manager.shutdown_all().await.expect("shutdown");
}
