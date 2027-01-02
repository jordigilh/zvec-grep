//! The scip-java index runner (DD R2/R6/R7/R8): the lookup/eviction facade
//! keyed by `(worktree, HEAD sha, language)`, over the admission queue and
//! the per-workspace job pipeline.

pub mod checks;
pub mod install;
mod pipeline;
pub mod process;
pub mod queue;

#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use sha2::{Digest, Sha256};

use crate::{
    ScipError, ingest,
    runner::{
        install::{Downloader, PinnedArtifact},
        pipeline::PipelineExecutor,
        process::ProcessRunner,
        queue::{MemoryProbe, QueueConfig, ScipJobQueue},
    },
};

/// The pinned JDK the repo toolchain expects; `None` records the observed
/// set without gating (R5).
pub type ExpectedJdk = Option<u32>;

/// Runner configuration (adopted policy defaults; every duration and the
/// pin are injectable — R#F9).
#[derive(Clone, Debug)]
pub struct ScipRunnerConfig {
    pub queue: QueueConfig,
    /// Per-run timeout for the external scip-java process (R8 / R#F2).
    pub run_timeout: Duration,
    /// Idle threshold for artifact eviction (R8).
    pub idle_ttl: Duration,
    /// The repo toolchain expectation for the compiler-identity check (R5).
    pub expected_jdk: ExpectedJdk,
    /// Cache root for the pinned binary and per-job targetroots (R2).
    pub cache_dir: PathBuf,
    /// JVM heap cap injected via `JAVA_TOOL_OPTIONS` (R2).
    pub java_tool_options: String,
    /// Language key of the indexes this runner serves (R7).
    pub language: String,
    /// The pinned indexer artifact (R1); test configurations substitute a
    /// fixture pin so the pipeline can run end-to-end hermetically.
    pub pinned: PinnedArtifact,
}

impl ScipRunnerConfig {
    /// The adopted policy (DD R8): 15 s debounce / 60 s cap, 2 concurrent
    /// builds memory-gated at 8/4 GiB, 15 min run timeout, 24 h idle
    /// eviction, `-Xmx1024m` per JVM, scip-java v0.14.2 pinned by sha256.
    #[must_use]
    pub fn adopted(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            queue: QueueConfig::default(),
            run_timeout: Duration::from_mins(15),
            idle_ttl: Duration::from_hours(24),
            expected_jdk: None,
            cache_dir: cache_dir.into(),
            java_tool_options: "-Xmx1024m".to_owned(),
            language: "java".to_owned(),
            pinned: PinnedArtifact::scip_java(),
        }
    }
}

/// A served, verified index artifact.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServedIndex {
    pub sqlite_path: PathBuf,
    pub head_sha: String,
    pub language: String,
}

/// The scip-java runner: lookup + regeneration admission + eviction.
#[derive(Clone)]
pub struct ScipJavaRunner {
    config: Arc<ScipRunnerConfig>,
    queue: ScipJobQueue,
    /// Runner-side activity clock for eviction (R#F18): a restart resets it
    /// (eviction is delayed, never violated — R#N3).
    activity: Arc<Mutex<HashMap<PathBuf, tokio::time::Instant>>>,
}

impl ScipJavaRunner {
    /// # Panics
    ///
    /// Panics when the queue config is invalid (see [`ScipJobQueue::new`]).
    pub fn new(
        config: ScipRunnerConfig,
        process: Arc<dyn ProcessRunner>,
        downloader: Arc<dyn Downloader>,
        memory: Arc<dyn MemoryProbe>,
    ) -> Self {
        let config = Arc::new(config);
        let executor = Arc::new(PipelineExecutor {
            config: Arc::clone(&config),
            process,
            downloader,
        });
        let queue = ScipJobQueue::new(executor, memory, config.queue);
        Self {
            config,
            queue,
            activity: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The served artifact path for one `(root, HEAD, language)` key:
    /// head-suffixed, so one immutable file per key. A concurrent
    /// regeneration for a different HEAD publishes its own file and cannot
    /// swap data under a served claim (finding M4). Built ONLY through
    /// [`served_artifact_path`] so the reader (lookup) and the writer
    /// (pipeline publish) cannot drift apart (OCR round-4 finding).
    fn served_path(&self, root: &Path, head_sha: &str) -> PathBuf {
        served_artifact_path(root, &self.config.language, head_sha)
    }

    /// Looks up the served index for `(root, HEAD, language)`. A HEAD
    /// mismatch (or a missing artifact) triggers a regeneration and returns
    /// a typed [`ScipError::WorkspaceFlushing`] while it runs (R7).
    ///
    /// # Errors
    ///
    /// [`ScipError::InvalidArgument`] when `head_sha` is not a 40- or
    /// 64-hex git object id — caller-supplied strings never reach the
    /// filesystem path (OCR round-2 finding on runner.rs:124);
    /// [`ScipError::WorkspaceFlushing`] while regeneration runs;
    /// [`ScipError::Io`] when the root cannot be canonicalized;
    /// [`ScipError::QueueClosed`] when the runner was shut down.
    pub async fn lookup(&self, root: &Path, head_sha: &str) -> Result<ServedIndex, ScipError> {
        validate_head_sha(head_sha)?;
        let root = root.canonicalize().map_err(ScipError::Io)?;
        self.record_activity(&root);
        self.evict_idle().await;
        let served_path = self.served_path(&root, head_sha);
        let served_head = {
            let path = served_path.clone();
            tokio::task::spawn_blocking(move || ingest::read_meta(&path, ingest::META_KEY_HEAD_SHA))
                .await
                .map_err(|error| ScipError::WorkerFailed(error.to_string()))?
        };
        if served_head.as_deref() == Some(head_sha) {
            return Ok(ServedIndex {
                sqlite_path: served_path,
                head_sha: head_sha.to_owned(),
                language: self.config.language.clone(),
            });
        }
        // Mismatch or missing: regenerate, report flushing (R7).
        self.queue.request_refresh(root.clone())?;
        Err(ScipError::WorkspaceFlushing {
            worktree: root,
            language: self.config.language.clone(),
            head: head_sha.to_owned(),
        })
    }

    /// Requests a regeneration outside the lookup path (3.3.4 freshness
    /// hooks will call this).
    ///
    /// # Errors
    ///
    /// [`ScipError::Io`] when the root cannot be canonicalized;
    /// [`ScipError::QueueClosed`] when the runner was shut down.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime context (the queue spawns its
    /// debounce task; OCR round-1 finding on queue.rs:203).
    pub fn request_refresh(&self, root: &Path) -> Result<(), ScipError> {
        let root = root.canonicalize().map_err(ScipError::Io)?;
        self.record_activity(&root);
        self.queue.request_refresh(root)
    }

    /// Evicts served artifacts, cached targetroots and runner state for
    /// worktrees idle past `idle_ttl` (R8). Called opportunistically from
    /// [`Self::lookup`]. Idleness is re-validated under the activity lock
    /// immediately before the cancel/delete: a concurrent lookup that
    /// re-activated a snapshotted root in the gap is skipped (OCR
    /// round-1 finding on runner.rs:192). A residual micro-window between
    /// the re-validation and `cancel_root` remains; its consequence is
    /// bounded (the cancelled job's next lookup regenerates).
    pub async fn evict_idle(&self) {
        let now = tokio::time::Instant::now();
        let ttl = self.config.idle_ttl;
        let mut idle: Vec<PathBuf> = Vec::new();
        {
            let activity = lock_activity(&self.activity);
            for (root, last) in activity.iter() {
                if now.saturating_duration_since(*last) >= ttl && !self.queue.is_active(root) {
                    idle.push(root.clone());
                }
            }
        }
        for root in idle {
            // Re-validate under the lock: a concurrent lookup may have
            // re-activated this root since the snapshot above (OCR
            // round-1 finding on runner.rs:192).
            let still_idle = {
                let mut activity = lock_activity(&self.activity);
                let still = activity
                    .get(&root)
                    .is_some_and(|last| now.saturating_duration_since(*last) >= ttl)
                    && !self.queue.is_active(&root);
                if still {
                    activity.remove(&root);
                }
                still
            };
            if !still_idle {
                continue;
            }
            self.queue.cancel_root(&root);
            let scip_dir = scip_artifact_dir(&root);
            let targetroots = self.targetroot_dir(&root);
            // Language-scoped deletion: only this runner's `{language}.`
            // artifacts are removed, so a future multi-language deployment
            // running one runner per language against a shared worktree
            // cannot cross-evict (ensemble round-14; retires the DD
            // residual note). The targetroot cache is runner-scoped by
            // its cache_dir config.
            let language = self.config.language.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(entries) = std::fs::read_dir(&scip_dir) {
                    let prefix = format!("{language}.");
                    for entry in entries.flatten() {
                        if entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| name.starts_with(&prefix))
                        {
                            let _ = std::fs::remove_file(entry.path());
                        }
                    }
                }
                let _ = std::fs::remove_dir_all(&targetroots);
            })
            .await;
        }
    }

    /// Shuts the queue down and waits for drain (R#F4).
    pub async fn close(&self) {
        self.queue.close().await;
    }

    fn targetroot_dir(&self, root: &Path) -> PathBuf {
        self.config
            .cache_dir
            .join("scip-targetroots")
            .join(worktree_slug(root))
    }

    fn record_activity(&self, root: &Path) {
        lock_activity(&self.activity).insert(root.to_owned(), tokio::time::Instant::now());
    }
}

/// The `.zvec-grep/scip` directory holding a worktree's artifacts.
fn scip_artifact_dir(root: &Path) -> PathBuf {
    root.join(".zvec-grep").join("scip")
}

/// The single construction point for the served artifact's filename —
/// `<scip dir>/<language>.<head_sha>.sqlite` — shared by the reader
/// (`ScipJavaRunner::lookup`) and the writer (`pipeline::publish`) so the
/// two sides cannot drift apart (OCR round-4 finding on runner.rs:124).
/// `head_sha` must already be validated as a 40/64-hex git object id.
pub(crate) fn served_artifact_path(root: &Path, language: &str, head_sha: &str) -> PathBuf {
    scip_artifact_dir(root).join(format!("{language}.{head_sha}.sqlite"))
}

fn lock_activity(
    activity: &Mutex<HashMap<PathBuf, tokio::time::Instant>>,
) -> std::sync::MutexGuard<'_, HashMap<PathBuf, tokio::time::Instant>> {
    activity
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A stable directory-safe slug for a worktree path.
pub(crate) fn worktree_slug(root: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(root.to_string_lossy().as_bytes());
    crate::runner::install::hex_lower(hasher.finalize())[..16].to_owned()
}

/// Rejects caller-supplied HEAD shas that are not git object ids: the sha
/// is interpolated into the served artifact's filename, so a non-hex value
/// must never reach the filesystem (OCR round-2 finding on runner.rs:124).
/// Lowercase only: `git rev-parse HEAD` emits lowercase, and the served
/// comparison is byte-exact — an uppercase spelling would pass validation
/// yet never match, regenerating forever (OCR round-6 finding).
fn validate_head_sha(head_sha: &str) -> Result<(), ScipError> {
    let valid = matches!(head_sha.len(), 40 | 64)
        && head_sha
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'a'..='f'));
    if valid {
        Ok(())
    } else {
        Err(ScipError::InvalidArgument(format!(
            "head_sha must be a lowercase 40- or 64-hex git object id, got {head_sha:?}"
        )))
    }
}
