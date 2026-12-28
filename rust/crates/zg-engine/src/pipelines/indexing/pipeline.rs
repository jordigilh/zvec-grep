use std::{
    borrow::Cow,
    collections::HashMap,
    future::Future,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use zg_host_native::{
    DiscoveredFile, HostError, HostErrorSite, ReadBatchRequest, RootSpec, ScanRequest,
    SourceFile as HostSource, TaskControl, WorkspaceScannerPort,
};

#[cfg(test)]
use zg_host_native::ScanSnapshot;

use crate::{
    EngineError, ErrorSite,
    api::{
        index::{
            options::WorkspaceChange,
            progress::{
                IndexEmbeddingProgress, IndexProgress, IndexProgressPhase, IndexProgressReporter,
            },
            result::{IndexResult, SkippedFile, SkippedFileReason, TimingEntry},
        },
        info::result::IndexStats,
    },
    domain::{
        Content, ContentKind, Entity, EntityFragment, EntityId, EntityMetadata, FileCategory,
        FileFormat, FileId, FileIndexStatus, FileRecord, FileSnapshot, FragmentId, Range,
        SourcePath, Workspace,
        model::{EmbeddingModelInfo, EmbeddingPurpose, EmbeddingResult},
    },
    extraction::{
        ExtractedEntity, SourceKind, TextSource, extract_for_indexing, source_kind,
        vector_content_for_fragment,
    },
    file_selection::ScanPolicy,
    models::{
        EmbeddingConcurrencyDefaults, EmbeddingOptions, EmbeddingPrepareOptions, ModelError,
        ModelRuntimeLease,
    },
    storage::types::IndexedFragment,
    utils::{collapse_whitespace, decode_index_text, sha256_hex},
};

use super::{input_budget::index_chunk_options, model_progress, storage::IndexStorage};

const MAX_SKIPPED_FILE_SAMPLES: usize = 20;
// All default file-size limits are at least this large.
const MIN_DEFAULT_FILE_SIZE_BYTES: u64 = 1024 * 1024;
const EMBEDDING_TRANSIENT_MAX_RETRIES: usize = 3;
const EMBEDDING_RATE_LIMIT_MAX_RETRIES: usize = 6;
const EMBEDDING_TRANSIENT_RETRY_BASE_DELAY: Duration = Duration::from_millis(500);
const EMBEDDING_RATE_LIMIT_RETRY_BASE_DELAY: Duration = Duration::from_secs(2);
const EMBEDDING_TRANSIENT_RETRY_MAX_DELAY: Duration = Duration::from_secs(8);
const EMBEDDING_RATE_LIMIT_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
const EMBEDDING_RETRY_JITTER_MILLIS: u64 = 500;
const EMBEDDING_SUCCESS_STREAK_MIN: usize = 4;

#[async_trait]
pub(crate) trait IndexEmbeddingRuntime: Send + Sync {
    fn info(&self) -> &EmbeddingModelInfo;

    /// The runtime's live backend identity, when it reports one separately
    /// from its construction-time info. Defaults to none.
    fn backend_identity(&self) -> Option<crate::domain::model::BackendIdentity> {
        None
    }

    fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults;

    async fn prepare(
        &self,
        options: EmbeddingPrepareOptions,
        progress: Option<IndexProgressReporter>,
    ) -> Result<(), ModelError>;

    async fn embed(
        &self,
        contents: &[Vec<Content>],
        options: EmbeddingOptions,
        progress: Option<IndexProgressReporter>,
    ) -> Result<EmbeddingResult, ModelError>;
}

#[async_trait]
impl IndexEmbeddingRuntime for ModelRuntimeLease {
    fn info(&self) -> &EmbeddingModelInfo {
        self.info()
    }

    fn backend_identity(&self) -> Option<crate::domain::model::BackendIdentity> {
        self.backend_identity()
    }

    fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
        self.concurrency_defaults()
    }

    async fn prepare(
        &self,
        options: EmbeddingPrepareOptions,
        progress: Option<IndexProgressReporter>,
    ) -> Result<(), ModelError> {
        self.prepare(options, progress.map(model_progress::for_index))
            .await
    }

    async fn embed(
        &self,
        contents: &[Vec<Content>],
        options: EmbeddingOptions,
        progress: Option<IndexProgressReporter>,
    ) -> Result<EmbeddingResult, ModelError> {
        self.embed(contents, options, progress.map(model_progress::for_index))
            .await
    }
}

pub(crate) struct IndexingContext<'context> {
    pub workspace_index: &'context Workspace,
    pub storage: &'context dyn IndexStorage,
    pub scanner: &'context dyn WorkspaceScannerPort,
    pub embedding_models: &'context [&'context dyn IndexEmbeddingRuntime],
    pub embedding_concurrency: Option<usize>,
    pub on_progress: Option<IndexProgressReporter>,
    pub signal: Option<CancellationToken>,
    pub changes: &'context [WorkspaceChange],
    /// Whether this run stages a new generation (a build: fresh,
    /// unindexed-existing, or explicit `--rebuild`) instead of appending to
    /// the live one. Explicit by construction — never inferred from the
    /// presence of an expected identity, which is also absent from
    /// identity-less incremental generations.
    pub is_build: bool,
    /// The recorded backend identity a run must not deviate from, checked per
    /// embedding batch before any record is committed. `None` for ordinary
    /// builds, which accept their starting identity and relabel the staging
    /// generation at publication, and for incremental runs on generations
    /// that recorded no identity. An adopted (seeded) build sets it to the
    /// seed's recorded identity: like an incremental update it must not mix
    /// runtimes, so provider fallback is disabled for it too.
    pub expected_backend_identity: Option<crate::domain::model::BackendIdentity>,
}

/// What the pipeline observed about the runtime identity of a run's batches.
/// `saw_batch` is set by the first batch that completes the run's identity
/// check — even if that batch's files all fail — so it stays `false` only
/// for runs that complete zero batches and embed nothing. `identity` is the
/// identity those batches ran under, `None` when the runtime reports none.
#[derive(Default)]
pub(crate) struct RunIdentityObservation {
    saw_batch: bool,
    identity: Option<crate::domain::model::BackendIdentity>,
}

impl RunIdentityObservation {
    /// Whether at least one batch completed the run's identity check.
    pub(crate) fn saw_batch(&self) -> bool {
        self.saw_batch
    }
}

/// Test-facing wrapper: production code uses [`index_workspace_observing`]
/// to learn whether the run embedded anything; the pipeline's own tests
/// exercise the identity-agnostic path directly.
#[cfg(test)]
pub(crate) async fn index_workspace(
    context: &IndexingContext<'_>,
) -> Result<IndexResult, EngineError> {
    let mut observed = RunIdentityObservation::default();
    index_workspace_observing(context, &mut observed).await
}

/// Index a workspace, reporting what the pipeline observed about the runtime
/// identity of this run's batches. The service's end-of-run identity backstop
/// keys on [`RunIdentityObservation::saw_batch`].
pub(crate) async fn index_workspace_observing(
    context: &IndexingContext<'_>,
    observed: &mut RunIdentityObservation,
) -> Result<IndexResult, EngineError> {
    validate_context(context)?;
    let started = Instant::now();
    let mut timings = TimingCollector::default();
    let mut model_prepared = false;
    *observed = RunIdentityObservation::default();

    let first = run_index_pass(
        context,
        &mut timings,
        None,
        &[],
        &mut model_prepared,
        observed,
    )
    .await?;
    let mut passes = vec![first];
    if passes[0].stats.files_failed > 0 {
        let succeeded = passes[0].stats.files_indexed;
        let files_total = passes[0].diff.pending_count();
        report(
            context,
            IndexProgress {
                phase: IndexProgressPhase::Scanning,
                files_total: Some(files_total),
                files_indexed: Some(succeeded),
                files_failed: Some(passes[0].stats.files_failed),
                detail: Some(format!(
                    "retrying {} failed files",
                    passes[0].stats.files_failed
                )),
                embedding: None,
            },
        );
        passes.push(
            run_index_pass(
                context,
                &mut timings,
                Some(ProgressBase {
                    files_succeeded: succeeded,
                    files_total,
                }),
                &passes[0].stats.failed_files,
                &mut model_prepared,
                observed,
            )
            .await?,
        );
    }

    throw_if_cancelled(context.signal.as_ref())?;
    let final_pass = passes.last().expect("an index pass is always present");
    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Indexing,
            files_total: Some(final_pass.diff.pending_count()),
            files_indexed: Some(final_pass.stats.files_indexed + final_pass.stats.files_failed),
            files_failed: Some(final_pass.stats.files_failed),
            detail: Some("finalizing index".to_owned()),
            embedding: None,
        },
    );
    let finalize_started = Instant::now();
    context.storage.checkpoint().map_err(|error| {
        EngineError::storage_failure(format!("failed to finalize index storage: {error}"))
    })?;
    timings.record("index_optimize", finalize_started.elapsed(), 1);

    let result = build_index_result(&passes, started.elapsed(), timings);
    if result.files_failed > 0 {
        report(
            context,
            IndexProgress {
                phase: IndexProgressPhase::Done,
                files_total: Some(final_pass.diff.pending_count()),
                files_indexed: Some(final_pass.stats.files_indexed),
                files_failed: Some(result.files_failed),
                detail: Some("indexing completed with failed files".to_owned()),
                embedding: None,
            },
        );
        return Ok(result);
    }

    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Done,
            files_total: Some(final_pass.diff.pending_count()),
            files_indexed: Some(final_pass.stats.files_indexed),
            files_failed: Some(0),
            detail: Some("indexing complete".to_owned()),
            embedding: None,
        },
    );
    Ok(result)
}

/// The manifest comparison behind a status scan: the counts
/// `info` reports, plus — when `collect_changes` — the workspace-relative
/// delta paths. The paths carry the same semantics as watcher-observed
/// changes, so a caller may seed them into a scoped index job instead of
/// re-baselining the whole tree.
pub(crate) struct WorkspaceDelta {
    pub(crate) stats: IndexStats,
    pub(crate) changes: Vec<WorkspaceChange>,
}

pub(crate) async fn workspace_index_delta(
    workspace_index: &Workspace,
    storage: &dyn IndexStorage,
    scanner: &dyn WorkspaceScannerPort,
    signal: Option<CancellationToken>,
    collect_changes: bool,
) -> Result<WorkspaceDelta, EngineError> {
    let stored_files = storage.list_files()?;
    let control = task_control(signal);
    let snapshot = scanner
        .discover(
            &ScanRequest {
                roots: vec![host_root(workspace_index)?],
                scope_paths: Vec::new(),
            },
            &control,
        )
        .await
        .map_err(map_host_error)?;
    let (discovered_files, _) =
        classify_files(workspace_index, snapshot.files, &stored_files, &control).await?;
    let mut diff = compute_diff(discovered_files, &stored_files);
    resolve_status_modifications(scanner, storage, &control, &mut diff).await?;

    let pending_files = stored_files
        .iter()
        .filter(|file| !file.index_status.is_indexed())
        .collect::<Vec<_>>();
    let indexed_files = stored_files
        .iter()
        .filter(|file| file.index_status.is_indexed())
        .collect::<Vec<_>>();

    let stats = IndexStats {
        files_scanned: diff.files_scanned,
        files_stored: stored_files.len(),
        files_indexed: indexed_files.len(),
        entities_indexed: indexed_files
            .iter()
            .map(|file| file.index_status.entity_count())
            .sum(),
        indexed_size_bytes: indexed_files
            .iter()
            .map(|file| file.snapshot.size_bytes)
            .sum(),
        files_pending: pending_files.len(),
        failed_files: pending_files
            .iter()
            .filter_map(|file| {
                file.index_status
                    .error()
                    .map(|reason| crate::api::info::result::FailedFile {
                        path: file.relative_path.to_path_buf(),
                        reason: reason.to_owned(),
                    })
            })
            .collect(),
        files_failed: pending_files
            .iter()
            .filter(|file| file.index_status.error().is_some())
            .count(),
        files_added: diff.added,
        files_modified: diff.modified,
        files_deleted: diff.deleted.len(),
        files_unchanged: diff.unchanged,
    };
    // The delta paths mirror what a full index pass would repair: every
    // candidate (added, modified, pending) becomes an upsert, every stored
    // record missing from the scan becomes a delete. Status-only callers
    // skip the collection.
    let changes = if collect_changes {
        let mut changes = diff
            .candidates
            .iter()
            .map(|candidate| WorkspaceChange::Upsert(candidate.scanned.relative_path.to_path_buf()))
            .collect::<Vec<_>>();
        changes.extend(
            diff.deleted
                .iter()
                .map(|file| WorkspaceChange::Delete(file.relative_path.to_path_buf())),
        );
        changes
    } else {
        Vec::new()
    };
    Ok(WorkspaceDelta { stats, changes })
}

pub(crate) async fn get_workspace_index_status(
    workspace_index: &Workspace,
    storage: &dyn IndexStorage,
    scanner: &dyn WorkspaceScannerPort,
    signal: Option<CancellationToken>,
) -> Result<IndexStats, EngineError> {
    // Status-only callers must not pay for the delta-path collection
    //: run the same comparison with the path list skipped.
    Ok(
        workspace_index_delta(workspace_index, storage, scanner, signal, false)
            .await?
            .stats,
    )
}

#[derive(Clone, Copy)]
struct ProgressBase {
    files_succeeded: usize,
    files_total: usize,
}

struct IndexPassResult {
    files_scanned: usize,
    diff: DiffPlan,
    stats: IndexWriteStats,
    skipped: Vec<SkippedFile>,
    skipped_counts: std::collections::BTreeMap<String, usize>,
}

#[derive(Default)]
struct IndexWriteStats {
    files_indexed: usize,
    files_failed: usize,
    entities_created: usize,
    failed_files: Vec<PathBuf>,
    failed_reasons: Vec<String>,
}

#[derive(Default)]
struct DiffPlan {
    files_scanned: usize,
    added: usize,
    modified: usize,
    pending: usize,
    unchanged: usize,
    deleted: Vec<FileRecord>,
    candidates: Vec<IndexCandidate>,
}

impl DiffPlan {
    const fn pending_count(&self) -> usize {
        self.added + self.modified + self.pending
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CandidateKind {
    Added,
    Modified,
    Pending,
}

struct IndexCandidate {
    kind: CandidateKind,
    scanned: ScannedFile,
    existing: Option<FileRecord>,
}

struct ScannedFile {
    id: Option<FileId>,
    relative_path: SourcePath,
    /// Runtime formats, absent when detection is skipped or fails.
    formats: Option<Vec<FileFormat>>,
    discovered: DiscoveredFile,
    detection_error: Option<EngineError>,
}

impl ScannedFile {
    fn to_record(&self) -> Result<FileRecord, EngineError> {
        Ok(FileRecord {
            id: self
                .id
                .ok_or_else(|| EngineError::internal("file must be registered before indexing"))?,
            relative_path: self.relative_path.clone(),
            snapshot: FileSnapshot {
                size_bytes: self.discovered.size_bytes,
                modified_epoch_ms: self.discovered.modified_epoch_ms,
                content_hash: None,
            },
            index_status: FileIndexStatus::NotIndexed,
        })
    }
}

async fn run_index_pass(
    context: &IndexingContext<'_>,
    timings: &mut TimingCollector,
    progress_base: Option<ProgressBase>,
    retry_paths: &[PathBuf],
    model_prepared: &mut bool,
    observed_identity: &mut RunIdentityObservation,
) -> Result<IndexPassResult, EngineError> {
    throw_if_cancelled(context.signal.as_ref())?;
    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Scanning,
            files_total: progress_base.map(|base| base.files_total),
            files_indexed: progress_base.map(|base| base.files_succeeded),
            files_failed: None,
            detail: Some(if progress_base.is_some() {
                "scanning retry candidates".to_owned()
            } else if context.changes.is_empty() {
                "scanning files".to_owned()
            } else {
                "scanning changed paths".to_owned()
            }),
            embedding: None,
        },
    );

    let mut scope = if progress_base.is_some() {
        ChangeScope::Paths(
            retry_paths
                .iter()
                .map(|path| context.workspace_index.root.join(path))
                .collect(),
        )
    } else {
        ChangeScope::from_changes(&context.workspace_index.root, context.changes)?
    };
    let all_stored = context.storage.list_files()?;
    scope.include_unfinished(&context.workspace_index.root, &all_stored);
    let existing = scope.filter_stored(&context.workspace_index.root, &all_stored);
    let scan_started = Instant::now();
    let control = task_control(context.signal.clone());
    let snapshot = context
        .scanner
        .discover(
            &ScanRequest {
                roots: vec![host_root(context.workspace_index)?],
                scope_paths: scope.scan_paths(),
            },
            &control,
        )
        .await
        .map_err(map_host_error)?;
    let (scanned, classification_skips) = classify_files(
        context.workspace_index,
        snapshot.files,
        &all_stored,
        &control,
    )
    .await?;
    let (skipped, skipped_counts) = collect_skips(&snapshot.diagnostics, classification_skips);
    let mut scanned = scope.filter_scanned(&context.workspace_index.root, scanned);
    resolve_scanned_identities(context.storage, &mut scanned)?;
    timings.record("index_scan", scan_started.elapsed(), scanned.len());

    let diff_started = Instant::now();
    let mut diff = compute_diff(scanned, &existing);
    timings.record("index_diff", diff_started.elapsed(), diff.files_scanned);
    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Scanning,
            files_total: Some(progress_base.map_or(diff.candidates.len(), |base| base.files_total)),
            files_indexed: Some(progress_base.map_or(0, |base| base.files_succeeded)),
            files_failed: None,
            detail: Some(format!(
                "{} candidates, {} deleted, {} unchanged",
                diff.candidates.len(),
                diff.deleted.len(),
                diff.unchanged
            )),
            embedding: None,
        },
    );

    let delete_started = Instant::now();
    delete_stale_files(context, &diff.deleted)?;
    timings.record(
        "index_delete_stale",
        delete_started.elapsed(),
        diff.deleted.len(),
    );

    let stats = index_candidates(
        context,
        &control,
        &mut diff,
        timings,
        progress_base,
        model_prepared,
        observed_identity,
    )
    .await?;
    Ok(IndexPassResult {
        files_scanned: diff.files_scanned,
        diff,
        stats,
        skipped,
        skipped_counts,
    })
}

fn delete_stale_files(
    context: &IndexingContext<'_>,
    deleted: &[FileRecord],
) -> Result<(), EngineError> {
    for file in deleted {
        throw_if_cancelled(context.signal.as_ref())?;
        context.storage.delete_file(file.id).map_err(|error| {
            EngineError::storage_failure(format!(
                "delete stale file {}: {error}",
                file.relative_path.display()
            ))
        })?;
    }
    Ok(())
}

fn resolve_scanned_identities(
    storage: &dyn IndexStorage,
    scanned: &mut [ScannedFile],
) -> Result<(), EngineError> {
    let paths = scanned
        .iter()
        .filter(|scan| scan.id.is_none())
        .map(|scan| scan.relative_path.to_path_buf())
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok(());
    }
    let ids = storage.resolve_file_ids(&paths)?;
    if ids.len() != paths.len() {
        return Err(EngineError::storage_failure(
            "storage returned an incorrect number of file IDs",
        ));
    }
    for (scan, id) in scanned.iter_mut().filter(|scan| scan.id.is_none()).zip(ids) {
        scan.id = Some(id);
    }
    Ok(())
}

fn compute_diff(scanned: Vec<ScannedFile>, existing_files: &[FileRecord]) -> DiffPlan {
    let mut existing_by_path = existing_files
        .iter()
        .cloned()
        .map(|file| (file.relative_path.clone(), file))
        .collect::<HashMap<_, _>>();
    let mut plan = DiffPlan {
        files_scanned: scanned.len(),
        ..DiffPlan::default()
    };

    for scanned in scanned {
        let existing = existing_by_path.remove(&scanned.relative_path);
        let kind = match &existing {
            Some(file) if matches!(file.index_status, FileIndexStatus::Deleting) => {
                plan.deleted.push(file.clone());
                continue;
            }
            None => CandidateKind::Added,
            Some(existing) if !existing.index_status.is_indexed() => CandidateKind::Pending,
            Some(existing)
                if scanned.detection_error.is_none()
                    && file_is_unchanged(existing, &scanned.discovered) =>
            {
                plan.unchanged += 1;
                continue;
            }
            Some(_) => CandidateKind::Modified,
        };
        plan.increment(kind);
        plan.candidates.push(IndexCandidate {
            kind,
            scanned,
            existing,
        });
    }
    plan.deleted.extend(existing_by_path.into_values());
    plan.deleted
        .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    plan
}

fn file_is_unchanged(existing: &FileRecord, discovered: &DiscoveredFile) -> bool {
    existing.index_status.is_indexed()
        && existing.snapshot.modified_epoch_ms.is_some()
        && existing.snapshot.size_bytes == discovered.size_bytes
        && existing.snapshot.modified_epoch_ms == discovered.modified_epoch_ms
        && existing.snapshot.content_hash.is_some()
}

impl DiffPlan {
    fn increment(&mut self, kind: CandidateKind) {
        match kind {
            CandidateKind::Added => self.added += 1,
            CandidateKind::Modified => self.modified += 1,
            CandidateKind::Pending => self.pending += 1,
        }
    }

    fn resolve_modified_as_unchanged(&mut self) {
        self.modified = self.modified.saturating_sub(1);
        self.unchanged += 1;
    }
}

async fn resolve_status_modifications(
    scanner: &dyn WorkspaceScannerPort,
    storage: &dyn IndexStorage,
    control: &TaskControl,
    diff: &mut DiffPlan,
) -> Result<(), EngineError> {
    let mut same_content = 0;
    // Same-content candidates must leave the delta path list, not just the
    // counts: an mtime-only touch would otherwise seed a
    // pointless upsert. Non-modified candidates keep their slot.
    let mut keep = vec![true; diff.candidates.len()];
    for (index, candidate) in diff.candidates.iter().enumerate() {
        if candidate.kind != CandidateKind::Modified || candidate.scanned.detection_error.is_some()
        {
            continue;
        }
        let source = read_source(scanner, control, &candidate.scanned.discovered).await?;
        let hash = sha256_hex(&source.bytes);
        if candidate.existing.as_ref().is_some_and(|existing| {
            existing.snapshot.size_bytes == candidate.scanned.discovered.size_bytes
                && existing.snapshot.content_hash.as_deref() == Some(hash.as_str())
        }) {
            same_content += 1;
            keep[index] = false;
            // The content is confirmed unchanged, so the fresh mtime is the
            // only stale field: persist it or this file is re-hashed on
            // every scan. Read-only stores no-op inside the seam.
            if let Some(existing) = candidate.existing.as_ref() {
                storage.refresh_file_mtime(
                    existing.id,
                    existing.snapshot.size_bytes,
                    Some(hash.as_str()),
                    candidate.scanned.discovered.modified_epoch_ms,
                )?;
            }
        }
    }
    diff.modified = diff.modified.saturating_sub(same_content);
    diff.unchanged += same_content;
    let mut kept = Vec::with_capacity(diff.candidates.len());
    for (candidate, keep_candidate) in diff.candidates.drain(..).zip(keep) {
        if keep_candidate {
            kept.push(candidate);
        }
    }
    diff.candidates = kept;
    Ok(())
}

#[derive(Clone)]
struct PreparedFragment {
    model: String,
    entity_id: EntityId,
    fragment_id: FragmentId,
    embedding_content: Vec<Content>,
    fts_text: String,
}

struct PreparedFile {
    file: FileRecord,
    entities: Vec<Entity>,
    fragments: Vec<PreparedFragment>,
}

enum PreparedCandidate {
    File(Box<PreparedFile>),
    Unchanged,
}

type EmbeddingFuture<'context> =
    Pin<Box<dyn Future<Output = Result<EmbeddingBatchOutcome, ModelError>> + Send + 'context>>;

#[expect(
    clippy::too_many_lines,
    reason = "the bounded prepare/schedule/drain loop is clearest as one linear orchestration"
)]
async fn index_candidates(
    context: &IndexingContext<'_>,
    control: &TaskControl,
    diff: &mut DiffPlan,
    timings: &mut TimingCollector,
    progress_base: Option<ProgressBase>,
    model_prepared: &mut bool,
    observed_identity: &mut RunIdentityObservation,
) -> Result<IndexWriteStats, EngineError> {
    let policy = resolve_embedding_policy(
        context.embedding_concurrency,
        context.embedding_models[0].concurrency_defaults(),
    )?;
    let scheduler = Arc::new(EmbeddingScheduler::new(policy));
    let max_batch_size = context.embedding_models[0].info().max_batch_size;
    let mut stats = IndexWriteStats::default();
    let mut current_batch = Vec::new();
    let mut current_fragments = 0;
    let mut running: FuturesUnordered<EmbeddingFuture<'_>> = FuturesUnordered::new();

    report_indexing(
        context,
        &stats,
        diff,
        progress_base,
        None,
        Some(scheduler.snapshot()),
    );

    let candidates = std::mem::take(&mut diff.candidates);
    for mut candidate in candidates {
        throw_if_cancelled(context.signal.as_ref())?;
        report_indexing(
            context,
            &stats,
            diff,
            progress_base,
            Some(format!(
                "reading {}",
                candidate.scanned.relative_path.display()
            )),
            None,
        );
        let prepare_started = Instant::now();
        let prepared = if let Some(error) = candidate.scanned.detection_error.take() {
            Err(error)
        } else {
            prepare_candidate(context, control, &candidate).await
        };
        timings.record("index_prepare", prepare_started.elapsed(), 1);
        let prepared = match prepared {
            Ok(PreparedCandidate::Unchanged) => {
                diff.resolve_modified_as_unchanged();
                // prepare_candidate verified the stored fingerprint against
                // the freshly hashed content, so persisting the fresh mtime
                // keeps the stat pre-filter absorbing this file on later
                // scans; entities and fragments are untouched.
                if let Some(existing) = candidate.existing.as_ref()
                    && let Err(error) = context.storage.refresh_file_mtime(
                        existing.id,
                        existing.snapshot.size_bytes,
                        existing.snapshot.content_hash.as_deref(),
                        candidate.scanned.discovered.modified_epoch_ms,
                    )
                {
                    // Active embedding work settles before the pass
                    // exits — dropping a future releases its operation
                    // permit while the submitted compute keeps running,
                    // so a retry could overlap it.
                    drain_embedding_futures(&mut running).await;
                    return Err(error);
                }
                continue;
            }
            Ok(PreparedCandidate::File(prepared)) => *prepared,
            Err(error) => {
                let file = candidate.scanned.to_record()?;
                let reason = mark_file_failed(context.storage, &file, "prepare", &error)?;
                record_file_failed(&mut stats, &file, &reason);
                report_indexing(
                    context,
                    &stats,
                    diff,
                    progress_base,
                    Some(format!(
                        "failed {}",
                        candidate.scanned.relative_path.display()
                    )),
                    None,
                );
                continue;
            }
        };

        if prepared.fragments.is_empty() {
            let commit_started = Instant::now();
            commit_file(context.storage, prepared, Vec::new(), &mut stats)?;
            timings.record("index_commit", commit_started.elapsed(), 1);
            report_indexing(context, &stats, diff, progress_base, None, None);
            continue;
        }

        if prepared.fragments.len() > max_batch_size {
            if !current_batch.is_empty() {
                ensure_model_prepared(context, model_prepared).await?;
                push_embedding(
                    &mut running,
                    std::mem::take(&mut current_batch),
                    context,
                    Arc::clone(&scheduler),
                );
                current_fragments = 0;
            }
            ensure_model_prepared(context, model_prepared).await?;
            push_embedding(
                &mut running,
                vec![prepared],
                context,
                Arc::clone(&scheduler),
            );
        } else {
            if current_fragments > 0
                && current_fragments + prepared.fragments.len() > max_batch_size
            {
                ensure_model_prepared(context, model_prepared).await?;
                push_embedding(
                    &mut running,
                    std::mem::take(&mut current_batch),
                    context,
                    Arc::clone(&scheduler),
                );
                current_fragments = 0;
            }
            current_fragments += prepared.fragments.len();
            current_batch.push(prepared);
            if current_fragments == max_batch_size {
                ensure_model_prepared(context, model_prepared).await?;
                push_embedding(
                    &mut running,
                    std::mem::take(&mut current_batch),
                    context,
                    Arc::clone(&scheduler),
                );
                current_fragments = 0;
            }
        }

        if running.len() >= scheduler.task_concurrency()
            && let Some(outcome) = running.next().await
            && let Err(error) = apply_embedding_outcome(
                context,
                diff,
                progress_base,
                timings,
                &mut stats,
                outcome,
                observed_identity,
            )
        {
            drain_embedding_futures(&mut running).await;
            return Err(error);
        }
    }

    if !current_batch.is_empty() {
        ensure_model_prepared(context, model_prepared).await?;
        push_embedding(&mut running, current_batch, context, Arc::clone(&scheduler));
    }
    while let Some(outcome) = running.next().await {
        if let Err(error) = apply_embedding_outcome(
            context,
            diff,
            progress_base,
            timings,
            &mut stats,
            outcome,
            observed_identity,
        ) {
            drain_embedding_futures(&mut running).await;
            return Err(error);
        }
    }
    throw_if_cancelled(context.signal.as_ref())?;
    Ok(stats)
}

async fn ensure_model_prepared(
    context: &IndexingContext<'_>,
    prepared: &mut bool,
) -> Result<(), EngineError> {
    if *prepared {
        return Ok(());
    }
    throw_if_cancelled(context.signal.as_ref())?;
    let model = context.embedding_models[0];
    model
        .prepare(
            EmbeddingPrepareOptions {
                signal: context.signal.clone(),
                ..EmbeddingPrepareOptions::default()
            },
            context.on_progress.clone(),
        )
        .await
        .map_err(|error| {
            error
                .wrap(
                    "Unable to prepare embedding model",
                    Some(format!("model={}", model.info().model.reference())),
                )
                .into_engine_error()
        })?;
    throw_if_cancelled(context.signal.as_ref())?;
    *prepared = true;
    Ok(())
}

fn push_embedding<'context>(
    running: &mut FuturesUnordered<EmbeddingFuture<'context>>,
    files: Vec<PreparedFile>,
    context: &'context IndexingContext<'context>,
    scheduler: Arc<EmbeddingScheduler>,
) {
    running.push(Box::pin(embed_prepared_files(
        files,
        context.embedding_models[0],
        scheduler,
        context.signal.clone(),
        context.on_progress.clone(),
        // An incremental update must not append fallback-runtime vectors to
        // a live generation; a fresh build may fall back and relabel itself
        // at publication. An adopted seed is a build that must keep the
        // seed's identity, so fallback stays disabled for it. The run mode
        // is explicit on the context.
        context.is_build && context.expected_backend_identity.is_none(),
    )));
}

async fn drain_embedding_futures(running: &mut FuturesUnordered<EmbeddingFuture<'_>>) {
    while running.next().await.is_some() {}
}

fn apply_embedding_outcome(
    context: &IndexingContext<'_>,
    diff: &DiffPlan,
    progress_base: Option<ProgressBase>,
    timings: &mut TimingCollector,
    stats: &mut IndexWriteStats,
    outcome: Result<EmbeddingBatchOutcome, ModelError>,
    observed_identity: &mut RunIdentityObservation,
) -> Result<(), EngineError> {
    let outcome = outcome.map_err(ModelError::into_engine_error)?;
    timings.record("index_embedding", outcome.duration, outcome.outcomes.len());
    apply_embedding_files(
        context,
        diff,
        progress_base,
        timings,
        stats,
        outcome.outcomes,
        observed_identity,
    )
}

/// Refuse to commit vectors produced by a runtime whose live identity no
/// longer matches the generation being appended to. Runs after a batch is
/// embedded but before any of its records are written, so an incremental
/// update whose provider fell back mid-run aborts with a single-runtime
/// prefix instead of committing a cross-runtime mixture; the run's identity
/// must also stay stable across batches.
fn ensure_runtime_identity(
    context: &IndexingContext<'_>,
    observed: &mut RunIdentityObservation,
) -> Result<(), EngineError> {
    let Some(model) = context.embedding_models.first() else {
        return Ok(());
    };
    let current = model
        .backend_identity()
        .or_else(|| model.info().backend_identity());
    if !observed.saw_batch {
        // First batch of this run: an incremental update must start from
        // the generation's recorded identity. A fresh build accepts its
        // starting point and relabels the staging generation at
        // publication. An adopted build's staging is discarded on failure,
        // so its recovery is retrying (and re-adopting), not rebuilding a
        // live generation.
        if let Some(expected) = context.expected_backend_identity.as_ref()
            && current.as_ref() != Some(expected)
        {
            return Err(if context.is_build {
                crate::domain::model::fresh_build_identity_flip(Some(expected), current.as_ref())
            } else {
                crate::domain::model::mid_run_backend_mismatch(Some(expected), current.as_ref())
            });
        }
        observed.identity = current;
        observed.saw_batch = true;
    } else if current.as_ref() != observed.identity.as_ref() {
        // A mid-run flip. A build has no live generation to rebuild: its
        // staging is discarded and the recovery is retrying the build. An
        // incremental update keeps its live generation's identity, so a
        // rebuild remains the guaranteed recovery there. The run mode is
        // explicit on the context — an identity-less incremental generation
        // also arrives with no expected identity.
        let started = observed.identity.as_ref();
        return Err(if context.is_build {
            crate::domain::model::fresh_build_identity_flip(started, current.as_ref())
        } else {
            crate::domain::model::mid_run_backend_mismatch(started, current.as_ref())
        });
    }
    Ok(())
}

fn apply_embedding_files(
    context: &IndexingContext<'_>,
    diff: &DiffPlan,
    progress_base: Option<ProgressBase>,
    timings: &mut TimingCollector,
    stats: &mut IndexWriteStats,
    outcomes: Vec<EmbeddedFileOutcome>,
    observed_identity: &mut RunIdentityObservation,
) -> Result<(), EngineError> {
    ensure_runtime_identity(context, observed_identity)?;
    for outcome in outcomes {
        throw_if_cancelled(context.signal.as_ref())?;
        match outcome {
            EmbeddedFileOutcome::Success { file, vectors } => {
                let path = file.file.relative_path.clone();
                let commit_started = Instant::now();
                commit_file(context.storage, file, vectors, stats)?;
                timings.record("index_commit", commit_started.elapsed(), 1);
                report_indexing(
                    context,
                    stats,
                    diff,
                    progress_base,
                    Some(format!("indexed {}", path.display())),
                    None,
                );
            }
            EmbeddedFileOutcome::Failed { file, reason } => {
                let reason = mark_file_failed(
                    context.storage,
                    &file.file,
                    "embed",
                    &EngineError::internal(format!("embedding failed: {reason}")),
                )?;
                record_file_failed(stats, &file.file, &reason);
                report_indexing(
                    context,
                    stats,
                    diff,
                    progress_base,
                    Some(format!("failed {}", file.file.relative_path.display())),
                    None,
                );
            }
        }
    }
    Ok(())
}

fn commit_file(
    storage: &dyn IndexStorage,
    file: PreparedFile,
    vectors: Vec<Vec<f32>>,
    stats: &mut IndexWriteStats,
) -> Result<(), EngineError> {
    if file.fragments.len() != vectors.len() {
        return Err(EngineError::internal(format!(
            "entity/vector count mismatch: fragments={} vectors={}",
            file.fragments.len(),
            vectors.len()
        )));
    }
    let public_entities = file.entities.len();
    let entries = file
        .fragments
        .into_iter()
        .zip(vectors)
        .map(|(fragment, vector)| IndexedFragment {
            model: fragment.model,
            entity_id: fragment.entity_id,
            fragment_id: fragment.fragment_id,
            fts_text: fragment.fts_text,
            vector,
        })
        .collect::<Vec<_>>();
    storage.replace_file(&file.file, &file.entities, &entries)?;
    stats.files_indexed += 1;
    stats.entities_created += public_entities;
    Ok(())
}

async fn prepare_candidate(
    context: &IndexingContext<'_>,
    control: &TaskControl,
    candidate: &IndexCandidate,
) -> Result<PreparedCandidate, EngineError> {
    let source = read_source(context.scanner, control, &candidate.scanned.discovered).await?;

    let mut file = candidate.scanned.to_record()?;
    file.snapshot.size_bytes = u64::try_from(source.bytes.len())
        .map_err(|_| EngineError::invalid_argument("source byte length exceeds u64"))?;
    file.snapshot.content_hash = Some(sha256_hex(&source.bytes));
    if candidate.kind == CandidateKind::Modified
        && candidate.existing.as_ref().is_some_and(|existing| {
            existing.snapshot.size_bytes == file.snapshot.size_bytes
                && existing.snapshot.content_hash == file.snapshot.content_hash
        })
    {
        return Ok(PreparedCandidate::Unchanged);
    }

    let formats = candidate
        .scanned
        .formats
        .as_ref()
        .ok_or_else(|| EngineError::internal("index candidate must have a detected format"))?;
    if !matches!(source_kind(formats), Some(SourceKind::Text)) {
        return Err(EngineError::unsupported(format!(
            "this version only indexes text content: {}",
            file.relative_path.display()
        )));
    }
    let source_text = decode_index_text(formats, &source.bytes).ok_or_else(|| {
        EngineError::invalid_argument(format!(
            "cannot extract text from {}: binary content or malformed BOM-marked text",
            file.relative_path.display()
        ))
    })?;
    let model = model_for_content(context, ContentKind::Text)?;
    let chunk_options = index_chunk_options(model.info().max_input_tokens, Some(&source_text));
    let text = TextSource {
        relative_path: file.relative_path.clone(),
        formats: formats.clone(),
        text: source_text.into_owned(),
    };
    let extracted = extract_for_indexing(&text, chunk_options)?;
    let entities = bind_entities(file.id, extracted)?;
    let owners = entities
        .iter()
        .map(|entity| {
            Ok((
                entity.id.clone(),
                model_for_content(context, entity.content.kind())?
                    .info()
                    .model
                    .reference(),
            ))
        })
        .collect::<Result<HashMap<_, _>, EngineError>>()?;
    let mut fragments = prepare_fragments(&entities, chunk_options.max_chunk_chars)?;
    for fragment in &mut fragments {
        fragment.model = owners[&fragment.entity_id].clone();
    }
    Ok(PreparedCandidate::File(Box::new(PreparedFile {
        file,
        entities,
        fragments,
    })))
}

fn model_for_content<'a>(
    context: &'a IndexingContext<'_>,
    kind: ContentKind,
) -> Result<&'a dyn IndexEmbeddingRuntime, EngineError> {
    if kind != ContentKind::Text {
        return Err(EngineError::unsupported(
            "this version only supports text embedding",
        ));
    }
    let index =
        context.workspace_index.index.descriptor().ok_or_else(|| {
            EngineError::invalid_argument("indexing requires an enabled workspace")
        })?;
    let reference = index.model_for(kind)?.model.reference();
    context
        .embedding_models
        .iter()
        .copied()
        .find(|model| model.info().model.reference() == reference)
        .ok_or_else(|| {
            EngineError::invalid_argument(format!("embedding runtime is missing for {reference}"))
        })
}

fn prepare_fragments(
    entities: &[Entity],
    max_chars: Option<usize>,
) -> Result<Vec<PreparedFragment>, EngineError> {
    entities
        .iter()
        .flat_map(|entity| {
            entity.fragments.iter().map(move |fragment| {
                let content = match (fragment.range, &entity.content) {
                    (Range::Full, content) => Cow::Borrowed(content),
                    (Range::Byte(range), Content::Text(text)) => {
                        let start = usize::try_from(range.start_offset()).map_err(|_| {
                            EngineError::invalid_argument("fragment start offset exceeds platform limits")
                        })?;
                        let end = usize::try_from(range.end_offset()).map_err(|_| {
                            EngineError::invalid_argument("fragment end offset exceeds platform limits")
                        })?;
                        Cow::Owned(Content::Text(crate::utils::slice_text(text, start, end)?.to_owned()))
                    }
                    _ => return Err(EngineError::invalid_argument(
                        "fragments use Full or entity-relative byte ranges for text; images and tables require Full",
                    )),
                };
                Ok(PreparedFragment {
                    model: String::new(),
                    entity_id: entity.id.clone(),
                    fragment_id: fragment.id.clone(),
                    fts_text: lexical_text(&content, entity.metadata.as_ref()),
                    embedding_content: vector_content_for_fragment(
                        &content,
                        entity.metadata.as_ref(),
                        max_chars,
                    ),
                })
            })
        })
        .collect()
}

fn lexical_text(content: &Content, metadata: Option<&EntityMetadata>) -> String {
    let mut output = String::new();
    if let Some(metadata) = metadata {
        match metadata {
            EntityMetadata::Code(code) => {
                let symbol = match (code.symbol_type, code.symbol_name.as_deref()) {
                    (Some(kind), Some(name)) => Some(format!("symbol: {} {name}", kind.as_str())),
                    (Some(kind), None) => Some(format!("symbol: {}", kind.as_str())),
                    (None, Some(name)) => Some(format!("symbol: {name}")),
                    (None, None) => None,
                };
                let qualified = [code.scope.as_deref(), code.symbol_name.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("::");
                let parts = identifier_parts(&qualified);
                for value in [
                    symbol,
                    (!qualified.is_empty()).then(|| format!("qualified: {qualified}")),
                    (!parts.is_empty()).then(|| format!("name_parts: {}", parts.join(" "))),
                    code.scope.as_ref().map(|scope| format!("scope: {scope}")),
                    code.signature
                        .as_ref()
                        .map(|signature| format!("signature: {}", collapse_whitespace(signature))),
                    code.documentation.as_ref().map(|documentation| {
                        format!("doc: {}", collapse_whitespace(documentation))
                    }),
                ]
                .into_iter()
                .flatten()
                {
                    output.push_str(&value);
                    output.push('\n');
                }
            }
            EntityMetadata::Markdown(markdown) => {
                for value in [&markdown.heading, &markdown.scope].into_iter().flatten() {
                    output.push_str(value);
                    output.push('\n');
                }
            }
        }
    }
    append_contents(&mut output, std::slice::from_ref(content));
    output
}

/// Apply the Node baseline's NFKC normalization, identifier tokenization,
/// ASCII camel/acronym boundaries and first-occurrence deduplication for FTS.
fn identifier_parts(value: &str) -> Vec<String> {
    use unicode_general_category::{GeneralCategory, get_general_category};
    use unicode_normalization::UnicodeNormalization;

    let normalized = value.nfkc().collect::<String>();
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut previous = None;
    let mut chars = normalized.chars().peekable();
    while let Some(ch) = chars.next() {
        // JavaScript /[\p{L}\p{N}]+/u excludes alphabetic combining marks.
        if !matches!(
            get_general_category(ch),
            GeneralCategory::UppercaseLetter
                | GeneralCategory::LowercaseLetter
                | GeneralCategory::TitlecaseLetter
                | GeneralCategory::ModifierLetter
                | GeneralCategory::OtherLetter
                | GeneralCategory::DecimalNumber
                | GeneralCategory::LetterNumber
                | GeneralCategory::OtherNumber
        ) {
            if !current.is_empty() {
                let part = current.to_lowercase();
                if !parts.contains(&part) {
                    parts.push(part);
                }
                current.clear();
            }
            previous = None;
            continue;
        }
        let split = previous.is_some_and(|prev: char| {
            (prev.is_ascii_uppercase()
                && ch.is_ascii_uppercase()
                && chars.peek().is_some_and(char::is_ascii_lowercase))
                || ((prev.is_ascii_lowercase() || prev.is_ascii_digit()) && ch.is_ascii_uppercase())
        });
        if split {
            let part = current.to_lowercase();
            if !parts.contains(&part) {
                parts.push(part);
            }
            current.clear();
        }
        current.push(ch);
        previous = Some(ch);
    }
    if !current.is_empty() {
        let part = current.to_lowercase();
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    parts
}

fn append_contents(output: &mut String, contents: &[Content]) {
    for content in contents {
        match content {
            Content::Text(text) => output.push_str(text),
            Content::Image(image) => {
                output.push_str("[image:");
                output.push_str(image.format().as_str());
                output.push(']');
            }
            Content::Table(table) => {
                for cell in &table.cells {
                    append_contents(output, &cell.contents);
                }
            }
        }
        output.push('\n');
    }
}

fn bind_entities(
    file_id: FileId,
    extracted: Vec<ExtractedEntity>,
) -> Result<Vec<Entity>, EngineError> {
    extracted
        .into_iter()
        .map(|entity| {
            let id = EntityId::new(file_id, &entity.content, entity.source_range)?;
            let fragments = entity
                .fragments
                .into_iter()
                .enumerate()
                .map(|(ordinal, fragment)| {
                    let ordinal = u32::try_from(ordinal).map_err(|_| {
                        EngineError::invalid_argument("fragment ordinal exceeds u32 limits")
                    })?;
                    Ok(EntityFragment {
                        id: FragmentId::new(&id, ordinal),
                        range: fragment.range,
                    })
                })
                .collect::<Result<Vec<_>, EngineError>>()?;
            Ok(Entity {
                id,
                file_id,
                source_range: entity.source_range,
                content: entity.content,
                metadata: entity.metadata,
                fragments,
            })
        })
        .collect()
}

fn mark_file_failed(
    storage: &dyn IndexStorage,
    file: &FileRecord,
    stage: &str,
    error: &EngineError,
) -> Result<String, EngineError> {
    let reason = collapse_whitespace(&format!("{stage}: {error}"));
    storage
        .mark_file_failed(file, &reason)
        .map_err(|mark_error| {
            EngineError::storage_failure(format!(
                "record failure for {}: {mark_error}; original={reason}",
                file.relative_path.display()
            ))
        })?;
    Ok(reason)
}

fn record_file_failed(stats: &mut IndexWriteStats, file: &FileRecord, reason: &str) {
    stats.files_failed += 1;
    stats.failed_files.push(file.relative_path.to_path_buf());
    stats.failed_reasons.push(reason.to_owned());
}

struct EmbeddingBatchOutcome {
    outcomes: Vec<EmbeddedFileOutcome>,
    duration: Duration,
}

enum EmbeddedFileOutcome {
    Success {
        file: PreparedFile,
        vectors: Vec<Vec<f32>>,
    },
    Failed {
        file: PreparedFile,
        reason: String,
    },
}

async fn embed_prepared_files(
    files: Vec<PreparedFile>,
    model: &dyn IndexEmbeddingRuntime,
    scheduler: Arc<EmbeddingScheduler>,
    signal: Option<CancellationToken>,
    progress: Option<IndexProgressReporter>,
    allow_provider_fallback: bool,
) -> Result<EmbeddingBatchOutcome, ModelError> {
    let started = Instant::now();
    if files.len() == 1 && files[0].fragments.len() > model.info().max_batch_size {
        let file = files.into_iter().next().expect("one prepared file");
        let outcome = match embed_file(
            &file.fragments,
            model,
            &scheduler,
            signal.as_ref(),
            progress,
            allow_provider_fallback,
        )
        .await
        {
            Ok(embedding) => EmbeddedFileOutcome::Success {
                file,
                vectors: embedding.vectors,
            },
            Err(error) if error.should_fail_fast() => return Err(error),
            Err(error) => EmbeddedFileOutcome::Failed {
                file,
                reason: model_error_text(&error),
            },
        };
        return Ok(EmbeddingBatchOutcome {
            outcomes: vec![outcome],
            duration: started.elapsed(),
        });
    }
    let contents = files
        .iter()
        .flat_map(|file| {
            file.fragments
                .iter()
                .map(|fragment| fragment.embedding_content.clone())
        })
        .collect::<Vec<_>>();
    report_embedding_progress(progress.as_ref(), &scheduler, describe_files(&files));
    let result = embed_with_retry(
        model,
        &contents,
        &scheduler,
        signal.as_ref(),
        progress.clone(),
        allow_provider_fallback,
    )
    .await;
    let outcomes = match result {
        Ok(embedding) => split_embedding(files, embedding),
        Err(error) if error.should_fail_fast() => return Err(error),
        Err(_) => {
            let mut outcomes = Vec::with_capacity(files.len());
            for file in files {
                match embed_file(
                    &file.fragments,
                    model,
                    &scheduler,
                    signal.as_ref(),
                    progress.clone(),
                    allow_provider_fallback,
                )
                .await
                {
                    Ok(embedding) => outcomes.push(EmbeddedFileOutcome::Success {
                        file,
                        vectors: embedding.vectors,
                    }),
                    Err(error) if error.should_fail_fast() => return Err(error),
                    Err(error) => outcomes.push(EmbeddedFileOutcome::Failed {
                        file,
                        reason: model_error_text(&error),
                    }),
                }
            }
            outcomes
        }
    };
    Ok(EmbeddingBatchOutcome {
        outcomes,
        duration: started.elapsed(),
    })
}

fn split_embedding(
    files: Vec<PreparedFile>,
    embedding: EmbeddingResult,
) -> Vec<EmbeddedFileOutcome> {
    if embedding.vectors.len() != files.iter().map(|file| file.fragments.len()).sum::<usize>() {
        let reason = format!(
            "embedding returned {} vectors for {} fragments",
            embedding.vectors.len(),
            files.iter().map(|file| file.fragments.len()).sum::<usize>()
        );
        return files
            .into_iter()
            .map(|file| EmbeddedFileOutcome::Failed {
                file,
                reason: reason.clone(),
            })
            .collect();
    }

    let mut vectors = embedding.vectors.into_iter();
    files
        .into_iter()
        .map(|file| {
            let count = file.fragments.len();
            let file_vectors = vectors.by_ref().take(count).collect::<Vec<_>>();
            EmbeddedFileOutcome::Success {
                file,
                vectors: file_vectors,
            }
        })
        .collect()
}

async fn embed_file(
    fragments: &[PreparedFragment],
    model: &dyn IndexEmbeddingRuntime,
    scheduler: &EmbeddingScheduler,
    signal: Option<&CancellationToken>,
    progress: Option<IndexProgressReporter>,
    allow_provider_fallback: bool,
) -> Result<EmbeddingResult, ModelError> {
    let maximum = model.info().max_batch_size;
    let batch_signal = signal.map_or_else(CancellationToken::new, CancellationToken::child_token);
    let mut running = FuturesUnordered::new();
    for (batch_index, fragments) in fragments.chunks(maximum).enumerate() {
        running.push(embed_fragment_batch(
            batch_index * maximum,
            fragments,
            model,
            scheduler,
            Some(&batch_signal),
            progress.clone(),
            allow_provider_fallback,
        ));
    }

    let mut batches = Vec::new();
    let mut first_error = None;
    while let Some(result) = running.next().await {
        match result {
            Ok(batch) => batches.push(batch),
            Err(error) => {
                if error.should_fail_fast() {
                    batch_signal.cancel();
                }
                if first_error.as_ref().is_none_or(|first: &ModelError| {
                    !first.should_fail_fast() && error.should_fail_fast()
                }) {
                    first_error = Some(error);
                }
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    batches.sort_by_key(|batch| batch.start);
    let mut vectors = Vec::with_capacity(fragments.len());
    let mut truncated = Vec::new();
    for batch in batches {
        vectors.extend(batch.embedding.vectors);
        truncated.extend(
            batch
                .embedding
                .truncated
                .into_iter()
                .map(|index| batch.start + index),
        );
    }
    Ok(EmbeddingResult { vectors, truncated })
}

struct FragmentBatchResult {
    start: usize,
    embedding: EmbeddingResult,
}

async fn embed_fragment_batch(
    start: usize,
    fragments: &[PreparedFragment],
    model: &dyn IndexEmbeddingRuntime,
    scheduler: &EmbeddingScheduler,
    signal: Option<&CancellationToken>,
    progress: Option<IndexProgressReporter>,
    allow_provider_fallback: bool,
) -> Result<FragmentBatchResult, ModelError> {
    let contents = fragments
        .iter()
        .map(|fragment| fragment.embedding_content.clone())
        .collect::<Vec<_>>();
    match embed_with_retry(
        model,
        &contents,
        scheduler,
        signal,
        progress.clone(),
        allow_provider_fallback,
    )
    .await
    {
        Ok(embedding) => Ok(FragmentBatchResult { start, embedding }),
        Err(error) if fragments.len() == 1 || error.should_fail_fast() => Err(error),
        Err(_) => {
            let mut vectors = Vec::with_capacity(fragments.len());
            let mut truncated = Vec::new();
            for (index, fragment) in fragments.iter().enumerate() {
                let embedding = embed_with_retry(
                    model,
                    std::slice::from_ref(&fragment.embedding_content),
                    scheduler,
                    signal,
                    progress.clone(),
                    allow_provider_fallback,
                )
                .await
                .map_err(|error| {
                    error.wrap(
                        "Embedding fragment failed after one-by-one fallback",
                        Some(format!("fragmentId={}", fragment.fragment_id.as_str())),
                    )
                })?;
                let Some(vector) = embedding.vectors.into_iter().next() else {
                    return Err(ModelError::internal(
                        "embedding returned no vector for a fragment",
                    )
                    .shared());
                };
                vectors.push(vector);
                if !embedding.truncated.is_empty() {
                    truncated.push(index);
                }
            }
            Ok(FragmentBatchResult {
                start,
                embedding: EmbeddingResult { vectors, truncated },
            })
        }
    }
}

async fn embed_with_retry(
    model: &dyn IndexEmbeddingRuntime,
    contents: &[Vec<Content>],
    scheduler: &EmbeddingScheduler,
    signal: Option<&CancellationToken>,
    progress: Option<IndexProgressReporter>,
    allow_provider_fallback: bool,
) -> Result<EmbeddingResult, ModelError> {
    let mut attempt = 0;
    loop {
        if signal.is_some_and(CancellationToken::is_cancelled) {
            return Err(ModelError::cancelled("embedding was cancelled"));
        }
        let permit = scheduler.acquire(signal).await?;
        let result = model
            .embed(
                contents,
                EmbeddingOptions {
                    purpose: EmbeddingPurpose::Document,
                    signal: signal.cloned(),
                    allow_provider_fallback,
                    ..EmbeddingOptions::default()
                },
                progress.clone(),
            )
            .await;
        drop(permit);
        match result {
            Ok(result) => {
                scheduler.record_success();
                return Ok(result);
            }
            Err(error) => {
                let retry = classify_embedding_retry(&error);
                if !retry.retryable || attempt >= maximum_retry_attempts(retry) {
                    return Err(error);
                }
                let delay = retry_delay(attempt, retry);
                scheduler.record_retryable_failure(retry.rate_limited, delay);
                abortable_delay(delay, signal).await?;
                attempt += 1;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct RetryClassification {
    retryable: bool,
    rate_limited: bool,
    retry_after: Option<Duration>,
}

fn classify_embedding_retry(error: &ModelError) -> RetryClassification {
    RetryClassification {
        retryable: error.is_retryable(),
        rate_limited: error.is_rate_limited(),
        retry_after: error.retry_after(),
    }
}

fn maximum_retry_attempts(retry: RetryClassification) -> usize {
    if retry.rate_limited {
        EMBEDDING_RATE_LIMIT_MAX_RETRIES
    } else {
        EMBEDDING_TRANSIENT_MAX_RETRIES
    }
}

fn retry_delay(attempt: usize, retry: RetryClassification) -> Duration {
    if let Some(retry_after) = retry.retry_after {
        return retry_after;
    }
    let (base, maximum) = if retry.rate_limited {
        (
            EMBEDDING_RATE_LIMIT_RETRY_BASE_DELAY,
            EMBEDDING_RATE_LIMIT_RETRY_MAX_DELAY,
        )
    } else {
        (
            EMBEDDING_TRANSIENT_RETRY_BASE_DELAY,
            EMBEDDING_TRANSIENT_RETRY_MAX_DELAY,
        )
    };
    let multiplier = 1_u32
        .checked_shl(attempt.try_into().unwrap_or(u32::MAX))
        .unwrap_or(u32::MAX);
    let exponential = base.saturating_mul(multiplier);
    exponential
        .saturating_add(Duration::from_millis(pseudo_jitter()))
        .min(maximum)
}

async fn abortable_delay(
    duration: Duration,
    signal: Option<&CancellationToken>,
) -> Result<(), ModelError> {
    if duration.is_zero() {
        return Ok(());
    }
    if let Some(signal) = signal {
        tokio::select! {
            () = tokio::time::sleep(duration) => Ok(()),
            () = signal.cancelled() => Err(ModelError::cancelled("embedding was cancelled")),
        }
    } else {
        tokio::time::sleep(duration).await;
        Ok(())
    }
}

fn model_error_text(error: &ModelError) -> String {
    let mut parts = vec![error.code().to_owned()];
    parts.push(error.to_string());
    if let Some(context) = error.context() {
        parts.push(context.to_owned());
    }
    if let Some(cause) = error.cause() {
        parts.push(cause.to_owned());
    }
    parts.join(": ")
}

fn pseudo_jitter() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::from(duration.subsec_nanos()) % EMBEDDING_RETRY_JITTER_MILLIS
        })
}

#[derive(Clone, Copy)]
struct EmbeddingConcurrencyPolicy {
    initial: usize,
    minimum: usize,
    maximum: usize,
    adaptive: bool,
}

fn resolve_embedding_policy(
    requested: Option<usize>,
    defaults: EmbeddingConcurrencyDefaults,
) -> Result<EmbeddingConcurrencyPolicy, EngineError> {
    if requested == Some(0) {
        return Err(EngineError::invalid_argument(
            "embedding_concurrency must be greater than zero",
        ));
    }
    if let Some(requested) = requested {
        return Ok(EmbeddingConcurrencyPolicy {
            initial: requested,
            minimum: 1,
            maximum: requested,
            adaptive: requested > 1,
        });
    }

    let initial = defaults.initial.max(1);
    let maximum = defaults.maximum.max(initial);
    Ok(EmbeddingConcurrencyPolicy {
        initial,
        minimum: initial.min(4),
        maximum,
        adaptive: maximum > 1,
    })
}

struct EmbeddingScheduler {
    policy: EmbeddingConcurrencyPolicy,
    state: Mutex<SchedulerState>,
    notify: Notify,
}

struct SchedulerState {
    active: usize,
    current: usize,
    cooldown_until: Option<Instant>,
    retryable_failures: usize,
    success_streak: usize,
}

impl EmbeddingScheduler {
    fn new(policy: EmbeddingConcurrencyPolicy) -> Self {
        Self {
            policy,
            state: Mutex::new(SchedulerState {
                active: 0,
                current: policy.initial,
                cooldown_until: None,
                retryable_failures: 0,
                success_streak: 0,
            }),
            notify: Notify::new(),
        }
    }

    const fn task_concurrency(&self) -> usize {
        self.policy.maximum
    }

    async fn acquire(
        &self,
        signal: Option<&CancellationToken>,
    ) -> Result<SchedulerPermit<'_>, ModelError> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if signal.is_some_and(CancellationToken::is_cancelled) {
                return Err(ModelError::cancelled(
                    "embedding was cancelled while waiting for capacity",
                ));
            }
            let cooldown = {
                let state = self.lock_state();
                state
                    .cooldown_until
                    .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
            };
            if let Some(duration) = cooldown {
                abortable_delay(duration, signal).await?;
                continue;
            }

            {
                let mut state = self.lock_state();
                if state.active < state.current {
                    state.active += 1;
                    return Ok(SchedulerPermit { scheduler: self });
                }
            }
            if let Some(signal) = signal {
                tokio::select! {
                    () = notified.as_mut() => {}
                    () = signal.cancelled() => {
                        return Err(ModelError::cancelled(
                            "embedding was cancelled while waiting for capacity",
                        ));
                    }
                }
            } else {
                notified.await;
            }
        }
    }

    fn release(&self) {
        let mut state = self.lock_state();
        state.active = state.active.saturating_sub(1);
        drop(state);
        self.notify.notify_waiters();
    }

    fn record_success(&self) {
        let mut state = self.lock_state();
        if !self.policy.adaptive || state.current >= self.policy.maximum {
            return;
        }
        state.success_streak += 1;
        if state.success_streak < EMBEDDING_SUCCESS_STREAK_MIN.max(state.current * 2) {
            return;
        }
        state.current += 1;
        state.success_streak = 0;
        drop(state);
        self.notify.notify_waiters();
    }

    fn record_retryable_failure(&self, rate_limited: bool, delay: Duration) {
        let mut state = self.lock_state();
        state.retryable_failures += 1;
        if rate_limited && !delay.is_zero() {
            let deadline = Instant::now() + delay;
            state.cooldown_until = Some(
                state
                    .cooldown_until
                    .map_or(deadline, |current| current.max(deadline)),
            );
        }
        if self.policy.adaptive {
            state.current = (state.current / 2).max(self.policy.minimum);
            state.success_streak = 0;
        }
    }

    fn snapshot(&self) -> IndexEmbeddingProgress {
        let state = self.lock_state();
        IndexEmbeddingProgress {
            concurrency: Some(state.current),
            max_concurrency: Some(self.policy.maximum),
            retryable_failures: Some(state.retryable_failures),
            ..IndexEmbeddingProgress::default()
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, SchedulerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct SchedulerPermit<'scheduler> {
    scheduler: &'scheduler EmbeddingScheduler,
}

impl Drop for SchedulerPermit<'_> {
    fn drop(&mut self) {
        self.scheduler.release();
    }
}

fn report_embedding_progress(
    reporter: Option<&IndexProgressReporter>,
    scheduler: &EmbeddingScheduler,
    detail: String,
) {
    if let Some(reporter) = reporter {
        reporter.report(IndexProgress {
            phase: IndexProgressPhase::Indexing,
            files_total: None,
            files_indexed: None,
            files_failed: None,
            detail: Some(detail),
            embedding: Some(scheduler.snapshot()),
        });
    }
}

fn report_indexing(
    context: &IndexingContext<'_>,
    stats: &IndexWriteStats,
    diff: &DiffPlan,
    progress_base: Option<ProgressBase>,
    detail: Option<String>,
    embedding: Option<IndexEmbeddingProgress>,
) {
    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Indexing,
            files_total: Some(progress_base.map_or(diff.pending_count(), |base| base.files_total)),
            files_indexed: Some(
                progress_base.map_or(0, |base| base.files_succeeded)
                    + stats.files_indexed
                    + stats.files_failed,
            ),
            files_failed: Some(stats.files_failed),
            detail,
            embedding,
        },
    );
}

fn report(context: &IndexingContext<'_>, progress: IndexProgress) {
    if let Some(reporter) = &context.on_progress {
        reporter.report(progress);
    }
}

fn describe_files(files: &[PreparedFile]) -> String {
    match files {
        [] => "embedding 0 files".to_owned(),
        [file] => format!("embedding {}", file.file.relative_path.display()),
        [first, ..] => format!(
            "embedding {} files, starting with {}",
            files.len(),
            first.file.relative_path.display()
        ),
    }
}

fn validate_context(context: &IndexingContext<'_>) -> Result<(), EngineError> {
    if context.storage.is_read_only() {
        return Err(EngineError::invalid_argument(
            "indexing requires writable workspace storage",
        ));
    }
    context.workspace_index.validate()?;
    if !context.workspace_index.index_enabled() {
        return Err(EngineError::invalid_argument(
            "indexing requires an enabled workspace",
        ));
    }
    if context.embedding_models.len() != 1 {
        return Err(EngineError::invalid_argument(
            "indexing requires exactly one embedding model",
        ));
    }
    let index = context
        .workspace_index
        .index
        .descriptor()
        .expect("enabled workspace");
    if context.embedding_models.len() != index.embeddings.len() {
        return Err(EngineError::invalid_argument(
            "runtime models differ from workspace models",
        ));
    }
    for model in context.embedding_models {
        model.info().validate()?;
        let schema = index
            .embeddings
            .iter()
            .find(|schema| schema.model.reference() == model.info().model.reference())
            .ok_or_else(|| {
                EngineError::invalid_argument("runtime model is not in workspace index")
            })?;
        // Capsle only: the recorded identity was already checked when the
        // storage opened against this manifest target, and a provider
        // fallback during this build is corrected at publication, so the
        // pipeline itself never compares a mid-build live identity.
        schema.ensure_model_compatible(model.info())?;
        let _ =
            resolve_embedding_policy(context.embedding_concurrency, model.concurrency_defaults())?;
    }
    Ok(())
}

fn host_root(workspace: &Workspace) -> Result<RootSpec, EngineError> {
    ScanPolicy::root_spec(&workspace.root, &workspace.scan)
}

async fn classify_files(
    workspace: &Workspace,
    files: Vec<DiscoveredFile>,
    stored: &[FileRecord],
    control: &TaskControl,
) -> Result<(Vec<ScannedFile>, Vec<SkippedFile>), EngineError> {
    let workspace = workspace.clone();
    let stored = stored.to_vec();
    let signal = control.cancellation.clone();
    tokio::task::spawn_blocking(move || {
        let mut skipped = Vec::new();
        let files = scanned_files(&workspace, files, &stored, &mut skipped, &signal)?;
        Ok((files, skipped))
    })
    .await
    .map_err(|error| EngineError::internal(format!("file classification worker failed: {error}")))?
}

fn scanned_files(
    workspace: &Workspace,
    files: Vec<DiscoveredFile>,
    stored: &[FileRecord],
    skipped: &mut Vec<SkippedFile>,
    signal: &CancellationToken,
) -> Result<Vec<ScannedFile>, EngineError> {
    let existing = stored
        .iter()
        .map(|file| (&file.relative_path, file))
        .collect::<HashMap<_, _>>();
    let mut scanned = Vec::with_capacity(files.len());
    throw_if_cancelled(Some(signal))?;
    for discovered in files {
        throw_if_cancelled(Some(signal))?;
        if discovered.root != workspace.root {
            return Err(EngineError::invalid_argument(
                "discovered file must belong to the workspace root",
            ));
        }
        let relative_path = SourcePath::new(discovered.relative_path.clone())?;
        let id = existing.get(&relative_path).map(|file| file.id);
        let absolute_path = workspace.source_path(&relative_path);
        // A saved successful index proves support, but larger files still need
        // classification when their limit depends on the format. This also
        // handles returning from an explicit size limit to the default limits.
        let known_limit = workspace
            .scan
            .max_file_size_bytes
            .unwrap_or(MIN_DEFAULT_FILE_SIZE_BYTES);
        if discovered.size_bytes <= known_limit
            && existing
                .get(&relative_path)
                .is_some_and(|file| file_is_unchanged(file, &discovered))
        {
            scanned.push(ScannedFile {
                id,
                relative_path,
                formats: None,
                discovered,
                detection_error: None,
            });
            continue;
        }
        let formats = match FileFormat::from_path(&absolute_path) {
            Ok(formats) => formats,
            Err(error) => {
                scanned.push(ScannedFile {
                    id,
                    relative_path,
                    formats: None,
                    discovered,
                    detection_error: Some(error),
                });
                continue;
            }
        };
        let explicit_maximum = workspace.scan.max_file_size_bytes;
        let maximum = explicit_maximum.unwrap_or_else(|| default_file_size_limit(&formats));
        let reason = match source_kind(&formats) {
            None | Some(SourceKind::Image(_)) => Some(
                if formats
                    .iter()
                    .any(|format| format.categories().contains(&FileCategory::Binary))
                {
                    SkippedFileReason::Binary
                } else {
                    SkippedFileReason::Unsupported
                },
            ),
            Some(_) if discovered.size_bytes > maximum => Some(SkippedFileReason::TooLarge),
            Some(_) => None,
        };
        if let Some(reason) = reason {
            if skipped.len() < MAX_SKIPPED_FILE_SAMPLES {
                skipped.push(SkippedFile {
                    path: absolute_path,
                    reason,
                    size_bytes: Some(discovered.size_bytes),
                    limit_bytes: (reason == SkippedFileReason::TooLarge).then_some(maximum),
                });
            }
            continue;
        }
        scanned.push(ScannedFile {
            id,
            relative_path,
            formats: Some(formats),
            discovered,
            detection_error: None,
        });
    }
    Ok(scanned)
}

fn default_file_size_limit(formats: &[FileFormat]) -> u64 {
    let has_category = |category| {
        formats
            .iter()
            .any(|format| format.categories().contains(&category))
    };
    if has_category(FileCategory::Image) {
        10 * 1024 * 1024
    } else if has_category(FileCategory::Data) {
        16 * 1024 * 1024
    } else if has_category(FileCategory::Code) {
        MIN_DEFAULT_FILE_SIZE_BYTES
    } else {
        256 * 1024 * 1024
    }
}

async fn read_source(
    scanner: &dyn WorkspaceScannerPort,
    control: &TaskControl,
    file: &DiscoveredFile,
) -> Result<HostSource, EngineError> {
    let mut sources = scanner
        .read_batch(
            &ReadBatchRequest {
                files: vec![file.clone()],
            },
            control,
        )
        .await
        .map_err(map_host_error)?;
    if sources.len() != 1 {
        return Err(EngineError::internal(format!(
            "native scanner returned {} sources for one requested file",
            sources.len()
        )));
    }
    let source = sources.remove(0);
    if source.root != file.root || source.relative_path != file.relative_path {
        return Err(EngineError::internal(
            "native scanner returned bytes for a different source file",
        ));
    }
    if source.source_fingerprint != file.source_fingerprint
        || u64::try_from(source.bytes.len()).ok() != Some(file.size_bytes)
    {
        return Err(EngineError::resource_busy(format!(
            "source changed while being read: {}",
            file.relative_path.display()
        )));
    }
    Ok(source)
}

fn count_skips(
    native: &zg_host_native::SkippedByReason,
    classified: &[SkippedFile],
) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::from([
        ("empty".to_owned(), native.empty),
        ("too_large".to_owned(), native.too_large),
        ("unsupported".to_owned(), native.unsupported),
        ("binary".to_owned(), native.binary),
    ]);
    for file in classified {
        let reason = match file.reason {
            SkippedFileReason::Empty => "empty",
            SkippedFileReason::TooLarge => "too_large",
            SkippedFileReason::Unsupported => "unsupported",
            SkippedFileReason::Binary => "binary",
        };
        *counts.entry(reason.to_owned()).or_default() += 1;
    }
    counts
}

fn collect_skips(
    diagnostics: &zg_host_native::ScanDiagnostics,
    classified: Vec<SkippedFile>,
) -> (Vec<SkippedFile>, std::collections::BTreeMap<String, usize>) {
    let counts = count_skips(&diagnostics.skipped_by_reason, &classified);
    let mut skipped = skipped_files(diagnostics);
    skipped.extend(classified);
    skipped.truncate(MAX_SKIPPED_FILE_SAMPLES);
    (skipped, counts)
}

fn skipped_files(diagnostics: &zg_host_native::ScanDiagnostics) -> Vec<SkippedFile> {
    diagnostics
        .skipped_samples
        .iter()
        .map(|skipped| SkippedFile {
            path: skipped.path.clone(),
            reason: match skipped.reason {
                zg_host_native::SkippedFileReason::Empty => SkippedFileReason::Empty,
                zg_host_native::SkippedFileReason::TooLarge => SkippedFileReason::TooLarge,
                zg_host_native::SkippedFileReason::Unsupported => SkippedFileReason::Unsupported,
                zg_host_native::SkippedFileReason::Binary => SkippedFileReason::Binary,
            },
            size_bytes: skipped.size_bytes,
            limit_bytes: skipped.limit_bytes,
        })
        .collect()
}

#[derive(Debug)]
enum ChangeScope {
    All,
    Paths(Vec<PathBuf>),
}

impl ChangeScope {
    fn from_changes(
        workspace_root: &Path,
        changes: &[WorkspaceChange],
    ) -> Result<Self, EngineError> {
        if changes.is_empty()
            || changes
                .iter()
                .any(|change| matches!(change, WorkspaceChange::Rescan))
        {
            return Ok(Self::All);
        }
        let mut paths = Vec::new();
        for change in changes {
            let path = match change {
                WorkspaceChange::Upsert(path)
                | WorkspaceChange::Delete(path)
                | WorkspaceChange::RescanDirectory(path)
                | WorkspaceChange::DeletePrefix(path) => path,
                WorkspaceChange::Rescan => continue,
            };
            let relative = if path.is_absolute() {
                path.strip_prefix(workspace_root).map_err(|_| {
                    EngineError::invalid_argument(
                        "changed path must stay within the workspace root",
                    )
                })?
            } else {
                path.as_path()
            };
            if relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
            {
                return Err(EngineError::invalid_argument(
                    "changed path must stay within the workspace root",
                ));
            }
            paths.push(workspace_root.join(relative));
        }
        paths.sort();
        paths.dedup();
        Ok(Self::Paths(paths))
    }

    /// A scoped update also repairs interrupted writes from previous runs.
    fn include_unfinished(&mut self, root: &Path, files: &[FileRecord]) {
        if let Self::Paths(paths) = self {
            paths.extend(
                files
                    .iter()
                    .filter(|file| {
                        matches!(
                            file.index_status,
                            FileIndexStatus::NotIndexed | FileIndexStatus::Deleting
                        )
                    })
                    .map(|file| root.join(&file.relative_path)),
            );
            paths.sort();
            paths.dedup();
        }
    }

    fn contains(&self, path: &Path) -> bool {
        match self {
            Self::All => true,
            Self::Paths(paths) => paths
                .iter()
                .any(|scope| path == scope || path.starts_with(scope)),
        }
    }

    fn scan_paths(&self) -> Vec<PathBuf> {
        match self {
            Self::All => Vec::new(),
            Self::Paths(paths) => paths.clone(),
        }
    }

    fn filter_stored(&self, workspace_root: &Path, files: &[FileRecord]) -> Vec<FileRecord> {
        files
            .iter()
            .filter(|file| self.contains(&workspace_root.join(&file.relative_path)))
            .cloned()
            .collect()
    }

    fn filter_scanned(&self, workspace_root: &Path, files: Vec<ScannedFile>) -> Vec<ScannedFile> {
        files
            .into_iter()
            .filter(|file| self.contains(&workspace_root.join(&file.relative_path)))
            .collect()
    }
}

fn task_control(signal: Option<CancellationToken>) -> TaskControl {
    TaskControl::new(signal.unwrap_or_default())
}

fn throw_if_cancelled(signal: Option<&CancellationToken>) -> Result<(), EngineError> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        Err(EngineError::cancelled("indexing was cancelled"))
    } else {
        Ok(())
    }
}

pub(crate) fn map_host_error(error: HostError) -> EngineError {
    match error {
        HostError::InvalidArgument { message, origin } => {
            host_engine_error(EngineError::INVALID_ARGUMENT, message, origin)
        }
        HostError::StorageFailure {
            component,
            message,
            origin,
        } => host_engine_error(
            EngineError::STORAGE_FAILURE,
            format!("{component} failed: {message}"),
            origin,
        ),
        HostError::Cancelled { message, origin } => {
            host_engine_error(EngineError::CANCELLED, message, origin)
        }
        HostError::DeadlineExceeded { message, origin } => {
            host_engine_error(EngineError::DEADLINE_EXCEEDED, message, origin)
        }
        HostError::ResourceClosed { message, origin } => {
            host_engine_error(EngineError::RESOURCE_CLOSED, message, origin)
        }
        HostError::Internal { message, origin } => {
            host_engine_error(EngineError::INTERNAL, message, origin)
        }
    }
}

fn host_engine_error(code: &'static str, message: String, origin: HostErrorSite) -> EngineError {
    EngineError::new_at(
        code,
        message,
        ErrorSite::new(origin.file(), origin.line(), origin.column()),
    )
}

fn build_index_result(
    passes: &[IndexPassResult],
    duration: Duration,
    timings: TimingCollector,
) -> IndexResult {
    let first = &passes[0];
    let final_pass = passes.last().expect("an index pass is always present");
    IndexResult {
        files_scanned: first.files_scanned,
        files_added: passes.iter().map(|pass| pass.diff.added).sum(),
        files_modified: passes.iter().map(|pass| pass.diff.modified).sum(),
        files_pending: passes.iter().map(|pass| pass.diff.pending).sum(),
        files_deleted: passes.iter().map(|pass| pass.diff.deleted.len()).sum(),
        files_unchanged: first.diff.unchanged,
        files_failed: final_pass.stats.files_failed,
        failed_files: final_pass
            .stats
            .failed_files
            .iter()
            .zip(&final_pass.stats.failed_reasons)
            .map(|(path, reason)| crate::api::info::result::FailedFile {
                path: path.clone(),
                reason: reason.clone(),
            })
            .collect(),
        entities_created: passes.iter().map(|pass| pass.stats.entities_created).sum(),
        duration_micros: duration.as_micros().try_into().unwrap_or(u64::MAX),
        timings: timings.entries,
        skipped: first.skipped.clone(),
        skipped_counts: first.skipped_counts.clone(),
        seeded: false,
        seed: None,
    }
}

#[derive(Default)]
struct TimingCollector {
    entries: Vec<TimingEntry>,
}

impl TimingCollector {
    fn record(&mut self, name: &str, duration: Duration, count: usize) {
        let duration_micros = duration.as_micros().try_into().unwrap_or(u64::MAX);
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.name == name) {
            entry.duration_micros = entry.duration_micros.saturating_add(duration_micros);
            entry.count = Some(entry.count.unwrap_or(0).saturating_add(count as u64));
        } else {
            self.entries.push(TimingEntry {
                name: name.to_owned(),
                duration_micros,
                count: Some(count.try_into().unwrap_or(u64::MAX)),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use futures_util::FutureExt;
    use tempfile::tempdir;
    use tokio::time::sleep;
    use zg_host_native::NativeScanner;

    use crate::{
        EngineResult,
        api::index::progress::IndexProgressPhase,
        domain::{
            Content, IndexDescriptor,
            model::{EmbeddingModelInfo, Metric},
        },
    };

    use super::*;

    #[test]
    fn sense_identifier_parts_match_the_node_baseline_for_scoped_code_names() {
        for (input, expected) in [
            ("WorkflowState::Add", vec!["workflow", "state", "add"]),
            ("XMLHttpServer2", vec!["xml", "http", "server2"]),
            (
                "owner_Éclair::CheckID",
                vec!["owner", "éclair", "check", "id"],
            ),
            (
                "PaymentLink::listWorkflows",
                vec!["payment", "link", "list", "workflows"],
            ),
            ("ＦｏｏＢａｒ::Reconcile", vec!["foo", "bar", "reconcile"]),
            ("ﬂowID::Save", vec!["flow", "id", "save"]),
            ("Ⅳalue::Next", vec!["i", "value", "next"]),
            ("AͅB", vec!["a", "b"]),
        ] {
            assert_eq!(identifier_parts(input), expected, "{input}");
        }
    }

    #[test]
    fn code_lexical_text_indexes_qualified_name_and_parts_but_keeps_source_exact() {
        use crate::domain::{CodeMetadata, SymbolType};

        let metadata = EntityMetadata::Code(CodeMetadata {
            symbol_type: Some(SymbolType::Function),
            symbol_name: Some("Add".into()),
            scope: Some("WorkflowState".into()),
            signature: Some("func (w *WorkflowState)\nAdd(id string)".into()),
            documentation: Some("Stores\nworkflow IDs.".into()),
        });
        let body = Content::Text("return w.ids[id]".into());
        assert_eq!(
            lexical_text(&body, Some(&metadata)),
            "symbol: function Add\nqualified: WorkflowState::Add\nname_parts: workflow state add\nscope: WorkflowState\nsignature: func (w *WorkflowState) Add(id string)\ndoc: Stores workflow IDs.\nreturn w.ids[id]\n"
        );
        assert_eq!(body, Content::Text("return w.ids[id]".into()));
        let vector_content = vector_content_for_fragment(&body, Some(&metadata), None);
        let [Content::Text(vector)] = vector_content.as_slice() else {
            panic!("vector text");
        };
        assert!(!vector.contains("name_parts:"));
        assert!(!vector.contains("qualified:"));
        assert!(vector.ends_with("return w.ids[id]"));

        assert_eq!(lexical_text(&body, None), "return w.ids[id]\n");
    }

    #[test]
    fn markdown_lexical_projection_does_not_add_code_name_parts() {
        use crate::domain::MarkdownMetadata;

        let body = Content::Text("The actual source text".into());
        let metadata = EntityMetadata::Markdown(MarkdownMetadata {
            heading: Some("WorkflowDiscovery".into()),
            level: Some(2),
            scope: Some("Guide".into()),
        });
        assert_eq!(
            lexical_text(&body, Some(&metadata)),
            "WorkflowDiscovery\nGuide\nThe actual source text\n"
        );
    }

    #[test]
    fn extracted_go_method_supplies_scoped_name_parts_to_prepared_fts() {
        let source = TextSource {
            relative_path: SourcePath::new("workflow.go").expect("path"),
            formats: vec![FileFormat::Go],
            text: "package demo\ntype WorkflowState struct { ids map[string]bool }\nfunc (w *WorkflowState) Add(id string) { w.ids[id] = true }\n".into(),
        };
        let extracted = extract_for_indexing(
            &source,
            crate::extraction::ChunkOptions {
                max_chunk_chars: Some(2048),
                chunk_overlap_chars: Some(0),
            },
        )
        .expect("extract Go source");
        let entities = bind_entities(FileId::new(1), extracted).expect("bind Go source");
        let prepared = prepare_fragments(&entities, Some(2048)).expect("prepare Go FTS");
        assert!(prepared.iter().any(|fragment| {
            fragment
                .fts_text
                .contains("qualified: WorkflowState::Add\n")
                && fragment
                    .fts_text
                    .contains("name_parts: workflow state add\n")
                && fragment.fts_text.contains("w.ids[id] = true")
        }));
    }

    #[test]
    fn binding_preserves_complete_entities_and_independent_fragment_ids() {
        let source = TextSource {
            relative_path: SourcePath::new("README.md").expect("source path"),
            formats: vec![FileFormat::Markdown],
            text: format!("preamble\n\n# Heading\n\n{}", "source contents ".repeat(80)),
        };
        let options = crate::extraction::ChunkOptions {
            max_chunk_chars: Some(64),
            chunk_overlap_chars: Some(0),
        };
        let extracted = extract_for_indexing(&source, options).expect("extract markdown");
        let file_id = FileId::new(42);
        let entities = bind_entities(file_id, extracted.clone()).expect("bind entities");
        let mut reordered = extracted;
        reordered.reverse();
        for (index, entity) in reordered.iter_mut().enumerate() {
            entity.index = index + 100;
        }
        let mut rebound = bind_entities(file_id, reordered).expect("bind reordered entities");
        rebound.reverse();
        assert_eq!(entities, rebound);
        let mut ids = HashSet::new();
        for entity in &entities {
            entity.validate().expect("valid entity");
            assert!(ids.insert(entity.id.as_str()));
            for (ordinal, fragment) in entity.fragments.iter().enumerate() {
                assert!(ids.insert(fragment.id.as_str()));
                assert_eq!(
                    fragment.id.as_str(),
                    format!("{}{:08x}", entity.id.as_str(), ordinal)
                );
            }
            if let crate::domain::Range::Text(range) = entity.source_range {
                assert_eq!(
                    entity.content,
                    Content::Text(
                        crate::utils::slice_text(
                            &source.text,
                            range.start_byte_offset(),
                            range.end_byte_offset()
                        )
                        .expect("source range")
                        .into()
                    )
                );
            }
        }
        let prepared =
            prepare_fragments(&entities, options.max_chunk_chars).expect("embedding inputs");
        assert_eq!(
            prepared.len(),
            entities
                .iter()
                .map(|entity| entity.fragments.len())
                .sum::<usize>()
        );
        let section = entities
            .iter()
            .find(|entity| entity.fragments.len() > 1)
            .expect("long section");
        for item in prepared.iter().filter(|item| item.entity_id == section.id) {
            let [Content::Text(text)] = item.embedding_content.as_slice() else {
                panic!("text embedding")
            };
            assert!(text.starts_with("heading: "));
            assert!(crate::utils::utf16_len(text) <= 64);
        }
    }

    #[derive(Default)]
    struct MemoryStorage {
        files: Mutex<Vec<FileRecord>>,
        entries: Mutex<HashMap<FileId, Vec<IndexedFragment>>>,
        identities: Mutex<HashMap<PathBuf, FileId>>,
        resolved_paths: Mutex<Vec<Vec<PathBuf>>>,
        finalized: AtomicUsize,
        failed_markers: AtomicUsize,
        fail_replacements_once: Mutex<HashSet<FileId>>,
        fail_refreshes_once: Mutex<HashSet<FileId>>,
    }

    #[test]
    fn prepared_content_and_fts_stay_with_their_fragment_vectors_at_commit() {
        use crate::domain::{ByteRange, MarkdownMetadata};

        let bodies = [" 中😀\0\r\n", "尾巴\n"];
        let file_id = FileId::new(42);
        let content = Content::Text(bodies.concat());
        let entity_id = EntityId::new(file_id, &content, Range::Full).expect("entity id");
        let entity = Entity {
            id: entity_id.clone(),
            file_id,
            source_range: Range::Full,
            content,
            metadata: Some(EntityMetadata::Markdown(MarkdownMetadata {
                heading: Some("Heading".into()),
                scope: Some("Parent".into()),
                level: Some(2),
            })),
            fragments: vec![
                EntityFragment {
                    id: FragmentId::new(&entity_id, 0),
                    range: Range::Byte(ByteRange::new(0, 11).expect("first range")),
                },
                EntityFragment {
                    id: FragmentId::new(&entity_id, 1),
                    range: Range::Byte(ByteRange::new(11, 18).expect("second range")),
                },
            ],
        };
        let entities = vec![entity];
        entities[0].validate().expect("valid entity");
        let mut fragments = prepare_fragments(&entities, None).expect("prepare both projections");
        for (fragment, body) in fragments.iter_mut().zip(bodies) {
            assert_eq!(fragment.fts_text, format!("Heading\nParent\n{body}\n"));
            let [Content::Text(embedding)] = fragment.embedding_content.as_slice() else {
                panic!("text embedding");
            };
            assert!(embedding.starts_with("heading: Heading\n"));
            assert!(embedding.ends_with(body));
            fragment.model = "fixture/model".into();
        }
        let storage = MemoryStorage::default();
        let prepared = PreparedFile {
            file: FileRecord {
                id: file_id,
                relative_path: SourcePath::new("file.md").expect("path"),
                snapshot: FileSnapshot {
                    size_bytes: 18,
                    modified_epoch_ms: None,
                    content_hash: Some(sha256_hex(bodies.concat().as_bytes())),
                },
                index_status: FileIndexStatus::NotIndexed,
            },
            entities,
            fragments,
        };
        let vectors = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        commit_file(
            &storage,
            prepared,
            vectors.clone(),
            &mut IndexWriteStats::default(),
        )
        .expect("commit prepared fragments");
        let entries = storage.entries.lock().expect("stored entries");
        for (((entry, body), vector), ordinal) in entries[&file_id]
            .iter()
            .zip(bodies)
            .zip(vectors)
            .zip(0_u32..)
        {
            assert_eq!(entry.entity_id, entity_id);
            assert_eq!(entry.fragment_id, FragmentId::new(&entity_id, ordinal));
            assert_eq!(entry.model, "fixture/model");
            assert_eq!(entry.vector, vector);
            assert_eq!(entry.fts_text, format!("Heading\nParent\n{body}\n"));
        }
    }

    impl IndexStorage for MemoryStorage {
        fn is_read_only(&self) -> bool {
            false
        }

        fn resolve_file_ids(&self, paths: &[PathBuf]) -> EngineResult<Vec<FileId>> {
            self.resolved_paths
                .lock()
                .expect("record allocation")
                .push(paths.to_vec());
            let mut identities = self
                .identities
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            paths
                .iter()
                .map(|path| {
                    if let Some(id) = identities.get(path) {
                        return Ok(*id);
                    }
                    let id = FileId::new(u32::try_from(identities.len()).expect("fixture ID"));
                    identities.insert(path.clone(), id);
                    Ok(id)
                })
                .collect()
        }

        fn list_files(&self) -> EngineResult<Vec<FileRecord>> {
            Ok(self
                .files
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone())
        }

        fn refresh_file_mtime(
            &self,
            file_id: FileId,
            size_bytes: u64,
            content_hash: Option<&str>,
            modified_epoch_ms: Option<u64>,
        ) -> EngineResult<()> {
            let Some(modified) = modified_epoch_ms else {
                return Ok(());
            };
            if self
                .fail_refreshes_once
                .lock()
                .expect("failure injection")
                .remove(&file_id)
            {
                return Err(EngineError::storage_failure("injected refresh failure"));
            }
            let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(file) = files.iter_mut().find(|file| file.id == file_id) else {
                return Ok(());
            };
            if file.snapshot.size_bytes != size_bytes
                || file.snapshot.content_hash.as_deref() != content_hash
                || file.snapshot.modified_epoch_ms == Some(modified)
            {
                return Ok(());
            }
            file.snapshot.modified_epoch_ms = Some(modified);
            Ok(())
        }

        fn replace_file(
            &self,
            file: &FileRecord,
            entities: &[Entity],
            entries: &[IndexedFragment],
        ) -> EngineResult<()> {
            if self
                .fail_replacements_once
                .lock()
                .expect("failure injection")
                .remove(&file.id)
            {
                return Err(EngineError::storage_failure("injected replacement failure"));
            }
            let mut stored = file.clone();
            stored.index_status = FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: entities.len() as u64,
            };
            stored.validate()?;
            self.entries
                .lock()
                .expect("stored entries")
                .insert(file.id, entries.to_vec());
            let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = files.iter_mut().find(|existing| existing.id == stored.id) {
                *existing = stored;
            } else {
                files.push(stored);
            }
            Ok(())
        }

        fn mark_file_failed(&self, file: &FileRecord, error: &str) -> EngineResult<()> {
            self.failed_markers.fetch_add(1, Ordering::AcqRel);
            self.entries
                .lock()
                .expect("stored entries")
                .remove(&file.id);
            let mut stored = file.clone();
            stored.index_status = FileIndexStatus::Failed {
                error: error.to_owned(),
            };
            let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = files.iter_mut().find(|existing| existing.id == stored.id) {
                *existing = stored;
            } else {
                files.push(stored);
            }
            Ok(())
        }

        fn delete_file(&self, file_id: FileId) -> EngineResult<()> {
            self.entries
                .lock()
                .expect("stored entries")
                .remove(&file_id);
            self.files
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|file| file.id != file_id);
            Ok(())
        }

        fn checkpoint(&self) -> EngineResult<()> {
            self.finalized.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    struct RecordingScanner {
        inner: NativeScanner,
        requests: Mutex<Vec<ScanRequest>>,
    }

    impl RecordingScanner {
        fn new() -> Self {
            Self {
                inner: NativeScanner::default(),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl WorkspaceScannerPort for RecordingScanner {
        async fn discover(
            &self,
            request: &ScanRequest,
            control: &TaskControl,
        ) -> Result<ScanSnapshot, HostError> {
            self.requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request.clone());
            self.inner.discover(request, control).await
        }

        async fn read_batch(
            &self,
            request: &ReadBatchRequest,
            control: &TaskControl,
        ) -> Result<Vec<HostSource>, HostError> {
            self.inner.read_batch(request, control).await
        }
    }

    struct ConcurrentModel {
        info: EmbeddingModelInfo,
        prepare_calls: AtomicUsize,
        prepare_failures: AtomicUsize,
        calls: AtomicUsize,
        active: AtomicUsize,
        maximum_active: AtomicUsize,
        fail_embeddings: bool,
        fail_shared: bool,
        transient_failures: AtomicUsize,
        rejected_text: Option<&'static str>,
    }

    struct DrainingFailureModel {
        info: EmbeddingModelInfo,
        calls: AtomicUsize,
        active: AtomicUsize,
        calls_changed: Notify,
        failure_emitted: AtomicBool,
        failure_changed: Notify,
        released: AtomicBool,
        release_changed: Notify,
    }

    struct UnknownModifiedScanner(NativeScanner);

    #[async_trait]
    impl WorkspaceScannerPort for UnknownModifiedScanner {
        async fn discover(
            &self,
            request: &ScanRequest,
            control: &TaskControl,
        ) -> Result<ScanSnapshot, HostError> {
            let mut snapshot = self.0.discover(request, control).await?;
            for file in &mut snapshot.files {
                file.modified_epoch_ms = None;
                file.source_fingerprint = format!("unknown-mtime:{}", file.size_bytes);
            }
            Ok(snapshot)
        }

        async fn read_batch(
            &self,
            request: &ReadBatchRequest,
            control: &TaskControl,
        ) -> Result<Vec<HostSource>, HostError> {
            let mut sources = self.0.read_batch(request, control).await?;
            for file in &mut sources {
                file.source_fingerprint = format!("unknown-mtime:{}", file.bytes.len());
            }
            Ok(sources)
        }
    }

    /// A scanner whose discoveries report a controlled mtime: a test bumps
    /// it between scans to reproduce a touch or a git-checkout rewrite
    /// without touching the filesystem clock. Reads pass through and are
    /// counted so cells can prove the re-hashing stopped.
    struct TouchingScanner(NativeScanner, AtomicU64, AtomicUsize);

    #[async_trait]
    impl WorkspaceScannerPort for TouchingScanner {
        async fn discover(
            &self,
            request: &ScanRequest,
            control: &TaskControl,
        ) -> Result<ScanSnapshot, HostError> {
            let mut snapshot = self.0.discover(request, control).await?;
            let mtime = self.1.load(Ordering::Acquire);
            for file in &mut snapshot.files {
                file.modified_epoch_ms = Some(mtime);
            }
            Ok(snapshot)
        }

        async fn read_batch(
            &self,
            request: &ReadBatchRequest,
            control: &TaskControl,
        ) -> Result<Vec<HostSource>, HostError> {
            self.2.fetch_add(1, Ordering::AcqRel);
            self.0.read_batch(request, control).await
        }
    }

    impl ConcurrentModel {
        fn new() -> Self {
            Self {
                info: EmbeddingModelInfo {
                    model: crate::domain::model::ModelInfo {
                        provider: "local".to_owned(),
                        name: "test".to_owned(),
                        endpoint: None,
                    },
                    dimension: 2,
                    metric: Metric::Cosine,
                    max_batch_size: 1,
                    max_input_tokens: Some(64),
                    max_image_bytes: None,
                    backend: None,
                    dtype: None,
                },
                prepare_calls: AtomicUsize::new(0),
                prepare_failures: AtomicUsize::new(0),
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                maximum_active: AtomicUsize::new(0),
                fail_embeddings: false,
                fail_shared: false,
                transient_failures: AtomicUsize::new(0),
                rejected_text: None,
            }
        }
    }

    impl DrainingFailureModel {
        fn new() -> Self {
            Self {
                info: EmbeddingModelInfo {
                    model: crate::domain::model::ModelInfo {
                        provider: "local".to_owned(),
                        name: "test".to_owned(),
                        endpoint: None,
                    },
                    dimension: 2,
                    metric: Metric::Cosine,
                    max_batch_size: 1,
                    max_input_tokens: Some(64),
                    max_image_bytes: None,
                    backend: None,
                    dtype: None,
                },
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                calls_changed: Notify::new(),
                failure_emitted: AtomicBool::new(false),
                failure_changed: Notify::new(),
                released: AtomicBool::new(false),
                release_changed: Notify::new(),
            }
        }

        async fn wait_for_both_calls(&self) {
            loop {
                let notified = self.calls_changed.notified();
                if self.calls.load(Ordering::Acquire) >= 2 {
                    return;
                }
                notified.await;
            }
        }

        async fn wait_for_release(&self) {
            loop {
                let notified = self.release_changed.notified();
                if self.released.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        }

        fn release(&self) {
            self.released.store(true, Ordering::Release);
            self.release_changed.notify_waiters();
        }
    }

    /// An embedding runtime whose calls return immediately until `hang` is
    /// armed, then hold each call active until `release` — modeling native
    /// work that entered a blocking inference runtime and must be settled by
    /// the caller before an error path returns.
    struct HangingModel {
        info: EmbeddingModelInfo,
        calls: AtomicUsize,
        active: AtomicUsize,
        calls_changed: Notify,
        hang: AtomicBool,
        released: AtomicBool,
        release_changed: Notify,
    }

    impl HangingModel {
        fn new() -> Self {
            Self {
                info: EmbeddingModelInfo {
                    model: crate::domain::model::ModelInfo {
                        provider: "local".to_owned(),
                        name: "test".to_owned(),
                        endpoint: None,
                    },
                    dimension: 2,
                    metric: Metric::Cosine,
                    max_batch_size: 1,
                    max_input_tokens: Some(64),
                    max_image_bytes: None,
                    backend: None,
                    dtype: None,
                },
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                calls_changed: Notify::new(),
                hang: AtomicBool::new(false),
                released: AtomicBool::new(false),
                release_changed: Notify::new(),
            }
        }

        async fn wait_for_release(&self) {
            loop {
                let notified = self.release_changed.notified();
                if self.released.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        }

        fn release(&self) {
            self.released.store(true, Ordering::Release);
            self.release_changed.notify_waiters();
        }
    }

    #[async_trait]
    impl IndexEmbeddingRuntime for HangingModel {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
            EmbeddingConcurrencyDefaults {
                initial: 2,
                maximum: 2,
            }
        }

        async fn prepare(
            &self,
            _options: EmbeddingPrepareOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<(), ModelError> {
            Ok(())
        }

        async fn embed(
            &self,
            contents: &[Vec<Content>],
            _options: EmbeddingOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<EmbeddingResult, ModelError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            self.active.fetch_add(1, Ordering::AcqRel);
            self.calls_changed.notify_waiters();
            if self.hang.load(Ordering::Acquire) {
                // Intentionally ignore cancellation to model native work that
                // has already entered a blocking inference runtime and must be
                // drained by its caller.
                self.wait_for_release().await;
            }
            self.active.fetch_sub(1, Ordering::AcqRel);
            Ok(EmbeddingResult {
                vectors: contents.iter().map(|_| vec![1.0, 0.0]).collect(),
                truncated: Vec::new(),
            })
        }
    }

    #[async_trait]
    impl IndexEmbeddingRuntime for ConcurrentModel {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
            EmbeddingConcurrencyDefaults {
                initial: 2,
                maximum: 2,
            }
        }

        async fn prepare(
            &self,
            options: EmbeddingPrepareOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<(), ModelError> {
            self.prepare_calls.fetch_add(1, Ordering::AcqRel);
            if options
                .signal
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(ModelError::cancelled("fixture preparation was cancelled"));
            }
            if self
                .prepare_failures
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(ModelError::storage_failure(
                    "injected model preparation failure",
                ));
            }
            Ok(())
        }

        async fn embed(
            &self,
            contents: &[Vec<Content>],
            _options: EmbeddingOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<EmbeddingResult, ModelError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            if self
                .transient_failures
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(ModelError::internal("injected transient embedding failure")
                    .transient(Some(Duration::ZERO)));
            }
            if self.fail_shared {
                return Err(ModelError::storage_failure(
                    "injected shared embedding failure",
                ));
            }
            if self.fail_embeddings {
                return Err(ModelError::internal("injected embedding failure"));
            }
            if self.rejected_text.is_some_and(|rejected| {
                contents.iter().flatten().any(
                    |content| matches!(content, Content::Text(text) if text.contains(rejected)),
                )
            }) {
                return Err(ModelError::invalid_argument(
                    "injected request-specific embedding failure",
                ));
            }
            let active = self.active.fetch_add(1, Ordering::AcqRel) + 1;
            self.maximum_active.fetch_max(active, Ordering::AcqRel);
            sleep(Duration::from_millis(10)).await;
            self.active.fetch_sub(1, Ordering::AcqRel);
            Ok(EmbeddingResult {
                vectors: contents.iter().map(|_| vec![1.0, 0.0]).collect(),
                truncated: Vec::new(),
            })
        }
    }

    #[async_trait]
    impl IndexEmbeddingRuntime for DrainingFailureModel {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
            EmbeddingConcurrencyDefaults {
                initial: 2,
                maximum: 2,
            }
        }

        async fn prepare(
            &self,
            _options: EmbeddingPrepareOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<(), ModelError> {
            Ok(())
        }

        async fn embed(
            &self,
            contents: &[Vec<Content>],
            _options: EmbeddingOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<EmbeddingResult, ModelError> {
            let call = self.calls.fetch_add(1, Ordering::AcqRel);
            self.active.fetch_add(1, Ordering::AcqRel);
            self.calls_changed.notify_waiters();
            self.wait_for_both_calls().await;

            if call == 0 {
                self.active.fetch_sub(1, Ordering::AcqRel);
                self.failure_emitted.store(true, Ordering::Release);
                self.failure_changed.notify_waiters();
                return Err(ModelError::storage_failure(
                    "injected terminal embedding failure",
                ));
            }

            // Intentionally ignore cancellation to model native work that has already
            // entered a blocking inference runtime and must be drained by its caller.
            self.wait_for_release().await;
            self.active.fetch_sub(1, Ordering::AcqRel);
            Ok(EmbeddingResult {
                vectors: contents.iter().map(|_| vec![1.0, 0.0]).collect(),
                truncated: Vec::new(),
            })
        }
    }

    fn prepared_fragment(text: &str, ordinal: u32) -> PreparedFragment {
        let content = Content::Text(text.to_owned());
        let entity_id =
            EntityId::new(FileId::new(91), &content, Range::Full).expect("fixture entity ID");
        PreparedFragment {
            model: "local/test".to_owned(),
            fragment_id: FragmentId::new(&entity_id, ordinal),
            entity_id,
            embedding_content: vec![content],
            fts_text: text.to_owned(),
        }
    }

    fn workspace(root: &Path) -> Workspace {
        Workspace {
            name: "fixture".to_owned(),
            root: root.to_path_buf(),
            scan: crate::domain::ScanRules::default(),
            index: crate::domain::IndexState::Enabled(IndexDescriptor::single(
                EmbeddingModelInfo {
                    model: crate::domain::model::ModelInfo {
                        provider: "local".to_owned(),
                        name: "test".to_owned(),
                        endpoint: None,
                    },
                    dimension: 2,
                    metric: Metric::Cosine,
                    max_batch_size: 32,
                    max_input_tokens: Some(64),
                    max_image_bytes: None,
                    backend: None,
                    dtype: None,
                },
            )),
            created_epoch_ms: 1,
            updated_epoch_ms: 1,
        }
    }

    #[tokio::test]
    async fn replacement_errors_abort_without_file_retry_or_checkpoint() {
        // Zero-byte files are skipped by scanning; whitespace reaches the no-fragment commit.
        for (source, embedding_calls) in [("indexable text", 1), (" \n", 0)] {
            let directory = tempdir().expect("workspace");
            std::fs::write(directory.path().join("file.txt"), source).expect("source");
            let workspace = workspace(directory.path());
            let scanner = RecordingScanner::new();
            let storage = MemoryStorage::default();
            let file_id = storage
                .resolve_file_ids(&[PathBuf::from("file.txt")])
                .expect("file identity")[0];
            storage
                .fail_replacements_once
                .lock()
                .expect("failure injection")
                .insert(file_id);
            let model = ConcurrentModel::new();

            let error = index_workspace(&IndexingContext {
                workspace_index: &workspace,
                storage: &storage,
                scanner: &scanner,
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
                is_build: true,
                expected_backend_identity: None,
            })
            .await
            .expect_err("a storage failure must abort indexing");

            assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
            assert!(error.to_string().contains("injected replacement failure"));
            assert_eq!(scanner.requests.lock().expect("scan requests").len(), 1);
            assert_eq!(
                model.prepare_calls.load(Ordering::Acquire),
                embedding_calls,
                "only a real embedding batch prepares the model"
            );
            assert_eq!(model.calls.load(Ordering::Acquire), embedding_calls);
            // These storage operations remain usable after the replacement fails,
            // so neither failed-file recovery nor finalization may hide the error.
            assert_eq!(storage.failed_markers.load(Ordering::Acquire), 0);
            assert_eq!(storage.finalized.load(Ordering::Acquire), 0);
            assert!(storage.list_files().expect("stored files").is_empty());
        }
    }

    #[tokio::test]
    async fn embedding_errors_remain_file_failures_after_retry() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let mut model = ConcurrentModel::new();
        model.fail_embeddings = true;

        let result = index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        })
        .await
        .expect("embedding errors allow the index to finish");

        assert_eq!(result.files_failed, 1);
        assert_eq!(storage.failed_markers.load(Ordering::Acquire), 2);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 1);
        let requests = scanner.requests.lock().expect("scan requests");
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].scope_paths,
            vec![directory.path().join("file.txt")]
        );
        let files = storage.list_files().expect("stored files");
        let FileIndexStatus::Failed { error } = &files[0].index_status else {
            panic!("embedding failure must remain attached to the file");
        };
        assert!(error.contains("injected embedding failure"));
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(model.calls.load(Ordering::Acquire), 4);
    }

    #[tokio::test]
    async fn preparation_failure_aborts_once_and_a_later_operation_can_retry() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        model.prepare_failures.store(1, Ordering::Release);
        let context = IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        };

        let error = index_workspace(&context)
            .await
            .expect_err("shared preparation failure must abort indexing");
        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
        assert!(
            error
                .to_string()
                .contains("injected model preparation failure")
        );
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(model.calls.load(Ordering::Acquire), 0);
        assert_eq!(scanner.requests.lock().expect("scan requests").len(), 1);
        assert_eq!(storage.failed_markers.load(Ordering::Acquire), 0);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 0);

        let result = index_workspace(&context)
            .await
            .expect("a later indexing operation retries preparation");
        assert_eq!(result.files_failed, 0);
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 2);
        assert_eq!(model.calls.load(Ordering::Acquire), 1);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn shared_embedding_failure_aborts_without_file_or_pass_fallback() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let mut model = ConcurrentModel::new();
        model.fail_shared = true;

        let error = index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        })
        .await
        .expect_err("shared embedding failure must abort indexing");

        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
        assert!(
            error
                .to_string()
                .contains("injected shared embedding failure")
        );
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(model.calls.load(Ordering::Acquire), 1);
        assert_eq!(scanner.requests.lock().expect("scan requests").len(), 1);
        assert_eq!(storage.failed_markers.load(Ordering::Acquire), 0);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn fail_fast_drains_other_index_batches_before_returning() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("first.txt"), "first text").expect("first source");
        std::fs::write(directory.path().join("second.txt"), "second text").expect("second source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = DrainingFailureModel::new();
        let context = IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: Some(2),
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        };
        let operation = index_workspace(&context);
        tokio::pin!(operation);

        loop {
            let failure = model.failure_changed.notified();
            if model.failure_emitted.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                result = operation.as_mut() => {
                    panic!(
                        "indexing returned before the other embedding batch settled: result={result:?}, active={}",
                        model.active.load(Ordering::Acquire)
                    );
                }
                () = failure => {}
            }
        }

        assert_eq!(model.calls.load(Ordering::Acquire), 2);
        assert_eq!(model.active.load(Ordering::Acquire), 1);
        assert!(operation.as_mut().now_or_never().is_none());

        model.release();
        let error = operation
            .await
            .expect_err("the original terminal failure must be returned");
        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
        assert_eq!(model.active.load(Ordering::Acquire), 0);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn fail_fast_drains_other_fragment_batches_before_returning() {
        let model = DrainingFailureModel::new();
        let scheduler = EmbeddingScheduler::new(
            resolve_embedding_policy(Some(2), model.concurrency_defaults())
                .expect("concurrency policy"),
        );
        let fragments = vec![
            prepared_fragment("first fragment", 0),
            prepared_fragment("second fragment", 1),
        ];
        let operation = embed_file(&fragments, &model, &scheduler, None, None, true);
        tokio::pin!(operation);

        loop {
            let failure = model.failure_changed.notified();
            if model.failure_emitted.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                result = operation.as_mut() => {
                    let _ = result;
                    panic!("file embedding returned before the other fragment batch settled");
                }
                () = failure => {}
            }
        }

        assert_eq!(model.calls.load(Ordering::Acquire), 2);
        assert_eq!(model.active.load(Ordering::Acquire), 1);
        assert!(operation.as_mut().now_or_never().is_none());

        model.release();
        let error = operation
            .await
            .expect_err("the original terminal failure must be returned");
        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
        assert_eq!(model.active.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn exhausted_transient_failure_aborts_after_one_bounded_retry_budget() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        model
            .transient_failures
            .store(EMBEDDING_TRANSIENT_MAX_RETRIES + 1, Ordering::Release);

        index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        })
        .await
        .expect_err("exhausted transient failures must abort indexing");

        assert_eq!(
            model.calls.load(Ordering::Acquire),
            EMBEDDING_TRANSIENT_MAX_RETRIES + 1
        );
        assert_eq!(scanner.requests.lock().expect("scan requests").len(), 1);
        assert_eq!(storage.failed_markers.load(Ordering::Acquire), 0);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn request_specific_failure_keeps_targeted_file_fallback() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("good.txt"), "good content").expect("good source");
        std::fs::write(directory.path().join("bad.txt"), "bad content").expect("bad source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let mut model = ConcurrentModel::new();
        model.info.max_batch_size = 32;
        model.rejected_text = Some("bad");

        let result = index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        })
        .await
        .expect("request-specific failures remain file failures");

        assert_eq!(result.files_failed, 1);
        assert_eq!(result.entities_created, 1);
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(model.calls.load(Ordering::Acquire), 5);
        let files = storage.list_files().expect("stored files");
        assert_eq!(files.len(), 2);
        assert_eq!(
            files
                .iter()
                .filter(|file| file.index_status.is_indexed())
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn pre_cancelled_index_does_not_prepare_the_model() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let signal = CancellationToken::new();
        signal.cancel();

        let error = index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: Some(signal),
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        })
        .await
        .expect_err("pre-cancelled indexing must stop before preparation");

        assert_eq!(error.code(), EngineError::CANCELLED);
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 0);
        assert_eq!(model.calls.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn unsupported_model_schemas_fail_before_embedding_or_storage_writes() {
        use std::collections::BTreeMap;
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("note.txt"), "text").expect("source");
        let first = ConcurrentModel::new();
        let mut second = ConcurrentModel::new();
        second.info.model.name = "image".into();
        second.info.max_image_bytes = Some(1024);
        let storage = MemoryStorage::default();
        let scanner = NativeScanner::default();
        for multiple in [true, false] {
            let mut workspace = workspace(directory.path());
            workspace.index = crate::domain::IndexState::Enabled(IndexDescriptor {
                fts: crate::domain::FTS_CONFIG,
                embeddings: if multiple {
                    vec![first.info.clone(), second.info.clone()]
                } else {
                    vec![second.info.clone()]
                },
                routes: if multiple {
                    BTreeMap::from([
                        (ContentKind::Text, first.info.model.reference()),
                        (ContentKind::Image, second.info.model.reference()),
                    ])
                } else {
                    BTreeMap::from([(ContentKind::Image, second.info.model.reference())])
                },
            });
            let models: Vec<&dyn IndexEmbeddingRuntime> = if multiple {
                vec![&first, &second]
            } else {
                vec![&second]
            };
            let context = IndexingContext {
                workspace_index: &workspace,
                storage: &storage,
                scanner: &scanner,
                embedding_models: &models,
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
                is_build: true,
                expected_backend_identity: None,
            };
            index_workspace(&context)
                .await
                .expect_err("unsupported model schema");
            assert_eq!(first.calls.load(Ordering::Acquire), 0);
            assert_eq!(second.calls.load(Ordering::Acquire), 0);
            assert!(storage.entries.lock().expect("entries").is_empty());
            assert!(storage.list_files().expect("files").is_empty());
        }
    }

    #[tokio::test]
    async fn unchanged_files_skip_allocation_and_updates_reuse_record_ids() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("file.txt");
        std::fs::write(&path, "alpha").expect("source");
        let workspace = workspace(directory.path());
        let scanner = UnknownModifiedScanner(NativeScanner::default());
        let storage = MemoryStorage::default();
        let status = get_workspace_index_status(&workspace, &storage, &scanner, None)
            .await
            .expect("status");
        assert_eq!(status.files_added, 1);
        assert!(storage.identities.lock().expect("catalog").is_empty());
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        };
        index_workspace(&context).await.expect("initial index");
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        let id = storage.list_files().expect("files")[0].id;
        assert_eq!(storage.resolved_paths.lock().expect("calls").len(), 1);
        index_workspace(&context).await.expect("unchanged index");
        assert_eq!(
            model.prepare_calls.load(Ordering::Acquire),
            1,
            "an unchanged operation must not prepare the model"
        );
        assert_eq!(storage.resolved_paths.lock().expect("calls").len(), 1);

        assert_eq!(
            storage
                .identities
                .lock()
                .expect("catalog")
                .get(Path::new("file.txt")),
            Some(&id)
        );
        std::fs::write(&path, "changed content").expect("update");
        std::fs::write(directory.path().join("new.txt"), "new source").expect("new source");
        let status = get_workspace_index_status(&workspace, &storage, &scanner, None)
            .await
            .expect("updated status");
        assert_eq!(status.files_added, 1);
        assert_eq!(status.files_modified, 1);
        assert_eq!(status.files_deleted, 0);
        assert_eq!(storage.identities.lock().expect("catalog").len(), 1);
        let result = index_workspace(&context).await.expect("incremental index");
        assert_eq!(result.files_added, 1);
        assert_eq!(result.files_modified, 1);
        let files = storage.list_files().expect("files");
        assert_eq!(
            files
                .iter()
                .find(|file| file.relative_path.as_path() == Path::new("file.txt"))
                .expect("original file")
                .id,
            id
        );
        assert_ne!(files[0].id, files[1].id);
        assert_eq!(
            *storage.resolved_paths.lock().expect("calls"),
            [
                vec![PathBuf::from("file.txt")],
                vec![PathBuf::from("new.txt")],
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn classification_keeps_distinct_non_unicode_paths_and_existing_ids() {
        use std::os::unix::ffi::OsStrExt;
        let directory = tempdir().expect("temporary directory");
        let paths = [b"source-\xff.txt".as_slice(), b"source-\xfe.txt".as_slice()]
            .map(|bytes| PathBuf::from(std::ffi::OsStr::from_bytes(bytes)));
        assert_eq!(paths[0].to_string_lossy(), paths[1].to_string_lossy());
        let discovered = paths
            .iter()
            .map(|path| DiscoveredFile {
                root: directory.path().to_path_buf(),
                relative_path: path.clone(),
                size_bytes: 4,
                modified_epoch_ms: None,
                source_fingerprint: String::new(),
            })
            .collect::<Vec<_>>();
        let workspace = workspace(directory.path());
        let control = TaskControl::default();
        let (first, _) = classify_files(&workspace, discovered.clone(), &[], &control)
            .await
            .expect("classify");
        assert!(first.iter().all(|scan| scan.id.is_none()));
        assert_ne!(first[0].relative_path, first[1].relative_path);
        assert!(first[0].to_record().is_err());
        let initial = compute_diff(first, &[]);
        assert_eq!(initial.added, 2);
        assert!(initial.deleted.is_empty());
        let stored = initial
            .candidates
            .into_iter()
            .enumerate()
            .map(|(index, candidate)| {
                let mut scan = candidate.scanned;
                scan.id = Some(FileId::new(u32::try_from(index + 1).expect("fixture ID")));
                scan.to_record().expect("registered source")
            })
            .collect::<Vec<_>>();
        let (second, _) = classify_files(&workspace, discovered, &stored, &control)
            .await
            .expect("reclassify");
        for (scan, stored) in second.iter().zip(&stored) {
            assert_eq!(scan.id, Some(stored.id));
            assert_eq!(scan.relative_path, stored.relative_path);
        }
        let diff = compute_diff(second, &stored);
        assert_eq!(diff.pending, 2);
        assert_eq!(diff.added, 0);
        assert!(diff.deleted.is_empty());
    }

    #[tokio::test]
    async fn unknown_mtime_uses_content_hash_and_reports_indexed_snapshot_bytes() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("file.txt");
        std::fs::write(&path, "alpha").expect("source");
        let workspace = workspace(directory.path());
        let scanner = UnknownModifiedScanner(NativeScanner::default());
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        };
        index_workspace(&context).await.expect("initial index");
        let calls = model.calls.load(Ordering::Acquire);
        let unchanged = index_workspace(&context).await.expect("same bytes");
        assert_eq!(unchanged.files_unchanged, 1);
        assert_eq!(model.calls.load(Ordering::Acquire), calls);

        std::fs::write(&path, "bravo").expect("same size, different bytes");
        let status = get_workspace_index_status(&workspace, &storage, &scanner, None)
            .await
            .expect("status");
        assert_eq!(status.files_modified, 1);
        assert_eq!(status.indexed_size_bytes, 5);
        let changed = index_workspace(&context).await.expect("changed bytes");
        assert_eq!(changed.files_modified, 1);
        assert!(model.calls.load(Ordering::Acquire) > calls);
        let files = storage.list_files().expect("stored files");
        assert_eq!(files[0].snapshot.modified_epoch_ms, None);
        assert_eq!(files[0].snapshot.size_bytes, 5);
        assert_eq!(files[0].snapshot.content_hash, Some(sha256_hex(b"bravo")));
        assert!(files[0].index_status.is_indexed());

        storage
            .mark_file_failed(&files[0], "test failure")
            .expect("failed state");
        let status = get_workspace_index_status(&workspace, &storage, &scanner, None)
            .await
            .expect("failed status");
        assert_eq!(status.files_failed, 1);
        assert_eq!(status.indexed_size_bytes, 0);
        assert_eq!(status.entities_indexed, 0);
    }

    /// A touched file with identical content is hashed once by
    /// the index pass, its fresh mtime is written back onto the stored
    /// record, and the second pass performs no read at all.
    #[tokio::test]
    async fn a_touched_file_with_identical_content_is_hashed_once() {
        let directory = tempdir().expect("temporary directory");
        std::fs::write(directory.path().join("file.txt"), "alpha").expect("source");
        let workspace = workspace(directory.path());
        let scanner = TouchingScanner(
            NativeScanner::default(),
            AtomicU64::new(1_000),
            AtomicUsize::new(0),
        );
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        };
        index_workspace(&context).await.expect("initial index");
        // Touch: same bytes, fresh mtime — the pass must hash once, write the
        // mtime back, and count the file unchanged.
        scanner.1.store(2_000, Ordering::Release);
        let touched = index_workspace(&context).await.expect("touched index");
        assert_eq!(touched.files_unchanged, 1);
        assert_eq!(touched.files_modified, 0);
        assert_eq!(
            storage.list_files().expect("files")[0]
                .snapshot
                .modified_epoch_ms,
            Some(2_000),
            "#177: the fresh mtime must be written back"
        );
        // The stat pre-filter absorbs the file: the next pass reads nothing.
        let reads = scanner.2.load(Ordering::Acquire);
        let again = index_workspace(&context).await.expect("second index");
        assert_eq!(again.files_unchanged, 1);
        assert_eq!(
            scanner.2.load(Ordering::Acquire),
            reads,
            "no read after the mtime write-back"
        );
    }

    /// The delta probe hashes a touched-but-unchanged file
    /// once, reports it unchanged without seeding a job, and writes the
    /// fresh mtime back to the stored record.
    #[tokio::test]
    async fn a_touched_file_seeds_no_job_and_writes_back_its_mtime() {
        let directory = tempdir().expect("temporary directory");
        std::fs::write(directory.path().join("file.txt"), "alpha").expect("source");
        let workspace = workspace(directory.path());
        let scanner = TouchingScanner(
            NativeScanner::default(),
            AtomicU64::new(1_000),
            AtomicUsize::new(0),
        );
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        };
        index_workspace(&context).await.expect("initial index");
        scanner.1.store(2_000, Ordering::Release);
        let delta = workspace_index_delta(&workspace, &storage, &scanner, None, true)
            .await
            .expect("delta");
        assert_eq!(delta.stats.files_modified, 0);
        assert_eq!(delta.stats.files_unchanged, 1);
        assert!(
            delta.changes.is_empty(),
            "an mtime-only touch must not seed a job"
        );
        assert_eq!(
            storage.list_files().expect("files")[0]
                .snapshot
                .modified_epoch_ms,
            Some(2_000),
            "#177: the delta probe must persist the fresh mtime"
        );
    }

    /// A refresh failure on a writable store fails the index
    /// pass — the error propagates like any storage failure, so the job's
    /// retry re-runs the write-back.
    #[tokio::test]
    async fn a_failed_mtime_write_back_fails_the_index_pass() {
        let directory = tempdir().expect("temporary directory");
        std::fs::write(directory.path().join("file.txt"), "alpha").expect("source");
        let workspace = workspace(directory.path());
        let scanner = TouchingScanner(
            NativeScanner::default(),
            AtomicU64::new(1_000),
            AtomicUsize::new(0),
        );
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        };
        index_workspace(&context).await.expect("initial index");
        scanner.1.store(2_000, Ordering::Release);
        let id = storage.list_files().expect("files")[0].id;
        storage
            .fail_refreshes_once
            .lock()
            .expect("failure injection")
            .insert(id);
        let error = index_workspace(&context)
            .await
            .expect_err("the write-back failure must fail the pass");
        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
    }

    /// A failed mtime write-back settles active embedding work before the
    /// index pass returns — the same drain the embedding-error paths
    /// perform. Without it the dropped future releases its operation permit
    /// while the submitted compute keeps running, so a retry could overlap.
    #[tokio::test]
    async fn a_failed_mtime_refresh_drains_active_embedding_work_before_returning() {
        let directory = tempdir().expect("temporary directory");
        std::fs::write(directory.path().join("first.txt"), "first text").expect("first source");
        std::fs::write(directory.path().join("second.txt"), "second text").expect("second source");
        let workspace = workspace(directory.path());
        let scanner = TouchingScanner(
            NativeScanner::default(),
            AtomicU64::new(1_000),
            AtomicUsize::new(0),
        );
        let storage = MemoryStorage::default();
        let model = HangingModel::new();
        let context = IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: Some(2),
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        };
        index_workspace(&context).await.expect("initial index");
        // A real edit on first.txt keeps its embedding active; the touch on
        // second.txt is content-identical and its write-back fails.
        std::fs::write(directory.path().join("first.txt"), "changed text").expect("edit first");
        scanner.1.store(2_000, Ordering::Release);
        model.hang.store(true, Ordering::Release);
        let second_id = storage
            .list_files()
            .expect("files")
            .iter()
            .find(|file| file.relative_path.as_path() == Path::new("second.txt"))
            .expect("second record")
            .id;
        storage
            .fail_refreshes_once
            .lock()
            .expect("failure injection")
            .insert(second_id);
        let operation = index_workspace(&context);
        tokio::pin!(operation);

        loop {
            let called = model.calls_changed.notified();
            if model.calls.load(Ordering::Acquire) >= 3 {
                break;
            }
            tokio::select! {
                result = operation.as_mut() => {
                    panic!(
                        "indexing returned before the active embedding settled: result={result:?}, active={}",
                        model.active.load(Ordering::Acquire)
                    );
                }
                () = called => {}
            }
        }
        assert_eq!(model.active.load(Ordering::Acquire), 1);
        assert!(operation.as_mut().now_or_never().is_none());

        model.release();
        let error = operation
            .await
            .expect_err("the refresh failure must surface after the drain");
        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
        assert_eq!(model.active.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn indexes_incrementally_reuses_unchanged_files_and_honors_concurrency() {
        let directory = tempdir().expect("temporary directory");
        for index in 0..4 {
            std::fs::write(
                directory.path().join(format!("file-{index}.txt")),
                format!("content {index}"),
            )
            .expect("fixture file");
        }
        let workspace = workspace(directory.path());
        let scanner = NativeScanner::default();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let progress = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&progress);
        let reporter = IndexProgressReporter::new(move |value| {
            captured
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(value);
        });
        let context = IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: Some(2),
            on_progress: Some(reporter),
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        };

        let first = index_workspace(&context).await.expect("initial index");
        assert_eq!(first.files_added, 4);
        assert_eq!(first.entities_created, 4);
        assert_eq!(storage.list_files().expect("stored files").len(), 4);
        assert_eq!(model.maximum_active.load(Ordering::Acquire), 2);
        assert!(
            progress
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|item| item.phase == IndexProgressPhase::Done)
        );

        let calls = model.calls.load(Ordering::Acquire);
        let prepare_calls = model.prepare_calls.load(Ordering::Acquire);
        let second = index_workspace(&context).await.expect("unchanged index");
        assert_eq!(second.files_unchanged, 4);
        assert_eq!(second.entities_created, 0);
        assert_eq!(model.calls.load(Ordering::Acquire), calls);
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), prepare_calls);

        std::fs::write(directory.path().join("file-0.txt"), "changed and longer")
            .expect("modified file");
        let third = index_workspace(&context).await.expect("modified index");
        assert_eq!(third.files_modified, 1);
        assert_eq!(third.files_unchanged, 3);

        std::fs::remove_file(directory.path().join("file-3.txt")).expect("deleted file");
        let fourth = index_workspace(&context).await.expect("deleted index");
        assert_eq!(fourth.files_deleted, 1);
        assert_eq!(storage.list_files().expect("stored files").len(), 3);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 4);
    }

    #[tokio::test]
    async fn changed_paths_limit_diff_and_storage_mutation_scope() {
        let directory = tempdir().expect("temporary directory");
        let first_path = directory.path().join("first.txt");
        let second_path = directory.path().join("second.txt");
        std::fs::write(&first_path, "first").expect("first fixture");
        std::fs::write(&second_path, "second").expect("second fixture");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: Some(2),
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        })
        .await
        .expect("initial index");

        std::fs::write(&first_path, "first changed").expect("first modified");
        std::fs::write(&second_path, "second changed").expect("second modified");
        let changes = [WorkspaceChange::Upsert(first_path.clone())];
        let result = index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: Some(2),
            on_progress: None,
            signal: None,
            changes: &changes,
            is_build: true,
            expected_backend_identity: None,
        })
        .await
        .expect("narrow index");

        let requests = scanner
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(requests[0].scope_paths.is_empty());
        assert_eq!(
            requests[1].scope_paths.as_slice(),
            std::slice::from_ref(&first_path)
        );
        assert_eq!(result.files_scanned, 1);
        assert_eq!(result.files_modified, 1);
        let stored = storage.list_files().expect("stored files");
        let untouched = stored
            .iter()
            .find(|file| file.relative_path.as_path() == Path::new("second.txt"))
            .expect("second stored file");
        let changed_hash = sha256_hex(b"second changed");
        assert_ne!(
            untouched.snapshot.content_hash.as_deref(),
            Some(changed_hash.as_str())
        );
    }

    #[tokio::test]
    async fn scoped_index_repairs_unfinished_files_and_completes_deletions() {
        let directory = tempdir().expect("temporary directory");
        let root = directory.path();
        for name in [
            "requested",
            "repair",
            "missing",
            "excluded",
            "deleting",
            "failed",
        ] {
            std::fs::write(root.join(format!("{name}.txt")), name).expect("fixture file");
        }
        let mut workspace = workspace(root);
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        })
        .await
        .expect("initial index");

        let repair_id = {
            let mut files = storage.files.lock().expect("stored files");
            for file in files.iter_mut() {
                file.index_status = match file
                    .relative_path
                    .as_path()
                    .file_stem()
                    .and_then(|name| name.to_str())
                {
                    Some("repair" | "missing" | "excluded") => FileIndexStatus::NotIndexed,
                    Some("deleting") => FileIndexStatus::Deleting,
                    Some("failed") => FileIndexStatus::Failed {
                        error: "previous failure".to_owned(),
                    },
                    _ => file.index_status.clone(),
                };
            }
            files
                .iter()
                .find(|file| file.relative_path.as_path() == Path::new("repair.txt"))
                .expect("repair file")
                .id
        };
        std::fs::remove_file(root.join("missing.txt")).expect("remove source");
        std::fs::write(root.join("requested.txt"), "requested changed").expect("change source");
        workspace.scan.globs.push("!excluded.txt".into());
        let changes = [WorkspaceChange::Upsert(PathBuf::from("requested.txt"))];
        let result = index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &changes,
            is_build: true,
            expected_backend_identity: None,
        })
        .await
        .expect("repair during scoped update");
        assert_eq!(result.files_deleted, 3);
        assert_eq!(result.files_pending, 1);
        assert_eq!(result.files_failed, 0);
        assert_eq!(result.files_modified, 1);
        let files = storage.list_files().expect("stored files");
        assert_eq!(files.len(), 3);
        let repaired = files
            .iter()
            .find(|file| file.id == repair_id)
            .expect("identity retained");
        assert!(repaired.index_status.is_indexed());
        assert!(
            files
                .iter()
                .any(|file| matches!(file.index_status, FileIndexStatus::Failed { .. }))
        );
        assert!(
            root.join("deleting.txt").exists(),
            "delete intent must win over source existence"
        );
        let requests = scanner.requests.lock().expect("scan requests");
        assert_eq!(requests.len(), 2);
        let scope = &requests[1].scope_paths;
        assert!(scope.contains(&root.join("repair.txt")));
        assert!(!scope.contains(&root.join("failed.txt")));
    }

    #[test]
    fn changed_paths_share_the_workspace_base_and_reject_outside_paths() {
        let directory = tempdir().expect("temporary directory");
        let root = directory.path().join("workspace");
        let absolute = root.join("nested/source.rs");
        let scope = ChangeScope::from_changes(
            &root,
            &[
                WorkspaceChange::Upsert(PathBuf::from("nested/source.rs")),
                WorkspaceChange::Upsert(absolute.clone()),
            ],
        )
        .expect("workspace-relative change scope");
        assert_eq!(scope.scan_paths(), std::slice::from_ref(&absolute));
        assert!(scope.contains(&absolute));
        assert!(!scope.contains(&root.join("source.rs")));

        for path in [
            PathBuf::from("../outside.rs"),
            directory.path().join("outside.rs"),
            root.join("../outside.rs"),
        ] {
            assert!(ChangeScope::from_changes(&root, &[WorkspaceChange::Upsert(path)]).is_err());
        }
    }

    #[tokio::test]
    async fn indexes_catalog_sources_readable_text_and_shebang_scripts() {
        let directory = tempdir().expect("temporary directory");
        std::fs::write(directory.path().join("readable"), "ordinary text 中文 😀").expect("text");
        std::fs::write(directory.path().join("known.txt"), "ordinary text 中文 😀")
            .expect("catalog text");
        std::fs::write(directory.path().join("script"), "#!/bin/sh\necho hello\n")
            .expect("shebang script");
        let mut utf16 = vec![0xff, 0xfe];
        utf16.extend("UTF-16 文本 😀".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(directory.path().join("encoded"), utf16).expect("UTF-16");
        std::fs::write(
            directory.path().join("database"),
            b"SQLite format 3\0payload",
        )
        .expect("database");
        std::fs::write(directory.path().join("unrecognized"), [0, 1, 2, 3]).expect("binary");
        std::fs::write(
            directory.path().join("document.pdf"),
            b"%PDF-1.7\nASCII-only syntax",
        )
        .expect("PDF");
        let workspace = workspace(directory.path());
        let scanner = NativeScanner::default();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let result = index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            embedding_concurrency: Some(1),
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: true,
            expected_backend_identity: None,
        })
        .await
        .expect("index supported sources");
        assert_eq!(result.files_added, 4);
        let files = storage.list_files().expect("files");
        assert_eq!(files.len(), 4);
        assert!(files.iter().all(|file| file.index_status.is_indexed()));
        assert_eq!(
            files
                .iter()
                .map(|file| file.relative_path.to_path_buf())
                .collect::<HashSet<_>>(),
            ["readable", "known.txt", "script", "encoded"]
                .into_iter()
                .map(PathBuf::from)
                .collect()
        );
        assert_eq!(storage.identities.lock().expect("catalog").len(), 4);
        assert_eq!(result.skipped.len(), 3);
        assert_eq!(
            result
                .skipped
                .iter()
                .map(|file| file.path.clone())
                .collect::<HashSet<_>>(),
            ["database", "unrecognized", "document.pdf"]
                .into_iter()
                .map(|name| directory.path().join(name))
                .collect()
        );
    }

    /// A stored not-indexed record the scan never sees (excluded by scan
    /// rules, or deleted) lands in the delta's deleted set — the mapping
    /// half of the seeded-Delete convergence. The seeded-job
    /// integration half is deferred with receipt in
    /// docs/resolutions/171-coldstart-dirty-seed.md.
    #[test]
    fn pending_stored_records_missing_from_the_scan_are_delta_deletes() {
        let stored = FileRecord {
            id: FileId::new(7),
            relative_path: SourcePath::new(PathBuf::from("excluded/secret.env"))
                .expect("valid source path"),
            snapshot: FileSnapshot {
                size_bytes: 32,
                modified_epoch_ms: Some(1),
                content_hash: Some("hash".to_owned()),
            },
            index_status: FileIndexStatus::NotIndexed,
        };
        let diff = compute_diff(Vec::new(), std::slice::from_ref(&stored));
        assert_eq!(diff.deleted.len(), 1);
        assert_eq!(
            diff.deleted[0].relative_path.to_path_buf(),
            PathBuf::from("excluded/secret.env")
        );
        assert_eq!(diff.pending, 0, "an unseen record is never a candidate");
    }

    #[tokio::test]
    async fn classification_errors_stay_with_files_and_missing_timestamps_are_not_cached() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("fixture");
        std::fs::write(&path, "#!/bin/sh\necho hello\n").expect("fixture");
        let workspace = workspace(directory.path());
        let discovered = DiscoveredFile {
            root: directory.path().to_path_buf(),
            relative_path: PathBuf::from("fixture"),
            size_bytes: 21,
            modified_epoch_ms: None,
            source_fingerprint: "metadata-v1:21:unknown".to_owned(),
        };
        let control = TaskControl::default();
        let (first, _) = classify_files(&workspace, vec![discovered.clone()], &[], &control)
            .await
            .expect("classify");
        let mut scan = first.into_iter().next().expect("scanned file");
        scan.id = Some(FileId::new(1));
        let mut stored = scan.to_record().expect("registered source");
        stored.snapshot.content_hash = Some("previous hash".to_owned());
        stored.index_status = FileIndexStatus::Indexed {
            indexed_epoch_ms: 1,
            entity_count: 1,
        };
        let (second, _) = classify_files(
            &workspace,
            vec![discovered.clone()],
            &[stored.clone()],
            &control,
        )
        .await
        .expect("reclassify");
        assert_eq!(
            second[0].formats.as_deref(),
            Some([FileFormat::Shell].as_slice())
        );
        assert_eq!(compute_diff(second, &[stored]).modified, 1);
        std::fs::remove_file(path).expect("remove source during scan");
        let (missing, _) = classify_files(&workspace, vec![discovered], &[], &control)
            .await
            .expect("per-file failure");
        assert_eq!(missing.len(), 1);
        assert_eq!(
            missing[0].detection_error.as_ref().expect("error").code(),
            EngineError::NOT_FOUND
        );
        control.cancellation.cancel();
        assert!(
            classify_files(&workspace, Vec::new(), &[], &control)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn unchanged_files_skip_detection_but_pending_files_are_reclassified() {
        let directory = tempdir().expect("temporary directory");
        let workspace = workspace(directory.path());
        let discovered = DiscoveredFile {
            root: directory.path().to_path_buf(),
            relative_path: PathBuf::from("no-extension"),
            size_bytes: 4,
            modified_epoch_ms: Some(1),
            source_fingerprint: String::new(),
        };
        let mut stored = FileRecord {
            id: FileId::new(1),
            relative_path: SourcePath::new("no-extension").expect("path"),
            snapshot: FileSnapshot {
                size_bytes: 4,
                modified_epoch_ms: Some(1),
                content_hash: Some("existing hash".to_owned()),
            },
            index_status: FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 1,
            },
        };
        let control = TaskControl::default();
        // No source exists: a format probe would fail. Discovery and the saved
        // snapshot are sufficient to retain a successful unchanged index.
        let (scanned, skipped) = classify_files(
            &workspace,
            vec![discovered.clone()],
            std::slice::from_ref(&stored),
            &control,
        )
        .await
        .expect("unchanged classification");
        assert!(skipped.is_empty());
        assert!(scanned[0].detection_error.is_none());
        assert_eq!(
            compute_diff(scanned, std::slice::from_ref(&stored)).unchanged,
            1
        );

        for status in [
            FileIndexStatus::NotIndexed,
            FileIndexStatus::Failed {
                error: "previous failure".to_owned(),
            },
        ] {
            stored.index_status = status;
            let (pending, _) = classify_files(
                &workspace,
                vec![discovered.clone()],
                std::slice::from_ref(&stored),
                &control,
            )
            .await
            .expect("pending classification");
            assert_eq!(
                pending[0]
                    .detection_error
                    .as_ref()
                    .expect("source must be read")
                    .code(),
                EngineError::NOT_FOUND
            );
            assert_eq!(
                compute_diff(pending, std::slice::from_ref(&stored)).pending,
                1
            );
        }
    }

    #[tokio::test]
    async fn restoring_default_size_limits_rechecks_unchanged_files() {
        let directory = tempdir().expect("temporary directory");
        std::fs::write(directory.path().join("large.rs"), "fn main() {}\n")
            .expect("source for format validation");
        let mut workspace = workspace(directory.path());
        workspace.scan.max_file_size_bytes = Some(3 * MIN_DEFAULT_FILE_SIZE_BYTES);
        let discovered = DiscoveredFile {
            root: directory.path().to_path_buf(),
            relative_path: PathBuf::from("large.rs"),
            size_bytes: 2 * MIN_DEFAULT_FILE_SIZE_BYTES,
            modified_epoch_ms: Some(1),
            source_fingerprint: String::new(),
        };
        let stored = FileRecord {
            id: FileId::new(1),
            relative_path: SourcePath::new("large.rs").expect("path"),
            snapshot: FileSnapshot {
                size_bytes: discovered.size_bytes,
                modified_epoch_ms: discovered.modified_epoch_ms,
                content_hash: Some("existing hash".to_owned()),
            },
            index_status: FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 1,
            },
        };
        let control = TaskControl::default();
        let (scanned, _) = classify_files(
            &workspace,
            vec![discovered.clone()],
            std::slice::from_ref(&stored),
            &control,
        )
        .await
        .expect("explicit limit");
        assert_eq!(
            compute_diff(scanned, std::slice::from_ref(&stored)).unchanged,
            1
        );

        workspace.scan.max_file_size_bytes = None;
        let (scanned, skipped) = classify_files(
            &workspace,
            vec![discovered],
            std::slice::from_ref(&stored),
            &control,
        )
        .await
        .expect("default limit");
        assert!(scanned.is_empty());
        assert_eq!(skipped[0].reason, SkippedFileReason::TooLarge);
        assert_eq!(skipped[0].limit_bytes, Some(MIN_DEFAULT_FILE_SIZE_BYTES));
        assert_eq!(
            compute_diff(scanned, std::slice::from_ref(&stored)).deleted,
            [stored]
        );
    }

    #[tokio::test]
    async fn large_unchanged_extensionless_text_is_retained_after_classification() {
        let directory = tempdir().expect("temporary directory");
        let workspace = workspace(directory.path());
        let size = MIN_DEFAULT_FILE_SIZE_BYTES + 1;
        std::fs::write(
            directory.path().join("notes"),
            vec![b'x'; usize::try_from(size).expect("test size")],
        )
        .expect("extensionless text");
        let discovered = DiscoveredFile {
            root: directory.path().to_path_buf(),
            relative_path: PathBuf::from("notes"),
            size_bytes: size,
            modified_epoch_ms: Some(1),
            source_fingerprint: String::new(),
        };
        let stored = FileRecord {
            id: FileId::new(1),
            relative_path: SourcePath::new("notes").expect("path"),
            snapshot: FileSnapshot {
                size_bytes: size,
                modified_epoch_ms: Some(1),
                content_hash: Some("existing hash".to_owned()),
            },
            index_status: FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 1,
            },
        };
        let (scanned, skipped) = classify_files(
            &workspace,
            vec![discovered],
            std::slice::from_ref(&stored),
            &TaskControl::default(),
        )
        .await
        .expect("text classification");
        assert_eq!(scanned.len(), 1);
        assert!(skipped.is_empty());
        assert_eq!(
            scanned[0].formats.as_deref(),
            Some([FileFormat::Text].as_slice())
        );
        let diff = compute_diff(scanned, &[stored]);
        assert_eq!(diff.unchanged, 1);
        assert!(diff.deleted.is_empty());
    }

    #[test]
    fn keeps_host_errors_outside_the_engine_api_boundary() {
        let origin_line = line!() + 1;
        let error = map_host_error(HostError::cancelled("native host operation was cancelled"));
        assert_eq!(error.code(), EngineError::CANCELLED);
        assert!(
            error
                .origin()
                .file
                .ends_with("src/pipelines/indexing/pipeline.rs")
        );
        assert_eq!(error.origin().line, origin_line);
        let invalid = map_host_error(HostError::invalid_argument("bad root"));
        assert_eq!(invalid.code(), EngineError::INVALID_ARGUMENT);
    }

    /// A runtime that reports a live backend identity which flips after a
    /// controlled number of embeds, for exercising the identity checks. It
    /// also records the last-seen `allow_provider_fallback` so tests can
    /// assert the run mode the pipeline handed to the embedding path.
    struct FlippingIdentityModel {
        info: EmbeddingModelInfo,
        embeds: std::sync::Arc<std::sync::atomic::AtomicU32>,
        fallback_after: std::sync::Arc<std::sync::atomic::AtomicU32>,
        observed_allow_fallback: AtomicBool,
    }

    impl FlippingIdentityModel {
        fn new(
            embeds: std::sync::Arc<std::sync::atomic::AtomicU32>,
            fallback_after: std::sync::Arc<std::sync::atomic::AtomicU32>,
        ) -> Self {
            Self {
                info: EmbeddingModelInfo {
                    model: crate::domain::model::ModelInfo {
                        provider: "local".to_owned(),
                        name: "test".to_owned(),
                        endpoint: None,
                    },
                    dimension: 2,
                    metric: Metric::Cosine,
                    max_batch_size: 1,
                    max_input_tokens: Some(64),
                    max_image_bytes: None,
                    backend: Some("stub-gpu".to_owned()),
                    dtype: Some("q8".to_owned()),
                },
                embeds,
                fallback_after,
                observed_allow_fallback: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl IndexEmbeddingRuntime for FlippingIdentityModel {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        fn backend_identity(&self) -> Option<crate::domain::model::BackendIdentity> {
            let fallen_back =
                self.embeds.load(Ordering::Acquire) > self.fallback_after.load(Ordering::Acquire);
            Some(crate::domain::model::BackendIdentity {
                backend: if fallen_back {
                    "stub-cpu".to_owned()
                } else {
                    "stub-gpu".to_owned()
                },
                dtype: "q8".to_owned(),
            })
        }

        fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
            EmbeddingConcurrencyDefaults {
                initial: 2,
                maximum: 2,
            }
        }

        async fn prepare(
            &self,
            _options: EmbeddingPrepareOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<(), ModelError> {
            Ok(())
        }

        async fn embed(
            &self,
            contents: &[Vec<Content>],
            options: EmbeddingOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<EmbeddingResult, ModelError> {
            self.embeds.fetch_add(1, Ordering::AcqRel);
            self.observed_allow_fallback
                .store(options.allow_provider_fallback, Ordering::Release);
            Ok(EmbeddingResult {
                vectors: contents
                    .iter()
                    .map(|_| vec![0.25; self.info.dimension])
                    .collect(),
                truncated: Vec::new(),
            })
        }
    }

    /// The production-unreachable combination — an incremental run whose
    /// generation recorded no identity — must keep the incremental flip
    /// wording: the run mode, not the absent expected identity, selects the
    /// guidance. Reached only by construction today (the service refuses
    /// identity-less incremental generations before the pipeline), so this
    /// locks the semantics in should a future backend make it reachable.
    #[tokio::test]
    async fn an_incremental_run_without_recorded_identity_keeps_incremental_flip_wording() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("one.txt"), "indexable text").expect("source");
        std::fs::write(directory.path().join("two.txt"), "more indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let embeds = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        // The identity flips after the first embed, so the first batch's
        // check accepts the starting identity and the second batch's flips.
        let fallback_after = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(1));
        let model = FlippingIdentityModel::new(
            std::sync::Arc::clone(&embeds),
            std::sync::Arc::clone(&fallback_after),
        );

        let error = index_workspace(&IndexingContext {
            workspace_index: &workspace,
            storage: &storage,
            scanner: &scanner,
            embedding_models: &[&model],
            // Serialize the batches so the flip lands between identity checks.
            embedding_concurrency: Some(1),
            on_progress: None,
            signal: None,
            changes: &[],
            is_build: false,
            expected_backend_identity: None,
        })
        .await
        .expect_err("a mid-run flip on an incremental run must refuse");
        assert_eq!(error.code(), EngineError::INDEX_BACKEND_MISMATCH);
        assert!(
            error.message().contains("the storage opened with")
                && error.message().contains("rebuild the index with"),
            "incremental runs keep the rebuild guidance: {}",
            error.message()
        );
        assert!(
            !error.message().contains("changed during the build"),
            "an incremental run never stages a build: {}",
            error.message()
        );
        // The run mode also governs the embedding path: an identity-less
        // incremental run must not allow provider fallback, which would let
        // fallback-runtime vectors append to a live generation.
        assert!(
            !model.observed_allow_fallback.load(Ordering::Acquire),
            "incremental runs must pass allow_provider_fallback: false"
        );
    }
}
