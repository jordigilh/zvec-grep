//! Typed errors for the SCIP read-path components (DD `runner/error.rs`).

use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ScipError {
    /// The served index does not match the requested `(worktree, HEAD,
    /// language)` key and a regeneration is running or queued (R7).
    #[error("workspace {worktree:?} is flushing its {language} index for HEAD {head}")]
    WorkspaceFlushing {
        worktree: PathBuf,
        language: String,
        head: String,
    },

    /// The requested HEAD is no longer the checked-out HEAD: a build
    /// would capture the checkout and could never serve the request, so
    /// nothing is scheduled and the caller re-reads HEAD (R7,
    /// request-consistency guard).
    #[error(
        "requested HEAD {requested} is not checked out at {worktree:?} (currently {current}); re-read HEAD and retry"
    )]
    CheckoutMoved {
        worktree: PathBuf,
        requested: String,
        current: String,
    },

    /// The index was produced by a JDK that does not match the repo
    /// toolchain; the artifact is never served (R5).
    #[error(
        "compiler identity mismatch for {worktree:?}: repo toolchain requires JDK {expected}, index was built with {observed:?} (toolchain bypassed by the scip-java javac shim)"
    )]
    ToolchainBypassed {
        expected: u32,
        observed: Vec<u32>,
        worktree: PathBuf,
    },

    /// The scip-java run failed the failure predicate (R3).
    #[error("scip-java indexing failed for {worktree:?}: {reason}")]
    RunFailed { worktree: PathBuf, reason: String },

    /// The pinned scip-java binary is missing or failed verification (R1).
    #[error("scip-java install failed: {reason}")]
    InstallFailed { reason: String },

    /// Reading or writing an index artifact failed.
    #[error("scip artifact io error: {0}")]
    Io(#[from] std::io::Error),

    /// The .scip payload could not be decoded.
    #[error("scip index decode failed: {0}")]
    Decode(String),

    /// A blocking worker panicked or the runtime shut down mid-task.
    /// Distinct from [`ScipError::Decode`]: nothing is wrong with the
    /// index payload.
    #[error("scip background task failed: {0}")]
    WorkerFailed(String),

    /// Writing the SQLite artifact failed.
    #[error("scip sqlite write failed: {0}")]
    Sqlite(String),

    /// The queue rejected the submission (closed or saturated).
    #[error("scip job queue rejected the submission: {0}")]
    QueueClosed(String),

    /// The job was cancelled (eviction, close, or an explicit cancel) —
    /// distinct from [`ScipError::QueueClosed`], which is only for real
    /// shutdown rejections.
    #[error("the scip-java indexing job was cancelled")]
    JobCancelled,

    /// The run exceeded its timeout and was group-killed (R8).
    #[error("scip-java run exceeded its timeout and was killed")]
    RunTimedOut { worktree: PathBuf },

    /// A caller-supplied argument has an invalid shape: a non-hex
    /// `head_sha` must never reach the filesystem path.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}
