use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use notify::{
    Config as NotifyConfig, Event, EventKind, PollWatcher, RecommendedWatcher, RecursiveMode,
    Watcher,
    event::{ModifyKind, RemoveKind, RenameMode},
};
use tokio::{
    sync::{Mutex, Notify, mpsc, oneshot},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    HostError,
    api::{
        RootSpec, TaskControl, WatchRequest, WorkspaceChange, WorkspaceChangeBatch,
        WorkspaceWatchSessionPort, WorkspaceWatcherFactoryPort,
    },
    change_set::ChangeSet,
};

const DEFAULT_RAW_EVENT_CAPACITY: usize = 4_096;
const DEFAULT_BATCH_CAPACITY: usize = 16;

#[derive(Clone, Debug)]
pub struct NativeWatcherConfig {
    pub debounce: Duration,
    pub max_wait: Duration,
    pub reconcile_interval: Option<Duration>,
    pub resume_check_interval: Option<Duration>,
    pub resume_threshold: Duration,
    pub max_changed_paths: usize,
    pub raw_event_capacity: usize,
    pub batch_capacity: usize,
    /// Uses notify's polling backend when set; `None` selects the native backend.
    pub poll_interval: Option<Duration>,
    /// Suppression window after each stream (re)creation during which the
    /// backend's initial-state artifact events for already-registered
    /// directories are dropped instead of manufacturing a dirty rescan.
    pub artifact_window: Duration,
}

impl Default for NativeWatcherConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(750),
            max_wait: Duration::from_secs(5),
            reconcile_interval: Some(Duration::from_hours(1)),
            resume_check_interval: Some(Duration::from_secs(30)),
            resume_threshold: Duration::from_secs(90),
            max_changed_paths: 1_000,
            raw_event_capacity: DEFAULT_RAW_EVENT_CAPACITY,
            batch_capacity: DEFAULT_BATCH_CAPACITY,
            poll_interval: None,
            artifact_window: Duration::from_secs(5),
        }
    }
}

#[derive(Clone, Debug)]
pub struct NativeWatcherFactory {
    config: NativeWatcherConfig,
}

impl NativeWatcherFactory {
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: NativeWatcherConfig::default(),
        }
    }

    #[must_use]
    pub fn with_config(mut self, config: NativeWatcherConfig) -> Self {
        self.config = config;
        self
    }
}

impl Default for NativeWatcherFactory {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl WorkspaceWatcherFactoryPort for NativeWatcherFactory {
    async fn watch(
        &self,
        request: &WatchRequest,
        control: &TaskControl,
    ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
        check_control(control)?;
        let root = request.root.clone();
        if !root.path.is_absolute() {
            return Err(HostError::invalid_argument(format!(
                "watch root must be absolute: {}",
                root.path.display()
            )));
        }
        let metadata = fs::metadata(&root.path).map_err(|error| {
            HostError::invalid_argument(format!(
                "watch root {} could not be inspected: {error}",
                root.path.display()
            ))
        })?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(HostError::invalid_argument(format!(
                "watch root {} must be a file or directory",
                root.path.display()
            )));
        }

        let config = normalize_config(self.config.clone());
        let (raw_sender, raw_receiver) = mpsc::channel(config.raw_event_capacity);
        let overflowed = Arc::new(AtomicBool::new(false));
        let overflow_notify = Arc::new(Notify::new());
        let watcher_root = root.clone();
        let watcher_sender = raw_sender.clone();
        let watcher_overflow = Arc::clone(&overflowed);
        let watcher_notify = Arc::clone(&overflow_notify);
        let root_is_file = metadata.is_file();
        let poll_interval = config.poll_interval;
        let suppressed_events = Arc::new(AtomicU64::new(0));
        let watcher_suppressed = Arc::clone(&suppressed_events);
        let initialization = tokio::task::spawn_blocking(move || {
            create_watcher(
                &watcher_root,
                root_is_file,
                &watcher_sender,
                &watcher_overflow,
                &watcher_notify,
                poll_interval,
                config.artifact_window,
                watcher_suppressed,
            )
        });
        let watcher = tokio::select! {
            () = control.cancellation.cancelled() => return Err(HostError::cancelled("watcher initialization was cancelled")),
            () = deadline_wait(control.deadline) => return Err(HostError::deadline_exceeded("watcher initialization exceeded its deadline")),
            result = initialization => match result.map_err(watcher_error)? {
                Ok(watcher) => Some(watcher),
                Err(error) => {
                    warn!(%error, "native watcher initialization failed; retrying in background");
                    None
                }
            },
        };
        let (batch_sender, batch_receiver) = mpsc::channel(config.batch_capacity);
        let close = CancellationToken::new();
        let (flush_sender, flush_receiver) = mpsc::channel(1);
        let task = tokio::spawn(watch_loop(WatchLoop {
            flush_receiver,
            root,
            root_is_file: metadata.is_file(),
            config,
            watcher,
            raw_sender,
            raw_receiver,
            overflowed,
            overflow_notify,
            batch_sender,
            close: close.clone(),
            suppressed_events,
        }));
        Ok(Arc::new(NativeWatchSession {
            inner: Arc::new(WatchSessionInner {
                receiver: Mutex::new(batch_receiver),
                flush_sender,
                close,
                task: StdMutex::new(Some(task)),
            }),
        }))
    }
}

#[derive(Debug)]
struct NativeWatchSession {
    inner: Arc<WatchSessionInner>,
}

#[derive(Debug)]
struct FlushRequest {
    reconcile: bool,
    acknowledge: oneshot::Sender<()>,
}

#[derive(Debug)]
struct WatchSessionInner {
    flush_sender: mpsc::Sender<FlushRequest>,
    receiver: Mutex<mpsc::Receiver<WorkspaceChangeBatch>>,
    close: CancellationToken,
    task: StdMutex<Option<JoinHandle<()>>>,
}

impl Drop for WatchSessionInner {
    fn drop(&mut self) {
        self.close.cancel();
        if let Ok(mut task) = self.task.lock()
            && let Some(task) = task.take()
        {
            task.abort();
        }
    }
}

impl NativeWatchSession {
    async fn flush_changes(&self, reconcile: bool) -> Result<(), HostError> {
        let (sender, receiver) = oneshot::channel();
        self.inner
            .flush_sender
            .send(FlushRequest {
                reconcile,
                acknowledge: sender,
            })
            .await
            .map_err(|_| HostError::resource_closed("workspace watcher has stopped"))?;
        receiver
            .await
            .map_err(|_| HostError::resource_closed("workspace watcher flush was interrupted"))
    }
}

#[async_trait]
impl WorkspaceWatchSessionPort for NativeWatchSession {
    async fn flush(&self) -> Result<(), HostError> {
        self.flush_changes(true).await
    }

    async fn flush_pending(&self) -> Result<(), HostError> {
        self.flush_changes(false).await
    }

    async fn next_changes(&self, control: &TaskControl) -> Result<WorkspaceChangeBatch, HostError> {
        check_control(control)?;
        if self.inner.close.is_cancelled() {
            return Err(HostError::resource_closed(
                "workspace watch session has been closed",
            ));
        }
        let mut receiver = self.inner.receiver.lock().await;
        tokio::select! {
            () = self.inner.close.cancelled() => Err(HostError::resource_closed(
                "workspace watch session has been closed",
            )),
            () = control.cancellation.cancelled() => Err(HostError::cancelled(
                "waiting for workspace changes was cancelled",
            )),
            () = deadline_wait(control.deadline) => Err(HostError::deadline_exceeded(
                "waiting for workspace changes exceeded its deadline",
            )),
            batch = receiver.recv() => batch.ok_or_else(|| HostError::resource_closed(
                "workspace watch session is no longer available",
            )),
        }
    }

    async fn close(&self) -> Result<(), HostError> {
        self.inner.close.cancel();
        let task = lock_task(&self.inner.task).take();
        if let Some(task) = task {
            task.await.map_err(|error| {
                HostError::internal(format!("native watcher task failed: {error}"))
            })?;
        }
        Ok(())
    }
}

struct WatchLoop {
    flush_receiver: mpsc::Receiver<FlushRequest>,
    root: RootSpec,
    root_is_file: bool,
    config: NativeWatcherConfig,
    watcher: Option<NativeWatcher>,
    raw_sender: mpsc::Sender<notify::Result<Event>>,
    raw_receiver: mpsc::Receiver<notify::Result<Event>>,
    overflowed: Arc<AtomicBool>,
    overflow_notify: Arc<Notify>,
    batch_sender: mpsc::Sender<WorkspaceChangeBatch>,
    close: CancellationToken,
    /// Shared with the resident watcher and threaded through recoveries so
    /// the suppressed-event count survives backend recreation.
    suppressed_events: Arc<AtomicU64>,
}

/// The post-recovery stabilization deadline must not expire while the
/// initial-state artifact window is still open: resetting `consecutive_errors`
/// inside the window would keep a replay-deterministic failure spinning at the
/// base retry cadence instead of backing off (jordigilh/zvec-grep#157).
fn stable_after_artifact_window(state: &WatchLoop, now: Instant) -> Instant {
    let plain = now + Duration::from_secs(1);
    match state
        .watcher
        .as_ref()
        .and_then(|watcher| watcher.artifact_deadline)
    {
        Some(window_end) => plain.max(window_end + Duration::from_secs(1)),
        None => plain,
    }
}

#[allow(clippy::too_many_lines)]
async fn watch_loop(mut state: WatchLoop) {
    let mut changes = ChangeSet::new(state.config.max_changed_paths);
    let mut debounce_deadline = None;
    let mut max_wait_deadline = None;
    let mut reconcile_deadline = state
        .config
        .reconcile_interval
        .map(|interval| Instant::now() + interval);
    let mut resume_deadline = state
        .config
        .resume_check_interval
        .map(|interval| Instant::now() + interval);
    let mut last_resume_check = Instant::now();
    let initialization_failed = state.watcher.is_none();
    let mut retry_deadline = initialization_failed.then(|| Instant::now() + retry_delay(1));
    let mut stable_deadline =
        (!initialization_failed).then(|| Instant::now() + Duration::from_secs(1));
    let mut consecutive_errors = u32::from(initialization_failed);
    let mut recovery_reconcile_pending = initialization_failed;
    let mut pending_flush: Option<oneshot::Sender<()>> = None;
    if initialization_failed {
        changes.require_full_rescan();
        schedule_flush(
            &state.config,
            &mut debounce_deadline,
            &mut max_wait_deadline,
        );
    }

    loop {
        // Drain delivered raw events before acknowledging a reader's barrier.
        // Events not delivered by the OS are covered by recovery/periodic rescans.
        if pending_flush.is_some() && state.raw_receiver.is_empty() {
            if state.overflowed.swap(false, Ordering::AcqRel)
                || state.watcher.is_none()
                || retry_deadline.is_some()
            {
                changes.require_full_rescan();
                match refresh_watcher(&mut state).await {
                    Ok(()) if state.watcher.is_some() && consecutive_errors > 0 => {
                        retry_deadline = None;
                        stable_deadline =
                            Some(stable_after_artifact_window(&state, Instant::now()));
                    }
                    Ok(()) => {}
                    Err(error) => {
                        warn!(%error, "could not refresh watcher registrations at reader barrier");
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        stable_deadline = None;
                        retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                        recovery_reconcile_pending = true;
                    }
                }
            }
            if !flush_changes(&mut changes, &state.batch_sender, &state.close).await {
                break;
            }
            debounce_deadline = None;
            max_wait_deadline = None;
            if let Some(acknowledge) = pending_flush.take() {
                let _ = acknowledge.send(());
            }
        }
        let mut refresh_registration = false;
        tokio::select! {
            () = state.close.cancelled() => break,
            Some(request) = state.flush_receiver.recv(), if pending_flush.is_none() => {
                if !request.reconcile {
                    pending_flush = Some(request.acknowledge);
                    continue;
                }
                // Reconciliation covers native events still pending delivery or normalization.
                refresh_registration = true;
                changes.require_full_rescan();
                if !flush_changes(&mut changes, &state.batch_sender, &state.close).await {
                    break;
                }
                debounce_deadline = None;
                max_wait_deadline = None;
                let _ = request.acknowledge.send(());
            }
            () = sleep_until_option(debounce_deadline) => {
                if !flush_changes(&mut changes, &state.batch_sender, &state.close).await {
                    break;
                }
                debounce_deadline = None;
                max_wait_deadline = None;
            }
            () = sleep_until_option(max_wait_deadline) => {
                if !flush_changes(&mut changes, &state.batch_sender, &state.close).await {
                    break;
                }
                debounce_deadline = None;
                max_wait_deadline = None;
            }
            () = sleep_until_option(reconcile_deadline) => {
                refresh_registration = true;
                changes.require_full_rescan();
                schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                reconcile_deadline = state.config.reconcile_interval.map(|interval| Instant::now() + interval);
            }
            () = sleep_until_option(resume_deadline) => {
                let now = Instant::now();
                if now.duration_since(last_resume_check) > state.config.resume_threshold {
                    refresh_registration = true;
                    changes.require_full_rescan();
                    schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                }
                last_resume_check = now;
                resume_deadline = state.config.resume_check_interval.map(|interval| now + interval);
            }
            () = sleep_until_option(stable_deadline) => {
                // A registration refresh can have re-armed the artifact window
                // after this deadline was scheduled; never reset the error
                // budget inside a window (jordigilh/zvec-grep#157).
                if state
                    .watcher
                    .as_ref()
                    .is_some_and(NativeWatcher::artifact_window_open)
                {
                    stable_deadline = Some(stable_after_artifact_window(&state, Instant::now()));
                } else {
                    consecutive_errors = 0;
                    recovery_reconcile_pending = false;
                    stable_deadline = None;
                }
            }
            () = sleep_until_option(retry_deadline) => {
                let root = state.root.clone();
                let root_is_file = state.root_is_file;
                let sender = state.raw_sender.clone();
                let overflowed = Arc::clone(&state.overflowed);
                let notify = Arc::clone(&state.overflow_notify);
                let interval = state.config.poll_interval;
                let artifact_window = state.config.artifact_window;
                let recovered_suppressed = Arc::clone(&state.suppressed_events);
                let recovered = tokio::task::spawn_blocking(move || create_watcher(
                    &root, root_is_file, &sender, &overflowed, &notify, interval, artifact_window, recovered_suppressed,
                )).await.map_err(watcher_error).and_then(|result| result);
                match recovered {
                    Ok(watcher) => {
                        state.watcher = Some(watcher);
                        retry_deadline = None;
                        stable_deadline = Some(stable_after_artifact_window(&state, Instant::now()));
                        // Reconcile changes missed between backend failure and recovery.
                        changes.require_full_rescan();
                        schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                    }
                    Err(error) => {
                        warn!(%error, "failed to recover native watcher");
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                    }
                }
            }
            () = state.overflow_notify.notified() => {
                if state.overflowed.swap(false, Ordering::AcqRel) {
                    refresh_registration = true;
                    changes.require_full_rescan();
                    schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                }
            }
            raw = state.raw_receiver.recv() => {
                let Some(raw) = raw else { break; };
                match raw {
                    Ok(event) => {
                        let root = state.root.clone();
                        let root_is_file = state.root_is_file;
                        let watcher = state.watcher.take();
                        let result = tokio::task::spawn_blocking(move || {
                            let mut watcher = watcher;
                            // Evaluate the initial-state artifact suppression on the
                            // raw event, before alias translation can expand it into
                            // paths outside the frozen snapshot, and skip the
                            // registration refresh for suppressed events.
                            let suppressed = watcher.as_ref().is_some_and(|watcher| {
                                suppresses_stream_start_artifact(
                                    &event,
                                    &watcher.artifact_snapshot,
                                    watcher.artifact_window_open(),
                                )
                            });
                            if suppressed {
                                if let Some(watcher) = watcher.as_ref() {
                                    // Logged with the running session total; the
                                    // counter is host-native-internal — a
                                    // suppressed event produces no batch, so the
                                    // daemon's watcher_batches never aliases it.
                                    let dropped = watcher
                                        .suppressed_artifact_events
                                        .fetch_add(1, Ordering::Relaxed)
                                        + 1;
                                    debug!(
                                        kind = ?event.kind,
                                        path = ?event.paths.first(),
                                        suppressed_artifact_events = dropped,
                                        "stream-start artifact event suppressed"
                                    );
                                }
                                return (watcher, Ok(Vec::new()));
                            }
                            let events = watcher.as_ref().map_or_else(
                                || vec![event.clone()],
                                |watcher| {
                                    watcher
                                        .aliases
                                        .translated_events(&event, &root.owned_paths)
                                },
                            );
                            let result = events.iter().try_fold(NormalizedEvent { changes: Vec::new(), refresh_registration: false }, |mut combined, translated| {
                                let normalized = normalize_event(&root, root_is_file, translated)?;
                                combined.changes.extend(normalized.changes);
                                combined.refresh_registration |= normalized.refresh_registration;
                                Ok::<_, HostError>(combined)
                            });
                            let result = result.and_then(|normalized| {
                                if let Some(watcher) = &mut watcher
                                    && (normalized.refresh_registration || watcher.registered_path_changed(&event)) {
                                    root.policy.invalidate()?;
                                    watcher.refresh(&root, root_is_file, false)?;
                                }
                                Ok(normalized.changes)
                            });
                            (watcher, result)
                        }).await;
                        match result {
                            Ok((watcher, Ok(event_changes))) => {
                                state.watcher = watcher;
                                for change in event_changes {
                                    changes.add(change);
                                }
                            }
                            Ok((watcher, Err(error))) => {
                                warn!(%error, "native watcher event policy failed");
                                state.watcher = watcher;
                                consecutive_errors = consecutive_errors.saturating_add(1);
                                stable_deadline = None;
                                retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                                if !recovery_reconcile_pending {
                                    recovery_reconcile_pending = true;
                                    changes.require_full_rescan();
                                }
                            }
                            Err(error) => {
                                warn!(%error, "native watcher event worker failed");
                                state.watcher.take();
                                consecutive_errors = consecutive_errors.saturating_add(1);
                                stable_deadline = None;
                                retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                                if !recovery_reconcile_pending {
                                    recovery_reconcile_pending = true;
                                    changes.require_full_rescan();
                                }
                            }
                        }
                        if !changes.is_empty() {
                            schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                        }
                    }
                    Err(error) => {
                        warn!(%error, "native watcher backend failed");
                        state.watcher.take();
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        stable_deadline = None;
                        retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                        if !recovery_reconcile_pending {
                            recovery_reconcile_pending = true;
                            changes.require_full_rescan();
                            schedule_flush(&state.config, &mut debounce_deadline, &mut max_wait_deadline);
                        }
                    }
                }
            }
        }
        if refresh_registration {
            match refresh_watcher(&mut state).await {
                Ok(()) if state.watcher.is_some() && consecutive_errors > 0 => {
                    retry_deadline = None;
                    stable_deadline = Some(stable_after_artifact_window(&state, Instant::now()));
                }
                Ok(()) => {}
                Err(error) => {
                    warn!(%error, "could not reconcile watcher registrations");
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    stable_deadline = None;
                    retry_deadline = Some(Instant::now() + retry_delay(consecutive_errors));
                    if !recovery_reconcile_pending {
                        recovery_reconcile_pending = true;
                        changes.require_full_rescan();
                        schedule_flush(
                            &state.config,
                            &mut debounce_deadline,
                            &mut max_wait_deadline,
                        );
                    }
                }
            }
        }
    }
    state.watcher.take();
}

async fn refresh_watcher(state: &mut WatchLoop) -> Result<(), HostError> {
    let Some(mut watcher) = state.watcher.take() else {
        return Ok(());
    };
    let root = state.root.clone();
    let root_is_file = state.root_is_file;
    let (watcher, result) = tokio::task::spawn_blocking(move || {
        let result = root
            .policy
            .invalidate()
            .and_then(|()| watcher.refresh(&root, root_is_file, false));
        (watcher, result)
    })
    .await
    .map_err(watcher_error)?;
    state.watcher = Some(watcher);
    result
}

#[allow(clippy::too_many_arguments)]
fn create_watcher(
    root: &RootSpec,
    root_is_file: bool,
    raw_sender: &mpsc::Sender<notify::Result<Event>>,
    overflowed: &Arc<AtomicBool>,
    overflow_notify: &Arc<Notify>,
    poll_interval: Option<Duration>,
    artifact_window: Duration,
    suppressed_events: Arc<AtomicU64>,
) -> Result<NativeWatcher, HostError> {
    root.policy.invalidate()?;
    let sender = raw_sender.clone();
    let overflowed = Arc::clone(overflowed);
    let overflow_notify = Arc::clone(overflow_notify);
    let handler = move |event| {
        enqueue_event(event, &sender, &overflowed, &overflow_notify);
    };
    let backend = if let Some(interval) = poll_interval {
        WatchBackend::Poll(
            PollWatcher::new(
                handler,
                NotifyConfig::default()
                    .with_poll_interval(interval)
                    .with_compare_contents(true)
                    .with_follow_symlinks(root.follow),
            )
            .map_err(watcher_error)?,
        )
    } else {
        WatchBackend::Recommended(
            RecommendedWatcher::new(
                handler,
                NotifyConfig::default().with_follow_symlinks(root.follow),
            )
            .map_err(watcher_error)?,
        )
    };
    let mut watcher = NativeWatcher {
        backend,
        registrations: BTreeMap::new(),
        aliases: WatchAliases::default(),
        artifact_window,
        artifact_deadline: None,
        artifact_snapshot: BTreeSet::new(),
        backend_touched: false,
        suppressed_artifact_events: suppressed_events,
    };
    watcher.refresh(root, root_is_file, true)?;
    if !watcher.backend_touched {
        // Registration discovered nothing to watch (for example a file root);
        // the window is still armed so the stream's own announcement of the
        // root cannot manufacture a rescan.
        watcher.arm_artifact_window(&root.path, true);
    }
    Ok(watcher)
}

/// Whether an event is part of the backend's initial-state artifact burst that
/// follows every stream (re)creation: creation or metadata-modification kinds
/// for directories frozen into the creation-time snapshot. Such events
/// are the watcher's own announcement of pre-existing state, not user changes,
/// and must not manufacture a rescan. Everything else — removals, renames,
/// content writes, unknown paths, and pathless events — always passes.
fn suppresses_stream_start_artifact(
    event: &Event,
    snapshot: &BTreeSet<PathBuf>,
    window_open: bool,
) -> bool {
    window_open
        && !event.paths.is_empty()
        && event.paths.iter().all(|path| snapshot.contains(path))
        && matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Modify(ModifyKind::Metadata(_))
        )
}

fn enqueue_event(
    event: notify::Result<Event>,
    sender: &mpsc::Sender<notify::Result<Event>>,
    overflowed: &AtomicBool,
    overflow_notify: &Notify,
) {
    // Directory enumeration itself produces access events on Linux. Drop them
    // before they can overflow the queue and trigger another enumeration.
    if matches!(&event, Ok(event) if matches!(event.kind, EventKind::Access(_)) && !event.need_rescan())
    {
        return;
    }
    if sender.try_send(event).is_err() {
        overflowed.store(true, Ordering::Release);
        overflow_notify.notify_one();
    }
}

fn watcher_error(error: impl std::fmt::Display) -> HostError {
    HostError::storage_failure("native-watcher", error.to_string())
}

struct NativeWatcher {
    backend: WatchBackend,
    registrations: BTreeMap<PathBuf, DirectoryIdentity>,
    aliases: WatchAliases,
    /// Suppression-window duration applied at each stream (re)creation.
    artifact_window: Duration,
    /// Deadline of the open initial-state artifact window, if any.
    artifact_deadline: Option<Instant>,
    /// Directories vouched for at watcher creation (registered + canonical
    /// forms). Shrinks only as registrations are unregistered — never grows
    /// between creations: incremental refreshes extend the deadline without
    /// recomputing membership.
    artifact_snapshot: BTreeSet<PathBuf>,
    /// Whether the current registration pass touched the OS backend; only a
    /// real backend call recreates the stream and rearms the window.
    backend_touched: bool,
    /// Artifact events dropped by the suppression window, with a summary in
    /// the logs. Shared across backend recoveries so the count is per session,
    /// mirroring the daemon's dirty-batch counter — a suppressed event
    /// produces no batch, so the two counters never alias (PR #158 review).
    suppressed_artifact_events: Arc<AtomicU64>,
}

#[derive(Default)]
struct WatchAliases {
    directories: BTreeMap<PathBuf, PathBuf>,
    files: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
}

impl WatchAliases {
    fn translated_events(&self, event: &Event, owned_paths: &[PathBuf]) -> Vec<Event> {
        if event.paths.is_empty() {
            return vec![event.clone()];
        }
        event
            .paths
            .iter()
            .enumerate()
            // Filter owned paths while the raw identity is still available:
            // alias translation below would replace them with non-owned alias
            // paths the normalize-level filter cannot recognize. Skipping a
            // raw index also drops that index's topology alias expansion —
            // desired, since that expansion is how storage-internal removals
            // would otherwise reach the workspace through an allowed symlink.
            // Rename direction is preserved: each emitted event's kind is
            // assigned from the original index before this filter.
            .filter(|(_, path)| !owned_paths.iter().any(|owned| path.starts_with(owned)))
            .map(|(index, path)| {
                let mut translated = event.clone();
                if matches!(
                    event.kind,
                    EventKind::Modify(ModifyKind::Name(RenameMode::Both))
                ) {
                    translated.kind = EventKind::Modify(ModifyKind::Name(if index == 0 {
                        RenameMode::From
                    } else {
                        RenameMode::To
                    }));
                }
                let mut paths = BTreeSet::new();
                let directory_alias = self
                    .directories
                    .iter()
                    .filter(|(target, _)| path.starts_with(target))
                    .max_by_key(|(target, _)| target.components().count());
                if let Some((target, alias)) = directory_alias {
                    paths.insert(
                        alias.join(path.strip_prefix(target).expect("matched directory prefix")),
                    );
                } else {
                    paths.insert(path.clone());
                }
                if let Some(aliases) = self.files.get(path) {
                    paths.extend(aliases.iter().cloned());
                }
                if is_topology_event(event.kind) {
                    // A missing target's ancestors are watched until its parent reappears.
                    for (target, aliases) in &self.files {
                        if target.starts_with(path) {
                            paths.extend(aliases.iter().cloned());
                        }
                    }
                    for (target, alias) in &self.directories {
                        if target.starts_with(path) {
                            paths.insert(alias.clone());
                        }
                    }
                }
                translated.paths = paths.into_iter().collect();
                translated
            })
            .collect()
    }
}

#[derive(Default)]
struct WatchPlan {
    directories: BTreeSet<PathBuf>,
    aliases: WatchAliases,
}

/// Stable directory identity without retaining an extra OS file handle per watch.
#[derive(Eq, PartialEq)]
struct DirectoryIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

impl DirectoryIdentity {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                created: metadata.created().ok(),
            }
        }
    }
}

enum WatchBackend {
    Recommended(RecommendedWatcher),
    Poll(PollWatcher),
}

impl NativeWatcher {
    /// Arms the initial-state artifact window: sets (or extends) the deadline
    /// during which creation/metadata-modification events for snapshot members
    /// are dropped as the backend's own announcement of pre-existing state.
    ///
    /// The initial-state artifact is an `FSEvents` behavior: the macOS native
    /// backend announces pre-existing directories once per stream (re)creation.
    /// Polling and inotify backends never produce it, and suppressing their
    /// genuine recreation events would lose changes (jordigilh/zvec-grep#157).
    ///
    /// The snapshot is seeded only at watcher creation (`seed_snapshot = true`),
    /// the one context where every registration's coverage is vouched for by
    /// construction: `watch_workspace` refuses unindexed roots, and the
    /// recovery path forces a full rescan. Incremental refreshes
    /// (`seed_snapshot = false`) extend the deadline only — membership never
    /// grows between creations, so a directory first registered mid-watch stays
    /// out of the snapshot until its own creation events pass and schedule its
    /// scan. The set shrinks only when `unregister` prunes a removed directory.
    ///
    /// Residual, named at the seed: a directory created after the index
    /// snapshot and before watcher creation is frozen here with no scheduled
    /// coverage — its files' write events predate the session and were never
    /// queued. Files written after the session starts always pass (suppression
    /// requires every event path in the snapshot). Strict refreshes recover
    /// through the daemon's reconciliation probe — the daemon marks the
    /// runtime un-reconciled when installing the watcher, so the probe
    /// rescans; eventual reads serve without it until a later event or the
    /// one-hour reconcile interval. File roots are never frozen: their
    /// recreation `Upsert` must pass, and a spurious root-file announcement
    /// is a bounded no-op refresh. A mid-watch-registered directory is re-announced
    /// by every later stream recreation — one coalesced `RescanDirectory`
    /// each, bounded, since arming only follows a real backend touch.
    /// Pre-fix, the artifact burst masked the seed residual by forcing a
    /// rescan; suppressing it is the trade that fixes jordigilh/zvec-grep#157.
    fn arm_artifact_window(&mut self, root: &Path, seed_snapshot: bool) {
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (root, seed_snapshot, &self.artifact_window);
        }
        #[cfg(target_os = "macos")]
        {
            if matches!(self.backend, WatchBackend::Poll(_)) {
                return;
            }
            if seed_snapshot {
                let mut snapshot = BTreeSet::new();
                // Only directory roots are frozen: a file root has no
                // unregister to clear its entry, so freezing it would drop
                // the recreation Upsert when the file is recreated inside the
                // window. A spurious root-file announcement passing through is
                // a bounded no-op refresh instead (jordigilh/zvec-grep#158).
                let mut paths: Vec<PathBuf> = Vec::new();
                if root.is_dir() {
                    paths.push(root.to_path_buf());
                }
                paths.extend(self.registrations.keys().cloned());
                for path in paths {
                    snapshot.insert(path.clone());
                    if let Ok(canonical) = fs::canonicalize(&path) {
                        snapshot.insert(canonical);
                    }
                }
                self.artifact_snapshot = snapshot;
            }
            self.artifact_deadline = Some(Instant::now() + self.artifact_window);
        }
    }

    /// Removes the unregistered path and its descendants from the snapshot in
    /// both raw and canonical forms, so a deleted-then-recreated directory is
    /// never stale-frozen: its recreation `Create` must pass.
    fn prune_artifact_snapshot(&mut self, path: &Path) {
        let mut prefixes = vec![path.to_path_buf()];
        if fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_symlink()) {
            // A real directory: its canonical form is itself, safe as a
            // prefix for the raw/canonical entry pair.
            if let Ok(canonical) = fs::canonicalize(path) {
                prefixes.push(canonical);
            }
        } else if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            // The path is a symlink or already gone. Never canonicalize the
            // symlink itself — that resolves to its target, an unrelated tree
            // whose entries below an outside-root ancestor would be wiped.
            // Derive the canonical form of the PATH LOCATION from the
            // surviving parent instead; the seeded target entry is handled
            // exactly by the alias lookup below.
            if let Ok(canonical_parent) = fs::canonicalize(parent) {
                prefixes.push(canonical_parent.join(name));
            }
        }
        // A registered symlink resolves to its target at seed time, so the
        // snapshot can hold the target under a path unrelated to the alias —
        // canonicalizing the now-dangling alias cannot recover it. Remove the
        // recorded canonical targets of this registration as exact entries,
        // and only when no remaining registration still resolves to them: a
        // target can coincide with another registration's canonical form (for
        // example the root's watched parent), and that registration's entries
        // must survive. Entries below an outside-root target belong to their
        // own registrations and are pruned when those unregister.
        let targets: Vec<PathBuf> = self
            .aliases
            .directories
            .iter()
            .filter(|(_, alias)| alias.as_path() == path)
            .map(|(target, _)| target.clone())
            .collect();
        for target in targets {
            let still_covered = self.registrations.keys().any(|registered| {
                fs::canonicalize(registered).is_ok_and(|canonical| canonical == target)
            });
            if !still_covered {
                self.artifact_snapshot.remove(&target);
            }
        }
        self.artifact_snapshot
            .retain(|entry| !prefixes.iter().any(|prefix| entry.starts_with(prefix)));
    }

    fn artifact_window_open(&self) -> bool {
        self.artifact_deadline
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    fn registered_path_changed(&self, event: &Event) -> bool {
        is_topology_event(event.kind)
            && event.paths.iter().any(|path| {
                self.registrations.contains_key(path)
                    || self
                        .aliases
                        .directories
                        .iter()
                        .any(|(target, alias)| target.starts_with(path) || alias == path)
                    || self
                        .aliases
                        .files
                        .iter()
                        .any(|(target, aliases)| target.starts_with(path) || aliases.contains(path))
            })
    }

    fn refresh(
        &mut self,
        root: &RootSpec,
        root_is_file: bool,
        seed_snapshot: bool,
    ) -> Result<(), HostError> {
        self.backend_touched = false;
        let desired = watch_directories(root, root_is_file, &mut |path| self.register(path))?;
        let stale: Vec<_> = self
            .registrations
            .keys()
            .filter(|path| !desired.directories.contains(*path))
            .cloned()
            .collect();
        for path in stale {
            self.unregister(&path);
        }
        self.aliases = desired.aliases;
        if self.backend_touched {
            self.arm_artifact_window(&root.path, seed_snapshot);
        }
        Ok(())
    }

    fn unregister(&mut self, path: &Path) {
        // Removed directories can have already been dropped by the backend.
        let _ = match &mut self.backend {
            WatchBackend::Recommended(watcher) => watcher.unwatch(path),
            WatchBackend::Poll(watcher) => watcher.unwatch(path),
        };
        self.backend_touched = true;
        self.registrations.remove(path);
        self.prune_artifact_snapshot(path);
    }

    fn register(&mut self, path: &Path) -> Result<(), HostError> {
        let identity = match fs::metadata(path) {
            Ok(metadata) => DirectoryIdentity::from_metadata(&metadata),
            Err(_) if !path.exists() => return Ok(()),
            Err(error) => return Err(watcher_error(error)),
        };
        if self.registrations.get(path) == Some(&identity) {
            return Ok(());
        }
        if self.registrations.contains_key(path) {
            self.unregister(path);
        }
        let result = match &mut self.backend {
            WatchBackend::Recommended(watcher) => watcher.watch(path, RecursiveMode::NonRecursive),
            WatchBackend::Poll(watcher) => watcher.watch(path, RecursiveMode::NonRecursive),
        };
        match result {
            Ok(()) => {
                self.backend_touched = true;
                self.registrations.insert(path.to_path_buf(), identity);
                Ok(())
            }
            Err(_) if !path.exists() => Ok(()),
            Err(error) => Err(watcher_error(format!(
                "could not watch {}: {error}",
                path.display()
            ))),
        }
    }
}

/// Discover only traversable directories before asking the OS to allocate watches.
fn watch_directories(
    root: &RootSpec,
    root_is_file: bool,
    register: &mut impl FnMut(&Path) -> Result<(), HostError>,
) -> Result<WatchPlan, HostError> {
    let mut plan = WatchPlan::default();
    // Watching the parent preserves root replacement and recreation detection.
    add_existing_parent(&root.path, &mut plan.directories);
    for control_path in root.policy.control_paths() {
        add_existing_parent(&control_path, &mut plan.directories);
    }
    for path in &plan.directories {
        register(path)?;
    }
    if root_is_file {
        if fs::symlink_metadata(&root.path).is_ok_and(|metadata| metadata.is_symlink()) {
            add_file_link(root, &root.path, &mut plan, register)?;
        }
    } else {
        let mut visited = BTreeSet::new();
        collect_watch_directories(root, &root.path, 0, &mut visited, &mut plan, register)?;
    }
    // Traversal may discover additional rule files (including symlink targets).
    for control in root.policy.control_paths() {
        let mut parents = BTreeSet::new();
        add_existing_parent(&control, &mut parents);
        for parent in parents {
            if plan.directories.insert(parent.clone()) {
                register(&parent)?;
            }
        }
    }
    Ok(plan)
}

fn add_existing_parent(path: &Path, directories: &mut BTreeSet<PathBuf>) {
    let mut parent = path.parent();
    while let Some(path) = parent {
        if path.is_dir() {
            directories.insert(path.to_path_buf());
            break;
        }
        parent = path.parent();
    }
}

fn collect_watch_directories(
    root: &RootSpec,
    path: &Path,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    plan: &mut WatchPlan,
    register: &mut impl FnMut(&Path) -> Result<(), HostError>,
) -> Result<(), HostError> {
    if !path.is_dir() || !root.policy.can_descend(path)? {
        return Ok(());
    }
    let Ok(canonical) = fs::canonicalize(path) else {
        return Ok(());
    };
    if !visited.insert(canonical.clone()) {
        return Ok(());
    }
    if canonical != path {
        plan.aliases
            .directories
            .insert(canonical, path.to_path_buf());
    }
    // Register before enumerating children so concurrent directory creation is queued.
    if plan.directories.insert(path.to_path_buf()) {
        register(path)?;
    }
    if root.max_depth.is_some_and(|maximum| depth + 1 > maximum) {
        return Ok(());
    }
    let descend = root.recursive && root.max_depth.is_none_or(|maximum| depth + 1 < maximum);
    let Ok(entries) = fs::read_dir(path) else {
        return Ok(());
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && descend {
            collect_watch_directories(root, &entry.path(), depth + 1, visited, plan, register)?;
        } else if root.follow && file_type.is_symlink() {
            if entry.path().is_dir() {
                if descend {
                    collect_watch_directories(
                        root,
                        &entry.path(),
                        depth + 1,
                        visited,
                        plan,
                        register,
                    )?;
                }
            } else {
                add_file_link(root, &entry.path(), plan, register)?;
            }
        }
    }
    Ok(())
}

fn add_file_link(
    root: &RootSpec,
    alias: &Path,
    plan: &mut WatchPlan,
    register: &mut impl FnMut(&Path) -> Result<(), HostError>,
) -> Result<(), HostError> {
    if !root.policy.includes_file(alias)? && !root.policy.can_descend(alias)? {
        return Ok(());
    }
    let Ok(link) = fs::read_link(alias) else {
        return Ok(());
    };
    let target = alias.parent().unwrap_or(&root.path).join(link);
    // Resolve as much as exists, preserving missing target components for recreation.
    let Some(target) = resolve_missing_path(&target) else {
        return Ok(());
    };
    plan.aliases
        .files
        .entry(target.clone())
        .or_default()
        .insert(alias.to_path_buf());
    let mut parents = BTreeSet::new();
    add_existing_parent(&target, &mut parents);
    for parent in parents {
        if plan.directories.insert(parent.clone()) {
            register(&parent)?;
        }
    }
    Ok(())
}

fn resolve_missing_path(path: &Path) -> Option<PathBuf> {
    for ancestor in path.ancestors() {
        if let Ok(canonical) = fs::canonicalize(ancestor) {
            return Some(canonical.join(path.strip_prefix(ancestor).ok()?));
        }
    }
    None
}

fn is_owned_path(root: &RootSpec, path: &Path) -> bool {
    root.owned_paths.iter().any(|owned| path.starts_with(owned))
}

fn is_topology_event(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    )
}

#[derive(Default)]
struct NormalizedEvent {
    changes: Vec<WorkspaceChange>,
    refresh_registration: bool,
}

fn normalize_event(
    root: &RootSpec,
    root_is_file: bool,
    event: &Event,
) -> Result<NormalizedEvent, HostError> {
    // The workspace's own index storage must never mark the workspace dirty,
    // including for shapes that bypass the policy gates below (kernel-coalesced
    // rescans, removals, rename sources). Events that carry only owned paths
    // are the watcher observing its own writes.
    if !event.paths.is_empty() && event.paths.iter().all(|path| is_owned_path(root, path)) {
        return Ok(NormalizedEvent::default());
    }
    let mut normalized = NormalizedEvent::default();
    if event.need_rescan() || matches!(event.kind, EventKind::Any | EventKind::Other) {
        root.policy.invalidate()?;
        normalized.changes.push(WorkspaceChange::Rescan);
        normalized.refresh_registration = true;
        return Ok(normalized);
    }
    if matches!(event.kind, EventKind::Access(_)) {
        return Ok(normalized);
    }
    let topology_event = is_topology_event(event.kind);
    let control_paths = root.policy.control_paths();
    for (index, path) in event.paths.iter().enumerate() {
        if is_owned_path(root, path) {
            continue;
        }
        if let Some(change) = normalize_policy_change(root, path, topology_event, &control_paths)? {
            normalized.changes.push(change);
            normalized.refresh_registration = true;
            continue;
        }
        if path == &root.path && !root_is_file {
            normalized.changes.push(WorkspaceChange::Rescan);
            normalized.refresh_registration |= topology_event;
            continue;
        }
        let Some(relative) = relative_change_path(root, root_is_file, path) else {
            continue;
        };
        // Rename sources and deletions must clear formerly indexed entries even if
        // current rules reject the path, or it cannot be inspected any more.
        if is_removed_path(event.kind, index) {
            normalized.changes.push(
                if matches!(event.kind, EventKind::Remove(RemoveKind::File)) {
                    WorkspaceChange::Delete(relative)
                } else {
                    WorkspaceChange::DeletePrefix(relative)
                },
            );
            continue;
        }
        let metadata = fs::symlink_metadata(path).ok();
        let Some(metadata) = metadata else {
            normalized
                .changes
                .push(WorkspaceChange::DeletePrefix(relative));
            continue;
        };
        let metadata = if metadata.is_symlink() {
            normalized.refresh_registration |= topology_event;
            if !root.follow {
                continue;
            }
            let Ok(metadata) = fs::metadata(path) else {
                normalized
                    .changes
                    .push(WorkspaceChange::DeletePrefix(relative));
                continue;
            };
            metadata
        } else {
            metadata
        };
        let depth = relative.components().count();
        if metadata.is_dir() {
            normalized.refresh_registration |= topology_event;
            if root.recursive
                && root.max_depth.is_none_or(|maximum| depth < maximum)
                && root.policy.can_descend(path)?
            {
                normalized
                    .changes
                    .push(WorkspaceChange::RescanDirectory(relative));
            }
        } else if metadata.is_file()
            && (root.recursive || depth <= 1)
            && root.max_depth.is_none_or(|maximum| depth <= maximum)
            && root.policy.includes_file(path)?
        {
            // Do not suppress empty/oversized files: rescanning removes their
            // previous indexed contents when they stop satisfying size limits.
            normalized.changes.push(WorkspaceChange::Upsert(relative));
        }
    }
    Ok(normalized)
}

fn normalize_policy_change(
    root: &RootSpec,
    path: &Path,
    topology_event: bool,
    control_paths: &[PathBuf],
) -> Result<Option<WorkspaceChange>, HostError> {
    if topology_event && path.is_dir() {
        // A replacement directory must not inherit its predecessor's cached rules.
        root.policy.invalidate()?;
    }
    if topology_event
        && ((root.path.starts_with(path) && path != root.path)
            || control_paths
                .iter()
                .any(|control| control != path && control.starts_with(path)))
    {
        root.policy.invalidate()?;
        return Ok(Some(WorkspaceChange::Rescan));
    }
    // Rule changes precede ordinary hidden/ignored-file checks.
    Ok(root
        .policy
        .control_file_changed(path)?
        .map(WorkspaceChange::RescanDirectory))
}

fn is_removed_path(kind: EventKind, index: usize) -> bool {
    matches!(
        kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From))
    ) || (matches!(kind, EventKind::Modify(ModifyKind::Name(RenameMode::Both))) && index == 0)
}

fn relative_change_path(root: &RootSpec, root_is_file: bool, path: &Path) -> Option<PathBuf> {
    if root_is_file && path == root.path {
        return root.path.file_name().map(PathBuf::from);
    }
    path.strip_prefix(&root.path)
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

fn schedule_flush(
    config: &NativeWatcherConfig,
    debounce_deadline: &mut Option<Instant>,
    max_wait_deadline: &mut Option<Instant>,
) {
    let now = Instant::now();
    *debounce_deadline = Some(now + config.debounce);
    max_wait_deadline.get_or_insert(now + config.max_wait);
}

async fn flush_changes(
    changes: &mut ChangeSet,
    sender: &mpsc::Sender<WorkspaceChangeBatch>,
    close: &CancellationToken,
) -> bool {
    if changes.is_empty() {
        return true;
    }
    let batch = changes.take_batch();
    tokio::select! {
        () = close.cancelled() => false,
        result = sender.send(batch) => result.is_ok(),
    }
}

async fn sleep_until_option(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn deadline_wait(deadline: Option<std::time::Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(Instant::from_std(deadline)).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn retry_delay(consecutive_errors: u32) -> Duration {
    let exponent = consecutive_errors.saturating_sub(1).min(6);
    Duration::from_millis((100_u64.saturating_mul(2_u64.pow(exponent))).min(5_000))
}

fn normalize_config(mut config: NativeWatcherConfig) -> NativeWatcherConfig {
    config.max_changed_paths = config.max_changed_paths.max(1);
    config.raw_event_capacity = config.raw_event_capacity.max(1);
    config.batch_capacity = config.batch_capacity.max(1);
    config.artifact_window = config.artifact_window.max(Duration::from_millis(1));
    config
}

fn check_control(control: &TaskControl) -> Result<(), HostError> {
    if control.cancellation.is_cancelled() {
        return Err(HostError::cancelled(
            "native watcher operation was cancelled",
        ));
    }
    if control
        .deadline
        .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    {
        return Err(HostError::deadline_exceeded(
            "native watcher operation exceeded its deadline",
        ));
    }
    Ok(())
}

fn lock_task(
    mutex: &StdMutex<Option<JoinHandle<()>>>,
) -> std::sync::MutexGuard<'_, Option<JoinHandle<()>>> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PathPolicy;
    use notify::event::{AccessKind, AccessMode, CreateKind, DataChange, Flag, MetadataKind};
    use std::{
        collections::BTreeSet,
        sync::atomic::{AtomicU64, AtomicUsize},
    };

    #[test]
    fn access_events_do_not_displace_changes_or_report_overflow() {
        let (sender, mut receiver) = mpsc::channel(1);
        let overflowed = AtomicBool::new(false);
        let overflow_notify = Notify::new();
        for kind in [
            AccessKind::Read,
            AccessKind::Open(AccessMode::Any),
            AccessKind::Close(AccessMode::Read),
            AccessKind::Close(AccessMode::Write),
        ] {
            for _ in 0..DEFAULT_RAW_EVENT_CAPACITY {
                enqueue_event(
                    Ok(Event::new(EventKind::Access(kind))),
                    &sender,
                    &overflowed,
                    &overflow_notify,
                );
            }
        }
        let change =
            Event::new(EventKind::Create(CreateKind::File)).add_path(PathBuf::from("tracked.rs"));
        enqueue_event(Ok(change.clone()), &sender, &overflowed, &overflow_notify);
        assert!(!overflowed.load(Ordering::Acquire));
        assert_eq!(receiver.try_recv().expect("change").expect("event"), change);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn raw_queue_preserves_rescan_flags_and_backend_errors() {
        let (sender, mut receiver) = mpsc::channel(2);
        let overflowed = AtomicBool::new(false);
        let overflow_notify = Notify::new();
        let event =
            Event::new(EventKind::Access(AccessKind::Open(AccessMode::Any))).set_flag(Flag::Rescan);
        enqueue_event(Ok(event.clone()), &sender, &overflowed, &overflow_notify);
        enqueue_event(
            Err(notify::Error::generic("watcher interrupted")),
            &sender,
            &overflowed,
            &overflow_notify,
        );
        assert_eq!(receiver.try_recv().expect("rescan").expect("event"), event);
        assert!(receiver.try_recv().expect("backend error").is_err());
        assert!(!overflowed.load(Ordering::Acquire));

        let temporary = tempfile::tempdir().expect("fixture");
        let root = test_root(temporary.path(), temporary.path().join(".rules"));
        let normalized = normalize_event(&root, false, &event).expect("rescan event");
        assert_eq!(normalized.changes, vec![WorkspaceChange::Rescan]);
        assert!(normalized.refresh_registration);
    }

    #[test]
    fn actionable_events_still_report_raw_queue_overflow() {
        let (sender, _receiver) = mpsc::channel(1);
        let overflowed = AtomicBool::new(false);
        let overflow_notify = Notify::new();
        for _ in 0..2 {
            enqueue_event(
                Ok(Event::new(EventKind::Create(CreateKind::File))),
                &sender,
                &overflowed,
                &overflow_notify,
            );
        }
        assert!(overflowed.load(Ordering::Acquire));
    }

    #[test]
    fn watcher_recovery_uses_node_backoff_schedule() {
        let expected = [100, 200, 400, 800, 1_600, 3_200, 5_000, 5_000];
        assert_eq!(
            (1..=8)
                .map(|attempt| retry_delay(attempt).as_millis())
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[derive(Debug)]
    struct TestPolicy {
        excluded: PathBuf,
        control_file: PathBuf,
        control_changes: AtomicUsize,
        invalidations: AtomicUsize,
    }

    impl PathPolicy for TestPolicy {
        fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
            Ok(!path.starts_with(&self.excluded) && path != self.control_file)
        }

        fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
            Ok(!path.starts_with(&self.excluded))
        }

        fn control_file_changed(&self, path: &Path) -> Result<Option<PathBuf>, HostError> {
            if path != self.control_file {
                return Ok(None);
            }
            self.control_changes.fetch_add(1, Ordering::Relaxed);
            Ok(Some(PathBuf::new()))
        }

        fn control_paths(&self) -> Vec<PathBuf> {
            vec![self.control_file.clone()]
        }

        fn invalidate(&self) -> Result<(), HostError> {
            self.invalidations.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    fn test_root(path: &Path, control_file: PathBuf) -> RootSpec {
        RootSpec::new(
            path.to_path_buf(),
            Arc::new(TestPolicy {
                excluded: path.join("blocked"),
                control_file,
                control_changes: AtomicUsize::new(0),
                invalidations: AtomicUsize::new(0),
            }),
        )
    }

    #[test]
    fn watch_registration_prunes_excluded_trees_and_preserves_external_controls() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        fs::create_dir_all(root.join("selected/deeper")).expect("selected directories");
        fs::create_dir_all(root.join("blocked/deep/deeper")).expect("excluded directories");
        fs::create_dir_all(temporary.path().join("config")).expect("external config directory");
        let spec = test_root(&root, temporary.path().join("config/missing/.ignore"));
        let mut registered = Vec::new();
        let plan = watch_directories(&spec, false, &mut |path| {
            registered.push(path.to_path_buf());
            Ok(())
        })
        .expect("watch paths");
        let paths = plan.directories;
        assert!(paths.contains(&root));
        assert!(paths.contains(&root.join("selected/deeper")));
        assert!(paths.contains(&temporary.path().join("config")));
        assert!(
            !paths
                .iter()
                .any(|path| path.starts_with(root.join("blocked")))
        );
        let parent = registered
            .iter()
            .position(|path| path == &root.join("selected"))
            .expect("parent watch");
        let child = registered
            .iter()
            .position(|path| path == &root.join("selected/deeper"))
            .expect("child watch");
        assert!(parent < child, "register before visiting children");
    }

    #[test]
    fn removed_or_renamed_sources_are_not_lost_to_current_selection_rules() {
        let temporary = tempfile::tempdir().expect("fixture");
        let spec = test_root(temporary.path(), temporary.path().join(".rules"));
        let old = temporary.path().join("blocked/old.rs");
        fs::create_dir_all(old.parent().expect("old parent")).expect("blocked directory");
        // A rename source can already have been recreated before delivery.
        fs::write(&old, "replacement").expect("replacement file");
        let destination = temporary.path().join("new.rs");
        fs::write(&destination, "renamed source").expect("destination");
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(old.clone())
            .add_path(destination);
        assert_eq!(
            normalize_event(&spec, false, &event)
                .expect("rename")
                .changes,
            vec![
                WorkspaceChange::DeletePrefix(PathBuf::from("blocked/old.rs")),
                WorkspaceChange::Upsert(PathBuf::from("new.rs")),
            ]
        );
        let event = Event::new(EventKind::Remove(RemoveKind::File)).add_path(old);
        assert_eq!(
            normalize_event(&spec, false, &event)
                .expect("deletion")
                .changes,
            vec![WorkspaceChange::Delete(PathBuf::from("blocked/old.rs"))]
        );
    }

    #[test]
    fn external_control_changes_invalidate_policy_before_normal_filtering() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        let control = temporary.path().join("external.ignore");
        let spec = test_root(&root, control.clone());
        let event = Event::new(EventKind::Remove(RemoveKind::File)).add_path(control);
        let result = normalize_event(&spec, false, &event).expect("control change");
        assert!(result.refresh_registration);
        assert_eq!(
            result.changes,
            vec![WorkspaceChange::RescanDirectory(PathBuf::new())]
        );
    }

    #[test]
    fn ordinary_file_creation_does_not_reenumerate_all_watch_directories() {
        let temporary = tempfile::tempdir().expect("fixture");
        let path = temporary.path().join("new.rs");
        fs::write(&path, "fn new() {}").expect("new file");
        let spec = test_root(temporary.path(), temporary.path().join(".rules"));
        let event = Event::new(EventKind::Create(CreateKind::File)).add_path(path);
        let result = normalize_event(&spec, false, &event).expect("creation");
        assert!(!result.refresh_registration);
        assert_eq!(
            result.changes,
            vec![WorkspaceChange::Upsert(PathBuf::from("new.rs"))]
        );
    }
    #[test]
    fn unknown_events_discard_cached_rules_before_reconciliation() {
        let temporary = tempfile::tempdir().expect("fixture");
        let policy = Arc::new(TestPolicy {
            excluded: temporary.path().join("blocked"),
            control_file: temporary.path().join(".rules"),
            control_changes: AtomicUsize::new(0),
            invalidations: AtomicUsize::new(0),
        });
        let spec = RootSpec::new(temporary.path().to_path_buf(), policy.clone());
        let result = normalize_event(&spec, false, &Event::new(EventKind::Any)).expect("reconcile");
        assert_eq!(policy.invalidations.load(Ordering::Relaxed), 1);
        assert!(result.refresh_registration);
        assert_eq!(result.changes, vec![WorkspaceChange::Rescan]);
    }
    #[test]
    fn owned_paths_never_produce_changes() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        fs::create_dir_all(root.join(".zvec-grep/generations")).expect("index home");
        let mut spec = test_root(&root, temporary.path().join(".rules"));
        spec.owned_paths = vec![root.join(".zvec-grep")];

        // (a) A kernel-coalesced rescan attributed to the index directory.
        let rescan = Event::new(EventKind::Other)
            .set_flag(Flag::Rescan)
            .add_path(root.join(".zvec-grep"));
        assert_eq!(
            normalize_event(&spec, false, &rescan)
                .expect("owned rescan")
                .changes,
            Vec::new(),
            "owned-path rescan flags must not produce changes"
        );

        // (b) Removal of the index directory itself.
        let removed =
            Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(root.join(".zvec-grep"));
        assert_eq!(
            normalize_event(&spec, false, &removed)
                .expect("owned removal")
                .changes,
            Vec::new(),
            "owned-path removals must not produce changes"
        );

        // (c) A rename source inside the index storage.
        let renamed = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(root.join(".zvec-grep/generations/g"));
        assert_eq!(
            normalize_event(&spec, false, &renamed)
                .expect("owned rename")
                .changes,
            Vec::new(),
            "owned-path rename sources must not produce changes"
        );

        // Controls: genuine shapes keep their current behavior.
        let root_rescan = Event::new(EventKind::Other)
            .set_flag(Flag::Rescan)
            .add_path(root.clone());
        assert_eq!(
            normalize_event(&spec, false, &root_rescan)
                .expect("root rescan")
                .changes,
            vec![WorkspaceChange::Rescan]
        );
        let pathless = Event::new(EventKind::Any);
        assert_eq!(
            normalize_event(&spec, false, &pathless)
                .expect("pathless rescan")
                .changes,
            vec![WorkspaceChange::Rescan]
        );
        fs::write(root.join("new.rs"), "destination").expect("destination");
        let mixed = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(root.join(".zvec-grep/generations/g"))
            .add_path(root.join("new.rs"));
        assert_eq!(
            normalize_event(&spec, false, &mixed)
                .expect("mixed rename")
                .changes,
            vec![WorkspaceChange::Upsert(PathBuf::from("new.rs"))],
            "the non-owned half of a mixed event must survive"
        );
    }

    #[test]
    fn stream_start_artifact_shapes_are_suppressed() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        fs::create_dir_all(root.join("src")).expect("tree");
        let mut snapshot = BTreeSet::new();
        snapshot.insert(root.clone());
        snapshot.insert(root.join("src"));

        for kind in [
            EventKind::Create(CreateKind::Folder),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Extended)),
        ] {
            let event = Event::new(kind).add_path(root.clone());
            assert!(
                suppresses_stream_start_artifact(&event, &snapshot, true),
                "artifact shape {kind:?} must be suppressed inside the window"
            );
        }

        // Window closed: never suppressed.
        let closed = Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.clone());
        assert!(!suppresses_stream_start_artifact(&closed, &snapshot, false));

        // Genuine shapes always pass, even in-window.
        let removed = Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(root.clone());
        assert!(!suppresses_stream_start_artifact(&removed, &snapshot, true));
        let renamed =
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any))).add_path(root.clone());
        assert!(!suppresses_stream_start_artifact(&renamed, &snapshot, true));
        let content = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(root.join("src/lib.rs"));
        assert!(!suppresses_stream_start_artifact(&content, &snapshot, true));
        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert!(
            !suppresses_stream_start_artifact(&rescan, &snapshot, true),
            "pathless events must never be suppressed"
        );

        // Unknown and mixed paths pass.
        let unknown =
            Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("elsewhere"));
        assert!(!suppresses_stream_start_artifact(&unknown, &snapshot, true));
        let mixed = Event::new(EventKind::Create(CreateKind::Folder))
            .add_path(root.clone())
            .add_path(root.join("elsewhere"));
        assert!(!suppresses_stream_start_artifact(&mixed, &snapshot, true));
    }

    // Uses the real backend through create_watcher, so the artifact window only
    // arms on macOS FSEvents; inotify and polling never deliver the shapes.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn stream_start_artifacts_do_not_dirty_the_batch_channel() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        fs::create_dir_all(root.join("src")).expect("tree");
        let spec = test_root(&root, temporary.path().join(".rules"));
        let (raw_sender, raw_receiver) = mpsc::channel(DEFAULT_RAW_EVENT_CAPACITY);
        let overflowed = Arc::new(AtomicBool::new(false));
        let overflow_notify = Arc::new(Notify::new());
        let config = NativeWatcherConfig {
            artifact_window: Duration::from_millis(80),
            ..NativeWatcherConfig::default()
        };
        let suppressed_events = Arc::new(AtomicU64::new(0));
        let watcher = create_watcher(
            &spec,
            false,
            &raw_sender,
            &overflowed,
            &overflow_notify,
            None,
            config.artifact_window,
            Arc::clone(&suppressed_events),
        )
        .expect("watcher");
        let (batch_sender, mut batch_receiver) = mpsc::channel(DEFAULT_BATCH_CAPACITY);
        let close = CancellationToken::new();
        let (flush_sender, flush_receiver) = mpsc::channel(1);
        let state = WatchLoop {
            flush_receiver,
            root: spec,
            root_is_file: false,
            config,
            watcher: Some(watcher),
            raw_sender: raw_sender.clone(),
            raw_receiver,
            overflowed,
            overflow_notify,
            batch_sender,
            close: close.clone(),
            suppressed_events: Arc::clone(&suppressed_events),
        };
        let task = tokio::spawn(watch_loop(state));

        // In-window artifact events must be consumed without producing a batch.
        for kind in [
            EventKind::Create(CreateKind::Folder),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Extended)),
        ] {
            let event = Event::new(kind).add_path(root.clone());
            raw_sender
                .send(Ok(event))
                .await
                .expect("artifact event queued");
        }
        let (acknowledge, acknowledged) = oneshot::channel();
        flush_sender
            .send(FlushRequest {
                reconcile: false,
                acknowledge,
            })
            .await
            .expect("flush requested");
        acknowledged.await.expect("flush acknowledged");
        let leaked = tokio::time::timeout(Duration::from_millis(200), batch_receiver.recv()).await;
        assert!(
            leaked.is_err(),
            "in-window artifact events must not produce a batch: {leaked:?}"
        );

        // P-H1: the dropped events are individually observable — the barrier
        // settles processing before the ack, so the counter is settled here.
        let suppressed_in_window = suppressed_events.load(Ordering::Relaxed);
        assert!(
            suppressed_in_window >= 2,
            "each suppressed artifact event must be counted: {suppressed_in_window}"
        );

        // After the window expires, the same shape is delivered again; the
        // baseline is taken after the window provably closed.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let baseline = suppressed_events.load(Ordering::Relaxed);
        let event = Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.clone());
        raw_sender
            .send(Ok(event))
            .await
            .expect("post-window event queued");
        let batch = tokio::time::timeout(Duration::from_secs(2), batch_receiver.recv())
            .await
            .expect("post-window batch")
            .expect("batch channel open");
        assert_eq!(batch.changes, vec![WorkspaceChange::Rescan]);
        assert_eq!(
            suppressed_events.load(Ordering::Relaxed),
            baseline,
            "a delivered event must not grow the suppressed counter"
        );

        close.cancel();
        let _ = task.await;
    }

    #[test]
    fn owned_paths_survive_alias_translation() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().canonicalize().expect("root");
        let owned = root.join(".zvec-grep");
        let alias = root.join("linked");
        let mut aliases = WatchAliases::default();
        aliases.directories.insert(owned.join("gen"), alias.clone());
        aliases.files.insert(
            owned.join("gen/file"),
            BTreeSet::from([alias.join("file-alias")]),
        );
        let owned_paths = vec![owned.clone()];

        // P-C1: an owned removal maps through the directory alias to a
        // non-owned path pre-fix; the raw-index filter must drop it entirely.
        let event = Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(owned.join("gen"));
        assert!(
            aliases.translated_events(&event, &owned_paths).is_empty(),
            "owned removals must not reach the workspace through an alias"
        );

        // P-C2: a mixed rename keeps the non-owned half with its original
        // direction; the owned half is skipped, not merged into the survivor.
        let destination = root.join("moved.rs");
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(owned.join("gen/manifest.json"))
            .add_path(destination.clone());
        let translated = aliases.translated_events(&event, &owned_paths);
        assert_eq!(translated.len(), 1);
        assert_eq!(
            translated[0].kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            "the non-owned half keeps the direction of its original index"
        );
        assert_eq!(translated[0].paths, vec![destination]);

        // P-C5: an owned topology event that is an ancestor of stored alias
        // targets must not expand to their non-owned alias paths.
        let event = Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(owned.clone());
        assert!(
            aliases.translated_events(&event, &owned_paths).is_empty(),
            "owned topology events must not expand into alias paths"
        );

        // Control: without owned paths the same events translate as before.
        assert_eq!(
            aliases
                .translated_events(
                    &Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(owned.join("gen")),
                    &[]
                )
                .len(),
            1
        );
    }

    // Uses the real backend through create_watcher, so the artifact window only
    // arms on macOS FSEvents; inotify and polling never deliver the shapes.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn newly_registered_directories_keep_their_creation_events() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        fs::create_dir_all(root.join("a")).expect("pre-existing tree");
        fs::write(root.join("a/lib.rs"), "fn initial() {}").expect("pre-existing file");
        let spec = test_root(&root, temporary.path().join(".rules"));
        let (raw_sender, raw_receiver) = mpsc::channel(DEFAULT_RAW_EVENT_CAPACITY);
        let overflowed = Arc::new(AtomicBool::new(false));
        let overflow_notify = Arc::new(Notify::new());
        let config = NativeWatcherConfig {
            artifact_window: Duration::from_secs(5),
            ..NativeWatcherConfig::default()
        };
        let suppressed_events = Arc::new(AtomicU64::new(0));
        let mut watcher = create_watcher(
            &spec,
            false,
            &raw_sender,
            &overflowed,
            &overflow_notify,
            None,
            config.artifact_window,
            Arc::clone(&suppressed_events),
        )
        .expect("watcher");

        // A sibling directory appears on disk; the incremental refresh
        // registers it, and its creation event is still queued in-window.
        fs::create_dir_all(root.join("b/inner")).expect("new tree");
        watcher
            .refresh(&spec, false, false)
            .expect("incremental refresh");

        // P-B1: the pre-existing directory stays frozen in the snapshot; the
        // newly-registered one does not.
        assert!(watcher.artifact_snapshot.contains(&root));
        assert!(watcher.artifact_snapshot.contains(&root.join("a")));
        assert!(
            !watcher.artifact_snapshot.contains(&root.join("b")),
            "newly-registered directories must not be frozen into the snapshot"
        );

        // P-D2: a second incremental pass (registering another new directory)
        // must not freeze the first pass's new directory either — the snapshot
        // never grows between creations.
        fs::create_dir_all(root.join("c")).expect("second new tree");
        watcher
            .refresh(&spec, false, false)
            .expect("second incremental refresh");
        assert!(
            !watcher.artifact_snapshot.contains(&root.join("b")),
            "a later pass must never freeze a mid-watch-registered directory"
        );
        assert!(
            !watcher.artifact_snapshot.contains(&root.join("c")),
            "the second pass's own registration stays unfrozen"
        );

        let (batch_sender, mut batch_receiver) = mpsc::channel(DEFAULT_BATCH_CAPACITY);
        let close = CancellationToken::new();
        let (flush_sender, flush_receiver) = mpsc::channel(1);
        let state = WatchLoop {
            flush_receiver,
            root: spec,
            root_is_file: false,
            config,
            watcher: Some(watcher),
            raw_sender: raw_sender.clone(),
            raw_receiver,
            overflowed,
            overflow_notify,
            batch_sender,
            close: close.clone(),
            suppressed_events,
        };
        let task = tokio::spawn(watch_loop(state));

        // P-B2: the newly-registered directory's creation event passes
        // in-window and schedules its rescan...
        raw_sender
            .send(Ok(
                Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("b"))
            ))
            .await
            .expect("new-tree event queued");
        let (acknowledge, acknowledged) = oneshot::channel();
        flush_sender
            .send(FlushRequest {
                reconcile: false,
                acknowledge,
            })
            .await
            .expect("flush requested");
        acknowledged.await.expect("flush acknowledged");
        let batch = tokio::time::timeout(Duration::from_secs(2), batch_receiver.recv())
            .await
            .expect("new-tree batch")
            .expect("batch channel open");
        assert!(
            batch
                .changes
                .contains(&WorkspaceChange::RescanDirectory(PathBuf::from("b"))),
            "newly-registered directories must keep their creation events: {batch:?}"
        );

        // ...while the pre-existing directory's artifact shape stays suppressed.
        raw_sender
            .send(Ok(
                Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("a"))
            ))
            .await
            .expect("pre-existing event queued");
        let (acknowledge, acknowledged) = oneshot::channel();
        flush_sender
            .send(FlushRequest {
                reconcile: false,
                acknowledge,
            })
            .await
            .expect("flush requested");
        acknowledged.await.expect("flush acknowledged");
        let leaked = tokio::time::timeout(Duration::from_millis(200), batch_receiver.recv()).await;
        assert!(
            leaked.is_err(),
            "pre-existing directories stay suppressed in-window: {leaked:?}"
        );

        // P-B4: the artifact suppression only freezes directories; file events
        // under a frozen directory always pass, which is also what bounds the
        // seed residual to directories left empty in the index-to-watch window.
        raw_sender
            .send(Ok(Event::new(EventKind::Modify(ModifyKind::Data(
                DataChange::Content,
            )))
            .add_path(root.join("a/lib.rs"))))
            .await
            .expect("file event queued");
        let (acknowledge, acknowledged) = oneshot::channel();
        flush_sender
            .send(FlushRequest {
                reconcile: false,
                acknowledge,
            })
            .await
            .expect("flush requested");
        acknowledged.await.expect("flush acknowledged");
        let batch = tokio::time::timeout(Duration::from_secs(2), batch_receiver.recv())
            .await
            .expect("file-event batch")
            .expect("batch channel open");
        assert!(
            batch
                .changes
                .contains(&WorkspaceChange::Upsert(PathBuf::from("a/lib.rs"))),
            "file events under frozen directories must pass: {batch:?}"
        );

        close.cancel();
        let _ = task.await;
    }

    // P-D3: unregistering a seeded directory prunes it (raw and canonical
    // forms), so a later recreation is not stale-frozen and its creation
    // event passes.
    #[cfg(target_os = "macos")]
    #[test]
    fn unregistered_directories_are_pruned_from_the_artifact_snapshot() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        fs::create_dir_all(root.join("a")).expect("seeded tree");
        let spec = test_root(&root, temporary.path().join(".rules"));
        let (sender, _receiver) = mpsc::channel(DEFAULT_RAW_EVENT_CAPACITY);
        let mut watcher = create_watcher(
            &spec,
            false,
            &sender,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Notify::new()),
            None,
            Duration::from_secs(5),
            Arc::new(AtomicU64::new(0)),
        )
        .expect("watcher");
        let raw_a = root.join("a");
        let canonical_a = fs::canonicalize(&raw_a).expect("canonical");
        assert!(watcher.artifact_snapshot.contains(&raw_a));
        assert!(watcher.artifact_snapshot.contains(&canonical_a));

        fs::remove_dir_all(&raw_a).expect("delete seeded directory");
        watcher
            .refresh(&spec, false, false)
            .expect("pruning refresh");
        assert!(
            !watcher.artifact_snapshot.contains(&raw_a)
                && !watcher.artifact_snapshot.contains(&canonical_a),
            "unregistered directories must leave the snapshot in both path forms"
        );

        fs::create_dir(&raw_a).expect("recreate directory");
        watcher
            .refresh(&spec, false, false)
            .expect("recreation refresh");
        assert!(
            !watcher.artifact_snapshot.contains(&raw_a),
            "a recreated directory must not be re-frozen: its creation event must pass"
        );
    }

    // A registered symlink seeds its resolved target into the snapshot; when
    // the registration goes away, the target must be pruned too, or a
    // recreated target announced on its canonical path would be stale-frozen.
    #[cfg(target_os = "macos")]
    #[test]
    fn pruning_a_symlink_registration_removes_its_resolved_target() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        let real = root.join("z-real");
        fs::create_dir_all(&real).expect("target directory");
        std::os::unix::fs::symlink(&real, root.join("a-alias")).expect("directory alias");
        let mut spec = test_root(&root, temporary.path().join(".rules"));
        spec.follow = true;
        let (sender, _receiver) = mpsc::channel(DEFAULT_RAW_EVENT_CAPACITY);
        let mut watcher = create_watcher(
            &spec,
            false,
            &sender,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Notify::new()),
            None,
            Duration::from_secs(5),
            Arc::new(AtomicU64::new(0)),
        )
        .expect("watcher");
        let alias = root.join("a-alias");
        let canonical_real = fs::canonicalize(&alias).expect("alias resolves to the target");
        assert_eq!(canonical_real, real.canonicalize().expect("real"));
        assert!(watcher.artifact_snapshot.contains(&alias));
        assert!(
            watcher.artifact_snapshot.contains(&canonical_real),
            "the seed holds the symlink's resolved target"
        );

        // The target disappears, so the dangling alias is unregistered; the
        // resolved target must leave the snapshot with it.
        fs::remove_dir_all(&real).expect("delete target");
        watcher
            .refresh(&spec, false, false)
            .expect("pruning refresh");
        assert!(
            !watcher.artifact_snapshot.contains(&canonical_real),
            "the resolved target must not survive the alias registration"
        );
        assert!(!watcher.artifact_snapshot.contains(&alias));
    }

    // File roots are never frozen: their recreation Upsert must pass, and the
    // seed covers only the registered parent directory.
    #[cfg(target_os = "macos")]
    #[test]
    fn file_roots_are_not_frozen_into_the_artifact_snapshot() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("single.rs");
        fs::write(&root, "fn root() {}").expect("file root");
        let mut spec = test_root(&root, temporary.path().join(".rules"));
        spec.recursive = false;
        let (sender, _receiver) = mpsc::channel(DEFAULT_RAW_EVENT_CAPACITY);
        let watcher = create_watcher(
            &spec,
            true,
            &sender,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Notify::new()),
            None,
            Duration::from_secs(5),
            Arc::new(AtomicU64::new(0)),
        )
        .expect("watcher");
        assert!(
            !watcher.artifact_snapshot.contains(&root),
            "a file root must never be frozen: its recreation Upsert must pass"
        );
        let parent = fs::canonicalize(root.parent().expect("parent")).expect("parent");
        assert!(
            watcher.artifact_snapshot.contains(&parent),
            "the registered parent is still suppressed"
        );
    }

    // An alias target outside the root is an ancestor of every snapshot
    // entry; pruning it must remove only what that alias seeded — the entries
    // below it, and the target itself when another registration still
    // resolves to it, must survive.
    #[cfg(target_os = "macos")]
    #[test]
    fn pruning_an_outside_root_alias_target_is_bounded_to_its_own_entries() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        let real = root.join("z-real");
        fs::create_dir_all(&real).expect("tree");
        // up -> .. : the alias resolves to the tempdir, an ancestor of the
        // whole workspace that the root's parent registration also watches.
        std::os::unix::fs::symlink("..", root.join("up")).expect("outside alias");
        let mut spec = test_root(&root, temporary.path().join(".rules"));
        spec.follow = true;
        let (sender, _receiver) = mpsc::channel(DEFAULT_RAW_EVENT_CAPACITY);
        let mut watcher = create_watcher(
            &spec,
            false,
            &sender,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Notify::new()),
            None,
            Duration::from_secs(5),
            Arc::new(AtomicU64::new(0)),
        )
        .expect("watcher");
        let alias = root.join("up");
        let outside_target = fs::canonicalize(&alias).expect("alias resolves");
        assert_eq!(
            outside_target,
            temporary.path().canonicalize().expect("tmp")
        );
        assert!(watcher.artifact_snapshot.contains(&alias));
        assert!(watcher.artifact_snapshot.contains(&root));
        assert!(watcher.artifact_snapshot.contains(&real));

        fs::remove_file(&alias).expect("remove alias");
        watcher
            .refresh(&spec, false, false)
            .expect("pruning refresh");
        assert!(
            !watcher.artifact_snapshot.contains(&alias),
            "the removed alias leaves the snapshot"
        );
        assert!(
            watcher.artifact_snapshot.contains(&root) && watcher.artifact_snapshot.contains(&real),
            "entries below an outside target must survive the prune"
        );
        assert!(
            watcher.artifact_snapshot.contains(&outside_target),
            "a target still resolved by a remaining registration is kept"
        );
    }

    // A policy change can unregister a symlink while it still resolves; the
    // canonicalized alias then points at an outside-root ancestor, and the
    // prune must not use it as a prefix — only the alias's own entries leave.
    #[cfg(target_os = "macos")]
    #[test]
    fn pruning_a_resolving_alias_keeps_entries_under_its_target() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().join("workspace");
        let real = root.join("z-real");
        fs::create_dir_all(&real).expect("tree");
        std::os::unix::fs::symlink("..", root.join("up")).expect("outside alias");
        let mut spec = test_root(&root, temporary.path().join(".rules"));
        spec.follow = true;
        let (sender, _receiver) = mpsc::channel(DEFAULT_RAW_EVENT_CAPACITY);
        let mut watcher = create_watcher(
            &spec,
            false,
            &sender,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Notify::new()),
            None,
            Duration::from_secs(5),
            Arc::new(AtomicU64::new(0)),
        )
        .expect("watcher");
        let alias = root.join("up");
        let outside_target = fs::canonicalize(&alias).expect("alias still resolves");
        assert!(watcher.artifact_snapshot.contains(&alias));
        assert!(watcher.artifact_snapshot.contains(&root));
        assert!(watcher.artifact_snapshot.contains(&real));

        // The policy now excludes the alias while it still resolves.
        let mut excluded = RootSpec::new(
            root.clone(),
            Arc::new(TestPolicy {
                excluded: alias.clone(),
                control_file: temporary.path().join(".rules"),
                control_changes: AtomicUsize::new(0),
                invalidations: AtomicUsize::new(0),
            }),
        );
        excluded.follow = true;
        watcher
            .refresh(&excluded, false, false)
            .expect("pruning refresh");
        assert!(
            !watcher.artifact_snapshot.contains(&alias),
            "the excluded alias leaves the snapshot"
        );
        assert!(
            watcher.artifact_snapshot.contains(&root) && watcher.artifact_snapshot.contains(&real),
            "entries under the resolving target must survive the prune"
        );
        assert!(
            watcher.artifact_snapshot.contains(&outside_target),
            "a target still resolved by a remaining registration is kept"
        );
    }

    #[cfg(unix)]
    #[test]
    fn canonical_directory_events_and_rename_sources_use_the_discovered_alias() {
        let temporary = tempfile::tempdir().expect("fixture");
        let root = temporary.path().canonicalize().expect("root");
        let real = root.join("z-real");
        fs::create_dir(&real).expect("target directory");
        std::os::unix::fs::symlink(&real, root.join("a-alias")).expect("directory alias");
        let mut spec = RootSpec::new(root.clone(), Arc::new(crate::AllowAllPaths));
        spec.follow = true;
        let plan = watch_directories(&spec, false, &mut |_| Ok(())).expect("watch plan");
        assert!(plan.directories.contains(&root.join("a-alias")));
        assert!(!plan.directories.contains(&real));
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(real.join("old.rs"))
            .add_path(real.join("new.rs"));
        let translated = plan.aliases.translated_events(&event, &[]);
        assert_eq!(translated.len(), 2);
        assert_eq!(
            translated[0].kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::From))
        );
        assert_eq!(translated[0].paths, vec![root.join("a-alias/old.rs")]);
        assert_eq!(
            translated[1].kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::To))
        );
        assert_eq!(translated[1].paths, vec![root.join("a-alias/new.rs")]);
    }

    #[test]
    fn replacement_directories_discard_cached_ignore_rules_before_matching() {
        let temporary = tempfile::tempdir().expect("fixture");
        let replacement = temporary.path().join("replacement");
        fs::create_dir(&replacement).expect("replacement directory");
        let policy = Arc::new(TestPolicy {
            excluded: temporary.path().join("blocked"),
            control_file: temporary.path().join(".rules"),
            control_changes: AtomicUsize::new(0),
            invalidations: AtomicUsize::new(0),
        });
        let spec = RootSpec::new(temporary.path().to_path_buf(), policy.clone());
        let event = Event::new(EventKind::Create(CreateKind::Folder)).add_path(replacement);
        let result = normalize_event(&spec, false, &event).expect("new directory");
        assert_eq!(policy.invalidations.load(Ordering::Relaxed), 1);
        assert_eq!(
            result.changes,
            vec![WorkspaceChange::RescanDirectory("replacement".into())]
        );
    }
    #[derive(Debug)]
    struct MarkerPolicy {
        directory: PathBuf,
        marker: PathBuf,
        controls: StdMutex<Vec<PathBuf>>,
    }

    impl PathPolicy for MarkerPolicy {
        fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
            self.can_descend(path)
        }

        fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
            if path.starts_with(&self.directory) && self.marker.exists() {
                *self.controls.lock().expect("controls") = vec![self.marker.clone()];
                return Ok(false);
            }
            Ok(!path.starts_with(&self.marker))
        }

        fn control_paths(&self) -> Vec<PathBuf> {
            self.controls.lock().expect("controls").clone()
        }
    }

    #[test]
    fn a_dynamically_discovered_marker_keeps_only_the_rejected_directory_watch() {
        let temporary = tempfile::tempdir().expect("fixture");
        let directory = temporary.path().join("nested");
        let marker = directory.join(".git");
        fs::create_dir_all(marker.join("objects/deep")).expect("marker subtree");
        fs::create_dir_all(directory.join("src/deep")).expect("source subtree");
        let policy = Arc::new(MarkerPolicy {
            directory: directory.clone(),
            marker: marker.clone(),
            controls: StdMutex::new(Vec::new()),
        });
        let spec = RootSpec::new(temporary.path().to_path_buf(), policy);
        let (sender, _receiver) = mpsc::channel(32);
        let mut watcher = create_watcher(
            &spec,
            false,
            &sender,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Notify::new()),
            Some(Duration::from_secs(60)),
            Duration::ZERO,
            Arc::new(AtomicU64::new(0)),
        )
        .expect("watcher");
        assert!(
            watcher.registrations.contains_key(&directory),
            "retain marker observation"
        );
        assert!(!watcher.registrations.contains_key(&marker));
        assert!(!watcher.registrations.contains_key(&directory.join("src")));
        fs::remove_dir_all(&marker).expect("remove directory marker");
        watcher
            .refresh(&spec, false, false)
            .expect("reopen subtree");
        assert!(
            watcher
                .registrations
                .contains_key(&directory.join("src/deep"))
        );
        fs::write(&marker, "marker file").expect("create file marker");
        watcher
            .refresh(&spec, false, false)
            .expect("close subtree again");
        assert!(watcher.registrations.contains_key(&directory));
        assert!(!watcher.registrations.contains_key(&directory.join("src")));
        assert!(
            !watcher
                .registrations
                .contains_key(&directory.join("src/deep"))
        );
    }

    mod flush;
}
