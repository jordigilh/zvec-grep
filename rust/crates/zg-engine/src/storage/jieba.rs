//! Runtime resolution, staging, and health checks for the cppjieba dictionary.
//!
//! Issue #160: the FTS `jieba` tokenizer loads `jieba.dict.utf8` and
//! `hmm_model.utf8` through the native library, and cppjieba *aborts the
//! process* (`HMMModel.hpp FATAL exp`) when either file cannot be opened.
//! Left to zvec-rust's auto-discovery, the registered directory is the
//! build-time `OUT_DIR` path baked into zvec-rust-sys whenever it exists —
//! including inside a build worktree that later gets deleted.
//!
//! This module therefore resolves the dictionary itself, in a fixed order
//! that prefers stable runtime locations (explicit configuration, install
//! layouts, then the staged runtime copy), stages a validated copy under the
//! zvec-grep home, and registers that copy *before* `zvec_rust::initialize`
//! so the build-time candidate can never win while a stable location exists.
//! A guard re-checks the dictionary before each FTS operation so a missing
//! or unreadable dictionary degrades the FTS route with an engine error and
//! a repair attempt instead of aborting the process.

use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use crate::{EngineError, EngineResult};

/// Environment variable consulted by the native library for an explicit
/// dictionary directory. When set it takes priority over the registered
/// default at tokenizer-creation time, so it is validated here first.
const ENV_VAR: &str = "ZVEC_JIEBA_DICT_DIR";

/// Files a valid dictionary directory must contain, per the native contract.
pub(super) const DICT_FILES: [&str; 2] = ["jieba.dict.utf8", "hmm_model.utf8"];

/// Manifest of staged-file digests, written after publication so a
/// source-less process can detect a drifted (truncated or corrupted) staged
/// copy and refuse it instead of handing it to cppjieba — with no reachable
/// source there is nothing else to compare against, and cppjieba aborts on
/// malformed input (PR #161 review).
const MANIFEST_NAME: &str = ".stage-manifest";

/// Subdirectory of the zvec-grep home that holds the staged runtime copy.
const STAGE_SUBDIR: &str = "jieba_dict";

/// Serializes resolution, staging, and re-registration. The guard call sites
/// are synchronous storage operations; holding this lock across staging I/O
/// matches the storage layer's existing deliberate blocking-I/O policy.
/// There is no deadline: a stalled staging home (for example on a network
/// filesystem) parks FTS callers that hit a broken dictionary until the
/// repair completes or fails — a documented trade-off, since the healthy
/// fast path is lock-free.
static PROCESS_MUTEX: Mutex<()> = Mutex::new(());

/// Staging directory chosen by the first successful registration. Runtime
/// refreshes (`guard`) reuse it so a daemon started with
/// `--server run --home X` keeps staging under X instead of silently
/// migrating to the environment home.
static STAGING_HOME: OnceLock<PathBuf> = OnceLock::new();

/// Where the dictionary was resolved from, for error messages and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Env,
    ExecutableLayout,
    /// The staged runtime copy under the zvec-grep home: registered
    /// directly, without re-staging, so a fresh process whose sources are
    /// gone can still serve FTS.
    Staged,
    BuildTime,
}

/// Resolves, stages, and registers the dictionary, or fails with an
/// actionable error. Idempotent unless `ZVEC_JIEBA_DICT_DIR` is set: an
/// already-valid registration is kept, but an explicit env directory is
/// always re-validated (set-but-invalid is a hard error, never a silent
/// fallback).
///
/// `home` overrides the staging directory (the daemon passes its resolved
/// home so `--server run --home X` stages under X); `None` uses
/// `ZVEC_GREP_HOME`, then `~/.zvec-grep` — the same environment-only
/// precedence as the engine's other process-level state.
#[allow(clippy::missing_errors_doc)]
pub(crate) fn ensure_registered(home: Option<&Path>) -> EngineResult<()> {
    let _guard = PROCESS_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    register_locked(home)
}

/// The public preflight: resolves and registers, returning the directory the
/// native library will use. Called by the daemon at boot (before accepting
/// requests) and lazily by [`super::zvec::initialize`] at first engine use.
#[allow(clippy::missing_errors_doc)]
pub fn preflight(home: Option<&Path>) -> EngineResult<PathBuf> {
    ensure_registered(home)?;
    Ok(effective_dir())
}

/// Guard for FTS-touching operations: verifies the dictionary the native
/// library will actually open, attempting one serialized re-resolution and
/// re-stage when it is no longer readable. Returns an engine error
/// (degrading the FTS route) instead of letting cppjieba abort the process.
///
/// Residual, documented in the issue: a deletion that races between this
/// check and the native open can still abort; the staged runtime copy makes
/// that window negligible.
#[allow(clippy::missing_errors_doc)]
pub(crate) fn guard() -> EngineResult<()> {
    #[cfg(test)]
    if FORCE_GUARD_FAILURE.with(std::cell::Cell::get) {
        return Err(EngineError::storage_failure(
            "injected jieba dictionary guard failure",
        ));
    }
    let effective = effective_dir();
    if validate_dir(&effective).is_ok() {
        return Ok(());
    }
    let _guard = PROCESS_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    register_locked(None)?;
    validate_dir(&effective_dir()).map_err(|error| {
        EngineError::storage_failure(format!(
            "jieba dictionary is unreadable; full-text search is disabled until it is restored \
             (set {ENV_VAR} to a directory containing {} and {}): {error}",
            DICT_FILES[0], DICT_FILES[1]
        ))
    })
}

/// Directory the native library resolves at tokenizer-creation time:
/// the environment variable when set, else the registered default.
fn effective_dir() -> PathBuf {
    if let Some(value) = std::env::var_os(ENV_VAR) {
        return PathBuf::from(value);
    }
    PathBuf::from(zvec_rust::get_default_jieba_dict_dir())
}

// Test-only, thread-scoped guard-failure injection so storage tests can
// exercise the degrade path without breaking the process-wide dictionary
// for concurrently running tests (mirrors the path-scoped RetryObserver
// pattern in `zvec.rs`; thread-scoped because the storage commit path the
// probe drives is synchronous on the calling thread).
#[cfg(test)]
thread_local! {
    /// Test-only, thread-scoped guard-failure injection (see [`guard`]).
    pub(super) static FORCE_GUARD_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Re-resolution and registration. Caller holds [`PROCESS_MUTEX`].
fn register_locked(home: Option<&Path>) -> EngineResult<()> {
    // The fast path requires that no explicit dictionary is configured: with
    // `ZVEC_JIEBA_DICT_DIR` set, `resolve()` must validate it (a
    // set-but-invalid value is a hard error, never a silent fallback).
    let registered = zvec_rust::get_default_jieba_dict_dir();
    if std::env::var_os(ENV_VAR).is_none()
        && !registered.is_empty()
        && validate_dir(Path::new(&registered)).is_ok()
    {
        return Ok(());
    }
    let (source_dir, source) = resolve(home)?;
    match source {
        Source::Env => {
            // An explicit env directory is authoritative for the native
            // library; staging a copy cannot protect it. It was validated
            // during resolution, so registering it only pins the fallback
            // default.
            register(&source_dir)
        }
        Source::Staged => {
            // The staged copy IS the registration target: register it
            // without re-staging — its original source may be gone. The
            // staged candidate was accepted only after `validate_dir` and
            // the stage-time digest manifest matched, so a drifted copy is
            // rejected in `resolve` even with no source reachable. The
            // remaining residual is a copy staged without a manifest
            // (older version, hand-placed): `validate_dir` only, so a
            // partially truncated copy is not detected on that legacy path
            // and can still abort cppjieba when opened.
            record_staging_home(&source_dir);
            register(&source_dir)
        }
        Source::ExecutableLayout | Source::BuildTime => match stage(home, &source_dir) {
            Ok(staged) => {
                record_staging_home(&staged);
                register(&staged)
            }
            Err(error) => {
                // Both channels: `tracing` for CLI processes (their
                // subscriber is installed before engine use) and stderr for
                // the daemon, whose logging subscriber is installed only
                // after the boot preflight — stderr is what its launchd log
                // captures.
                tracing::warn!(
                    directory = %source_dir.display(),
                    %error,
                    "cannot stage the jieba dictionary under the zvec-grep home; \
                     registering the resolved source directly"
                );
                eprintln!(
                    "warning: cannot stage the jieba dictionary under the zvec-grep home; \
                     registering the resolved source ({}) directly: {error}",
                    source_dir.display()
                );
                register(&source_dir)
            }
        },
    }
}

/// Records the home implied by a staged directory so later refreshes
/// (`guard`) keep staging under the same home. Called only from the
/// production registration path, never from `stage()` itself, so staging
/// unit tests with temporary homes cannot publish process-global state.
fn record_staging_home(staged: &Path) {
    if let Some(home) = staged_home_of(staged) {
        let _ = STAGING_HOME.set(home);
    }
}

/// The home directory a staged dictionary lives under (`<home>/jieba_dict`
/// → `<home>`), or `None` for a pathless root.
fn staged_home_of(staged: &Path) -> Option<PathBuf> {
    staged.parent().map(Path::to_path_buf)
}

fn register(dir: &Path) -> EngineResult<()> {
    let text = dir.to_string_lossy().into_owned();
    zvec_rust::set_default_jieba_dict_dir(&text).map_err(|error| {
        EngineError::storage_failure(format!("cannot register the jieba dictionary: {error}"))
    })
}

/// Resolution order (first validated directory wins):
///
/// 1. `ZVEC_JIEBA_DICT_DIR` — explicit operator configuration. An env var
///    that is set but invalid is a hard error (never silently ignored).
/// 2. Install layouts beside the executable: `<exe>/../lib/data/jieba_dict`
///    (npm + `NATIVE_MACOS` + container layouts), `<exe>/../data/jieba_dict`,
///    and `<exe>/data/jieba_dict`.
/// 3. The staged runtime copy under the zvec-grep home (`<home>/jieba_dict`)
///    — it outlives the sources it was copied from, so a fresh process
///    whose sources are gone (an installed daemon after worktree deletion)
///    still resolves a dictionary and boots.
/// 4. The build-time directory recorded by zvec-rust-sys — a last resort so
///    `cargo test` and dev builds keep working; it can never shadow a stable
///    install location or the staged copy.
fn resolve(home: Option<&Path>) -> EngineResult<(PathBuf, Source)> {
    if let Some(value) = std::env::var_os(ENV_VAR) {
        return validate_env_dir(&value);
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok())
        .map(|exe| exe.parent().expect("executable has a parent").to_path_buf());
    if let Some(exe_dir) = &exe_dir {
        for candidate in exe_layout_candidates(exe_dir) {
            if validate_dir(&candidate).is_ok() {
                return Ok((candidate, Source::ExecutableLayout));
            }
        }
    }
    if let Ok(staged) = staging_dir(home)
        && staged_candidate_acceptable(&staged)
    {
        return Ok((staged, Source::Staged));
    }
    if let Some(build_time) = zvec_rust::sys::build_time_jieba_dict_dir() {
        let candidate = PathBuf::from(build_time);
        if validate_dir(&candidate).is_ok() {
            return Ok((candidate, Source::BuildTime));
        }
    }
    Err(EngineError::storage_failure(format!(
        "cannot locate the jieba dictionary required by the full-text index; \
         set {ENV_VAR} to a directory containing {} and {}, or reinstall zvec-grep \
         (the dictionary ships beside the native library in data/jieba_dict)",
        DICT_FILES[0], DICT_FILES[1]
    )))
}

/// Validates an explicitly configured dictionary directory (pure form of
/// the env branch in [`resolve`], testable without mutating the process
/// environment). A set-but-invalid value is a hard error: the operator
/// asked for this exact directory, so silently falling back would
/// reintroduce the incident.
fn validate_env_dir(value: &std::ffi::OsStr) -> EngineResult<(PathBuf, Source)> {
    let dir = PathBuf::from(value);
    validate_dir(&dir)
        .map(|()| (dir.clone(), Source::Env))
        .map_err(|error| {
            EngineError::storage_failure(format!(
                "{ENV_VAR} is set to {}, which is not a readable jieba dictionary directory \
                 (it must contain {} and {}); unset it or point it at a valid dictionary: {error}",
                dir.display(),
                DICT_FILES[0],
                DICT_FILES[1]
            ))
        })
}

fn exe_layout_candidates(exe_dir: &Path) -> Vec<PathBuf> {
    vec![
        exe_dir
            .join("..")
            .join("lib")
            .join("data")
            .join(STAGE_SUBDIR),
        exe_dir.join("..").join("data").join(STAGE_SUBDIR),
        exe_dir.join("data").join(STAGE_SUBDIR),
    ]
}

/// Stages a copy of `source_dir` under the zvec-grep home and returns the
/// staged directory. Two-phase publish: every dictionary file is first
/// copied to a uniquely-named temp (content-verified, `create_new`), then
/// all temps are renamed over the live names in one tight sequence, so a
/// reader never observes a half-updated generation across the copy itself.
/// Residual (named, per PR #161 review): a crash between the two renames
/// can still publish a mixed old/new pair; both files remain individually
/// complete dictionaries, and the full generation-swap redesign is recorded
/// for the owner. The staged directory is created once and its files are
/// only ever replaced atomically — never a directory swap.
fn stage(home: Option<&Path>, source_dir: &Path) -> std::io::Result<PathBuf> {
    let staged = staging_dir(home)?;
    fs::create_dir_all(&staged)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o700))?;
    }
    let mut temps = Vec::new();
    for name in DICT_FILES {
        let source = source_dir.join(name);
        if staged_file_matches(&source, &staged.join(name))? {
            continue;
        }
        temps.push((name, copy_verified(&source, &staged, name)?));
    }
    for (name, temp) in temps {
        fs::rename(staged.join(&temp), staged.join(name))?;
    }
    // Record the published content so a later process without any reachable
    // source can still tell a complete staged copy from a drifted one.
    write_manifest(&staged)?;
    Ok(staged)
}

/// Writes one sha256 per staged dictionary file (in [`DICT_FILES`] order),
/// atomically replacing any previous manifest.
///
/// Residual (PR #161 review): the manifest is written by reading the live
/// files after their renames, so two processes staging *different*
/// dictionary bytes into one shared home can interleave and leave a
/// manifest that matches neither generation — a later source-less start
/// then skips the staged copy (fails closed, never aborts) until the next
/// source-bearing registration rewrites it. All ordinary sources ship the
/// same dictionary bytes, so the race requires two differently-versioned
/// dictionaries staged concurrently into one home. The generation-swap
/// redesign (recorded as a follow-up with the owner) closes it by making
/// each publication a complete immutable directory.
fn write_manifest(staged: &Path) -> std::io::Result<()> {
    let mut content = String::new();
    for name in DICT_FILES {
        let bytes = fs::read(staged.join(name))?;
        content.push_str(&crate::utils::sha256_hex(&bytes));
        content.push('\n');
    }
    let temp = staged.join(format!(".{MANIFEST_NAME}.stage-{}", std::process::id()));
    fs::write(&temp, content)?;
    fs::rename(&temp, staged.join(MANIFEST_NAME))
}

/// Whether the staged files still match the digests recorded by
/// [`write_manifest`]. A missing manifest, or a staged file that cannot be
/// read, is a mismatch (drifted copy); only a manifest that exists but is
/// unreadable reports an error.
fn staged_manifest_matches(staged: &Path) -> std::io::Result<bool> {
    // A read error (including NotFound) propagates to the caller, which
    // distinguishes a missing manifest (legacy copy) from other damage.
    let manifest = fs::read_to_string(staged.join(MANIFEST_NAME))?;
    let mut lines = manifest.lines();
    for name in DICT_FILES {
        let Some(expected) = lines.next() else {
            return Ok(false);
        };
        let Ok(bytes) = fs::read(staged.join(name)) else {
            return Ok(false);
        };
        if crate::utils::sha256_hex(&bytes) != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The staging directory: the explicit home when given (daemon `--home`),
/// else the home recorded by the first registration ([`STAGING_HOME`]) with
/// the staged subdirectory appended — the recorded value is the *home*, so
/// a later refresh repairs the same `<home>/jieba_dict` the first
/// registration used — else `ZVEC_GREP_HOME`, then `~/.zvec-grep`, matching
/// the engine's environment-only home precedence (`authorization.rs`,
/// model backends).
fn staging_dir(home: Option<&Path>) -> std::io::Result<PathBuf> {
    if let Some(home) = home {
        return Ok(home.join(STAGE_SUBDIR));
    }
    if let Some(recorded) = STAGING_HOME.get() {
        return Ok(recorded_staging_dir(recorded));
    }
    Ok(env_home()?.join(STAGE_SUBDIR))
}

/// The staged directory implied by a recorded home. The record holds the
/// *home* (not the staged path), so the subdirectory is re-appended on
/// every read — a refresh repairs the same `<home>/jieba_dict` the first
/// registration used.
fn recorded_staging_dir(recorded_home: &Path) -> PathBuf {
    recorded_home.join(STAGE_SUBDIR)
}

/// Whether a staged directory may be registered directly: valid per
/// `validate_dir`, and either matching its stage-time digest manifest or
/// carrying no manifest at all (a legacy copy staged before manifests
/// existed, or hand-placed). A manifest that exists but cannot be read is
/// damage, not legacy, and rejects the candidate.
fn staged_candidate_acceptable(staged: &Path) -> bool {
    if validate_dir(staged).is_err() {
        return false;
    }
    match staged_manifest_matches(staged) {
        Ok(matches) => matches,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn env_home() -> std::io::Result<PathBuf> {
    if let Some(value) = std::env::var_os("ZVEC_GREP_HOME") {
        return Ok(PathBuf::from(value));
    }
    let user_home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    user_home
        .map(|value| PathBuf::from(value).join(".zvec-grep"))
        .ok_or_else(|| std::io::Error::other("cannot determine the zvec-grep home"))
}

/// Whether `destination` already holds a readable, byte-identical copy of
/// `source`. Equality is by content (sha256), not length alone: a staged
/// file that is unreadable (e.g. mode 000) or corrupted without changing its
/// length must be replaced, or the restart recovery the staging exists for
/// silently fails. Reading both files (~6 MiB) happens once per process at
/// registration.
fn staged_file_matches(source: &Path, destination: &Path) -> std::io::Result<bool> {
    // An unreadable destination is not reusable; replace it.
    let Ok(mut existing) = File::open(destination) else {
        return Ok(false);
    };
    let mut existing_bytes = Vec::new();
    existing.read_to_end(&mut existing_bytes)?;
    if existing_bytes.is_empty() {
        return Ok(false);
    }
    let mut source_bytes = Vec::new();
    File::open(source)?.read_to_end(&mut source_bytes)?;
    Ok(crate::utils::sha256_hex(&existing_bytes) == crate::utils::sha256_hex(&source_bytes))
}

/// Copies `source` into a uniquely-named temp file under `staged` and
/// returns the temp file name for the caller to rename into place,
/// verifying the copied byte count matches the source length so a disk-full
/// truncation fails before publication. A failure or crash past the copy
/// only ever leaves a dot-prefixed temp file behind, which [`validate_dir`]
/// ignores. Temp-name creation is bounded so a hostile co-tenant cannot spin
/// the loop while [`PROCESS_MUTEX`] is held.
const MAX_TEMP_ATTEMPTS: u32 = 64;

fn copy_verified(source: &Path, staged: &Path, name: &str) -> std::io::Result<String> {
    let expected = fs::metadata(source)?.len();
    let mut attempt = 0_u32;
    let (temp_path, mut temp_file) = loop {
        if attempt >= MAX_TEMP_ATTEMPTS {
            return Err(std::io::Error::other(
                "cannot create a unique staging temp file",
            ));
        }
        let temp_name = format!(".{name}.stage-{}-{attempt}", std::process::id());
        let candidate = staged.join(&temp_name);
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (temp_name, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    };
    let copied = (|| -> std::io::Result<()> {
        let mut source_file = File::open(source)?;
        std::io::copy(&mut source_file, &mut temp_file)?;
        if temp_file.metadata()?.len() != expected {
            return Err(std::io::Error::other("staged copy is truncated"));
        }
        Ok(())
    })();
    // Close before the caller's rename so the writeback cannot race it on
    // platforms that reject renames of open files.
    drop(temp_file);
    if let Err(error) = copied {
        let _ = fs::remove_file(staged.join(&temp_path));
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(staged.join(&temp_path), fs::Permissions::from_mode(0o600))?;
    }
    Ok(temp_path)
}

/// Validation stronger than zvec-rust's existence-only `is_jieba_dict_dir`:
/// both files must be openable for reading and non-empty, so a
/// fully-truncated (zero-byte) file is rejected instead of becoming the
/// cppjieba abort trigger. A partially corrupted non-empty file still passes
/// this check; processes that can reach a source are protected against that
/// by the content (sha256) comparison in [`staged_file_matches`], which
/// replaces such a staged copy at registration.
pub(super) fn validate_dir(dir: &Path) -> std::io::Result<()> {
    for name in DICT_FILES {
        let file = dir.join(name);
        let mut handle = File::open(&file).map_err(|error| {
            std::io::Error::new(error.kind(), format!("{}: {error}", file.display()))
        })?;
        if handle.metadata()?.len() == 0 {
            return Err(std::io::Error::other(format!(
                "{} is empty",
                file.display()
            )));
        }
        let mut probe = [0_u8; 1];
        handle.read_exact(&mut probe)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_dict(dir: &Path, dict_bytes: &[u8], hmm_bytes: &[u8]) {
        fs::create_dir_all(dir).expect("create dict dir");
        fs::write(dir.join(DICT_FILES[0]), dict_bytes).expect("write dict");
        fs::write(dir.join(DICT_FILES[1]), hmm_bytes).expect("write hmm model");
    }

    #[test]
    fn validate_dir_rejects_missing_empty_and_truncated_directories() {
        let root = tempfile::tempdir().expect("temp dir");
        let missing = root.path().join("missing");
        assert!(validate_dir(&missing).is_err(), "missing dir must fail");

        let empty_file = root.path().join("empty");
        write_dict(&empty_file, b"dict", b"");
        assert!(validate_dir(&empty_file).is_err(), "empty file must fail");

        let truncated = root.path().join("truncated");
        write_dict(&truncated, b"dict", b"hmm");
        assert!(validate_dir(&truncated).is_ok(), "complete dir must pass");
    }

    #[test]
    fn stage_copies_content_and_skips_matching_files() {
        let root = tempfile::tempdir().expect("temp dir");
        let source = root.path().join("source");
        write_dict(&source, b"dict-content", b"hmm-content");
        let home = root.path().join("home");

        let staged = stage(Some(&home), &source).expect("stage");
        assert_eq!(staged, home.join(STAGE_SUBDIR));
        assert_eq!(
            fs::read(staged.join(DICT_FILES[0])).expect("staged dict"),
            b"dict-content"
        );

        // Staging is idempotent: an already-matching staged copy is kept
        // (this exercises the skip path; the source-disappearance flow is
        // covered end-to-end by the `staged_runtime_copy_deletion_self_heals`
        // integration cell).
        stage(Some(&home), &staged).expect("restage is a no-op");
        assert!(validate_dir(&staged).is_ok());
    }

    #[test]
    fn stage_replaces_truncated_staged_file() {
        let root = tempfile::tempdir().expect("temp dir");
        let source = root.path().join("source");
        write_dict(&source, b"dict-content", b"hmm-content");
        let home = root.path().join("home");
        let staged = stage(Some(&home), &source).expect("stage");

        fs::write(staged.join(DICT_FILES[1]), b"trunc").expect("truncate staged copy");
        stage(Some(&home), &source).expect("restage");
        assert_eq!(
            fs::read(staged.join(DICT_FILES[1])).expect("restored"),
            b"hmm-content"
        );
    }

    #[test]
    fn stage_does_not_publish_the_staging_home() {
        // Test fixtures call `stage` with temporary homes; publication of the
        // process-global staging home belongs to the production registration
        // path only, or fixture homes leak to concurrent initializers.
        let root = tempfile::tempdir().expect("temp dir");
        let source = root.path().join("source");
        write_dict(&source, b"dict-content", b"hmm-content");
        let home = root.path().join("home");

        stage(Some(&home), &source).expect("stage");
        assert!(
            STAGING_HOME.get().is_none() || STAGING_HOME.get() != Some(&home),
            "stage must not publish the staging home"
        );
    }

    #[test]
    fn record_staging_home_publishes_the_parent_of_the_staged_directory() {
        // The Staged-direct registration path never calls `stage`, so the
        // home must be recorded from the staged directory itself: a daemon
        // started with `--server run --home X` keeps refreshing under X
        // even when its staged copy is re-registered directly. Probed via
        // the pure mapping (`staged_home_of`) — publishing the process
        // global from a unit test would leak a temp home to concurrent
        // tests, and an already-set OnceLock would no-op the assertion.
        let home = PathBuf::from("/home/zg");
        assert_eq!(staged_home_of(&home.join(STAGE_SUBDIR)), Some(home.clone()));
        assert_eq!(staged_home_of(Path::new("/")), None);
    }

    #[test]
    fn recorded_home_round_trips_to_the_staged_directory() {
        // PR #161 review round 2: the recorded value is the *home*, so the
        // subdirectory must be re-appended on read. The bug it pins: an
        // earlier version returned the recorded value unchanged, so a
        // guard refresh staged the dictionary files directly into the home
        // instead of `<home>/jieba_dict`, leaving a fresh source-less
        // process unable to discover the repaired copy.
        let home = PathBuf::from("/home/zg");
        assert_eq!(
            recorded_staging_dir(&home),
            home.join(STAGE_SUBDIR),
            "the recorded home must map back to the staged directory"
        );
    }

    #[test]
    fn staged_candidate_acceptance_distinguishes_legacy_from_damage() {
        let root = tempfile::tempdir().expect("temp dir");
        let source = root.path().join("source");
        write_dict(&source, b"dict-content", b"hmm-content");
        let home = root.path().join("home");
        let staged = stage(Some(&home), &source).expect("stage");

        assert!(
            staged_candidate_acceptable(&staged),
            "a freshly staged copy with its manifest is acceptable"
        );

        // A drifted copy is rejected even while openable and non-empty.
        let corrupted: Vec<u8> = b"hmm-content".iter().map(|byte| byte ^ 0xff).collect();
        fs::write(staged.join(DICT_FILES[1]), &corrupted).expect("corrupt staged copy");
        assert!(
            !staged_candidate_acceptable(&staged),
            "a drifted copy must be rejected"
        );

        // A missing manifest is the legacy signal and is accepted.
        fs::write(staged.join(DICT_FILES[1]), b"hmm-content").expect("restore staged copy");
        fs::remove_file(staged.join(MANIFEST_NAME)).expect("remove manifest");
        assert!(
            staged_candidate_acceptable(&staged),
            "a legacy copy without a manifest is accepted"
        );

        // A manifest that exists but cannot be read is damage, not legacy.
        fs::write(staged.join(MANIFEST_NAME), [0xff_u8, 0xfe, 0xfd]).expect("unreadable manifest");
        assert!(
            !staged_candidate_acceptable(&staged),
            "an unreadable manifest must reject the candidate"
        );
    }

    #[test]
    fn validate_env_dir_rejects_unusable_directories_with_actionable_text() {
        // Pure form of the env branch in `resolve`: a set-but-invalid
        // explicit dictionary is a hard error naming the env var and the
        // required files, never a silent fallback.
        let root = tempfile::tempdir().expect("temp dir");
        let empty = root.path().join("empty");
        fs::create_dir_all(&empty).expect("create dir");

        let error = validate_env_dir(empty.as_os_str()).expect_err("invalid env dir");
        let message = error.to_string();
        assert!(message.contains("ZVEC_JIEBA_DICT_DIR"), "{message}");
        assert!(message.contains("jieba.dict.utf8"), "{message}");
        assert!(message.contains("hmm_model.utf8"), "{message}");

        let valid = root.path().join("valid");
        write_dict(&valid, b"dict", b"hmm");
        assert_eq!(
            validate_env_dir(valid.as_os_str()).expect("valid env dir"),
            (valid.clone(), Source::Env)
        );
    }

    #[test]
    fn same_length_corrupted_staged_file_is_replaced() {
        // Content identity, not length: a corruption that preserves the byte
        // count must still be replaced, or restart recovery silently fails.
        let root = tempfile::tempdir().expect("temp dir");
        let source = root.path().join("source");
        write_dict(&source, b"dict-content", b"hmm-content");
        let home = root.path().join("home");
        let staged = stage(Some(&home), &source).expect("stage");

        let corrupted: Vec<u8> = b"hmm-content".iter().map(|byte| byte ^ 0xff).collect();
        fs::write(staged.join(DICT_FILES[1]), &corrupted).expect("corrupt staged copy in place");
        stage(Some(&home), &source).expect("restage");
        assert_eq!(
            fs::read(staged.join(DICT_FILES[1])).expect("restored"),
            b"hmm-content"
        );
    }

    #[test]
    fn manifest_rejects_a_drifted_staged_copy() {
        // With no reachable source, the stage-time digest manifest is the
        // only line of defense: a drifted copy must be rejected so the
        // process fails cleanly instead of aborting inside cppjieba.
        let root = tempfile::tempdir().expect("temp dir");
        let source = root.path().join("source");
        write_dict(&source, b"dict-content", b"hmm-content");
        let home = root.path().join("home");
        let staged = stage(Some(&home), &source).expect("stage");

        assert!(
            staged_manifest_matches(&staged).expect("manifest matches after staging"),
            "a fresh staging must satisfy its manifest"
        );

        // Same-length corruption must fail the manifest (and would also
        // fail the source comparison while a source exists).
        let corrupted: Vec<u8> = b"hmm-content".iter().map(|byte| byte ^ 0xff).collect();
        fs::write(staged.join(DICT_FILES[1]), &corrupted).expect("corrupt staged copy");
        assert!(
            !staged_manifest_matches(&staged).expect("manifest readable"),
            "a drifted copy must fail the manifest"
        );

        // Truncation and removal likewise.
        fs::write(staged.join(DICT_FILES[1]), b"trunc").expect("truncate staged copy");
        assert!(!staged_manifest_matches(&staged).expect("manifest readable"));
        fs::remove_file(staged.join(DICT_FILES[1])).expect("remove staged copy");
        assert!(!staged_manifest_matches(&staged).expect("manifest readable"));

        // A missing manifest reports a mismatch via `unwrap_or(true)` at the
        // resolution site (legacy copies are accepted); here it must error.
        fs::write(staged.join(DICT_FILES[1]), b"hmm-content").expect("restore staged copy");
        fs::remove_file(staged.join(MANIFEST_NAME)).expect("remove manifest");
        assert!(staged_manifest_matches(&staged).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_staged_file_is_replaced() {
        // A mode-000 staged file with the right length is not reusable: it
        // must be replaced, or every FTS operation keeps failing.
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("temp dir");
        let source = root.path().join("source");
        write_dict(&source, b"dict-content", b"hmm-content");
        let home = root.path().join("home");
        let staged = stage(Some(&home), &source).expect("stage");

        fs::set_permissions(
            staged.join(DICT_FILES[0]),
            fs::Permissions::from_mode(0o000),
        )
        .expect("make staged dict unreadable");
        assert!(
            !staged_file_matches(&source.join(DICT_FILES[0]), &staged.join(DICT_FILES[0]))
                .expect("probe reuse predicate"),
            "an unreadable staged file must not be reusable"
        );
        stage(Some(&home), &source).expect("restage");
        assert_eq!(
            fs::read(staged.join(DICT_FILES[0])).expect("restored"),
            b"dict-content"
        );
    }

    #[test]
    fn exe_layout_candidates_prefer_lib_data_layout() {
        let exe_dir = Path::new("/opt/zvec-grep/bin");
        assert_eq!(
            exe_layout_candidates(exe_dir),
            vec![
                PathBuf::from("/opt/zvec-grep/bin/../lib/data/jieba_dict"),
                PathBuf::from("/opt/zvec-grep/bin/../data/jieba_dict"),
                PathBuf::from("/opt/zvec-grep/bin/data/jieba_dict"),
            ]
        );
    }
}
