//! High-level Rust API for zvec-grep.
//!
//! Create one [`ZvecGrep`] for a process and call its typed methods. Command
//! dispatch, transport envelopes and adapter composition are not part of this
//! public API.

pub mod api;
pub mod authorization;
pub mod config;

pub use zg_codegraph as codegraph;
mod domain;
mod error;
mod extraction;
mod file_selection;
mod lexical;
mod models;
mod pipelines;
mod service;
mod storage;
mod utils;
mod workspace;

use api::{
    context::{ContextOptions, ContextResult},
    index::{IndexOptions, IndexResult},
    info::{InfoOptions, InfoResult},
};

pub use error::{EngineError, EngineResult, ErrorReport, ErrorSite};

/// Resolves, stages, and registers the jieba FTS dictionary before the
/// daemon accepts requests, so a broken dictionary fails boot with an
/// actionable message instead of aborting the process mid-flight
/// (issue #160). Returns the directory the native library will use.
///
/// `home` overrides the staging directory (the daemon passes its resolved
/// home so `--server run --home X` stages under X); `None` follows
/// `ZVEC_GREP_HOME`, then `~/.zvec-grep`.
///
/// # Errors
///
/// Returns an engine error when no valid dictionary can be resolved, or an
/// explicitly configured `ZVEC_JIEBA_DICT_DIR` is set but unusable.
pub fn preflight_jieba_dict(home: Option<&std::path::Path>) -> EngineResult<std::path::PathBuf> {
    crate::storage::jieba::preflight(home)
}

/// Process-level resource counts used by resident daemon diagnostics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EngineRuntimeSnapshot {
    pub loaded_models: usize,
    pub active_model_leases: usize,
}

/// Reusable zvec-grep engine. One instance may serve multiple workspaces.
#[derive(Clone, Debug)]
pub struct ZvecGrep {
    service: service::EngineService,
}

#[allow(clippy::missing_errors_doc)]
impl ZvecGrep {
    #[must_use]
    pub fn new() -> Self {
        Self {
            service: service::EngineService::new(),
        }
    }

    pub async fn context(&self, options: ContextOptions) -> EngineResult<ContextResult> {
        self.service
            .context(options)
            .await
            .map_err(|error| error.report_here())
    }

    /// Queries an index after a resident coordinator has completed its refresh.
    /// The caller must drain delivered watcher events and wait for indexing
    /// before each call. OS notifications still in flight are outside that
    /// guarantee. No disk freshness scan is repeated here; the request's
    /// refresh policy still controls whether an active writer may be borrowed.
    pub async fn context_after_refresh(
        &self,
        options: ContextOptions,
    ) -> EngineResult<ContextResult> {
        self.service
            .context_after_refresh(options)
            .await
            .map_err(|error| error.report_here())
    }

    pub async fn index(&self, options: IndexOptions) -> EngineResult<IndexResult> {
        self.service
            .index(options)
            .await
            .map_err(|error| error.report_here())
    }

    pub async fn info(&self, options: InfoOptions) -> EngineResult<InfoResult> {
        self.service
            .info(options)
            .await
            .map_err(|error| error.report_here())
    }

    /// Compares the workspace against its persisted index manifest and
    /// returns the pending delta as workspace-relative paths (issue #171):
    /// the caller can seed an incremental index job instead of
    /// re-baselining the whole tree after a restart.
    pub async fn probe_workspace_delta(
        &self,
        root: Option<&std::path::Path>,
        signal: Option<tokio_util::sync::CancellationToken>,
        lock_timeout_ms: Option<u64>,
    ) -> EngineResult<crate::api::index::options::WorkspaceDeltaProbe> {
        self.service
            .probe_workspace_delta(root, signal, lock_timeout_ms)
            .await
            .map_err(|error| error.report_here())
    }

    /// Watches a workspace using its saved, resolved file selection.
    /// The caller owns the returned session and schedules incremental indexing.
    pub async fn watch_workspace(
        &self,
        root: &std::path::Path,
        control: &zg_host_native::TaskControl,
    ) -> EngineResult<std::sync::Arc<dyn zg_host_native::WorkspaceWatchSessionPort>> {
        use zg_host_native::WorkspaceWatcherFactoryPort;

        let info = self
            .info(InfoOptions {
                root: Some(root.to_path_buf()),
                include_status: false,
            })
            .await?;
        info.compatibility.ensure_compatible()?;
        if !info.indexed {
            return Err(EngineError::invalid_argument(
                "workspace must have an index before it can be watched",
            ));
        }
        let workspace = info
            .workspace_index
            .ok_or_else(|| EngineError::invalid_argument("workspace configuration is missing"))?;
        let mut root = file_selection::ScanPolicy::root_spec(&workspace.root, &workspace.scan)?;
        // The workspace's own index storage must never feed the watcher: its
        // writes are self-observations, not user changes. Set the owned paths
        // here (not in root_spec) so scan-only specs stay unfiltered.
        let mut owned_paths = Vec::new();
        for path in [&info.home, &info.index_path] {
            owned_paths.push(path.clone());
            if let Ok(canonical) = std::fs::canonicalize(path) {
                owned_paths.push(canonical);
            }
        }
        root.owned_paths = owned_paths;
        zg_host_native::NativeWatcherFactory::default()
            .watch(&zg_host_native::WatchRequest { root }, control)
            .await
            .map_err(pipelines::indexing::pipeline::map_host_error)
    }

    pub async fn drop_index(&self, options: InfoOptions) -> EngineResult<bool> {
        self.service
            .drop_index(options)
            .await
            .map_err(|error| error.report_here())
    }

    pub fn close(&self) {
        self.service.close();
    }

    /// Reuses index read handles between requests, closing them after 60 idle seconds.
    /// Workspace writes retire cached handles before opening writable storage.
    /// Repeated calls are idempotent; ordinary engine instances remain uncached.
    ///
    /// # Errors
    ///
    /// Returns an error if the engine is closed or cache maintenance cannot start.
    pub fn enable_read_session_cache(&self) -> EngineResult<()> {
        self.service
            .enable_read_session_cache()
            .map_err(|error| error.report_here())
    }

    #[must_use]
    pub fn runtime_snapshot(&self) -> EngineRuntimeSnapshot {
        self.service.runtime_snapshot()
    }
}

impl Default for ZvecGrep {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{EngineRuntimeSnapshot, ZvecGrep};

    #[test]
    fn fresh_engine_reports_an_empty_process_runtime() {
        assert_eq!(
            ZvecGrep::new().runtime_snapshot(),
            EngineRuntimeSnapshot {
                loaded_models: 0,
                active_model_leases: 0,
            }
        );
    }
}
