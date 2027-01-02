//! The external-process seam: group spawn, captured output, timeout and
//! group kill (DD R6/D3). `command-group` puts the unsafe where the
//! workspace's `unsafe_code = "forbid"` cannot see it.

use std::{path::PathBuf, time::Duration};

use async_trait::async_trait;
use command_group::{AsyncCommandGroup, AsyncGroupChild};
use tokio::{io::AsyncReadExt, process::Command};

use crate::ScipError;

/// One external command execution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub timeout: Duration,
}

impl ProcessSpec {
    #[must_use]
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            timeout: Duration::from_mins(15),
        }
    }

    #[must_use]
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    #[must_use]
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    #[must_use]
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// The result of one execution. `exit_code` is `None` when the process died
/// to a signal or was killed for timeout.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProcessOutcome {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

impl ProcessOutcome {
    /// True when the process exited with status 0.
    #[must_use]
    pub fn exited_zero(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out
    }
}

/// Executes [`ProcessSpec`]s. Production spawns a fresh process group and
/// kills the whole group on timeout, cancellation or abort; test doubles
/// script outcomes without spawning anything.
#[async_trait]
pub trait ProcessRunner: Send + Sync {
    async fn run(&self, spec: ProcessSpec) -> Result<ProcessOutcome, ScipError>;
}

/// Production implementation: `command-group`'s async group spawn. On unix
/// the crate's `kill_on_drop` builder flag is only honored on Windows (job
/// objects), so an explicit drop guard group-kills on every exit path —
/// timeout, cancellation, panic and normal return (the D3 invariant).
#[derive(Clone, Copy, Debug, Default)]
pub struct GroupProcessRunner;

/// Kills the whole process group when dropped without an explicit take —
/// the direct child, the forked `javac` and the `mvn` grandchildren.
struct GroupGuard {
    child: Option<AsyncGroupChild>,
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
        }
    }
}

#[async_trait]
impl ProcessRunner for GroupProcessRunner {
    async fn run(&self, spec: ProcessSpec) -> Result<ProcessOutcome, ScipError> {
        let mut command = Command::new(&spec.program);
        command.args(&spec.args);
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        // Windows: close-on-drop job object semantics; unix is covered by
        // the guard below.
        let child = command
            .group()
            .kill_on_drop(true)
            .spawn()
            .map_err(ScipError::Io)?;
        let mut guard = GroupGuard { child: Some(child) };
        let mut stdout_buffer = Vec::new();
        let mut stderr_buffer = Vec::new();
        let stdout_pipe = guard
            .child
            .as_mut()
            .expect("child present")
            .inner()
            .stdout
            .take();
        let stderr_pipe = guard
            .child
            .as_mut()
            .expect("child present")
            .inner()
            .stderr
            .take();
        let waited = tokio::time::timeout(spec.timeout, async {
            // Pipes are owned handles taken from the child: both read
            // CONCURRENTLY with the wait — a sequential drain deadlocks
            // when the child fills one pipe before exiting (a verbose
            // Maven run writes >64 KiB to stderr), and the buffers fill
            // even when the timeout drops this future mid-read.
            let stdout_read = async {
                if let Some(mut pipe) = stdout_pipe {
                    let _ = pipe.read_to_end(&mut stdout_buffer).await;
                }
            };
            let stderr_read = async {
                if let Some(mut pipe) = stderr_pipe {
                    let _ = pipe.read_to_end(&mut stderr_buffer).await;
                }
            };
            let wait_and_cleanup = async {
                let status = guard.child.as_mut().expect("child present").wait().await;
                // Direct child reaped: group-kill the remainder. Without
                // this, a lingering grandchild (forked javac, daemon JVM
                // threads) keeps the pipes open past the direct child's
                // exit — read_to_end would block until the timeout and a
                // successful run would be misreported as timed_out, and
                // the survivors would orphan. After the kill the pipes
                // close and the reads complete at EOF.
                let _ = guard.child.as_mut().expect("child present").kill();
                status
            };
            tokio::join!(stdout_read, stderr_read, wait_and_cleanup).2
        })
        .await;
        match waited {
            Ok(Ok(status)) => {
                // reaped and the group was killed inside the wait arm;
                // disarming the guard avoids a second kill of a dead group
                let _ = guard.child.take();
                Ok(ProcessOutcome {
                    exit_code: status.code(),
                    timed_out: false,
                    stdout: lossy(&stdout_buffer),
                    stderr: lossy(&stderr_buffer),
                })
            }
            Ok(Err(error)) => Err(ScipError::Io(error)),
            Err(_elapsed) => {
                // the guard drop below group-kills the still-running job;
                // the buffers keep whatever was read before the drop
                Ok(ProcessOutcome {
                    exit_code: None,
                    timed_out: true,
                    stdout: lossy(&stdout_buffer),
                    stderr: lossy(&stderr_buffer),
                })
            }
        }
    }
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_large_stderr_without_deadlock() {
        // A verbose Maven run writes more than the OS pipe buffer to
        // stderr before exiting; a sequential drain deadlocks (the child
        // blocks on the full pipe, stdout never EOFs, the run times out).
        let runner = GroupProcessRunner;
        let spec = ProcessSpec::new("sh")
            .arg("-c")
            .arg("head -c 200000 /dev/zero >&2; echo done")
            .timeout(Duration::from_secs(5));
        let outcome = runner.run(spec).await.expect("run");
        assert!(
            !outcome.timed_out,
            "the concurrent drain must not deadlock: {outcome:?}"
        );
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.stdout.trim(), "done");
        assert_eq!(outcome.stderr.len(), 200_000);
    }

    #[tokio::test]
    async fn grandchild_holding_the_pipe_cannot_misreport_success() {
        // The direct child exits 0 immediately; a backgrounded grandchild
        // inherits stdout and sleeps. Without the post-reap group-kill the
        // pipes stay open, read_to_end blocks, and the timeout fires — a
        // successful run misreported as timed_out, with the grandchild
        // orphaned.
        let marker = "sleep 987655";
        let _ = tokio::process::Command::new("pkill")
            .arg("-f")
            .arg(marker)
            .output()
            .await;
        let runner = GroupProcessRunner;
        let spec = ProcessSpec::new("sh")
            .arg("-c")
            .arg("echo done; sleep 987655 & exit 0")
            .timeout(Duration::from_secs(2));
        let start = std::time::Instant::now();
        let outcome = runner.run(spec).await.expect("run");
        assert!(
            !outcome.timed_out,
            "the direct child exited 0; the lingering grandchild must not turn it into a timeout: {outcome:?}"
        );
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.stdout.trim(), "done");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the group-kill after reap closes the pipes promptly"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        let check = tokio::process::Command::new("pgrep")
            .arg("-f")
            .arg(marker)
            .output()
            .await
            .expect("pgrep");
        assert!(
            check.stdout.is_empty(),
            "the success path must not orphan the grandchild: {}",
            String::from_utf8_lossy(&check.stdout)
        );
    }

    #[tokio::test]
    async fn runner_process_group_kill() {
        let runner = GroupProcessRunner;
        // A distinctive sleep so unrelated processes never match; pre-clean
        // any leftovers from a previously failed run of this test.
        let marker = "sleep 987654";
        let _ = tokio::process::Command::new("pkill")
            .arg("-f")
            .arg(marker)
            .output()
            .await;
        // A shell that spawns a long-lived grandchild; a direct-child kill
        // would orphan it, the group kill must not.
        let spec = ProcessSpec::new("sh")
            .arg("-c")
            .arg("echo started; sleep 987654 & sleep 987654")
            .timeout(Duration::from_millis(200));
        let start = std::time::Instant::now();
        let outcome = runner.run(spec).await.expect("run");
        assert!(outcome.timed_out);
        assert_eq!(outcome.stdout.trim(), "started");
        assert!(start.elapsed() < Duration::from_secs(5));
        // give the group kill a beat to reach the grandchildren, then prove
        // none survive
        tokio::time::sleep(Duration::from_millis(300)).await;
        let check = tokio::process::Command::new("pgrep")
            .arg("-f")
            .arg(marker)
            .output()
            .await
            .expect("pgrep");
        assert!(
            check.stdout.is_empty(),
            "orphaned processes: {}",
            String::from_utf8_lossy(&check.stdout)
        );
    }

    #[tokio::test]
    async fn captures_output_and_exit_code() {
        let runner = GroupProcessRunner;
        let outcome = runner
            .run(
                ProcessSpec::new("sh")
                    .arg("-c")
                    .arg("echo out; echo err >&2; exit 3"),
            )
            .await
            .expect("run");
        assert_eq!(outcome.exit_code, Some(3));
        assert_eq!(outcome.stdout.trim(), "out");
        assert_eq!(outcome.stderr.trim(), "err");
        assert!(!outcome.exited_zero());
    }

    #[tokio::test]
    async fn env_and_cwd_apply() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let runner = GroupProcessRunner;
        let outcome = runner
            .run(
                ProcessSpec::new("sh")
                    .arg("-c")
                    .arg("echo $ZG_SCIP_PROBE; pwd")
                    .env("ZG_SCIP_PROBE", "42")
                    .cwd(dir.path()),
            )
            .await
            .expect("run");
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.stdout.lines().next(), Some("42"));
    }

    #[tokio::test]
    async fn captures_large_stdout_without_deadlock() {
        // The stderr-side cell (captures_large_stderr_without_deadlock)
        // covers a verbose Maven run's stderr; the STDOUT arm is a
        // separate surface of the same drain. A child interleaving
        // >64 KiB writes on BOTH pipes deadlocks a sequential drain in
        // either read order: stdout-first deadlocks when the child
        // blocks on the full stderr pipe mid-stream, stderr-first
        // deadlocks on the full stdout pipe. Only a concurrent drain
        // completes. (The writer is the direct child on purpose: a
        // grandchild writer would race the post-reap group-kill, which
        // truncates its output nondeterministically.)
        let runner = GroupProcessRunner;
        let spec = ProcessSpec::new("sh")
            .arg("-c")
            .arg(
                "head -c 200000 /dev/zero; head -c 200000 /dev/zero >&2; \
                 head -c 100000 /dev/zero; echo done",
            )
            .timeout(Duration::from_secs(5));
        let outcome = runner.run(spec).await.expect("run");
        assert!(
            !outcome.timed_out,
            "the concurrent drain must hold on the stdout arm too: {outcome:?}"
        );
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.stderr.len(), 200_000);
        assert_eq!(outcome.stdout.len(), 300_005);
        assert!(outcome.stdout.ends_with("done\n"));
    }
}
