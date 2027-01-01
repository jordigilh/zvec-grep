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

    /// The index was produced by a JDK that does not match the repo
    /// toolchain; the artifact is never served (R5).
    #[error(
        "compiler identity mismatch: repo toolchain requires JDK {expected}, index was built with {observed:?} (toolchain bypassed by the scip-java javac shim)"
    )]
    ToolchainBypassed {
        expected: u32,
        observed: Vec<u32>,
        worktree: PathBuf,
    },

    /// The scip-java run failed the failure predicate (R3).
    #[error("scip-java indexing failed: {reason}")]
    RunFailed {
        worktree: PathBuf,
        reason: String,
        retryable: bool,
    },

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
    /// index payload (OCR round-1 finding on runner.rs:145).
    #[error("scip background task failed: {0}")]
    WorkerFailed(String),

    /// Writing the SQLite artifact failed.
    #[error("scip sqlite write failed: {0}")]
    Sqlite(String),

    /// The queue rejected the submission (closed or saturated).
    #[error("scip job queue rejected the submission: {0}")]
    QueueClosed(String),

    /// The run exceeded its timeout and was group-killed (R8).
    #[error("scip-java run exceeded its timeout and was killed")]
    RunTimedOut { worktree: PathBuf },
}

impl ScipError {
    /// Whether a retry may succeed without operator intervention.
    #[must_use]
    pub fn retryable(&self) -> bool {
        match self {
            Self::WorkspaceFlushing { .. } | Self::RunTimedOut { .. } => true,
            Self::RunFailed { retryable, .. } => *retryable,
            Self::Io(error) => error.kind() == std::io::ErrorKind::Interrupted,
            Self::QueueClosed { .. }
            | Self::ToolchainBypassed { .. }
            | Self::InstallFailed { .. }
            | Self::Decode(_)
            | Self::Sqlite(_)
            | Self::WorkerFailed(_) => false,
        }
    }
}
