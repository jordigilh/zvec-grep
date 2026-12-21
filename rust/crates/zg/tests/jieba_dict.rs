//! Issue #160: the jieba FTS dictionary must resolve to a stable runtime
//! location, and an unusable dictionary must fail startup (or degrade the
//! FTS route) with an actionable error instead of aborting the process
//! through cppjieba's `FATAL exp`.
//!
//! These are subprocess cells: the dictionary registration is process-global
//! state, so each cell drives a fresh `zg` process with its own environment,
//! home, and model cache.

use std::{
    fs,
    io::Read,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    user: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: TempDir::new().expect("empty workspace"),
            user: TempDir::new().expect("isolated user home"),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_at(Path::new(env!("CARGO_BIN_EXE_zg")), args)
    }

    fn command_at(&self, binary: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(binary);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("ZVEC_GREP_") {
                command.env_remove(key);
            }
        }
        command
            .env_remove("ZVEC_JIEBA_DICT_DIR")
            .current_dir(self.root.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("ZVEC_GREP_HOME", self.user.path().join("runtime"))
            .env("ZVEC_GREP_MODEL_CACHE", self.user.path().join("models"))
            .env("NO_COLOR", "1")
            .args(args);
        command
    }

    fn success(&self, args: &[&str]) -> Output {
        let output = self.command(args).output().expect("run CLI");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        output
    }

    fn index_and_query_fts(&self, needle: &str) -> Output {
        fs::write(
            self.root.path().join("source.txt"),
            format!("{needle} unrelated content\n"),
        )
        .expect("fixture source");
        self.success(&["--mode", "direct", "--fts", needle, "--no-color"])
    }

    fn home(&self) -> PathBuf {
        self.user.path().join("runtime")
    }
}

/// Copies the workspace build-time dictionary into a fresh directory so a
/// cell can point `ZVEC_JIEBA_DICT_DIR` at a private, deletable copy.
fn private_dict_copy(tag: &str) -> TempDir {
    let dir = TempDir::new().expect("dict copy");
    let source = PathBuf::from(
        zvec_rust::sys::build_time_jieba_dict_dir().expect("build-time dictionary is present"),
    );
    for name in ["jieba.dict.utf8", "hmm_model.utf8"] {
        fs::copy(source.join(name), dir.path().join(name))
            .unwrap_or_else(|error| panic!("copy {name} for {tag}: {error}"));
    }
    dir
}

/// A dictionary directory that is missing both dictionary files.
fn empty_dict_dir() -> TempDir {
    TempDir::new().expect("empty dict dir")
}

fn assert_clean_startup_failure(output: &Output) {
    // The defect this cell catches: cppjieba aborts the whole process
    // (`FATAL exp`, SIGABRT) when the configured dictionary cannot be
    // opened. A fixed build reports an actionable error and exits normally.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.code().is_some(),
        "process was killed by a signal (abort) instead of exiting: {stderr}"
    );
    assert!(
        !output.status.success(),
        "an unusable dict must fail: {stderr}"
    );
    assert!(
        stderr.contains("ZVEC_JIEBA_DICT_DIR"),
        "the error must name the environment variable: {stderr}"
    );
    assert!(
        stderr.contains("jieba.dict.utf8"),
        "the error must name the required files: {stderr}"
    );
}

#[test]
fn explicitly_configured_dict_missing_files_fails_startup_without_abort() {
    let fixture = Fixture::new();
    let dict = empty_dict_dir();
    let output = fixture
        .command(&["--mode", "direct", "--fts", "orchard", "--no-color"])
        .env("ZVEC_JIEBA_DICT_DIR", dict.path())
        .output()
        .expect("run CLI");
    assert_clean_startup_failure(&output);
}

#[test]
fn explicitly_configured_dict_directory_absent_fails_startup() {
    let fixture = Fixture::new();
    let dict = empty_dict_dir();
    let missing = dict.path().join("deleted");
    let output = fixture
        .command(&["--mode", "direct", "--fts", "orchard", "--no-color"])
        .env("ZVEC_JIEBA_DICT_DIR", &missing)
        .output()
        .expect("run CLI");
    assert_clean_startup_failure(&output);
}

#[test]
fn valid_explicit_dict_serves_full_text_search() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.path().join("source.txt"),
        "orchard unrelated content\n",
    )
    .expect("fixture source");
    let dict = private_dict_copy("valid-env");
    let output = fixture
        .command(&["--mode", "direct", "--fts", "orchard", "--no-color"])
        .env("ZVEC_JIEBA_DICT_DIR", dict.path())
        .output()
        .expect("run CLI");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "a valid explicit dictionary must serve FTS: {stderr}"
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("orchard"),
        "the FTS match must be reported"
    );
    // An explicit dictionary is authoritative; the engine must not stage or
    // rely on any other location.
    let staged = fixture.home().join("jieba_dict");
    assert!(
        !staged.exists(),
        "an explicit dictionary must not trigger staging: {stderr}"
    );
}

#[test]
fn runtime_copy_is_staged_under_home_and_serves_fts() {
    let fixture = Fixture::new();
    let output = fixture.index_and_query_fts("orchard");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("orchard"), "FTS must serve: {stdout}");

    // The defect this cell catches: without staging, the process registers
    // the build-time dictionary directly, and nothing lands under the home.
    // The staged copy is what survives build-worktree deletion.
    let staged = fixture.home().join("jieba_dict");
    for name in ["jieba.dict.utf8", "hmm_model.utf8"] {
        let file = staged.join(name);
        let len = fs::metadata(&file)
            .unwrap_or_else(|error| panic!("staged {name} must exist: {error}"))
            .len();
        assert!(len > 0, "staged {name} must not be empty");
    }
}

#[test]
fn staged_runtime_copy_deletion_self_heals() {
    let fixture = Fixture::new();
    fixture.index_and_query_fts("orchard");
    let staged = fixture.home().join("jieba_dict");
    assert!(staged.join("hmm_model.utf8").is_file(), "staged first");
    fs::remove_dir_all(&staged).expect("delete staged copy");

    // A missing staged copy must be re-staged from the resolved source and
    // keep serving FTS, never abort (the daemon cannot rely on a restart).
    let output = fixture.index_and_query_fts("orchard");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("orchard"),
        "FTS must serve after re-staging"
    );
    assert!(staged.join("hmm_model.utf8").is_file(), "re-staged");
}

/// A drifted staged copy must never abort the process — with a reachable
/// source it is re-staged cleanly. (The truly source-less rejection is
/// pinned by the `manifest_rejects_a_drifted_staged_copy` unit cell plus
/// resolution ordering: a copied binary still carries the absolute baked
/// build-time path, so a dev machine cannot construct the no-source case
/// end-to-end.)
#[test]
fn drifted_staged_copy_recovers_cleanly_with_a_reachable_source() {
    let fixture = Fixture::new();
    let output = fixture.index_and_query_fts("orchard");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("orchard"),
        "FTS must serve after staging"
    );
    let staged = fixture.home().join("jieba_dict");
    assert!(staged.join(".stage-manifest").is_file(), "manifest staged");
    // Corrupt the staged copy without changing that it is openable and
    // non-empty — exactly the shape cppjieba aborts on.
    fs::write(staged.join("hmm_model.utf8"), b"truncated").expect("corrupt staged copy");

    let output = fixture.index_and_query_fts("orchard");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && output.status.code().is_some(),
        "the drifted copy must be re-staged, not abort: {stderr}"
    );
    assert!(stdout.contains("orchard"), "FTS must serve after recovery");
    assert!(
        fs::metadata(staged.join("hmm_model.utf8"))
            .expect("restored hmm model")
            .len()
            > u64::try_from(b"truncated".len()).expect("usize fits u64"),
        "the drifted copy must have been replaced"
    );
}

/// A staged copy that differs from every reachable source must be
/// registered as-is: it is a resolution candidate *before* the build-time
/// source, so no re-staging attempt happens. Pre-fix, resolution fell
/// through to the build-time source and staging replaced the staged copy
/// with the pristine source bytes.
///
/// The CLI under test is copied (with its native library) into a temporary
/// directory whose exe-relative install layouts are all empty, so the only
/// resolvable candidates are the staged copy and the build-time source.
#[cfg(unix)]
#[test]
fn staged_copy_resolves_directly_and_is_not_restaged() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.path().join("source.txt"),
        "orchard unrelated content\n",
    )
    .expect("fixture source");

    // A private binary copy whose exe-relative layouts miss by construction.
    let source_dict =
        PathBuf::from(zvec_rust::sys::build_time_jieba_dict_dir().expect("build-time dictionary"));
    let binary_dir = fixture.root.path().join("bin");
    fs::create_dir_all(&binary_dir).expect("create binary dir");
    fs::copy(env!("CARGO_BIN_EXE_zg"), binary_dir.join("zg")).expect("copy binary");
    // The native library location comes from the build script's resolved
    // lib dir (never assume a layout relative to the dictionary): the
    // binary's `@loader_path` rpath resolves it from its own directory.
    // The name is platform-specific (`libzvec_c_api.dylib` on macOS,
    // `libzvec_c_api.so` on Linux).
    let native_library =
        PathBuf::from(env!("ZVEC_RUST_NATIVE_LIB_DIR")).join(if cfg!(target_os = "macos") {
            "libzvec_c_api.dylib"
        } else {
            "libzvec_c_api.so"
        });
    let library_name = native_library.file_name().expect("library name").to_owned();
    fs::copy(native_library, binary_dir.join(&library_name)).expect("copy native library");

    // Pre-stage a copy that differs from every reachable source by one
    // valid dict entry, so a restage (if attempted) would rewrite it.
    let staged = fixture.home().join("jieba_dict");
    fs::create_dir_all(&staged).expect("create staged dir");
    fs::copy(
        source_dict.join("hmm_model.utf8"),
        staged.join("hmm_model.utf8"),
    )
    .expect("stage hmm model");
    let mut dict = fs::read(source_dict.join("jieba.dict.utf8")).expect("read dict");
    while matches!(dict.last(), Some(b'\n' | b'\r' | b' ')) {
        dict.pop();
    }
    dict.extend_from_slice(b"\nstagedcopymarker 1 n\n");
    fs::write(staged.join("jieba.dict.utf8"), &dict).expect("stage modified dict");

    let output = fixture
        .command_at(
            &binary_dir.join("zg"),
            &["--mode", "direct", "--fts", "orchard", "--no-color"],
        )
        .output()
        .expect("run CLI");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the staged copy must serve FTS: {stderr}"
    );
    assert!(
        stdout.contains("orchard"),
        "the match must be reported: {stdout}"
    );
    assert!(
        !stderr.contains("cannot stage the jieba dictionary"),
        "resolving the staged copy must not attempt staging: {stderr}"
    );
    // The registered dictionary is the pre-staged copy itself: it still
    // holds the marker entry a restage from the build-time source would
    // have removed. Pre-fix this assertion fails (the copy is replaced).
    let staged_dict = fs::read(staged.join("jieba.dict.utf8")).expect("staged dict readable");
    assert!(
        String::from_utf8_lossy(&staged_dict).contains("stagedcopymarker"),
        "the staged copy must not have been replaced"
    );
}

#[test]
fn incomplete_staged_copy_is_rejected_and_restaged() {
    // PR #161 review: an incomplete staged copy (missing dictionary files)
    // must not resolve; the resolver must fall through to a real source and
    // complete the staged copy.
    let fixture = Fixture::new();
    fs::write(
        fixture.root.path().join("source.txt"),
        "orchard unrelated content\n",
    )
    .expect("fixture source");

    let staged = fixture.home().join("jieba_dict");
    fs::create_dir_all(&staged).expect("create staged dir");
    let source =
        PathBuf::from(zvec_rust::sys::build_time_jieba_dict_dir().expect("build-time dictionary"));
    fs::copy(source.join("hmm_model.utf8"), staged.join("hmm_model.utf8"))
        .expect("stage only the hmm model");

    let output = fixture
        .command(&["--mode", "direct", "--fts", "orchard", "--no-color"])
        .output()
        .expect("run CLI");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the completed staged copy must serve FTS: {stderr}"
    );
    assert!(
        staged.join("jieba.dict.utf8").is_file(),
        "dict must be staged"
    );
    let len = fs::metadata(staged.join("jieba.dict.utf8"))
        .expect("staged dict")
        .len();
    assert!(len > 0, "staged dict must not be empty");
}

#[test]
fn truncated_staged_copy_is_replaced_before_use() {
    let fixture = Fixture::new();
    fixture.index_and_query_fts("orchard");
    // Simulate the Dec 19 disk-full aftermath: a present but truncated file.
    fs::write(
        fixture.home().join("jieba_dict").join("hmm_model.utf8"),
        b"truncated",
    )
    .expect("truncate staged copy");
    let output = fixture.index_and_query_fts("orchard");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("orchard"),
        "FTS must serve after the truncated copy is replaced"
    );
    let mut restored = fs::File::open(fixture.home().join("jieba_dict").join("hmm_model.utf8"))
        .expect("restored hmm model");
    let mut restored_bytes = Vec::new();
    restored.read_to_end(&mut restored_bytes).expect("read");
    assert!(
        restored_bytes.len() > b"truncated".len(),
        "the truncated copy must have been replaced: {} bytes",
        restored_bytes.len()
    );
}

#[test]
fn daemon_boot_preflight_fails_fast_on_unusable_dict() {
    let fixture = Fixture::new();
    let dict = empty_dict_dir();
    let listener = TcpListener::bind("127.0.0.1:0").expect("available port");
    let address = listener.local_addr().expect("address").to_string();
    drop(listener);

    let mut child = fixture
        .command(&["--server", "run", "--listen", &address])
        .env("ZVEC_JIEBA_DICT_DIR", dict.path())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn daemon");

    // The defect this cell catches: without a boot preflight, a broken
    // dictionary aborts (or strands) a running daemon mid-flight. A fixed
    // build fails boot quickly with an actionable message.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut stderr = Vec::new();
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll daemon") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("daemon kept running with an unusable jieba dictionary");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        status.code().is_some(),
        "the daemon must exit cleanly, not abort"
    );
    assert!(!status.success(), "boot must fail on an unusable dict");
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_end(&mut stderr).expect("read daemon stderr");
    }
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(
        stderr.contains("cannot start the resident daemon"),
        "the boot error must be actionable: {stderr}"
    );
    assert!(
        stderr.contains("ZVEC_JIEBA_DICT_DIR"),
        "the boot error must name the environment variable: {stderr}"
    );
}
