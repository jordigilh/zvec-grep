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
        process::{ProcessRunner, ProcessSpec},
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
    /// The request-consistency guard's `git rev-parse` runs on the
    /// lookup path, outside the job executor.
    process: Arc<dyn ProcessRunner>,
    /// Runner-side activity clock for eviction
    /// .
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
            process: Arc::clone(&process),
            downloader,
        });
        let queue = ScipJobQueue::new(executor, memory, config.queue);
        Self {
            config,
            queue,
            process,
            activity: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The newest served artifact for one `(root, HEAD, language)` key.
    /// Artifacts are generation-suffixed (`<language>.<head>.<gen>.sqlite`)
    /// and immutable per generation: a same-HEAD refresh publishes a NEW
    /// generation and supersedes the old file, so a retained path either
    /// keeps its snapshot (open handle) or goes missing — it never
    /// silently reads different content. Superseded-HEAD artifacts age out
    /// the same way.
    fn served_path(&self, root: &Path, head_sha: &str) -> Option<PathBuf> {
        let dir = scip_artifact_dir(root);
        let prefix = format!("{}.{head_sha}.", self.config.language);
        let entries = std::fs::read_dir(&dir).ok()?;
        let newest = entries
            .flatten()
            .map(|entry| entry.file_name())
            .filter_map(|name| name.to_str().map(str::to_owned))
            .filter(|name| name.starts_with(&prefix) && name.ends_with(".sqlite"))
            .max()?;
        Some(dir.join(newest))
    }

    /// Looks up the served index for `(root, HEAD, language)`. A HEAD
    /// mismatch (or a missing artifact) triggers a regeneration and returns
    /// a typed [`ScipError::WorkspaceFlushing`] while it runs (R7). A
    /// request for a HEAD that is no longer the CHECKOUT is never
    /// scheduled — a build captures the checkout and could not serve the
    /// request — and returns [`ScipError::CheckoutMoved`] so the caller
    /// re-reads HEAD (request-consistency guard).
    ///
    /// # Errors
    ///
    /// [`ScipError::InvalidArgument`] when `head_sha` is not a 40- or
    /// 64-hex git object id — caller-supplied strings never reach the
    /// filesystem path;
    /// [`ScipError::WorkspaceFlushing`] while regeneration runs;
    /// [`ScipError::CheckoutMoved`] when the requested HEAD is not the
    /// checked-out HEAD (nothing scheduled);
    /// [`ScipError::Io`] when the root cannot be canonicalized;
    /// [`ScipError::QueueClosed`] when the runner was shut down.
    pub async fn lookup(&self, root: &Path, head_sha: &str) -> Result<ServedIndex, ScipError> {
        validate_head_sha(head_sha)?;
        let root = root.canonicalize().map_err(ScipError::Io)?;
        self.record_activity(&root);
        self.evict_idle().await;
        let Some(served_path) = self.served_path(&root, head_sha) else {
            // Request-consistency guard: a build for a HEAD the checkout
            // has left is provably futile — it captures the checkout,
            // publishes it, and supersedes the requested HEAD's
            // generations. Decline with the typed error; nothing runs.
            self.decline_stale_request(&root, head_sha).await?;
            // Idempotent submission: a poller during an active build must
            // not schedule a second full run (OCR r2). The flushing
            // contract is unchanged — the in-flight build serves it.
            self.queue.request_refresh_if_idle(root.clone())?;
            return Err(ScipError::WorkspaceFlushing {
                worktree: root,
                language: self.config.language.clone(),
                head: head_sha.to_owned(),
            });
        };
        let served_head = {
            let path = served_path.clone();
            tokio::task::spawn_blocking(move || ingest::read_meta(&path, ingest::META_KEY_HEAD_SHA))
                .await
                .map_err(|error| ScipError::WorkerFailed(error.to_string()))?
        };
        if served_head.as_deref() == Some(head_sha) {
            // The compiler-identity gate ran at conversion time against
            // the THEN-current expectation; a cached artifact must also
            // satisfy the CURRENT expectation, or it is regenerated
            // rather than served.
            let expected = self.config.expected_jdk;
            let path = served_path.clone();
            let jdk_ok = tokio::task::spawn_blocking(move || {
                let observed = ingest::read_meta(&path, ingest::META_KEY_OBSERVED_JDK);
                match expected {
                    Some(expected) => observed.as_deref().is_some_and(|stored| {
                        stored
                            .split(',')
                            .filter_map(|major| major.parse::<u32>().ok())
                            .any(|major| major == expected)
                    }),
                    None => true,
                }
            })
            .await
            .map_err(|error| ScipError::WorkerFailed(error.to_string()))?;
            if jdk_ok {
                return Ok(ServedIndex {
                    sqlite_path: served_path,
                    head_sha: head_sha.to_owned(),
                    language: self.config.language.clone(),
                });
            }
        }
        // Mismatch or missing: regenerate, report flushing (R7). The
        // request-consistency guard applies here too — an artifact
        // carrying the requested HEAD but failing the CURRENT JDK
        // expectation is equally unbuildable once the checkout has moved
        // on. The submission is idempotent — a poller during a
        // regeneration the mismatch already requested must not schedule a
        // second run.
        self.decline_stale_request(&root, head_sha).await?;
        self.queue.request_refresh_if_idle(root.clone())?;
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
    /// debounce task).
    pub fn request_refresh(&self, root: &Path) -> Result<(), ScipError> {
        let root = root.canonicalize().map_err(ScipError::Io)?;
        self.record_activity(&root);
        self.queue.request_refresh(root)
    }

    /// Evicts served artifacts, cached targetroots and runner state for
    /// worktrees idle past `idle_ttl`
    /// . A residual micro-window between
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
            // re-activated this root since the snapshot above.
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
            // cannot cross-evict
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

    /// The request-consistency guard: declines (with a typed error) when
    /// the requested HEAD is POSITIVELY not the checked-out HEAD — a
    /// build captures the checkout, so scheduling would be futile. An
    /// indeterminate read (rev-parse failure or timeout) PROCEEDS: the
    /// scheduled build then fails loudly at its own head capture if the
    /// root is not a usable repo, so indeterminate-then-schedule never
    /// publishes wrong data.
    async fn decline_stale_request(&self, root: &Path, requested: &str) -> Result<(), ScipError> {
        let spec = ProcessSpec::new("git")
            .arg("rev-parse")
            .arg("HEAD")
            .cwd(root)
            .timeout(Duration::from_secs(10));
        let Ok(outcome) = self.process.run(spec).await else {
            return Ok(());
        };
        if !outcome.exited_zero() {
            return Ok(());
        }
        let current = outcome.stdout.trim();
        if current != requested {
            return Err(ScipError::CheckoutMoved {
                worktree: root.to_owned(),
                requested: requested.to_owned(),
                current: current.to_owned(),
            });
        }
        Ok(())
    }

    fn record_activity(&self, root: &Path) {
        lock_activity(&self.activity).insert(root.to_owned(), tokio::time::Instant::now());
    }
}

/// A zero-padded unix-nanoseconds generation: fixed-width so filenames
/// sort chronologically (the lookup picks the newest generation for a
/// head by max filename).
pub(crate) fn generation_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("{nanos:019}")
}

/// The `.zvec-grep/scip` directory holding a worktree's artifacts.
fn scip_artifact_dir(root: &Path) -> PathBuf {
    root.join(".zvec-grep").join("scip")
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
/// must never reach the filesystem.
/// Lowercase only: `git rev-parse HEAD` emits lowercase, and the served
/// comparison is byte-exact — an uppercase spelling would pass validation
/// yet never match, regenerating forever.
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
