use super::*;
use crate::job_scheduler::{JobReason, JobState};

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
    *executor.probe.lock().expect("probe should be writable") = Some(true);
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
    *executor.probe.lock().expect("probe should be writable") = Some(false);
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
    *executor.probe.lock().expect("probe should be writable") = Some(true);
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
    *executor.probe.lock().expect("probe should be writable") = Some(false);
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
