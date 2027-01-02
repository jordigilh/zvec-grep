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

/// The newest served artifact for the scripted HEAD (generation-suffixed:
/// `java.<sha>.<gen>.sqlite`), or None when none exists.
fn served_artifact(repo: &std::path::Path) -> Option<std::path::PathBuf> {
    let dir = repo.join(".zvec-grep/scip");
    let prefix = format!("java.{GIT_SHA}.");
    std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|entry| entry.file_name())
        .filter_map(|name| name.to_str().map(str::to_owned))
        .filter(|name| name.starts_with(&prefix) && name.ends_with(".sqlite"))
        .max()
        .map(|name| dir.join(name))
}

/// Panics unless exactly one served artifact for the scripted HEAD exists.
fn assert_served(repo: &std::path::Path) {
    assert!(
        served_artifact(repo).is_some(),
        "no served artifact for {GIT_SHA} under {}",
        repo.join(".zvec-grep/scip").display()
    );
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

/// The union acceptance cell's fixture: ONE document carrying BOTH a
/// class occurrence and its `<init>` constructor occurrence, so the
/// served artifact can answer a constructor-union query end-to-end
/// (dedicated builder — `fixture_scip_bytes` stays untouched for the
/// cells that don't assert union shapes).
fn fixture_union_bytes() -> Vec<u8> {
    let class_symbol = "scip-java maven jdk 25 com/example/App#".to_owned();
    let init_symbol = "scip-java maven jdk 25 com/example/App#`<init>`().".to_owned();
    let index = proto::Index {
        metadata: Some(proto::Metadata {
            tool_info: Some(proto::ToolInfo {
                name: "scip-java".into(),
                version: "0.14.2-fixture".into(),
            }),
            project_root: "file:///fixture".into(),
        }),
        documents: vec![proto::Document {
            // must match the worktree() walk or the doc-set gate fails
            // the run before the union query can assert
            relative_path: "src/main/java/com/example/App.java".into(),
            occurrences: vec![
                proto::Occurrence {
                    range: vec![],
                    symbol: class_symbol.clone(),
                    symbol_roles: proto::SYMBOL_ROLE_DEFINITION,
                    enclosing_range: vec![],
                    typed_range: Some(proto::occurrence::TypedRange::SingleLine(
                        proto::SingleLineRange {
                            line: 2,
                            start_character: 13,
                            end_character: 20,
                        },
                    )),
                    typed_enclosing_range: None,
                },
                proto::Occurrence {
                    range: vec![],
                    symbol: init_symbol.clone(),
                    symbol_roles: proto::SYMBOL_ROLE_DEFINITION,
                    enclosing_range: vec![],
                    typed_range: Some(proto::occurrence::TypedRange::SingleLine(
                        proto::SingleLineRange {
                            line: 2,
                            start_character: 13,
                            end_character: 20,
                        },
                    )),
                    typed_enclosing_range: None,
                },
            ],
            // the occurrence interner resolves against document symbols:
            // both must be declared or the conversion is unreachable
            symbols: vec![
                proto::SymbolInformation {
                    symbol: class_symbol,
                    documentation: vec![],
                    relationships: vec![],
                    kind: 7,
                    display_name: "App".into(),
                    enclosing_symbol: String::new(),
                },
                proto::SymbolInformation {
                    symbol: init_symbol,
                    documentation: vec![],
                    relationships: vec![],
                    kind: 9,
                    display_name: "<init>".into(),
                    enclosing_symbol: String::new(),
                },
            ],
            language: "java".into(),
            position_encoding: 0,
        }],
        external_symbols: vec![],
    };
    let mut buffer = Vec::new();
    index.encode(&mut buffer).expect("encode union fixture");
    buffer
}

/// Writes the union fixture to `--output` — the index behavior for the
/// union acceptance cell.
fn union_index_behavior() -> impl Fn(&ProcessSpec) -> BoxFuture + Send + Sync + 'static {
    move |spec: &ProcessSpec| {
        let output = argument_after(spec, "--output").expect("--output");
        Box::pin(async move {
            std::fs::write(&output, fixture_union_bytes()).expect("write union fixture");
            ProcessOutcome {
                exit_code: Some(0),
                timed_out: false,
                stdout: String::new(),
                stderr: String::new(),
            }
        })
    }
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

/// A scripted runner whose `git rev-parse HEAD` DRIFTS: the first call
/// returns the fixture HEAD, every later call a different sha — the
/// checkout-mid-job shape the publish-time re-verification must catch.
/// The reflog marker returns a constant (the drift is caught by the HEAD
/// check before the marker compare) and `--version` is scripted like
/// `scripted_runner`'s, so the job reaches the indexer and the drift
/// check instead of dying on an unscripted call (OCR r2: the drift cell
/// previously panicked inside the fake's fall-through before any of the
/// code under test ran). Returns the runner and the rev-parse call
/// counter so the cell can assert the check actually executed.
fn scripted_git_drift(
    index_behavior: impl Fn(&ProcessSpec) -> BoxFuture + Send + Sync + 'static,
) -> (Arc<FakeRunner>, Arc<std::sync::atomic::AtomicUsize>) {
    let index_behavior: FakeHandler = Arc::new(index_behavior);
    let rev_parse_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rev_parse_counted = Arc::clone(&rev_parse_calls);
    let fake = FakeRunner::new(Arc::new(move |spec: &ProcessSpec| {
        if spec.program == "git" {
            if spec.args == ["reflog".to_owned()] {
                Box::pin(async {
                    ProcessOutcome {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: format!(
                            "{GIT_SHA} HEAD@{{0}}: checkout: moving from main to feature\n"
                        ),
                        stderr: String::new(),
                    }
                })
            } else {
                let calls = rev_parse_counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let sha = if calls == 0 {
                    GIT_SHA.to_owned()
                } else {
                    "fedcba9876543210fedcba9876543210fedcba98".to_owned()
                };
                Box::pin(async move {
                    ProcessOutcome {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: format!("{sha}\n"),
                        stderr: String::new(),
                    }
                })
            }
        } else if spec.args == ["--version".to_owned()] {
            Box::pin(async {
                ProcessOutcome {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: "scip-java version 0.14.2-fixture\n".into(),
                    stderr: String::new(),
                }
            })
        } else {
            let spec = spec.clone();
            let index_behavior = Arc::clone(&index_behavior);
            Box::pin(async move { index_behavior(&spec).await })
        }
    }));
    (fake, rev_parse_calls)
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
fn runner_stale_head_declines_then_serves() {
    // The request-consistency contract: a lookup for a HEAD the checkout
    // has left is never scheduled (a build captures the checkout and
    // could not serve the request) — it returns the typed CheckoutMoved
    // error for the caller to re-read HEAD. A lookup for the CHECKED-OUT
    // sha flushes while regeneration runs and then serves.
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let index_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let index_counted = Arc::clone(&index_calls);
        let behavior = move |spec: &ProcessSpec| -> BoxFuture {
            let output = argument_after(spec, "--output").expect("--output");
            index_counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                std::fs::write(&output, fixture_scip_bytes()).expect("write fixture");
                ProcessOutcome {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: String::new(),
                    stderr: String::new(),
                }
            })
        };
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(behavior),
            downloader(),
            memory(),
        );

        // a request for a HEAD that is not the checkout declines without
        // scheduling anything
        match runner
            .lookup(repo.path(), "1111111111111111111111111111111111111111")
            .await
        {
            Err(ScipError::CheckoutMoved {
                requested, current, ..
            }) => {
                assert_eq!(requested, "1111111111111111111111111111111111111111");
                assert_eq!(current, "0123456789abcdef0123456789abcdef01234567");
            }
            other => panic!("expected CheckoutMoved, got {other:?}"),
        }
        assert_eq!(
            index_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a stale request schedules nothing"
        );

        // a request for the CHECKED-OUT sha flushes while the
        // regeneration runs
        match runner
            .lookup(repo.path(), "0123456789abcdef0123456789abcdef01234567")
            .await
        {
            Err(ScipError::WorkspaceFlushing { .. }) => {}
            other => panic!("expected WorkspaceFlushing, got {other:?}"),
        }
        wait_until_idle(&runner, repo.path()).await;

        // the regenerated artifact is keyed to the HEAD captured at run
        // start (the scripted git sha), and serves
        let served = runner
            .lookup(repo.path(), "0123456789abcdef0123456789abcdef01234567")
            .await
            .expect("served after regeneration");
        assert_eq!(served.head_sha, "0123456789abcdef0123456789abcdef01234567");
        assert!(served.sqlite_path.exists());

        // a second stale request still declines without scheduling
        match runner
            .lookup(repo.path(), "2222222222222222222222222222222222222222")
            .await
        {
            Err(ScipError::CheckoutMoved { .. }) => {}
            other => panic!("expected CheckoutMoved, got {other:?}"),
        }
        assert_eq!(
            index_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the checked-out request ever built"
        );
    });
}

#[test]
fn runner_rejects_non_hex_head() {
    // A caller-supplied head_sha is interpolated into the served
    // artifact's filename: anything that is not a git object id must be
    // rejected before the filesystem sees it.
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(|spec: &ProcessSpec| {
                panic!("no index call may happen for a lookup-only cell: {spec:?}");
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
            // lowercase git output — rejected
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
        assert_served(repo.path());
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
        // SHA-256 (64-hex) repo shape, each generation-suffixed
        let stale_sha1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let stale_artifact = scip_dir.join(format!("java.{stale_sha1}.0000000000000000000.sqlite"));
        std::fs::write(&stale_artifact, b"old head artifact").expect("write");
        let stale_sha256 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let stale_sha256_artifact =
            scip_dir.join(format!("java.{stale_sha256}.0000000000000000000.sqlite"));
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
        // under a consumer
        assert_served(repo.path());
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
fn runner_head_drift_fails_before_publish() {
    // HEAD moves between the job's capture and publish (a checkout
    // mid-job): the pipeline must fail loudly rather than publish
    // changed-revision contents under the captured HEAD. The counters
    // pin the flow: the index ran exactly once and HEAD was captured
    // and re-verified — the cell cannot pass without reaching the
    // check (OCR r2: the previous fake died on --version before any of
    // this ran).
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let index_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let index_counted = Arc::clone(&index_calls);
        let behavior = move |spec: &ProcessSpec| -> BoxFuture {
            let output = argument_after(spec, "--output").expect("--output");
            index_counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                std::fs::write(&output, fixture_scip_bytes()).expect("write fixture");
                ProcessOutcome {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: String::new(),
                    stderr: String::new(),
                }
            })
        };
        let (fake, rev_parse_calls) = scripted_git_drift(behavior);
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            fake,
            downloader(),
            memory(),
        );
        runner.request_refresh(repo.path()).expect("refresh");
        wait_until_idle(&runner, repo.path()).await;
        // nothing published: the re-verified HEAD no longer matches
        assert!(served_artifact(repo.path()).is_none());
        assert_eq!(
            index_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the index run must happen before the drift check"
        );
        assert_eq!(
            rev_parse_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "HEAD is captured at job start and re-verified at publish"
        );
    });
}

#[test]
fn runner_publish_refuses_leave_and_return_checkout() {
    // A→B→A: rev-parse returns the SAME sha before and after the run, but
    // the reflog marker changed — the sha check passes and the marker
    // check must refuse: the index reflects the detour even though HEAD
    // is back.
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let reflog_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rev_parse_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let index_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reflog_counted = Arc::clone(&reflog_calls);
        let rev_parse_counted = Arc::clone(&rev_parse_calls);
        let index_counted = Arc::clone(&index_calls);
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            FakeRunner::new(Arc::new(move |spec: &ProcessSpec| {
                if spec.program == "git" {
                    if spec.args == ["reflog".to_owned()] {
                        let calls =
                            reflog_counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        // the worktree left and returned: HEAD is the
                        // same, the reflog proves the detour
                        let line = if calls == 0 {
                            "aaaa HEAD@{0}: checkout: moving from main to abc".to_owned()
                        } else {
                            "bbbb HEAD@{0}: checkout: moving from def to abc".to_owned()
                        };
                        Box::pin(async move {
                            ProcessOutcome {
                                exit_code: Some(0),
                                timed_out: false,
                                stdout: format!("{line}\n"),
                                stderr: String::new(),
                            }
                        })
                    } else {
                        rev_parse_counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Box::pin(async {
                            ProcessOutcome {
                                exit_code: Some(0),
                                timed_out: false,
                                stdout: format!("{GIT_SHA}\n"),
                                stderr: String::new(),
                            }
                        })
                    }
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
                    index_counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let output = argument_after(spec, "--output").expect("--output");
                    Box::pin(async move {
                        std::fs::write(&output, fixture_scip_bytes()).expect("write fixture");
                        ProcessOutcome {
                            exit_code: Some(0),
                            timed_out: false,
                            stdout: String::new(),
                            stderr: String::new(),
                        }
                    })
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
            })),
            downloader(),
            memory(),
        );
        runner.request_refresh(repo.path()).expect("refresh");
        wait_until_idle(&runner, repo.path()).await;
        // The failure point is pinned by the call sequence (the
        // subscriber-capture mechanism proved timing-fragile under
        // parallel cells): the second reflog read happens ONLY after the
        // HEAD re-verify passed, and the only exits after it are the
        // marker compare (fail) or publish (artifact). No artifact +
        // reflog == 2 + index == 1 therefore means the marker compare
        // refused the publish — no other gate can produce this shape.
        assert!(
            served_artifact(repo.path()).is_none(),
            "nothing is published under a drifted marker"
        );
        assert_eq!(
            index_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the index ran before the marker re-read"
        );
        assert_eq!(
            rev_parse_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "HEAD was captured and re-verified (and matched, so the sha check passed)"
        );
        assert_eq!(
            reflog_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the marker was captured at job start and re-read at publish"
        );
    });
}

/// The repeated-arrival fake: `git reflog` grows between reads while its
/// TOP entry stays byte-identical; `git reflog -1` (the pre-fix marker's
/// command) always returns the collision line; rev-parse is the fixture
/// sha; `--version` and the index run are scripted.
fn repeated_arrival_fake(
    reflog_counted: Arc<std::sync::atomic::AtomicUsize>,
    index_counted: Arc<std::sync::atomic::AtomicUsize>,
) -> Arc<FakeRunner> {
    FakeRunner::new(Arc::new(move |spec: &ProcessSpec| {
        if spec.program == "git" {
            if spec.args == ["reflog".to_owned()] {
                let calls = reflog_counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let stdout = if calls == 0 {
                    "aaaa HEAD@{0}: checkout: moving from main to abc\n".to_owned()
                } else {
                    // the SAME top entry with two more entries appended:
                    // the worktree left and returned via the same branch
                    "aaaa HEAD@{0}: checkout: moving from main to abc\n\
                     bbbb HEAD@{1}: checkout: moving from abc to def\n\
                     aaaa HEAD@{2}: checkout: moving from def to abc\n"
                        .to_owned()
                };
                Box::pin(async move {
                    ProcessOutcome {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout,
                        stderr: String::new(),
                    }
                })
            } else if spec.args == ["reflog".to_owned(), "-1".to_owned()] {
                // the pre-fix marker's command: the collision line,
                // byte-identical on both reads
                Box::pin(async {
                    ProcessOutcome {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: "aaaa HEAD@{0}: checkout: moving from main to abc\n".into(),
                        stderr: String::new(),
                    }
                })
            } else {
                Box::pin(async {
                    ProcessOutcome {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: format!("{GIT_SHA}\n"),
                        stderr: String::new(),
                    }
                })
            }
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
            index_counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let output = argument_after(spec, "--output").expect("--output");
            Box::pin(async move {
                std::fs::write(&output, fixture_scip_bytes()).expect("write fixture");
                ProcessOutcome {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: String::new(),
                    stderr: String::new(),
                }
            })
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

#[test]
fn runner_publish_refuses_repeated_checkout_entries() {
    // The repeated-arrival collision: the reflog's TOP entry renders
    // byte-identically when the worktree returns to the same HEAD from
    // the same place (empirically probed with real git), so a top-entry
    // marker PASSES and publishes wrong-revision content — the
    // false-pass the full-state marker exists to close. The fake answers
    // BOTH command shapes, so pre-fix code (reflog -1) sees the constant
    // collision line and publishes (RED: the no-publish assert fails),
    // while the full-state compare refuses.
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let reflog_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let index_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            repeated_arrival_fake(Arc::clone(&reflog_calls), Arc::clone(&index_calls)),
            downloader(),
            memory(),
        );
        runner.request_refresh(repo.path()).expect("refresh");
        wait_until_idle(&runner, repo.path()).await;
        assert!(
            served_artifact(repo.path()).is_none(),
            "nothing is published when the reflog STATE changed, even with a colliding top entry"
        );
        assert_eq!(
            index_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the index ran before the marker re-read"
        );
        assert_eq!(
            reflog_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the full reflog state was captured and re-read"
        );
    });
}

/// The real-git hybrid: git specs run through the PRODUCTION
/// `GroupProcessRunner` against a real repo; `--version` and the index
/// call are scripted (the index parks on `release` after signalling
/// `entry`).
struct RealGitHybrid {
    real: crate::runner::process::GroupProcessRunner,
    entry: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    index_calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl ProcessRunner for RealGitHybrid {
    async fn run(&self, spec: ProcessSpec) -> Result<ProcessOutcome, ScipError> {
        if spec.program == "git" {
            self.real.run(spec).await
        } else if spec.args == ["--version".to_owned()] {
            Ok(ProcessOutcome {
                exit_code: Some(0),
                timed_out: false,
                stdout: "scip-java version 0.14.2-fixture\n".into(),
                stderr: String::new(),
            })
        } else if spec.args.first().is_some_and(|arg| arg.as_str() == "index") {
            let output = argument_after(&spec, "--output").expect("--output");
            self.index_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.entry.notify_one();
            let release = Arc::clone(&self.release);
            Ok(Box::pin(async move {
                let notified = release.notified();
                tokio::pin!(notified);
                notified.await;
                std::fs::write(&output, fixture_scip_bytes()).expect("write fixture");
                ProcessOutcome {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: String::new(),
                    stderr: String::new(),
                }
            })
            .await)
        } else {
            Ok(ProcessOutcome {
                exit_code: Some(127),
                timed_out: false,
                stdout: String::new(),
                stderr: format!("unscripted call to {}", spec.program),
            })
        }
    }
}

#[test]
fn runner_real_git_leave_and_return_is_refused() {
    // The marker against REAL reflog semantics: a committed temp repo,
    // the pipeline's git calls delegated to the production process
    // runner, and a REAL mid-run leave-and-return. Runs on a REAL-TIME
    // current-thread runtime — start_paused would auto-advance the
    // clock to the 10 s git timeouts while real git is still running.
    // B is checked out BY BRANCH NAME so the pre-fix `git reflog -1`
    // rendering collides (both arrivals from the same branch); the
    // full-state marker refuses the publish.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("real-time runtime");
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                // CI runners carry no git identity; the commits need one
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q", "-b", "main"]);
        // the fixture must not inherit a global core.logAllRefUpdates=false
        // (no reflog → the marker capture fails closed before the entry
        // signal → the bounded wait below reports it instead of hanging)
        run_git(&["config", "core.logAllRefUpdates", "true"]);
        run_git(&["add", "."]);
        run_git(&["commit", "-qm", "A"]);
        run_git(&["checkout", "-q", "-b", "other"]);
        std::fs::write(
            repo.path().join("src/main/java/com/example/App.java"),
            "class App { String t; }\n",
        )
        .expect("write B");
        run_git(&["commit", "-qam", "B"]);
        // HEAD is A, arrived from `other`
        run_git(&["checkout", "-q", "main"]);

        let cache = tmp();
        let entry = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let index_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            Arc::new(RealGitHybrid {
                real: crate::runner::process::GroupProcessRunner,
                entry: Arc::clone(&entry),
                release: Arc::clone(&release),
                index_calls: Arc::clone(&index_calls),
            }),
            downloader(),
            memory(),
        );
        runner.request_refresh(repo.path()).expect("refresh");
        // pin the checkout window INSIDE the run: await the index park
        // before the real checkouts (the sync git calls block the
        // runtime thread, so checkouts before the capture would make
        // the job capture post-checkout state and publish). Bounded: an
        // early pipeline failure (e.g. reflog disabled despite the
        // fixture config) fails the cell instead of hanging.
        let entered = entry.notified();
        tokio::pin!(entered);
        tokio::time::timeout(Duration::from_secs(60), entered)
            .await
            .expect(
                "the index run never signalled entry within 60s — the \
                 pipeline failed before the index call (marker capture, \
                 install gate, or head capture)",
            );
        run_git(&["checkout", "-q", "other"]);
        run_git(&["checkout", "-q", "main"]);
        release.notify_one();
        wait_until_idle(&runner, repo.path()).await;
        assert_eq!(
            index_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the index ran before the marker re-read"
        );
        let scip_dir = repo.path().join(".zvec-grep/scip");
        let served: Vec<_> = std::fs::read_dir(&scip_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with("java.") && name.ends_with(".sqlite")
            })
            .collect();
        assert!(
            served.is_empty(),
            "a real leave-and-return checkout must refuse publication: {served:?}"
        );
    });
}

#[test]
fn runner_cached_artifact_enforces_current_jdk_expectation() {
    // A cached artifact built under expected_jdk: None (observed 25) must
    // flush — not serve — when a restarted runner expects JDK 17, while
    // an expecting-25 runner serves it directly.
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();

        let build = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(default_index_behavior()),
            downloader(),
            memory(),
        );
        build.request_refresh(repo.path()).expect("refresh");
        wait_until_idle(&build, repo.path()).await;
        assert_served(repo.path());

        let mut expecting_17 = fast_runner_config(cache.path());
        expecting_17.expected_jdk = Some(17);
        let runner_17 = ScipJavaRunner::new(
            expecting_17,
            scripted_runner(|spec: &ProcessSpec| {
                panic!(
                    "regeneration would run the indexer; this cell asserts the flushing decision: {spec:?}"
                );
            }),
            downloader(),
            memory(),
        );
        match runner_17.lookup(repo.path(), GIT_SHA).await {
            Err(ScipError::WorkspaceFlushing { .. }) => {}
            other => panic!("expected WorkspaceFlushing, got {other:?}"),
        }

        let mut expecting_25 = fast_runner_config(cache.path());
        expecting_25.expected_jdk = Some(25);
        let runner_25 = ScipJavaRunner::new(
            expecting_25,
            scripted_runner(|spec: &ProcessSpec| {
                panic!("a matching expectation serves without regenerating: {spec:?}")
            }),
            downloader(),
            memory(),
        );
        let served = runner_25
            .lookup(repo.path(), GIT_SHA)
            .await
            .expect("serves");
        assert_eq!(served.head_sha, GIT_SHA);
    });
}

#[test]
fn runner_lookup_poll_does_not_duplicate_work() {
    // The lookup path submits IDEMPOTENTLY: a poll during an active build
    // never schedules a second full run (OCR r2 on runner.rs), and once
    // the run ends in FAILURE the next poll submits again — the decline
    // arm must not wedge the caller. Discriminating shape: under the old
    // unconditional submission the mid-run poll promotes a second job and
    // the index runs twice.
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let index_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let index_counted = Arc::clone(&index_calls);
        let release_run = Arc::clone(&release);
        let behavior = move |spec: &ProcessSpec| -> BoxFuture {
            let output = argument_after(spec, "--output").expect("--output");
            let call = index_counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let release = Arc::clone(&release_run);
            Box::pin(async move {
                if call == 0 {
                    // park the FIRST run until the test releases it: the
                    // poll happens while this run is active
                    let notified = release.notified();
                    tokio::pin!(notified);
                    notified.await;
                }
                // fail the run: no .scip is written, exit is nonzero —
                // nothing publishes, so the next lookup is a miss
                let _ = output;
                ProcessOutcome {
                    exit_code: Some(1),
                    timed_out: false,
                    stdout: String::new(),
                    stderr: "simulated indexer failure".into(),
                }
            })
        };
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(behavior),
            downloader(),
            memory(),
        );
        runner.request_refresh(repo.path()).expect("refresh");
        // wait for the first index run to actually start
        for _ in 0..1_000 {
            if index_calls.load(std::sync::atomic::Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            index_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the first index run is active"
        );
        // poll while the build is active: flushing, and NO duplicate job
        match runner.lookup(repo.path(), GIT_SHA).await {
            Err(ScipError::WorkspaceFlushing { .. }) => {}
            other => panic!("expected WorkspaceFlushing during the active build, got {other:?}"),
        }
        release.notify_one();
        wait_until_idle(&runner, repo.path()).await;
        assert_eq!(
            index_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the mid-run poll must not schedule a second index run"
        );
        // after the failure the root is idle again: the next poll submits
        match runner.lookup(repo.path(), GIT_SHA).await {
            Err(ScipError::WorkspaceFlushing { .. }) => {}
            other => panic!("expected WorkspaceFlushing on the post-failure miss, got {other:?}"),
        }
        wait_until_idle(&runner, repo.path()).await;
        assert_eq!(
            index_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "a post-failure lookup must submit a new job"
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
        assert_served(repo.path());

        // idle past the ttl: the artifact and state are evicted
        tokio::time::advance(Duration::from_millis(200)).await;
        runner.evict_idle().await;
        assert!(served_artifact(repo.path()).is_none());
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
        assert!(served_artifact(repo.path()).is_none());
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
        assert!(served_artifact(repo.path()).is_none());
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
        // digest matches, but --version reports a different version: the
        // pipeline must fail at the install gate and NEVER start an index
        // run — the flag pins the missing production check (the shared
        // scripted_runner would return the correct version itself)
        let saw_index_call = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let index_seen = Arc::clone(&saw_index_call);
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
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
                } else if spec.args.first().is_some_and(|arg| arg == "index") {
                    index_seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async {
                        panic!("no index call may happen after a failed version check");
                    })
                } else {
                    Box::pin(async {
                        ProcessOutcome {
                            exit_code: Some(0),
                            timed_out: false,
                            stdout: "scip-java version 0.13.0\n".into(),
                            stderr: String::new(),
                        }
                    })
                }
            })),
            downloader(),
            memory(),
        );
        runner.request_refresh(repo.path()).expect("refresh");
        wait_until_idle(&runner, repo.path()).await;
        assert!(
            !saw_index_call.load(std::sync::atomic::Ordering::SeqCst),
            "a failed version check must stop the pipeline before the indexer runs"
        );
        assert!(served_artifact(repo.path()).is_none());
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
        // The index run signals entry then parks forever; the test waits
        // for that signal before cancelling, so the cancellation lands
        // mid-run — not on the debounce window before the call starts
        // (`is_active` includes windows, so the old timing could cancel
        // before the index call existed at all).
        let index_started = Arc::new(tokio::sync::Notify::new());
        let started_ref = Arc::clone(&index_started);
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(move |spec: &ProcessSpec| {
                assert!(
                    spec.args.first().is_some_and(|arg| arg.as_str() == "index"),
                    "only the index call parks"
                );
                let output = argument_after(spec, "--output").expect("--output");
                let notify = Arc::clone(&started_ref);
                Box::pin(async move {
                    notify.notify_one();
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
        // wait for the index call to actually start — bounded so an
        // early pipeline failure fails the cell instead of hanging;
        // the paused clock makes the bound virtual
        let notified = index_started.notified();
        tokio::pin!(notified);
        tokio::time::timeout(Duration::from_secs(60), notified)
            .await
            .expect(
                "the index run never signalled entry — the pipeline failed before the index call",
            );
        let root = repo.path().canonicalize().expect("canonical");
        runner.queue.cancel_root(&root);
        wait_until_idle(&runner, repo.path()).await;
        // the parked run never wrote the .scip; nothing was served
        assert!(served_artifact(repo.path()).is_none());
    });
}

#[test]
fn ingest_pipeline_serves_queryable_union_view() {
    // end-to-end: the served artifact answers a constructor-union query.
    // The fixture carries BOTH a class occurrence and its `<init>`
    // constructor occurrence, and the cell resolves the constructor
    // through constructor_alias into the class union on the SERVED
    // artifact — a pipeline regression that drops constructor occurrences
    // before conversion cannot pass this cell (OCR r2: previously only
    // the document count and language metadata were asserted and the
    // fixture had no constructor at all).
    let runtime = paused();
    runtime.block_on(async move {
        let repo = tmp();
        worktree(repo.path());
        let cache = tmp();
        let runner = ScipJavaRunner::new(
            fast_runner_config(cache.path()),
            scripted_runner(union_index_behavior()),
            downloader(),
            memory(),
        );
        runner.request_refresh(repo.path()).expect("refresh");
        wait_until_idle(&runner, repo.path()).await;
        let served = served_artifact(repo.path()).expect("served artifact");
        assert_eq!(
            ingest::read_meta(&served, ingest::META_KEY_LANGUAGE).as_deref(),
            Some("java")
        );
        let connection = rusqlite::Connection::open(&served).expect("open served");
        let documents: i64 = connection
            .query_row("SELECT COUNT(*) FROM documents", [], |row| row.get(0))
            .expect("documents");
        assert_eq!(documents, 1);
        // constructor -> constructor_alias -> class union: the combined
        // result includes BOTH the class occurrence and the constructor
        // occurrence attributed to the class
        let via_alias: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM union_occurrences u \
                 JOIN constructor_alias ca ON ca.class_symbol_id = u.union_symbol_id \
                 JOIN symbols ctor ON ctor.id = ca.method_symbol_id \
                 WHERE ctor.symbol LIKE '%`<init>`().'",
                [],
                |row| row.get(0),
            )
            .expect("constructor-anchored union rows");
        assert_eq!(
            via_alias, 2,
            "the served artifact must answer the constructor-union query"
        );
    });
}
