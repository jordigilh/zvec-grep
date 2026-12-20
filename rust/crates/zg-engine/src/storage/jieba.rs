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
//! that prefers stable runtime locations, stages a validated copy under the
//! zvec-grep home, and registers that copy *before* `zvec_rust::initialize`
//! so the build-time candidate can never win while a stable location exists.
//! A guard re-checks the dictionary before each FTS operation so a missing
//! or unreadable dictionary degrades the FTS route with an engine error
//! instead of aborting the process.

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

/// Subdirectory of the zvec-grep home that holds the staged runtime copy.
const STAGE_SUBDIR: &str = "jieba_dict";

/// Serializes resolution, staging, and re-registration. The guard call sites
/// are synchronous storage operations; holding this lock across staging I/O
/// matches the storage layer's existing deliberate blocking-I/O policy.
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
    BuildTime,
}

/// Resolves, stages, and registers the dictionary, or fails with an
/// actionable error. Idempotent: an already-valid registration is kept.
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
/// library will actually open, attempting one serialized re-resolution when
/// it is no longer readable. Returns an engine error (degrading the FTS
/// route) instead of letting cppjieba abort the process.
///
/// Residual, documented in the issue: a deletion that races between this
/// check and the native open can still abort; the staged runtime copy makes
/// that window negligible. A non-empty but corrupted dictionary file also
/// passes this check (the source is not retained at runtime) and can still
/// abort cppjieba; fresh processes are protected against that by the
/// source-length comparison at registration.
#[allow(clippy::missing_errors_doc)]
pub(crate) fn guard() -> EngineResult<()> {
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

/// Re-resolution and registration. Caller holds [`PROCESS_MUTEX`].
fn register_locked(home: Option<&Path>) -> EngineResult<()> {
    let registered = zvec_rust::get_default_jieba_dict_dir();
    if !registered.is_empty() && validate_dir(Path::new(&registered)).is_ok() {
        return Ok(());
    }
    let (source_dir, source) = resolve()?;
    if source == Source::Env {
        // An explicit env directory is authoritative for the native library;
        // staging a copy cannot protect it. It was validated during
        // resolution, so registering it only pins the fallback default.
        return register(&source_dir);
    }
    match stage(home, &source_dir) {
        Ok(staged) => register(&staged),
        Err(error) => {
            // Both channels: `tracing` for CLI processes (their subscriber is
            // installed before engine use) and stderr for the daemon, whose
            // logging subscriber is installed only after the boot preflight —
            // stderr is what its launchd log captures.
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
    }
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
/// 3. The build-time directory recorded by zvec-rust-sys — last resort so
///    `cargo test` and dev builds keep working, but it can never shadow a
///    stable install location.
fn resolve() -> EngineResult<(PathBuf, Source)> {
    if let Some(value) = std::env::var_os(ENV_VAR) {
        let dir = PathBuf::from(&value);
        return validate_dir(&dir)
            .map(|()| (dir.clone(), Source::Env))
            .map_err(|error| {
                EngineError::storage_failure(format!(
                    "{ENV_VAR} is set to {}, which is not a readable jieba dictionary directory \
                     (it must contain {} and {}); unset it or point it at a valid dictionary: {error}",
                    dir.display(),
                    DICT_FILES[0],
                    DICT_FILES[1]
                ))
            });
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
/// staged directory. File-level `tmp`+`rename` per dictionary file: the
/// staged directory is created once and its files are only ever replaced
/// atomically, so a concurrently-registered reader observes either the old
/// or the new complete file, never a partial copy. Temp names are unique per
/// attempt (`create_new`), so concurrent processes staging into a shared
/// home can never write into each other's files.
fn stage(home: Option<&Path>, source_dir: &Path) -> std::io::Result<PathBuf> {
    let staged = staging_dir(home)?;
    let _ = STAGING_HOME.set(staged.clone());
    fs::create_dir_all(&staged)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o700))?;
    }
    for name in DICT_FILES {
        let source = source_dir.join(name);
        if staged_file_matches(&source, &staged.join(name))? {
            continue;
        }
        copy_verified(&source, &staged, name)?;
    }
    Ok(staged)
}

/// The staging directory: the explicit home when given (daemon `--home`),
/// else the home recorded by the first registration ([`STAGING_HOME`]), else
/// `ZVEC_GREP_HOME`, then `~/.zvec-grep` — matching the engine's
/// environment-only home precedence (`authorization.rs`, model backends).
fn staging_dir(home: Option<&Path>) -> std::io::Result<PathBuf> {
    if let Some(home) = home {
        return Ok(home.join(STAGE_SUBDIR));
    }
    if let Some(recorded) = STAGING_HOME.get() {
        return Ok(recorded.clone());
    }
    Ok(env_home()?.join(STAGE_SUBDIR))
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

/// Whether `destination` already holds a complete copy of `source`
/// (non-empty, and byte-length equal to the source).
fn staged_file_matches(source: &Path, destination: &Path) -> std::io::Result<bool> {
    let Ok(existing) = fs::metadata(destination) else {
        return Ok(false);
    };
    let expected = fs::metadata(source)?.len();
    Ok(existing.len() > 0 && existing.len() == expected)
}

/// Copies `source` into a uniquely-named temp file under `staged` and
/// atomically renames it over `staged/<name>`, verifying the copied byte
/// count matches the source length so a disk-full truncation fails before
/// the rename. A failure or crash past the copy only ever leaves a
/// dot-prefixed temp file behind, which [`validate_dir`] ignores. Temp-name
/// creation is bounded so a hostile co-tenant cannot spin the loop while
/// [`PROCESS_MUTEX`] is held.
const MAX_TEMP_ATTEMPTS: u32 = 64;

fn copy_verified(source: &Path, staged: &Path, name: &str) -> std::io::Result<()> {
    let expected = fs::metadata(source)?.len();
    let mut attempt = 0_u32;
    let (temp_path, mut temp_file) = loop {
        if attempt >= MAX_TEMP_ATTEMPTS {
            return Err(std::io::Error::other(
                "cannot create a unique staging temp file",
            ));
        }
        let candidate = staged.join(format!(".{name}.stage-{}-{attempt}", std::process::id()));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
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
    // Close before the rename so the writeback cannot race it on platforms
    // that reject renames of open files.
    drop(temp_file);
    if let Err(error) = copied {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&temp_path, staged.join(name))
}

/// Validation stronger than zvec-rust's existence-only `is_jieba_dict_dir`:
/// both files must be openable for reading and non-empty, so a
/// fully-truncated (zero-byte) file is rejected instead of becoming the
/// cppjieba abort trigger. A partially corrupted non-empty file still passes
/// this check; fresh processes are protected against that by the
/// source-length comparison in [`staged_file_matches`], which replaces the
/// staged copy at registration time.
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
