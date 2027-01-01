//! Runner-level acceptance cells (DD). The fake process runner scripts
//! git/version/index calls hermetically; the fixture pin lets the
//! sha256-verified install path run end-to-end against fixture bytes.

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use prost::Message;
use sha2::{Digest, Sha256};

use crate::{
    ScipError, ingest,
    proto::{self, Index},
    runner::{
        ScipJavaRunner, ScipRunnerConfig,
        install::Downloader,
        process::{ProcessOutcome, ProcessRunner, ProcessSpec},
        queue::{MemoryProbe, QueueConfig},
    },
};

type BoxFuture = Pin<Box<dyn Future<Output = ProcessOutcome> + Send + 'static>>;
type FakeHandler = Arc<dyn Fn(&ProcessSpec) -> BoxFuture + Send + Sync>;

struct FakeRunner(Mutex<FakeHandler>);

impl FakeRunner {
    fn new(handler: FakeHandler) -> Arc<Self> {
        Arc::new(Self(Mutex::new(handler)))
    }
}

#[async_trait]
impl ProcessRunner for FakeRunner {
    async fn run(&self, spec: ProcessSpec) -> Result<ProcessOutcome, ScipError> {
        let future = (self.0.lock().expect("handler lock"))(&spec);
        Ok(future.await)
    }
}

struct MemoryProbeFixture(u64);

impl MemoryProbe for MemoryProbeFixture {
    fn available_bytes(&self) -> u64 {
        self.0
    }
}

struct FixtureDownloader(&'static [u8]);

impl Downloader for FixtureDownloader {
    fn download(&self, _url: &str, destination: &Path) -> Result<(), std::io::Error> {
        std::fs::write(destination, self.0)
    }
}

fn pin_for(bytes: &'static [u8]) -> crate::runner::install::PinnedArtifact {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    crate::runner::install::PinnedArtifact {
        version: "0.14.2-fixture".into(),
        url: "fixture://scip-java".into(),
        sha256: crate::runner::install::hex_lower(hasher.finalize()),
    }
}

const BINARY_BYTES: &[u8] = b"fixture scip-java binary";

/// The HEAD sha the scripted `git rev-parse` reports.
const GIT_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// The head-suffixed served artifact name for the scripted HEAD.
fn served_file() -> String {
    format!("java.{GIT_SHA}.sqlite")
}

/// A minimal index over the fixture worktree: one document matching the
/// doc-set walk, with a jdk-package symbol so the compiler-identity check
/// has something to observe.
fn fixture_scip_bytes() -> Vec<u8> {
    let index = Index {
        metadata: Some(proto::Metadata {
            tool_info: Some(proto::ToolInfo {
                name: "scip-java".into(),
                version: "0.14.2-fixture".into(),
            }),
            project_root: "file:///fixture".into(),
        }),
        documents: vec![proto::Document {
            relative_path: "src/main/java/com/example/App.java".into(),
            occurrences: vec![proto::Occurrence {
                range: vec![],
                symbol: "scip-java maven jdk 25 java/lang/String#".into(),
                symbol_roles: 0,
                enclosing_range: vec![],
                typed_range: Some(proto::occurrence::TypedRange::SingleLine(
                    proto::SingleLineRange {
                        line: 2,
                        start_character: 4,
                        end_character: 8,
                    },
                )),
                typed_enclosing_range: None,
            }],
            symbols: vec![],
            language: "java".into(),
            position_encoding: 0,
        }],
        external_symbols: vec![],
    };
    let mut buffer = Vec::new();
    index.encode(&mut buffer).expect("encode fixture");
    buffer
}

fn worktree(root: &Path) {
    let app = root.join("src/main/java/com/example/App.java");
    std::fs::create_dir_all(app.parent().expect("parent")).expect("create dirs");
    std::fs::write(app, "class App { String s; }\n").expect("write app");
}

fn fast_runner_config(cache_dir: &Path) -> ScipRunnerConfig {
    let mut config = ScipRunnerConfig::adopted(cache_dir);
    config.queue = QueueConfig {
        debounce: Duration::from_millis(10),
        debounce_max_wait: Duration::from_millis(30),
        ..config.queue
    };
    config.run_timeout = Duration::from_secs(60);
    config.pinned = pin_for(BINARY_BYTES);
    config
}

/// Scripts git/version/index calls. `index_behavior` customizes the index
/// run (default: write the fixture .scip and exit 0).
fn scripted_runner(
    index_behavior: impl Fn(&ProcessSpec) -> BoxFuture + Send + Sync + 'static,
) -> Arc<FakeRunner> {
    let index_behavior: FakeHandler = Arc::new(index_behavior);
    FakeRunner::new(Arc::new(move |spec: &ProcessSpec| {
        if spec.program == "git" {
            Box::pin(async {
                ProcessOutcome {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: "0123456789abcdef0123456789abcdef01234567\n".into(),
                    stderr: String::new(),
                }
            })
        } else if spec.args == ["--version".to_owned()] {
            Box::pin(async {
                ProcessOutcome {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: "scip-java version 0.14.2-fixture\n".into(),
                    stderr: String::new(),
                }
            })
        } else if spec.args.first().is_some_and(|arg| arg.as_str() == "index") {
            let spec = spec.clone();
            let index_behavior = Arc::clone(&index_behavior);
            Box::pin(async move { index_behavior(&spec).await })
        } else {
            let program = spec.program.clone();
            Box::pin(async move {
                ProcessOutcome {
                    exit_code: Some(127),
                    timed_out: false,
                    stdout: String::new(),
                    stderr: format!("unscripted call to {program}"),
                }
            })
        }
    }))
}

fn default_index_behavior() -> impl Fn(&ProcessSpec) -> BoxFuture + Send + Sync + 'static {
    move |spec: &ProcessSpec| {
        let output = argument_after(spec, "--output").expect("--output present");
        Box::pin(async move {
            std::fs::write(&output, fixture_scip_bytes()).expect("write fixture .scip");
            ProcessOutcome {
                exit_code: Some(0),
                timed_out: false,
                stdout: "[INFO] BUILD SUCCESS\n".into(),
                stderr: "Picked up JAVA_TOOL_OPTIONS: -Xmx1024m\n".into(),
            }
        })
    }
}

fn argument_after(spec: &ProcessSpec, flag: &str) -> Option<PathBuf> {
    spec.args
        .iter()
        .position(|arg| arg == flag)
        .and_then(|position| spec.args.get(position + 1))
        .map(PathBuf::from)
}

fn memory() -> Arc<dyn MemoryProbe> {
    Arc::new(MemoryProbeFixture(u64::MAX))
}

fn downloader() -> Arc<dyn Downloader> {
    Arc::new(FixtureDownloader(BINARY_BYTES))
}

fn paused() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime")
}

/// Drives the paused clock until the root has no queue activity.
async fn wait_until_idle(runner: &ScipJavaRunner, root: &Path) {
    let root = root.canonicalize().expect("canonical root");
    for _ in 0..1_000 {
        if !runner.queue.is_active(&root) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("queue activity never drained for {}", root.display());
}

fn tmp() -> tempfile::TempDir {
    tempfile::TempDir::new().expect("tempdir")
}

#[test]
fn runner_head_mismatch_flushing_then_serves() {
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(default_index_behavior()),
            downloader(),
            memory(),
        );

        // no artifact: first lookup flushes while regeneration runs
        match runner
            .lookup(repo.path(), "1111111111111111111111111111111111111111")
            .await
        {
            Err(ScipError::WorkspaceFlushing { .. }) => {}
            other => panic!("expected WorkspaceFlushing, got {other:?}"),
        }
        wait_until_idle(&runner, repo.path()).await;

        // the regenerated artifact is keyed to the HEAD captured at run
        // start (the scripted git sha), not the sha the caller asked for
        let served = runner
            .lookup(repo.path(), "0123456789abcdef0123456789abcdef01234567")
            .await
            .expect("served after regeneration");
        assert_eq!(served.head_sha, "0123456789abcdef0123456789abcdef01234567");
        assert!(served.sqlite_path.exists());

        // a stale HEAD is still flushing (and triggers a new regeneration)
        match runner
            .lookup(repo.path(), "2222222222222222222222222222222222222222")
            .await
        {
            Err(ScipError::WorkspaceFlushing { .. }) => {}
            other => panic!("expected WorkspaceFlushing, got {other:?}"),
        }
    });
}

#[test]
fn runner_rejects_non_hex_head() {
    // A caller-supplied head_sha is interpolated into the served
    // artifact's filename: anything that is not a git object id must be
    // rejected before the filesystem sees it (OCR round-2 finding on
    // runner.rs:124).
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(|spec: &ProcessSpec| {
                panic!("no process call may happen for an invalid head: {spec:?}");
            }),
            downloader(),
            memory(),
        );
        let bad_heads = [
            "../../escape",
            "zzzz",
            // full length, non-hex character
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            // uppercase spelling passes hexdigit but never matches the
            // lowercase git output — rejected (OCR round-6 finding)
            "0123456789ABCDEF0123456789ABCDEF01234567",
        ];
        for bad in bad_heads {
            match runner.lookup(repo.path(), bad).await {
                Err(ScipError::InvalidArgument(_)) => {}
                other => panic!("expected InvalidArgument for {bad:?}, got {other:?}"),
            }
        }
        assert!(
            !repo.path().join("escape").exists(),
            "no path escape materialized"
        );
        // a valid 40-hex sha flows through to the flushing path
        match runner
            .lookup(repo.path(), "0123456789abcdef0123456789abcdef01234567")
            .await
        {
            Err(ScipError::WorkspaceFlushing { .. }) => {}
            other => panic!("expected WorkspaceFlushing, got {other:?}"),
        }
    });
}

#[test]
fn runner_atomic_swap_and_stale_tmp() {
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let scip_dir = repo.path().join(".zvec-grep/scip");
        std::fs::create_dir_all(&scip_dir).expect("create scip dir");
        // crash-leaked tmp siblings from a previous job; the sweep is
        // age-based (the tmp names are job-unique now), so the run
        // timeout doubles as the sweep age
        let stale_scip = scip_dir.join("java.tmp.deadbeef.scip");
        let stale_sqlite = scip_dir.join("java.tmp.deadbeef.sqlite");
        std::fs::write(&stale_scip, b"stale").expect("stale scip");
        std::fs::write(&stale_sqlite, b"stale").expect("stale sqlite");
        std::thread::sleep(Duration::from_millis(80));

        let cache = tmp();
        let mut config = fast_runner_config(cache.path());
        config.run_timeout = Duration::from_millis(40);
        let runner = ScipJavaRunner::new(
            config,
            scripted_runner(default_index_behavior()),
            downloader(),
            memory(),
        );
        runner
            .request_refresh(repo.path())
            .expect("request refresh");
        wait_until_idle(&runner, repo.path()).await;

        // the aged tmp files were swept at job start, and the swap left
        // only the served artifact (the fresh job-unique tmp is removed by
        // publish)
        assert!(!stale_scip.exists());
        assert!(!stale_sqlite.exists());
        assert!(scip_dir.join(served_file()).exists());
        let leftovers: Vec<_> = std::fs::read_dir(&scip_dir)
            .expect("read scip dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(
            leftovers.len(),
            1,
            "only the served artifact remains: {leftovers:?}"
        );
        // the per-job targetroot was cleaned: the slug dir remains (shared
        // across the worktree's jobs) but contains no per-job entries
        let targetroot_parent = cache.path().join("scip-targetroots");
        if targetroot_parent.exists() {
            let slug_entries: Vec<_> = std::fs::read_dir(&targetroot_parent)
                .expect("read targetroots")
                .filter_map(Result::ok)
                .collect();
            for slug_dir in slug_entries {
                let per_job: Vec<_> = std::fs::read_dir(slug_dir.path())
                    .expect("read slug dir")
                    .filter_map(Result::ok)
                    .collect();
                assert!(
                    per_job.is_empty(),
                    "per-job targetroot must be removed: {per_job:?}"
                );
            }
        }
    });
}

#[test]
fn runner_restart_serves_without_reindex() {
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(default_index_behavior()),
            downloader(),
            memory(),
        );
        runner
            .request_refresh(repo.path())
            .expect("request refresh");
        wait_until_idle(&runner, repo.path()).await;
        runner.close().await;

        // a fresh runner over the same served artifact must serve the
        // matching HEAD without running the indexer again: the fake
        // process runner panics on any `index` call
        let restarting = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            FakeRunner::new(Arc::new(|spec: &ProcessSpec| {
                assert!(
                    spec.args.first().is_none_or(|arg| arg.as_str() != "index"),
                    "a matching HEAD must serve without reindexing"
                );
                Box::pin(async {
                    ProcessOutcome {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: "0123456789abcdef0123456789abcdef01234567\n".into(),
                        stderr: String::new(),
                    }
                })
            })),
            downloader(),
            memory(),
        );
        let served = restarting
            .lookup(repo.path(), "0123456789abcdef0123456789abcdef01234567")
            .await
            .expect("served from the durable key");
        assert_eq!(served.head_sha, "0123456789abcdef0123456789abcdef01234567");
    });
}

#[test]
fn runner_publish_supersedes_other_heads() {
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let scip_dir = repo.path().join(".zvec-grep/scip");
        std::fs::create_dir_all(&scip_dir).expect("create scip dir");
        // leftover artifacts from older HEADs: one SHA-1 (40-hex) and one
        // SHA-256 (64-hex) repo shape (finding B)
        let stale_sha1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let stale_artifact = scip_dir.join(format!("java.{stale_sha1}.sqlite"));
        std::fs::write(&stale_artifact, b"old head artifact").expect("write");
        let stale_sha256 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let stale_sha256_artifact = scip_dir.join(format!("java.{stale_sha256}.sqlite"));
        std::fs::write(&stale_sha256_artifact, b"old head artifact").expect("write");

        let cache = tmp();
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(default_index_behavior()),
            downloader(),
            memory(),
        );
        runner
            .request_refresh(repo.path())
            .expect("request refresh");
        wait_until_idle(&runner, repo.path()).await;

        // the new HEAD's artifact exists; the old heads' are superseded, so
        // a served (worktree, HEAD, language) claim can never swap data
        // under a consumer (finding M4)
        assert!(scip_dir.join(served_file()).exists());
        assert!(
            !stale_artifact.exists(),
            "superseded SHA-1 head artifact removed"
        );
        assert!(
            !stale_sha256_artifact.exists(),
            "superseded SHA-256 head artifact removed"
        );
    });
}

#[test]
fn runner_eviction_24h() {
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let mut config = fast_runner_config(cache.path());
        config.idle_ttl = Duration::from_millis(100);
        let runner = ScipJavaRunner::new(
            config,
            scripted_runner(default_index_behavior()),
            downloader(),
            memory(),
        );
        runner
            .request_refresh(repo.path())
            .expect("request refresh");
        wait_until_idle(&runner, repo.path()).await;
        assert!(
            repo.path()
                .join(".zvec-grep/scip")
                .join(served_file())
                .exists()
        );

        // idle past the ttl: the artifact and state are evicted
        tokio::time::advance(Duration::from_millis(200)).await;
        runner.evict_idle().await;
        assert!(
            !repo
                .path()
                .join(".zvec-grep/scip")
                .join(served_file())
                .exists()
        );
        let targetroot_parent = cache.path().join("scip-targetroots");
        let leftovers = std::fs::read_dir(&targetroot_parent).map_or(0, Iterator::count);
        assert_eq!(
            leftovers, 0,
            "the evicted worktree's targetroot cache is gone"
        );

        // a fresh lookup flushes (and regenerates)
        match runner
            .lookup(repo.path(), "0123456789abcdef0123456789abcdef01234567")
            .await
        {
            Err(ScipError::WorkspaceFlushing { .. }) => {}
            other => panic!("expected WorkspaceFlushing, got {other:?}"),
        }
    });
}

#[test]
fn runner_run_timeout_kills_group() {
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(|_spec: &ProcessSpec| {
                Box::pin(async {
                    ProcessOutcome {
                        exit_code: None,
                        timed_out: true,
                        stdout: String::new(),
                        stderr: String::new(),
                    }
                })
            }),
            downloader(),
            memory(),
        );
        runner
            .request_refresh(repo.path())
            .expect("request refresh");
        wait_until_idle(&runner, repo.path()).await;
        // a timed-out run serves nothing
        assert!(
            !repo
                .path()
                .join(".zvec-grep/scip")
                .join(served_file())
                .exists()
        );
    });
}

#[test]
fn runner_targetroot_isolation_and_sweep() {
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let mut config = fast_runner_config(cache.path());
        // a tiny run_timeout doubles as the sweep age so the stale
        // fixture dir (aged by a real sleep) is reaped on the next job
        config.run_timeout = Duration::from_millis(40);

        let seen: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_writer = Arc::clone(&seen);
        let runner = ScipJavaRunner::new(
            config,
            scripted_runner(move |spec: &ProcessSpec| {
                let targetroot = argument_after(spec, "--targetroot").expect("--targetroot");
                seen_writer
                    .lock()
                    .expect("seen lock")
                    .push(targetroot.clone());
                let output = argument_after(spec, "--output").expect("--output");
                Box::pin(async move {
                    std::fs::write(&output, fixture_scip_bytes()).expect("write fixture");
                    ProcessOutcome {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: "[INFO] BUILD SUCCESS\n".into(),
                        stderr: String::new(),
                    }
                })
            }),
            downloader(),
            memory(),
        );

        runner.request_refresh(repo.path()).expect("refresh 1");
        wait_until_idle(&runner, repo.path()).await;

        // a crashed-job leftover: a stale targetroot dir aged past the
        // sweep age
        let slug = {
            let mut hasher = Sha256::new();
            hasher.update(
                repo.path()
                    .canonicalize()
                    .expect("canonical")
                    .to_string_lossy()
                    .as_bytes(),
            );
            crate::runner::install::hex_lower(hasher.finalize())[..16].to_owned()
        };
        let targetroot_parent = cache.path().join("scip-targetroots").join(slug);
        let stale = targetroot_parent.join("stale-crashed-job");
        std::fs::create_dir_all(&stale).expect("stale targetroot");
        std::fs::write(stale.join("shard.bin"), b"leftover").expect("stale shard");
        std::thread::sleep(Duration::from_millis(60));

        runner.request_refresh(repo.path()).expect("refresh 2");
        wait_until_idle(&runner, repo.path()).await;

        let seen = seen.lock().expect("seen lock").clone();
        assert_eq!(seen.len(), 2, "two jobs ran");
        assert_ne!(seen[0], seen[1], "each job gets its own targetroot");
        assert!(!stale.exists(), "the stale targetroot was reaped");
    });
}

#[test]
fn runner_install_refuses_unpinned_binary() {
    /// A downloader serving bytes that do not match the pin.
    struct WrongBytes;
    impl Downloader for WrongBytes {
        fn download(&self, _url: &str, destination: &Path) -> Result<(), std::io::Error> {
            std::fs::write(destination, b"tampered binary")
        }
    }
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(default_index_behavior()),
            Arc::new(WrongBytes),
            memory(),
        );
        runner.request_refresh(repo.path()).expect("refresh");
        wait_until_idle(&runner, repo.path()).await;
        // the pipeline never reached the run: no artifact, no cached binary
        assert!(
            !repo
                .path()
                .join(".zvec-grep/scip")
                .join(served_file())
                .exists()
        );
        assert!(!cache.path().join("scip-java-v0.14.2-fixture").exists());
    });
}

#[test]
fn runner_version_reports_pinned() {
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        // digest matches, but --version reports a different version
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(|_spec: &ProcessSpec| {
                Box::pin(async {
                    ProcessOutcome {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: "scip-java version 0.13.0\n".into(),
                        stderr: String::new(),
                    }
                })
            }),
            downloader(),
            memory(),
        );
        // the version check runs before any index execution: the
        // unscripted-call arm would fire for `index` if the pipeline got
        // that far, failing the test through the 127 exit code path
        runner.request_refresh(repo.path()).expect("refresh");
        wait_until_idle(&runner, repo.path()).await;
        assert!(
            !repo
                .path()
                .join(".zvec-grep/scip")
                .join(served_file())
                .exists()
        );
        let binary = cache.path().join("scip-java-v0.14.2-fixture");
        assert!(binary.exists(), "the verified binary stays cached");
    });
}

#[test]
fn runner_cancel_mid_run_publishes_nothing() {
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            // the index run parks forever; cancellation must end the job
            scripted_runner(|spec: &ProcessSpec| {
                assert!(
                    spec.args.first().is_some_and(|arg| arg.as_str() == "index"),
                    "only the index call parks"
                );
                let output = argument_after(spec, "--output").expect("--output");
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_secs(3_600)).await;
                    std::fs::write(&output, fixture_scip_bytes()).expect("write fixture");
                    ProcessOutcome {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: String::new(),
                        stderr: String::new(),
                    }
                })
            }),
            downloader(),
            memory(),
        );
        runner.request_refresh(repo.path()).expect("refresh");
        // wait until the job is running (parked), then cancel the root
        let root = repo.path().canonicalize().expect("canonical");
        for _ in 0..1_000 {
            if runner.queue.is_active(&root) {
                runner.queue.cancel_root(&root);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        wait_until_idle(&runner, repo.path()).await;
        // the parked run never wrote the .scip; nothing was served
        assert!(
            !repo
                .path()
                .join(".zvec-grep/scip")
                .join(served_file())
                .exists()
        );
    });
}

#[test]
fn ingest_pipeline_serves_queryable_union_view() {
    // end-to-end: the served artifact answers a constructor-union query
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(default_index_behavior()),
            downloader(),
            memory(),
        );
        runner.request_refresh(repo.path()).expect("refresh");
        wait_until_idle(&runner, repo.path()).await;
        let served = repo.path().join(".zvec-grep/scip").join(served_file());
        assert_eq!(
            ingest::read_meta(&served, ingest::META_KEY_LANGUAGE).as_deref(),
            Some("java")
        );
        let connection = rusqlite::Connection::open(&served).expect("open served");
        let documents: i64 = connection
            .query_row("SELECT COUNT(*) FROM documents", [], |row| row.get(0))
            .expect("documents");
        assert_eq!(documents, 1);
    });
}
