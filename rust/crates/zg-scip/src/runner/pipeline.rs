//! The production pipeline executor (DD R2/R6): one `execute` is one
//! scip-java indexing job — install → run → checks → convert → atomic
//! swap. Split into named steps so each is reviewable whole (REFACTOR Form
//! A over the grown `execute_inner`).

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::{
    ScipError,
    ingest::{self, ConvertOptions},
    runner::{
        checks,
        checks::DocSetReport,
        generation_suffix, install,
        install::Downloader,
        process::{ProcessRunner, ProcessSpec},
        queue::{JobOutcome, ScipJob, ScipJobExecutor},
        worktree_slug,
    },
};

pub(super) struct PipelineExecutor {
    pub(super) config: Arc<crate::runner::ScipRunnerConfig>,
    pub(super) process: Arc<dyn ProcessRunner>,
    pub(super) downloader: Arc<dyn Downloader>,
}

#[async_trait]
impl ScipJobExecutor for PipelineExecutor {
    async fn execute(&self, job: &ScipJob) -> JobOutcome {
        match self.execute_inner(job).await {
            Ok(()) => JobOutcome::Succeeded,
            Err(_) if job.cancellation.is_cancelled() => JobOutcome::Cancelled,
            Err(error) => JobOutcome::Failed(error),
        }
    }
}

/// The per-job scratch and publish paths (R6): work happens on the tmp
/// siblings; the SQLite result renames over the served path. The served
/// path is head-suffixed and therefore immutable per key: a concurrent
/// regeneration for a different HEAD publishes its own file and cannot
/// swap data under a served `(worktree, HEAD, language)` claim.
struct WorkspacePaths {
    served: PathBuf,
    scip_tmp: PathBuf,
    sqlite_tmp: PathBuf,
    /// Armed until publish succeeds; Drop removes the per-job targetroot
    /// AND this job's tmp siblings on every other exit path — failure,
    /// timeout, cancellation, panic
    /// failed job left its .scip tmp behind for the age sweep).
    targetroot: Option<PathBuf>,
}

impl Drop for WorkspacePaths {
    fn drop(&mut self) {
        if let Some(targetroot) = self.targetroot.take() {
            // Offloaded, not inline: a Drop impl cannot spawn_blocking (no
            // runtime guarantee), and an inline remove_dir_all would stall
            // the async worker on exactly the failure paths this guard
            // covers. Detached on purpose — the sweep at the
            // next job start is the backstop if this thread dies first,
            // and Builder::spawn over thread::spawn makes creation
            // failure degrade to that backstop instead of aborting the
            // process.
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = std::fs::remove_dir_all(targetroot);
            });
            // This job's tmp siblings are job-unique: removing them here
            // cannot touch a concurrent job's files, and it closes the
            // leftover-tmp class without waiting for the age sweep.
            let _ = std::fs::remove_file(&self.scip_tmp);
            let _ = std::fs::remove_file(&self.sqlite_tmp);
        }
    }
}

impl PipelineExecutor {
    async fn execute_inner(&self, job: &ScipJob) -> Result<(), ScipError> {
        let root = job.root.canonicalize().map_err(ScipError::Io)?;
        let token = &job.cancellation;

        // R7: HEAD is captured when the job starts executing.
        let head_sha = self.head_sha(&root, token).await?;
        throw_if_cancelled(token)?;
        // Checkout-stability marker: the HEAD reflog's top entry changes
        // on every HEAD movement, so a worktree that leaves and RETURNS
        // to the captured HEAD mid-job (A→B→A) is caught at publish where
        // the sha comparison alone sees no change. Fail-closed: a missing
        // marker means no revision-stability proof (OCR r2).
        let head_marker = self.head_marker(&root, token).await?;
        throw_if_cancelled(token)?;
        let binary_path = self.ensure_pinned_binary(token).await?;
        let paths = self.prepare_workspace(&root, &head_sha).await?;

        // R2: run scip-java; cancellation drops the run future, whose
        // guard group-kills the whole process tree (D3).
        let outcome = self.run_indexer(&root, token, &paths, &binary_path).await?;

        // R3: failure predicate over stdout AND stderr.
        checks::evaluate_failure_predicate(&root, &outcome, &paths.scip_tmp)?;
        throw_if_cancelled(token)?;

        let stats = self
            .verify_and_convert(&root, token, &paths, &head_sha)
            .await?;
        // Re-verify HEAD before publishing: the worktree is mutable, and
        // scip-java read it after this job captured HEAD — a checkout
        // mid-job must fail loudly rather than publish changed-revision
        // contents under the captured HEAD.
        let current_head = self.head_sha(&root, token).await?;
        if current_head != head_sha {
            return Err(ScipError::RunFailed {
                worktree: root.clone(),
                reason: format!(
                    "HEAD moved from {head_sha} to {current_head} during indexing; \
                     refusing to publish changed-revision contents under the captured HEAD"
                ),
            });
        }
        // The marker re-read catches the leave-and-return shape the sha
        // comparison cannot: HEAD is back to the captured value, but the
        // reflog proves the worktree moved away in between.
        let current_marker = self.head_marker(&root, token).await?;
        if current_marker != head_marker {
            return Err(ScipError::RunFailed {
                worktree: root.clone(),
                reason: format!(
                    "HEAD reflog marker changed during indexing \
                     ({head_marker:?} -> {current_marker:?}); refusing to publish: \
                     the worktree left and returned to the captured HEAD mid-job"
                ),
            });
        }
        self.publish(&root, paths, &head_sha, &stats).await?;
        Ok(())
    }

    /// R1: pinned install, verified on every job, then a `--version` check
    /// against the pin.
    async fn ensure_pinned_binary(&self, token: &CancellationToken) -> Result<PathBuf, ScipError> {
        let pin = self.config.pinned.clone();
        let cache_dir = self.config.cache_dir.clone();
        let downloader = Arc::clone(&self.downloader);
        let pinned = pin.clone();
        let install_token = CancellationToken::clone(token);
        let binary_path = tokio::task::spawn_blocking(move || {
            install::ensure_installed(&cache_dir, &pinned, downloader.as_ref(), &install_token)
        })
        .await
        .map_err(|error| ScipError::InstallFailed {
            reason: error.to_string(),
        })??;
        throw_if_cancelled(token)?;

        let version_spec = ProcessSpec::new(binary_path.to_string_lossy())
            .arg("--version")
            // A --version call completes in milliseconds; a wedged JVM must
            // not hold a slot for the 15-minute default.
            .timeout(Duration::from_secs(30));
        let version_outcome = tokio::select! {
            () = token.cancelled() => {
                // the select drop group-kills; the job ends cancelled
                return Err(ScipError::JobCancelled);
            }
            outcome = self.process.run(version_spec) => outcome?,
        };
        // Exact token match on a clean exit: "0.14.20" or "0.14.2-rc1"
        // must not pass a substring check against "0.14.2", and a wedged
        // `--version` that times out reports `timed_out` — only a clean
        // exit with the exact version token passes.
        if !version_outcome.exited_zero()
            || !version_outcome
                .stdout
                .split_whitespace()
                .any(|token| token == pin.version)
        {
            return Err(ScipError::InstallFailed {
                reason: format!(
                    "scip-java --version reported {:?} (exit {:?}), expected {}",
                    version_outcome.stdout.trim(),
                    version_outcome.exit_code,
                    pin.version
                ),
            });
        }
        throw_if_cancelled(token)?;
        Ok(binary_path)
    }

    /// R2/R6/R#N4: per-job targetroot outside the reactor (stale entries
    /// from crashed jobs reaped here), tmp siblings swept by age at job
    /// start (a running job's fresh files are never touched; this job's
    /// own tmp is removed by the Drop guard or publish). All fs work runs
    /// off the async workers. The tmp names carry the job's
    /// uuid: two jobs for one worktree (only possible through distinct
    /// path spellings) cannot stomp each other's in-progress files.
    async fn prepare_workspace(
        &self,
        root: &Path,
        head_sha: &str,
    ) -> Result<WorkspacePaths, ScipError> {
        super::validate_head_sha(head_sha)?;
        let job_id = uuid::Uuid::new_v4().to_string();
        let targetroot_parent = self
            .config
            .cache_dir
            .join("scip-targetroots")
            .join(worktree_slug(root));
        let targetroot = targetroot_parent.join(&job_id);
        let scip_dir = root.join(".zvec-grep").join("scip");
        let language = self.config.language.clone();
        let sweep_age = self.config.run_timeout;
        let blocking_scip_dir = scip_dir.clone();
        let blocking_language = language.clone();
        let blocking_targetroot = targetroot.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            sweep_stale_targetroots(&targetroot_parent, sweep_age)?;
            sweep_stale_tmp(&blocking_scip_dir, &blocking_language, sweep_age)?;
            std::fs::create_dir_all(&blocking_scip_dir)?;
            // The targetroot is created LAST: a failure in any earlier
            // step leaves nothing unguarded behind.
            std::fs::create_dir_all(&blocking_targetroot)?;
            Ok(())
        })
        .await
        .map_err(|error| ScipError::WorkerFailed(error.to_string()))?
        .map_err(ScipError::Io)?;
        Ok(WorkspacePaths {
            // Generation-suffixed: one immutable artifact per publish.
            // A same-HEAD refresh lands at a NEW generation path and the
            // supersede removes the old one, so a retained path keeps
            // its snapshot or goes missing — never different content.
            served: scip_dir.join(format!(
                "{language}.{head_sha}.{}.sqlite",
                generation_suffix()
            )),
            scip_tmp: scip_dir.join(format!("{language}.tmp.{job_id}.scip")),
            sqlite_tmp: scip_dir.join(format!("{language}.tmp.{job_id}.sqlite")),
            targetroot: Some(targetroot),
        })
    }

    async fn run_indexer(
        &self,
        root: &Path,
        token: &CancellationToken,
        paths: &WorkspacePaths,
        binary_path: &Path,
    ) -> Result<crate::runner::process::ProcessOutcome, ScipError> {
        let targetroot = paths
            .targetroot
            .as_deref()
            .expect("the targetroot is armed until publish disarms it");
        let run_spec = ProcessSpec::new(binary_path.to_string_lossy())
            .arg("index")
            .arg("--output")
            .arg(paths.scip_tmp.to_string_lossy())
            .arg("--targetroot")
            .arg(targetroot.to_string_lossy())
            .env("JAVA_TOOL_OPTIONS", &self.config.java_tool_options)
            .cwd(root)
            .timeout(self.config.run_timeout);
        tokio::select! {
            () = token.cancelled() => {
                // the select drop group-kills; the caller sees Cancelled
                Err(ScipError::JobCancelled)
            }
            outcome = self.process.run(run_spec) => outcome,
        }
    }

    /// R4/R5/R9: decode the index, gate on the doc-set and
    /// compiler-identity checks, convert into the tmp sibling. All
    /// blocking work runs off the async workers (R#F5).
    async fn verify_and_convert(
        &self,
        root: &Path,
        token: &CancellationToken,
        paths: &WorkspacePaths,
        head_sha: &str,
    ) -> Result<ingest::ConvertStats, ScipError> {
        let index = {
            let scip_tmp = paths.scip_tmp.clone();
            tokio::task::spawn_blocking(move || ingest::decode_index(&scip_tmp))
                .await
                .map_err(|error| ScipError::WorkerFailed(error.to_string()))??
        };
        throw_if_cancelled(token)?;

        let expected = {
            let root = root.to_owned();
            tokio::task::spawn_blocking(move || checks::expected_document_set(&root))
                .await
                .map_err(|error| ScipError::WorkerFailed(error.to_string()))?
                .map_err(ScipError::Io)?
        };
        let doc_set = checks::check_doc_set(&index, &expected);
        if !doc_set.passed() {
            return Err(ScipError::RunFailed {
                worktree: root.to_owned(),
                reason: format!(
                    "doc-set check failed: {} expected documents missing from the index: {:?}",
                    doc_set.missing.len(),
                    DocSetReport::summary(&doc_set)
                ),
            });
        }
        if !doc_set.extra.is_empty() {
            tracing::warn!(
                extra = ?DocSetReport::summary(&doc_set),
                "scip-java indexed documents outside the expected set"
            );
        }
        // R5: compiler-identity check; a bypassed artifact is never served.
        // Without an expectation the observed set is recorded in the job's
        // log line (R5, finding m5).
        let observed = checks::check_compiler_identity(&index, self.config.expected_jdk, root)?;
        if self.config.expected_jdk.is_none() {
            tracing::info!(
                root = %root.display(),
                observed_jdk = ?observed,
                "compiler identity recorded (no toolchain expectation supplied)"
            );
        }
        throw_if_cancelled(token)?;

        let options = ConvertOptions {
            worktree: root.to_string_lossy().into_owned(),
            head_sha: head_sha.to_owned(),
            language: self.config.language.clone(),
            created_at_unix: unix_now(),
            observed_jdk: observed.clone(),
        };
        let stats = {
            let sqlite_tmp = paths.sqlite_tmp.clone();
            // `index` is not used after this point: move it into the
            // closure instead of deep-cloning a potentially huge payload
            //.
            tokio::task::spawn_blocking(move || ingest::convert(&index, &sqlite_tmp, &options))
                .await
                .map_err(|error| ScipError::WorkerFailed(error.to_string()))??
        };
        throw_if_cancelled(token)?;
        Ok(stats)
    }

    /// R6: rename the verified artifact over its head-suffixed served path,
    /// remove the transient .scip, supersede other heads' artifacts, and
    /// disarm the targetroot guard (its Drop still covers failure paths —
    /// finding M2). All fs work runs off the async workers.
    /// Cancellation after the gates may still publish: the artifact is
    /// fully verified and immutable per key, so serving it is always safe.
    async fn publish(
        &self,
        root: &Path,
        mut paths: WorkspacePaths,
        head_sha: &str,
        stats: &ingest::ConvertStats,
    ) -> Result<(), ScipError> {
        let served = paths.served.clone();
        let scip_tmp = paths.scip_tmp.clone();
        let sqlite_tmp = paths.sqlite_tmp.clone();
        let targetroot = paths.targetroot.clone();
        let language = self.config.language.clone();
        let scip_dir = served
            .parent()
            .map(Path::to_owned)
            .expect("a joined served path always has a parent");
        tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
            std::fs::rename(&sqlite_tmp, &served)?;
            // The intermediate .scip is transient; the Drop guard removes
            // it on failure paths and the age sweep heals crash leftovers
            // (R6).
            let _ = std::fs::remove_file(&scip_tmp);
            // Supersede: keep exactly one served file per (worktree,
            // language) — every OTHER `{language}.*.sqlite` artifact (old
            // generations of this head, and other heads' files) is
            // removed. Tmp files carry a `.tmp.` infix and never match
            // the `<language>.<40/64-hex>.<gen>` shape.
            let keep = served
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Ok(entries) = std::fs::read_dir(&scip_dir) {
                for entry in entries.flatten() {
                    let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                        continue;
                    };
                    if name == keep {
                        continue;
                    }
                    let Some(stem) = name
                        .strip_prefix(&format!("{language}."))
                        .and_then(|stem| stem.strip_suffix(".sqlite"))
                    else {
                        continue;
                    };
                    let mut head_and_gen = stem.splitn(2, '.');
                    let head = head_and_gen.next().unwrap_or_default();
                    let generation = head_and_gen.next().unwrap_or_default();
                    let valid_head = matches!(head.len(), 40 | 64)
                        && head.chars().all(|c| c.is_ascii_hexdigit());
                    let valid_generation =
                        !generation.is_empty() && generation.chars().all(|c| c.is_ascii_digit());
                    if valid_head && valid_generation {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
            if let Some(targetroot) = &targetroot {
                let _ = std::fs::remove_dir_all(targetroot);
            }
            Ok(())
        })
        .await
        .map_err(|error| ScipError::WorkerFailed(error.to_string()))?
        .map_err(ScipError::Io)?;
        // published: disarm the Drop guard so the targetroot is not
        // removed twice (it is already gone).
        paths.targetroot = None;
        tracing::info!(
            root = %root.display(),
            head = %head_sha,
            documents = stats.documents,
            occurrences = stats.occurrences,
            "scip-java index served"
        );
        Ok(())
    }

    async fn head_sha(&self, root: &Path, token: &CancellationToken) -> Result<String, ScipError> {
        let spec = ProcessSpec::new("git")
            .arg("rev-parse")
            .arg("HEAD")
            .cwd(root)
            .timeout(Duration::from_secs(10));
        // Cancellation is observed here, not only at the next checkpoint:
        // a cancelled job must not block the slot drain on a wedged git —
        // every external call is bounded and cancellable.
        let outcome = tokio::select! {
            () = token.cancelled() => {
                return Err(ScipError::JobCancelled);
            }
            outcome = self.process.run(spec) => outcome?,
        };
        if !outcome.exited_zero() {
            return Err(ScipError::RunFailed {
                worktree: root.to_owned(),
                reason: format!("git rev-parse HEAD failed: {:?}", outcome.exit_code),
            });
        }
        Ok(outcome.stdout.trim().to_owned())
    }

    /// The checkout-stability marker: the COMPLETE HEAD reflog state.
    /// Every HEAD movement (checkout, commit, reset, branch switch)
    /// appends an entry, so the full text differs after any mid-job
    /// checkout — including the repeated-arrival shape where the top
    /// entry renders byte-identically (empirically probed: arriving at A
    /// from the same branch twice leaves `git reflog -1` unchanged while
    /// the full reflog grows). Deliberately conservative: same-commit
    /// symref touches and `git gc` reflog pruning also change it and
    /// fail the run (bounded false-fail, never wrong data — DD
    /// residuals). Unavailable or empty output fails the run: no reflog
    /// means no revision-stability proof.
    async fn head_marker(
        &self,
        root: &Path,
        token: &CancellationToken,
    ) -> Result<String, ScipError> {
        let spec = ProcessSpec::new("git")
            .arg("reflog")
            .cwd(root)
            .timeout(Duration::from_secs(10));
        // Select-guarded like head_sha: a cancelled job must not block the
        // slot drain on a wedged git.
        let outcome = tokio::select! {
            () = token.cancelled() => {
                return Err(ScipError::JobCancelled);
            }
            outcome = self.process.run(spec) => outcome?,
        };
        if !outcome.exited_zero() || outcome.stdout.trim().is_empty() {
            return Err(ScipError::RunFailed {
                worktree: root.to_owned(),
                reason: format!(
                    "git reflog unavailable (exit {:?}, output {:?}): the \
                     checkout-stability marker is required to publish (fail-closed)",
                    outcome.exit_code,
                    outcome.stdout.trim()
                ),
            });
        }
        Ok(outcome.stdout.trim().to_owned())
    }
}

fn throw_if_cancelled(token: &CancellationToken) -> Result<(), ScipError> {
    if token.is_cancelled() {
        // JobCancelled, never QueueClosed: routine eviction/refresh
        // cancellation must not read as a shutdown.
        return Err(ScipError::JobCancelled);
    }
    Ok(())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

/// Reaps targetroot entries older than `max_age` (R#N4): the crash-heal
/// backstop for jobs whose drop-guard cleanup never ran.
fn sweep_stale_targetroots(parent: &Path, max_age: Duration) -> Result<(), std::io::Error> {
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let cutoff = std::time::SystemTime::now()
        .checked_sub(max_age)
        .unwrap_or(std::time::UNIX_EPOCH);
    for entry in entries {
        let entry = entry?;
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or_else(|_| std::time::SystemTime::now());
        if modified < cutoff {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    Ok(())
}

/// Reaps `{language}.tmp.*` siblings older than `max_age`: a running
/// job's fresh tmp files are never touched; a crashed job's leftovers
/// age out like its targetroot.
fn sweep_stale_tmp(scip_dir: &Path, language: &str, max_age: Duration) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(scip_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let prefix = format!("{language}.tmp.");
    let cutoff = std::time::SystemTime::now()
        .checked_sub(max_age)
        .unwrap_or(std::time::UNIX_EPOCH);
    for entry in entries {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
        {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or_else(|_| std::time::SystemTime::now());
        if modified < cutoff {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}
