//! MCP transport adapter for the public agent and full toolsets.
//!
//! This crate owns MCP schemas and formatting only. It translates tool input
//! into typed requests executed by the engine or the resident workspace provider.

mod consent;
mod request;
mod request_log;
mod rg_format;
mod search_format;

pub use request_log::{REQUEST_RECORD_SCHEMA_VERSION, RequestRecord, RequestRecorder};

pub use search_format::SearchPreview;

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use chrono::{DateTime, Local, NaiveDate, TimeZone};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    handler::server::{router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerInfo,
    },
    service::RequestContext,
    tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use zg_cli::parse_managed_rg_args;
use zg_engine::{
    EngineError, ErrorReport, ErrorSite, ZvecGrep,
    api::{
        context::{
            ContextOptions, ContextResult,
            options::{
                ContextRoute, ContextRouteMode, FileCategory, FileFormat, QueryFilter,
                RefreshPolicy, SymbolType,
            },
            result::{ContentRange, MatchedBy},
        },
        index::{
            IndexOptions,
            options::{
                Device, EmbeddingModelSpec, GlobRule, ScanRules, ScanRulesUpdate,
                deserialize_optional_update,
            },
        },
        info::{
            InfoOptions, InfoResult,
            result::{IndexCompatibility, InfoSource, WorkspaceIndexPolicy},
        },
    },
};

pub const AGENT_TOOL_NAME: &str = "zvec_grep_search";
pub const AGENT_TOOL_NAMES: [&str; 11] = [
    "zvec_grep_callgraph_blast_radius",
    "zvec_grep_callgraph_cluster",
    "zvec_grep_callgraph_communities",
    "zvec_grep_callgraph_shortest_path",
    "zvec_grep_codegraph_affected",
    "zvec_grep_codegraph_capabilities",
    "zvec_grep_codegraph_explain",
    "zvec_grep_codegraph_neighbors",
    "zvec_grep_codegraph_node",
    "zvec_grep_codegraph_relation_path",
    AGENT_TOOL_NAME,
];
pub const FULL_TOOL_NAMES: [&str; 16] = [
    "zvec_grep_callgraph_blast_radius",
    "zvec_grep_callgraph_cluster",
    "zvec_grep_callgraph_communities",
    "zvec_grep_callgraph_shortest_path",
    "zvec_grep_codegraph_affected",
    "zvec_grep_codegraph_capabilities",
    "zvec_grep_codegraph_explain",
    "zvec_grep_codegraph_neighbors",
    "zvec_grep_codegraph_node",
    "zvec_grep_codegraph_relation_path",
    "zvec_grep_index",
    "zvec_grep_index_drop",
    "zvec_grep_index_status",
    "zvec_grep_rg",
    "zvec_grep_search",
    "zvec_grep_server_status",
];

macro_rules! workspace_evidence_rules {
    () => { concat!(
        "- Use the current workspace as the evidence source when the user asks about local material, prior context establishes it as relevant, or the question concerns how the current project works—even if the workspace is not mentioned explicitly.\n",
        "- A workspace may contain any mix of code, documents, configuration, and data.\n",
        "- Do not use workspace retrieval for unrelated open-world questions, current external facts, or web content that does not depend on local evidence.\n",
    ) };
}

macro_rules! search_routing_rules {
    ($exact:literal, $focused:literal) => { concat!(
        "- Use ", $exact, " first only when exact lookup alone is sufficient, such as locating one definition, literal, filename, configuration key, error message, regex match, or exhaustive occurrence list.\n",
        "- Use zvec_grep_search first when wording or location is unknown, or when the answer requires architecture, lifecycle, call relationships, dependencies, data or control flow, design rationale, comparison, or synthesis across files or components.\n",
        "- When user-provided or verified exact symbols are present but the answer spans multiple files, components, stages, implementations, or relationships, treat the task as mixed: call zvec_grep_search with the semantic intent and those anchors, then use ", $focused, " for focused verification.\n",
        "- For a semantic or mixed workspace task, start discovery with focused zvec_grep_search before broad file discovery.\n",
        "- Preserve the question's concepts, relationships, and constraints from the user request and established context in semantic queries. Treat inferred names as supplemental hypotheses, not replacements for or constraints on the stated intent.\n",
        "- `query` creates one primary hybrid FTS-plus-vector group; `queries` creates one or more primary hybrid groups; `fts` and `vector` add supplemental lexical-only or semantic-only route groups. These are retrieval routes, not hard constraints. Without `fuse`, the response is one deduplicated and reranked list with query-group metadata; set `fuse: true` to collapse every group into one ranked search plan.\n",
        "- For a fused mixed search, use arguments such as {\"root\":\"/absolute/workspace\",\"query\":\"how are results ranked and fused\",\"fts\":[\"RRF\",\"score\"],\"fuse\":true}.\n",
        "- Search results include bounded source snippets by default. Set preview: \"full\" for all available content of each retrieved item; this does not retrieve the entire file or change ranking. Treat sufficient returned content as already-read evidence, and open only the cited file or range when a required detail falls outside it.\n",
        "- If semantic retrieval remains irrelevant, fall back to ", $exact, ".\n",
        "- Stop searching once the available evidence is sufficient for the requested task. Continue only to resolve a material gap or ambiguity; do not repeat similar searches or broaden the investigation merely to reconfirm what is already established.\n",
        "- Do not launch a sub-agent solely to locate workspace material.\n",
    ) };
}

pub const AGENT_INSTRUCTIONS: &str = concat!(
    "Use zvec-grep with these workspace retrieval rules:\n",
    workspace_evidence_rules!(),
    search_routing_rules!("native Grep or rg", "Read, Grep, or rg"),
    "- Every workspace operation requires an absolute root path visible to the daemon.\n",
    "- Read freshness and background_refresh directly from zvec_grep_search responses without a status preflight.\n",
    "- When results are served_from_current_index, use them immediately when they are sufficient; do not perform extra diagnostics merely because a background refresh is active.\n",
    "- When an index is missing and literal or regex search can answer the task, use native Grep or rg. Creating or rebuilding a persistent index requires explicit user authorization.",
);

pub const FULL_INSTRUCTIONS: &str = concat!(
    "Use zvec-grep with these workspace retrieval and lifecycle rules:\n",
    workspace_evidence_rules!(),
    search_routing_rules!("zvec_grep_rg", "Read or zvec_grep_rg"),
    "- Every workspace operation requires an absolute root path visible to the daemon.\n",
    "- Use the zvec_grep_* tools directly for workspace search, status, indexing, deletion, and exhaustive lexical search.\n",
    "- Use freshness and background_refresh from zvec_grep_search without a status preflight; call zvec_grep_index_status only for a missing index, failed or cancelled indexing, diagnostics, or explicit progress monitoring.\n",
    "- When results are served_from_current_index, use them immediately when they are sufficient; do not call status merely because a background refresh is active.\n",
    "- Call zvec_grep_index only when persistent indexing or index deletion is explicitly requested. Never silently create, rebuild, or drop an index.\n",
    "- For a new index, use a user-selected embedding or omit it only when a server default model is known; never guess a model.\n",
    "- zvec_grep_index wait defaults to false; poll zvec_grep_index_status for background progress and set wait to true only when completion is required before continuing.\n",
    "- Use zvec_grep_index with drop: true, or zvec_grep_index_drop, only when index deletion is explicitly requested.\n",
    "- Call zvec_grep_server_status only for daemon diagnostics, not before ordinary searches.",
);

const MAX_QUERY_GROUPS: usize = 32;
const MAX_QUERY_CHARS: usize = 4_000;
const MAX_PATH_FILTERS: usize = 128;
const MAX_PATH_CHARS: usize = 1_024;
const MAX_SEARCH_LIMIT: usize = 50;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolset {
    #[default]
    Agent,
    Full,
}

impl fmt::Display for McpToolset {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Agent => "agent",
            Self::Full => "full",
        })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServerStatusSnapshot {
    pub version: String,
    pub uptime_ms: u64,
    pub shutting_down: bool,
    pub active_runtimes: usize,
    pub queued_jobs: usize,
    pub running_jobs: usize,
    pub loaded_models: usize,
    pub active_model_leases: usize,
}

pub trait ServerStatusProvider: Send + Sync {
    fn snapshot(&self) -> ServerStatusSnapshot;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexOperationState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexOperationError {
    pub report: ErrorReport,
    pub retryable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexOperationResult {
    pub root: PathBuf,
    pub job_id: String,
    pub state: IndexOperationState,
    pub reused: bool,
    pub error: Option<IndexOperationError>,
    pub result: Option<zg_engine::api::index::IndexResult>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexRuntimeSnapshot {
    pub index_status: Option<zg_engine::api::info::result::IndexStatusSnapshot>,
    pub completion_baseline: Option<zg_engine::api::info::result::IndexStatusSnapshot>,
    pub watcher_active: bool,
    pub dirty_revision: u64,
    pub indexed_revision: u64,
    pub active_job_id: Option<String>,
    pub job_state: Option<IndexOperationState>,
    pub progress: Option<zg_engine::api::index::progress::IndexProgress>,
    pub error: Option<IndexOperationError>,
}

#[async_trait]
pub trait IndexOperationProvider: Send + Sync {
    async fn submit_index(
        &self,
        options: IndexOptions,
        wait: bool,
    ) -> Result<IndexOperationResult, EngineError>;

    async fn drop_index(&self, options: InfoOptions) -> Result<bool, EngineError>;

    async fn info(
        &self,
        engine: &ZvecGrep,
        options: InfoOptions,
    ) -> Result<InfoResult, EngineError> {
        engine.info(options).await
    }

    async fn search(
        &self,
        engine: &ZvecGrep,
        request: ContextOptions,
    ) -> Result<ContextResult, EngineError> {
        engine.context(request).await
    }

    fn runtime_snapshot(&self, _root: &Path) -> Option<IndexRuntimeSnapshot> {
        None
    }
}

struct DirectIndexOperationProvider {
    engine: Arc<ZvecGrep>,
}

#[async_trait]
impl IndexOperationProvider for DirectIndexOperationProvider {
    async fn submit_index(
        &self,
        options: IndexOptions,
        _wait: bool,
    ) -> Result<IndexOperationResult, EngineError> {
        let root = request_root(options.root.as_deref());
        let result = self.engine.index(options).await?;
        Ok(IndexOperationResult {
            root,
            job_id: uuid::Uuid::new_v4().to_string(),
            state: IndexOperationState::Succeeded,
            reused: false,
            error: None,
            result: Some(result),
        })
    }

    async fn drop_index(&self, options: InfoOptions) -> Result<bool, EngineError> {
        self.engine.drop_index(options).await
    }
}

#[derive(Clone)]
pub struct ZvecGrepMcpServer {
    engine: Arc<ZvecGrep>,
    index_operations: Arc<dyn IndexOperationProvider>,
    status: Option<Arc<dyn ServerStatusProvider>>,
    toolset: McpToolset,
    codegraph_cache: Arc<CodeGraphIndexCache>,
    router: ToolRouter<Self>,
    consent_state: Arc<consent::ContinuationState>,
    /// Per-request recorder (issue #114): the daemon installs a rotated
    /// JSONL writer; direct servers run without one.
    request_recorder: Option<Arc<dyn RequestRecorder>>,
}

#[derive(Default)]
struct CodeGraphIndexCache {
    indexes: Mutex<HashMap<PathBuf, CachedCodeGraphIndex>>,
}

#[derive(Clone)]
struct CachedCodeGraphIndex {
    source_stamps: BTreeMap<String, zg_engine::codegraph::CodeGraphSourceStamp>,
    index: Arc<zg_engine::codegraph::CallGraphIndex>,
}

impl ZvecGrepMcpServer {
    #[must_use]
    /// Direct engine adapter without daemon watchers or background scheduling.
    pub fn agent_direct(engine: Arc<ZvecGrep>) -> Self {
        Self::build(engine, McpToolset::Agent, None)
    }

    #[must_use]
    pub fn agent_with_index_operations(
        engine: Arc<ZvecGrep>,
        index_operations: Arc<dyn IndexOperationProvider>,
    ) -> Self {
        Self::build_with_index_operations(engine, McpToolset::Agent, None, index_operations)
    }

    #[must_use]
    /// Direct engine adapter without daemon watchers or background scheduling.
    pub fn full_direct(engine: Arc<ZvecGrep>, status: Arc<dyn ServerStatusProvider>) -> Self {
        Self::build(engine, McpToolset::Full, Some(status))
    }

    #[must_use]
    pub fn full_with_index_operations(
        engine: Arc<ZvecGrep>,
        status: Arc<dyn ServerStatusProvider>,
        index_operations: Arc<dyn IndexOperationProvider>,
    ) -> Self {
        Self::build_with_index_operations(engine, McpToolset::Full, Some(status), index_operations)
    }

    fn build(
        engine: Arc<ZvecGrep>,
        toolset: McpToolset,
        status: Option<Arc<dyn ServerStatusProvider>>,
    ) -> Self {
        let index_operations: Arc<dyn IndexOperationProvider> =
            Arc::new(DirectIndexOperationProvider {
                engine: Arc::clone(&engine),
            });
        Self::build_with_index_operations(engine, toolset, status, index_operations)
    }

    fn build_with_index_operations(
        engine: Arc<ZvecGrep>,
        toolset: McpToolset,
        status: Option<Arc<dyn ServerStatusProvider>>,
        index_operations: Arc<dyn IndexOperationProvider>,
    ) -> Self {
        let mut router = Self::tool_router();
        if toolset == McpToolset::Full {
            let search = router.map.get_mut(AGENT_TOOL_NAME).expect("search route");
            search.attr.description = search.attr.description.as_ref().map(|description| {
                description
                    .replace("Use native Grep or rg instead", "Use zvec_grep_rg instead")
                    .replace(
                        "from the response without a status preflight",
                        "from the response",
                    )
                    .into()
            });
        }
        if toolset == McpToolset::Agent {
            for name in FULL_TOOL_NAMES {
                if !AGENT_TOOL_NAMES.contains(&name) {
                    router.disable_route(name);
                }
            }
        }
        Self {
            engine,
            index_operations,
            status,
            toolset,
            codegraph_cache: Arc::new(CodeGraphIndexCache::default()),
            router,
            consent_state: Arc::new(consent::ContinuationState::default()),
            request_recorder: None,
        }
    }

    /// Installs a per-request recorder (issue #114). The recorder is
    /// observability only: it never changes a call's outcome.
    #[must_use]
    pub fn with_request_recorder(mut self, recorder: Arc<dyn RequestRecorder>) -> Self {
        self.request_recorder = Some(recorder);
        self
    }

    /// The tool-call body behind the recording wrapper: argument validation,
    /// consent gating, then routing.
    async fn call_tool_validated(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Some(arguments) = &request.arguments {
            for (field, value) in arguments {
                if value.is_null()
                    && !(request.name == "zvec_grep_index"
                        && matches!(field.as_str(), "maxDepth" | "maxFileSizeBytes"))
                {
                    return Err(ErrorData::invalid_params(
                        format!("{field} cannot be null; omit the field to use its default"),
                        None,
                    ));
                }
                if matches!(request.name.as_ref(), AGENT_TOOL_NAME | "zvec_grep_index") {
                    if field == "insensitiveGlobs" {
                        return Err(ErrorData::invalid_params(
                            r#"use globs with caseInsensitive on each rule, e.g. [{"pattern":"*.rs","caseInsensitive":true}]"#,
                            None,
                        ));
                    }
                    if field == "globs"
                        && !value.as_array().is_some_and(|rules| {
                            rules.iter().all(serde_json::Value::is_object)
                                || rules.iter().all(serde_json::Value::is_string)
                        })
                    {
                        return Err(ErrorData::invalid_params(
                            r#"globs must be an array of strings or an array of rule objects, e.g. ["src/**"] or [{"pattern":"src/**"}]"#,
                            None,
                        ));
                    }
                }
                if let Some(example) = list_argument_example(&request.name, field) {
                    if !value
                        .as_array()
                        .is_some_and(|items| items.iter().all(serde_json::Value::is_string))
                    {
                        return Err(ErrorData::invalid_params(
                            format!("{field} must be an array of strings, e.g. {example}"),
                            None,
                        ));
                    }
                    continue;
                }
                if request.name == "zvec_grep_search"
                    && matches!(
                        field.as_str(),
                        "hidden"
                            | "noIgnore"
                            | "ignoreFiles"
                            | "maxDepth"
                            | "maxFileSizeBytes"
                            | "follow"
                    )
                {
                    return Err(ErrorData::invalid_params(
                        format!(
                            "{field} configures scanning; use zvec_grep_index to change the indexed scope"
                        ),
                        None,
                    ));
                }
            }
        }
        if self
            .router
            .list_all()
            .iter()
            .any(|tool| tool.name == request.name)
        {
            match self.consent_state.prepare(&request, &mut context) {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => {}
                Err(error) => return Err(error),
            }
        }
        self.router
            .call(ToolCallContext::new(self, request, context))
            .await
    }

    async fn codegraph_index(
        &self,
        root: PathBuf,
    ) -> Result<Arc<zg_engine::codegraph::CallGraphIndex>, String> {
        let root = root
            .canonicalize()
            .map_err(|error| format!("resolve codegraph root {}: {error}", root.display()))?;
        let cached = self
            .codegraph_cache
            .indexes
            .lock()
            .map_err(|_| "codegraph cache lock is poisoned".to_owned())?
            .get(&root)
            .cloned();
        let scan_root = root.clone();
        let source_stamps = tokio::task::spawn_blocking(move || {
            zg_engine::codegraph::codegraph_source_stamps(&scan_root)
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| format!("codegraph freshness scan failed: {error}"))??;
        if let Some(cached) = cached
            && cached.source_stamps == source_stamps
        {
            return Ok(cached.index);
        }

        let refresh_root = root.clone();
        let artifact = tokio::task::spawn_blocking(move || {
            let (_, artifact) = zg_engine::codegraph::refresh_codegraph(&refresh_root)
                .map_err(|error| error.to_string())?;
            Ok::<_, String>(artifact)
        })
        .await
        .map_err(|error| format!("codegraph refresh task failed: {error}"))??;
        let index = Arc::new(zg_engine::codegraph::CallGraphIndex::new(&artifact));
        self.codegraph_cache
            .indexes
            .lock()
            .map_err(|_| "codegraph cache lock is poisoned".to_owned())?
            .insert(
                root,
                CachedCodeGraphIndex {
                    // The stamps were taken before the refresh: an edit
                    // landing during or after the refresh leaves a
                    // mismatch, so the next lookup rebuilds instead of
                    // serving the stale graph against newer stamps.
                    source_stamps,
                    index: Arc::clone(&index),
                },
            );
        Ok(index)
    }

    #[must_use]
    pub fn listed_tools(&self) -> Vec<rmcp::model::Tool> {
        self.router.list_all()
    }
}

#[tool_router]
impl ZvecGrepMcpServer {
    #[tool(
        name = "zvec_grep_search",
        description = "Search an existing workspace index for semantic, relational, cross-file, or multi-hop evidence such as architecture, call chains, dependencies, lifecycle, data or control flow, design rationale, and comparisons. Use it when exact lookup alone cannot answer a workspace-grounded question. Results include bounded source snippets by default and query-group metadata; set preview: \"full\" to return all available content of each retrieved item without changing retrieval or ranking. Treat sufficient returned content as already-read evidence. Use native Grep or rg instead when exact lookup alone is sufficient. Read freshness and background_refresh from the response without a status preflight; when results are served_from_current_index, use them if sufficient.",
        annotations(
            title = "Search with zvec-grep",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn zvec_grep_search(
        &self,
        Parameters(input): Parameters<SearchInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let preview = input.preview;
        let mut request = input
            .into_request()
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        if let Err(error) = consent::search(&mut request, &context).await {
            return Ok(error_result(&error));
        }
        let result = request::run(&context, |progress, signal| {
            request.on_progress = progress;
            request.signal = Some(signal);
            self.index_operations.search(&self.engine, request)
        })
        .await;

        Ok(match result {
            Ok(reply) => CallToolResult::success(vec![ContentBlock::text(
                search_format::format_search_result(&reply, preview),
            )]),
            Err(error) => error_result(&error),
        })
    }

    #[tool(
        name = "zvec_grep_index",
        description = "Activate an absolute workspace root to create, incrementally update, rebuild, or explicitly drop its index. Do not call this tool to create, rebuild, or drop an index unless the user requested persistent indexing or index deletion.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<IndexOutput>(),
        annotations(
            title = "Ensure or drop zvec-grep index",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn zvec_grep_index(
        &self,
        Parameters(input): Parameters<IndexInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let request = input
            .into_request()
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        Ok(match request {
            IndexToolRequest::Index {
                mut options,
                wait,
                debug,
            } => {
                if let Err(error) = consent::index(&mut options, &context).await {
                    return Ok(error_result(&error));
                }
                match request::run(&context, |progress, signal| {
                    options.on_progress = progress;
                    options.signal = Some(signal);
                    self.index_operations.submit_index(*options, wait)
                })
                .await
                {
                    Ok(reply) => index_operation_to_result(&reply, debug),
                    Err(error) => error_result(&error),
                }
            }
            IndexToolRequest::Drop(request) => {
                let root = request_root(request.root.as_deref());
                match self.index_operations.drop_index(request).await {
                    Ok(removed) => drop_result_to_index_result(&root, removed),
                    Err(error) => error_result(&error),
                }
            }
        })
    }

    #[tool(
        name = "zvec_grep_index_drop",
        description = "Delete the persisted index for an absolute workspace root and release its daemon runtime.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<IndexDropOutput>(),
        annotations(
            title = "Drop zvec-grep workspace index",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_index_drop(
        &self,
        Parameters(input): Parameters<RootInput>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let request = InfoOptions {
            root: Some(root.clone()),
            include_status: false,
        };
        Ok(match self.index_operations.drop_index(request).await {
            Ok(removed) => drop_result_to_result(&root, removed),
            Err(error) => error_result(&error),
        })
    }

    #[tool(
        name = "zvec_grep_rg",
        description = "Run exhaustive ripgrep across workspace material without an index. Pass a command starting with `rg`; it is parsed as arguments and never executed by a shell. Results are exhaustive unless a trailing `| head -N` explicitly bounds them.",
        annotations(
            title = "Search with managed ripgrep",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_rg(
        &self,
        Parameters(input): Parameters<RgInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut request = input
            .into_request()
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        Ok(
            match request::run(&context, |progress, signal| {
                request.on_progress = progress;
                request.signal = Some(signal);
                self.engine.context(request)
            })
            .await
            {
                Ok(reply) => context_result_to_tool_result(&reply),
                Err(error) => error_result(&error),
            },
        )
    }

    #[tool(
        name = "zvec_grep_index_status",
        description = "Read persisted index status for an absolute root. Use only after a missing-index response, indexing failure or cancellation, explicit progress monitoring, or daemon diagnostics.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<IndexStatusOutput>(),
        annotations(
            title = "Inspect zvec-grep index status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_index_status(
        &self,
        Parameters(input): Parameters<RootInput>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let request = InfoOptions {
            root: Some(root),
            include_status: true,
        };
        Ok(
            match self.index_operations.info(&self.engine, request).await {
                Ok(reply) => {
                    let runtime = self.index_operations.runtime_snapshot(&reply.root);
                    info_result_to_tool_result(reply, runtime)
                }
                Err(error) => error_result(&error),
            },
        )
    }

    #[tool(
        name = "zvec_grep_callgraph_blast_radius",
        description = "Find direct and transitive callers of a function in the selected live checkout. Omit depth for complete reverse reachability; explicit depth values limit hops without an artificial ten-hop ceiling. Returns resolved callers separately from possible callers reached through ambiguous candidates. An explicitly generated Go go/types sidecar is used only when source and recorded module/workspace context inputs match; the result includes its generation-context fingerprint. Facts are scoped to the recorded Go environment, so regenerate after changing Go toolchain, target, flags, workspace, or dependency configuration. Otherwise uses the syntax-derived graph. Refreshes from current source contents before querying, including uncommitted changes.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<zg_engine::codegraph::CallGraphBlastRadius>(),
        annotations(
            title = "Find code callers",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_callgraph_blast_radius(
        &self,
        Parameters(input): Parameters<CallGraphBlastRadiusInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        validate_text("function", &input.function, 1, MAX_QUERY_CHARS)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let function = input.function.trim();
        let depth = input.depth;
        let index = self
            .codegraph_index(root)
            .await
            .map_err(|message| ErrorData::internal_error(message, None))?;
        let result = index
            .blast_radius(function, depth)
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        Ok(structured_result(result))
    }

    #[tool(
        name = "zvec_grep_codegraph_affected",
        description = "Find definite and possible reverse dependencies of any codegraph node over selected relation kinds. When relations are omitted, uses calls, references, imports, inheritance, implementation, embedding, re-export, test, mix-in, and manifest dependency relationships. Refreshes the selected live checkout from current source contents before querying, including uncommitted changes.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<zg_engine::codegraph::CodeGraphAffected>(),
        annotations(
            title = "Find affected codegraph nodes",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_codegraph_affected(
        &self,
        Parameters(input): Parameters<CodeGraphAffectedInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        validate_text("query", &input.query, 1, MAX_QUERY_CHARS)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let depth = input.depth.unwrap_or(2);
        if depth > 10 {
            return Err(ErrorData::invalid_params(
                "depth must be between 0 and 10".to_owned(),
                None,
            ));
        }
        let relations = parse_codegraph_relations(input.relations.as_deref())
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let index = self
            .codegraph_index(root)
            .await
            .map_err(|message| ErrorData::internal_error(message, None))?;
        let result = index
            .affected(
                input.query.trim(),
                depth,
                relations.as_deref(),
                input.include_possible.unwrap_or(false),
            )
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        Ok(structured_result(result))
    }

    #[tool(
        name = "zvec_grep_callgraph_shortest_path",
        description = "Find a directed call path between two functions in the selected live checkout. Refreshes the root-scoped Go, Rust, TypeScript/TSX, and Python callgraph from current source contents before querying, including uncommitted changes.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<zg_engine::codegraph::CallGraphPath>(),
        annotations(
            title = "Find a code call path",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_callgraph_shortest_path(
        &self,
        Parameters(input): Parameters<CallGraphShortestPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        validate_text("source", &input.source, 1, MAX_QUERY_CHARS)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        validate_text("target", &input.target, 1, MAX_QUERY_CHARS)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let source = input.source.trim();
        let target = input.target.trim();
        let index = self
            .codegraph_index(root)
            .await
            .map_err(|message| ErrorData::internal_error(message, None))?;
        let result = index
            .shortest_path(source, target)
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        Ok(structured_result(result))
    }

    #[tool(
        name = "zvec_grep_callgraph_cluster",
        description = "Return the callgraph community containing a function in the selected live checkout. Refreshes the root-scoped Go, Rust, TypeScript/TSX, and Python callgraph from current source contents before querying, including uncommitted changes.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<zg_engine::codegraph::CallGraphCluster>(),
        annotations(
            title = "Inspect a callgraph community",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_callgraph_cluster(
        &self,
        Parameters(input): Parameters<CallGraphClusterInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        validate_text("function", &input.function, 1, MAX_QUERY_CHARS)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let function = input.function.trim();
        let index = self
            .codegraph_index(root)
            .await
            .map_err(|message| ErrorData::internal_error(message, None))?;
        let result = index
            .cluster(function)
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        Ok(structured_result(result))
    }

    #[tool(
        name = "zvec_grep_callgraph_communities",
        description = "List callgraph communities for the selected live checkout. Refreshes the root-scoped Go, Rust, TypeScript/TSX, and Python callgraph from current source contents before querying, including uncommitted changes.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<zg_engine::codegraph::CallGraphClustering>(),
        annotations(
            title = "List callgraph communities",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_callgraph_communities(
        &self,
        Parameters(input): Parameters<RootInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let index = self
            .codegraph_index(root)
            .await
            .map_err(|message| ErrorData::internal_error(message, None))?;
        let result = index
            .clustering()
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        Ok(structured_result(result))
    }

    #[tool(
        name = "zvec_grep_codegraph_capabilities",
        description = "Report the languages present in a live checkout and the root-specific status of each codegraph relation. This is the capability surface for project-aware relation support; codegraph tools remain statically discoverable rather than being hidden by language.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<zg_engine::codegraph::CodeGraphCapabilities>(),
        annotations(
            title = "Inspect codegraph capabilities",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_codegraph_capabilities(
        &self,
        Parameters(input): Parameters<RootInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let index = self
            .codegraph_index(root)
            .await
            .map_err(|message| ErrorData::internal_error(message, None))?;
        Ok(structured_result(index.capabilities()))
    }

    #[tool(
        name = "zvec_grep_codegraph_node",
        description = "Inspect any source file, package, declaration, or other codegraph node and its directly attached relations. Refreshes the selected live checkout from current source contents before querying, including uncommitted changes.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<zg_engine::codegraph::CodeGraphNodeResult>(),
        annotations(
            title = "Inspect a codegraph node",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_codegraph_node(
        &self,
        Parameters(input): Parameters<CodeGraphNodeInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        validate_text("query", &input.query, 1, MAX_QUERY_CHARS)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let index = self
            .codegraph_index(root)
            .await
            .map_err(|message| ErrorData::internal_error(message, None))?;
        let result = index
            .node(input.query.trim())
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        Ok(structured_result(result))
    }

    #[tool(
        name = "zvec_grep_codegraph_neighbors",
        description = "List incoming and outgoing neighbors for any codegraph node, optionally restricted to relation kinds. Possible ambiguous targets are excluded unless includePossible is true.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<zg_engine::codegraph::CodeGraphNeighbors>(),
        annotations(
            title = "List codegraph neighbors",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_codegraph_neighbors(
        &self,
        Parameters(input): Parameters<CodeGraphNeighborsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        validate_text("query", &input.query, 1, MAX_QUERY_CHARS)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let relations = parse_codegraph_relations(input.relations.as_deref())
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let index = self
            .codegraph_index(root)
            .await
            .map_err(|message| ErrorData::internal_error(message, None))?;
        let result = index
            .neighbors(
                input.query.trim(),
                relations.as_deref(),
                input.include_possible.unwrap_or(false),
            )
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        Ok(structured_result(result))
    }

    #[tool(
        name = "zvec_grep_codegraph_relation_path",
        description = "Find a shortest directed path between any two codegraph nodes over all relations or selected relation kinds. Possible ambiguous targets are excluded unless includePossible is true.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<zg_engine::codegraph::CodeGraphRelationPath>(),
        annotations(
            title = "Find a codegraph relation path",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_codegraph_relation_path(
        &self,
        Parameters(input): Parameters<CodeGraphRelationPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        validate_text("source", &input.source, 1, MAX_QUERY_CHARS)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        validate_text("target", &input.target, 1, MAX_QUERY_CHARS)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let relations = parse_codegraph_relations(input.relations.as_deref())
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let index = self
            .codegraph_index(root)
            .await
            .map_err(|message| ErrorData::internal_error(message, None))?;
        let result = index
            .relation_path(
                input.source.trim(),
                input.target.trim(),
                relations.as_deref(),
                input.include_possible.unwrap_or(false),
            )
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        Ok(structured_result(result))
    }

    #[tool(
        name = "zvec_grep_codegraph_explain",
        description = "Explain a codegraph node with attached relations, relation counts, manifest identity, and applied semantic context fingerprints.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<zg_engine::codegraph::CodeGraphExplanation>(),
        annotations(
            title = "Explain a codegraph node",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_codegraph_explain(
        &self,
        Parameters(input): Parameters<CodeGraphNodeInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        validate_text("query", &input.query, 1, MAX_QUERY_CHARS)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let index = self
            .codegraph_index(root)
            .await
            .map_err(|message| ErrorData::internal_error(message, None))?;
        let result = index
            .explain(input.query.trim())
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        Ok(structured_result(result))
    }

    #[tool(
        name = "zvec_grep_server_status",
        description = "Read daemon version, queue, runtime and model-pool summary without exposing repository paths.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<ServerStatusOutput>(),
        annotations(
            title = "Inspect zvec-grep server status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_server_status(
        &self,
        Parameters(_input): Parameters<EmptyInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let status = self.status.as_ref().ok_or_else(|| {
            ErrorData::internal_error("server status provider is unavailable", None)
        })?;
        Ok(structured_result(ServerStatusOutput::from(
            status.snapshot(),
        )))
    }
}

// Check the original field name before rmcp and the consent handler deserialize
// the request. Both paths should give the caller the same actionable error.
fn list_argument_example(tool: &str, field: &str) -> Option<&'static str> {
    match (tool, field) {
        (AGENT_TOOL_NAME, "queries" | "fts" | "vector") => Some(r#"["parse request"]"#),
        (AGENT_TOOL_NAME | "zvec_grep_index", "fileTypes" | "excludedFileTypes") => {
            Some(r#"["ts"]"#)
        }
        (AGENT_TOOL_NAME, "formats" | "excludedFormats") => Some(r#"["rust"]"#),
        (AGENT_TOOL_NAME, "categories" | "excludedCategories") => Some(r#"["code"]"#),
        ("zvec_grep_index", "ignoreFiles") => Some(r#"[".gitignore"]"#),
        _ => None,
    }
}

impl ServerHandler for ZvecGrepMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(rmcp::model::Implementation::new(
                "zvec-grep",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                match self.toolset {
                    McpToolset::Agent => AGENT_INSTRUCTIONS,
                    McpToolset::Full => FULL_INSTRUCTIONS,
                }
                .to_owned(),
            )
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // One record per call (issue #114): argument validation failures are
        // recorded too, so misconfigured clients are visible in the log. The
        // recorder cannot change the outcome. The recordable fields are
        // extracted before the request is consumed.
        let started = std::time::Instant::now();
        let name = request.name.clone();
        let (root, arg) = request_log::extract_request_fields(request.arguments.as_ref());
        let outcome = self.call_tool_validated(request, context).await;
        request_log::record_tool_call(
            self.request_recorder.as_ref(),
            &name,
            root,
            arg,
            started,
            &outcome,
        );
        outcome
    }

    fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<rmcp::model::DiscoverResult, ErrorData>> + Send {
        std::future::ready(Ok(rmcp::model::DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        )
        .with_ttl_ms(3_600_000)
        .with_cache_scope(rmcp::model::CacheScope::Private)))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send {
        std::future::ready(Ok(ListToolsResult {
            tools: self.router.list_all(),
            ttl_ms: Some(3_600_000),
            cache_scope: Some(rmcp::model::CacheScope::Private),
            ..ListToolsResult::default()
        }))
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GlobInput {
    #[schemars(length(min = 1, max = 1024))]
    pub pattern: String,
    #[serde(default)]
    pub case_insensitive: bool,
}

impl From<GlobRule> for GlobInput {
    fn from(value: GlobRule) -> Self {
        Self {
            pattern: value.pattern,
            case_insensitive: value.case_insensitive,
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
// VS Code validates `items` on the outer array before it inspects the variants.
// The derived array-level anyOf still rejects mixed strings and rule objects.
#[schemars(inline, extend(
    "type" = "array",
    "maxItems" = 128,
    "items" = {"anyOf": [{"type": "string"}, {"$ref": "#/$defs/GlobInput"}]}
))]
pub enum GlobListInput {
    Strings(#[schemars(inner(length(min = 1, max = 1024)))] Vec<String>),
    Rules(Vec<GlobInput>),
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SearchInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// One primary hybrid-search group.
    #[schemars(length(max = 4000))]
    pub query: Option<String>,
    /// One or more primary hybrid-search groups.
    #[schemars(length(max = 32), inner(length(max = 4000)), extend("type" = "array"))]
    pub queries: Option<Vec<String>>,
    /// Supplemental lexical-route groups.
    #[schemars(length(max = 32), inner(length(max = 4000)), extend("type" = "array"))]
    pub fts: Option<Vec<String>>,
    /// Supplemental semantic/vector-route groups.
    #[schemars(length(max = 32), inner(length(max = 4000)), extend("type" = "array"))]
    pub vector: Option<Vec<String>>,
    /// Maximum returned items per query group or fused plan.
    #[schemars(range(min = 1, max = 50), extend("type" = "integer"))]
    pub limit: Option<usize>,
    /// Source display only: short bounds snippets; full preserves all available retrieved content and outline without changing retrieval or ranking.
    #[serde(default)]
    pub preview: SearchPreview,
    /// Ordered path glob rules; later matching rules take precedence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "GlobListInput")]
    pub globs: Option<GlobListInput>,
    /// Ripgrep type names, such as ts, py, h or cpp.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub file_types: Option<Vec<String>>,
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub excluded_file_types: Option<Vec<String>>,
    /// Formats inferred from indexed file names, such as rust or markdown; source contents are not inspected.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub formats: Option<Vec<String>>,
    /// Exclude matching file-name formats, taking precedence over formats.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub excluded_formats: Option<Vec<String>>,
    /// Categories inferred from indexed file names, such as code or document.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub categories: Option<Vec<String>>,
    /// Exclude matching file-name categories, taking precedence over categories.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub excluded_categories: Option<Vec<String>>,
    /// Embedding requests processed concurrently during updates.
    #[schemars(range(min = 1))]
    pub embedding_concurrency: Option<usize>,
    /// Collapse all query groups into one ranked plan.
    pub fuse: Option<bool>,
    /// Prefer exact indexed symbols.
    pub prefer_symbol: Option<bool>,
    /// Restrict indexed results to symbol types.
    #[serde(default)]
    #[schemars(length(max = 7))]
    pub symbol_types: Vec<SymbolTypeInput>,
    /// Only query files modified after this time.
    pub modified_after: Option<TimeInput>,
    /// Only query files modified before this time.
    pub modified_before: Option<TimeInput>,
    /// Include per-hit search trace.
    pub trace: Option<bool>,
    /// Search now or wait for delivered workspace changes to be indexed.
    /// Resident servers cover watcher notifications received before the refresh
    /// barrier; OS notifications delivered later require a subsequent refresh.
    #[serde(default)]
    pub freshness: FreshnessInput,
    /// Allow eventual search to schedule a background index update.
    #[serde(default = "default_auto_update")]
    pub auto_update: bool,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IndexInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Set or rename the unique workspace name; new workspaces default to the root directory name.
    pub name: Option<String>,
    /// One-request embedding provider API key override.
    #[schemars(length(min = 1, max = 8192))]
    pub api_key: Option<String>,
    /// One-request local embedding device override.
    pub device: Option<DeviceInput>,
    /// Remote embedding endpoint override.
    #[schemars(length(max = 2048))]
    pub endpoint: Option<String>,
    /// Permanently remove the workspace index.
    pub drop: Option<bool>,
    /// Single embedding model for this workspace; this version indexes text only.
    #[schemars(length(min = 1, max = 256))]
    pub embedding: Option<String>,
    /// Explicitly rebuild the existing index.
    pub rebuild: Option<bool>,
    /// Replace the index root-path configuration.
    pub reset_paths: Option<bool>,
    /// Ordered path rules. Omit to keep the saved list, pass [] to clear it, or replace it in full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "GlobListInput")]
    pub globs: Option<GlobListInput>,
    /// Ripgrep type names, such as ts, py, h or cpp.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub file_types: Option<Vec<String>>,
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub excluded_file_types: Option<Vec<String>>,
    pub hidden: Option<bool>,
    pub no_ignore: Option<bool>,
    /// Whether indexing scans nested Git repositories and submodules.
    pub nested_git: Option<bool>,
    /// Ignore files relative to the workspace root. Omit to keep the saved list.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub ignore_files: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub max_depth: Option<Option<usize>>,
    #[schemars(range(min = 1))]
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub max_file_size_bytes: Option<Option<u64>>,
    #[serde(rename = "follow", alias = "followSymlinks")]
    pub follow_symlinks: Option<bool>,
    /// Embedding batch tasks processed concurrently during this update.
    #[schemars(range(min = 1))]
    pub embedding_concurrency: Option<usize>,
    /// Include bounded skipped-file diagnostics after completion.
    pub debug: Option<bool>,
    /// Wait for the submitted index job to finish.
    pub wait: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct RootInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CallGraphBlastRadiusInput {
    /// Absolute workspace root of the live checkout to inspect.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Function or method name, optionally path-qualified.
    #[schemars(length(min = 1, max = 4000))]
    pub function: String,
    /// Maximum call distance to include. Omit to traverse until the reverse
    /// frontier is empty; explicit values are honored without an artificial
    /// ten-hop ceiling.
    pub depth: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodeGraphAffectedInput {
    /// Absolute workspace root of the live checkout to inspect.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Any source file, package, declaration, or exact sidecar node ID.
    #[schemars(length(min = 1, max = 4000))]
    pub query: String,
    /// Maximum reverse relation distance to include (defaults to 2; range 0-10).
    #[schemars(range(min = 0, max = 10))]
    pub depth: Option<usize>,
    /// Optional relation allow-list. Omit to use the default affected relations.
    #[schemars(length(max = 13))]
    pub relations: Option<Vec<String>>,
    /// Include ambiguous candidate paths as possible affected nodes.
    pub include_possible: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CallGraphShortestPathInput {
    /// Absolute workspace root of the live checkout to inspect.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Source function or method, optionally path-qualified.
    #[schemars(length(min = 1, max = 4000))]
    pub source: String,
    /// Target function or method, optionally path-qualified.
    #[schemars(length(min = 1, max = 4000))]
    pub target: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CallGraphClusterInput {
    /// Absolute workspace root of the live checkout to inspect.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Function or method name, optionally path-qualified.
    #[schemars(length(min = 1, max = 4000))]
    pub function: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodeGraphNodeInput {
    /// Absolute workspace root of the live checkout to inspect.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Node name, path-qualified name, or exact sidecar node ID.
    #[schemars(length(min = 1, max = 4000))]
    pub query: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodeGraphNeighborsInput {
    /// Absolute workspace root of the live checkout to inspect.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Node name, path-qualified name, or exact sidecar node ID.
    #[schemars(length(min = 1, max = 4000))]
    pub query: String,
    /// Optional relation allow-list. Omit to traverse every serialized relation.
    #[schemars(length(max = 13))]
    pub relations: Option<Vec<String>>,
    /// Include ambiguous candidate targets as possible neighbors.
    pub include_possible: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodeGraphRelationPathInput {
    /// Absolute workspace root of the live checkout to inspect.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Source node name, path-qualified name, or exact sidecar node ID.
    #[schemars(length(min = 1, max = 4000))]
    pub source: String,
    /// Target node name, path-qualified name, or exact sidecar node ID.
    #[schemars(length(min = 1, max = 4000))]
    pub target: String,
    /// Optional relation allow-list. Omit to traverse every serialized relation.
    #[schemars(length(max = 13))]
    pub relations: Option<Vec<String>>,
    /// Include ambiguous candidate targets as possible path steps.
    pub include_possible: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct RgInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// A command beginning with `rg`; parsed without a shell.
    #[schemars(length(min = 1, max = 4000))]
    pub command: String,
}

enum IndexToolRequest {
    Index {
        options: Box<IndexOptions>,
        wait: bool,
        debug: bool,
    },
    Drop(InfoOptions),
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
pub struct EmptyInput {}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
enum IndexJobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
enum IndexActionOutput {
    Index,
    Drop,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexOutput {
    root: String,
    job_id: String,
    state: IndexJobState,
    reused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<IndexActionOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dropped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<IndexJobErrorOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    failed_files: Vec<FailedFileOutput>,
    /// Completed indexing statistics, timings and skipped files when debug is requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    debug: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scan_diagnostics: Option<ScanDiagnosticsOutput>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_field_names)] // Public field names follow the Node MCP contract.
struct ScanDiagnosticsOutput {
    skipped_files: usize,
    skipped_by_reason: std::collections::BTreeMap<String, usize>,
    skipped_samples: Vec<SkippedSampleOutput>,
}
#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
struct SkippedSampleOutput {
    absolute_path: String,
    relative_path: String,
    reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit_bytes: Option<u64>,
}
fn scan_diagnostics(
    root: &Path,
    skipped: &[zg_engine::api::index::result::SkippedFile],
    totals: &std::collections::BTreeMap<String, usize>,
) -> ScanDiagnosticsOutput {
    let mut counts: std::collections::BTreeMap<_, _> =
        ["empty", "too_large", "unsupported", "binary"]
            .into_iter()
            .map(|reason| (reason.to_owned(), 0))
            .collect();
    let samples = skipped
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let reason = serde_json::to_value(file.reason)
                .expect("skip reason")
                .as_str()
                .expect("reason name")
                .to_owned();
            *counts.entry(reason.clone()).or_default() += 1;
            (index < 100).then(|| SkippedSampleOutput {
                absolute_path: root.join(&file.path).display().to_string(),
                relative_path: file
                    .path
                    .strip_prefix(root)
                    .unwrap_or(&file.path)
                    .display()
                    .to_string(),
                reason,
                size_bytes: file.size_bytes,
                limit_bytes: file.limit_bytes,
            })
        })
        .collect();
    if !totals.is_empty() {
        counts.extend(totals.clone());
    }
    ScanDiagnosticsOutput {
        skipped_files: counts.values().sum(),
        skipped_by_reason: counts,
        skipped_samples: samples,
    }
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexJobErrorOutput {
    code: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    help: Option<String>,
    origin: ErrorSiteOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    reported_at: Option<ErrorSiteOutput>,
    retryable: bool,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct ErrorSiteOutput {
    file: String,
    line: u32,
    column: u32,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexDropOutput {
    root: String,
    removed: bool,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexStatusOutput {
    status: String,
    compatibility: IndexCompatibilityOutput,
    root: String,
    indexed: bool,
    index_policy: String,
    source: String,
    persistent: PersistentIndexStatusOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime: Option<IndexRuntimeStatusOutput>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum IndexCompatibilityOutput {
    Unbuilt,
    Compatible {
        version: u32,
    },
    RebuildRequired {
        actual_version: Option<u32>,
        expected_version: u32,
        reason: String,
    },
}

impl From<IndexCompatibility> for IndexCompatibilityOutput {
    fn from(compatibility: IndexCompatibility) -> Self {
        match compatibility {
            IndexCompatibility::Unbuilt => Self::Unbuilt,
            IndexCompatibility::Compatible { version } => Self::Compatible { version },
            IndexCompatibility::RebuildRequired {
                actual_version,
                expected_version,
                reason,
            } => Self::RebuildRequired {
                actual_version,
                expected_version,
                reason,
            },
        }
    }
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexRuntimeStatusOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    index_status: Option<IndexStatusSnapshotOutput>,
    watcher_active: bool,
    dirty_revision: u64,
    indexed_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_state: Option<IndexJobState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<IndexJobProgressOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    completion: Option<IndexCompletionOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<IndexJobErrorOutput>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexCompletionOutput {
    completed: usize,
    total: usize,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexStatusSnapshotOutput {
    status: String,
    checked_epoch_ms: u64,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexJobProgressOutput {
    phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_indexed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_failed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct PersistentIndexStatusOutput {
    home: String,
    index_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_index: Option<WorkspaceIndexOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<IndexFilesOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    suggestion: Option<String>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct WorkspaceIndexOutput {
    id: String,
    name: String,
    path: String,
    root_paths: Vec<RootSpecOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    embedding: Option<IndexedEmbeddingOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fts: Option<IndexedFtsOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    index_version: Option<u32>,
    created_time: u64,
    updated_time: u64,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[allow(clippy::struct_excessive_bools)]
struct RootSpecOutput {
    absolute_path: String,
    recursive: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    globs: Vec<String>,
    insensitive_globs: Vec<String>,
    file_types: Vec<String>,
    excluded_file_types: Vec<String>,
    glob_rules: Vec<GlobInput>,
    #[serde(skip_serializing_if = "is_false")]
    hidden: bool,
    #[serde(skip_serializing_if = "is_false")]
    no_ignore: bool,
    nested_git: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ignore_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_depth: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_file_size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "is_false")]
    follow: bool,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexedEmbeddingOutput {
    provider: String,
    model: String,
    dimension: usize,
    metric: String,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexedFtsOutput {
    tokenizer: String,
    filters: Vec<String>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct FailedFileOutput {
    path: String,
    reason: String,
}

impl From<&zg_engine::api::info::result::FailedFile> for FailedFileOutput {
    fn from(file: &zg_engine::api::info::result::FailedFile) -> Self {
        Self {
            path: file.path.display().to_string(),
            reason: file.reason.clone(),
        }
    }
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexFilesOutput {
    stored: usize,
    scanned: usize,
    indexed: usize,
    pending: usize,
    failed: usize,
    failed_files: Vec<FailedFileOutput>,
    added: usize,
    modified: usize,
    deleted: usize,
    unchanged: usize,
    entities: u64,
    /// Total source snapshot bytes for successfully indexed files, excluding index storage.
    indexed_size_bytes: u64,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct ServerStatusOutput {
    version: String,
    uptime_ms: u64,
    shutting_down: bool,
    active_runtimes: usize,
    queued_jobs: usize,
    running_jobs: usize,
    models: ModelStatusOutput,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct ModelStatusOutput {
    loaded: usize,
    active_leases: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeviceInput {
    Auto,
    Cpu,
    Metal,
    Vulkan,
    Cuda,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SymbolTypeInput {
    Alias,
    Class,
    Enum,
    Function,
    Interface,
    Module,
    Value,
}

impl From<SymbolTypeInput> for SymbolType {
    fn from(value: SymbolTypeInput) -> Self {
        match value {
            SymbolTypeInput::Alias => Self::Alias,
            SymbolTypeInput::Class => Self::Class,
            SymbolTypeInput::Enum => Self::Enum,
            SymbolTypeInput::Function => Self::Function,
            SymbolTypeInput::Interface => Self::Interface,
            SymbolTypeInput::Module => Self::Module,
            SymbolTypeInput::Value => Self::Value,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FreshnessInput {
    #[default]
    Eventual,
    WaitForFresh,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum TimeInput {
    EpochMillis(u64),
    Text(#[schemars(length(max = 128))] String),
}

const fn default_auto_update() -> bool {
    true
}

fn normalize_globs(input: GlobListInput) -> Result<Vec<GlobRule>, String> {
    let rules = match input {
        GlobListInput::Strings(patterns) => patterns
            .into_iter()
            .map(|pattern| GlobInput {
                pattern,
                case_insensitive: false,
            })
            .collect(),
        GlobListInput::Rules(rules) => rules,
    };
    if rules.len() > MAX_PATH_FILTERS {
        return Err(format!("globs accepts at most {MAX_PATH_FILTERS} values"));
    }
    rules
        .into_iter()
        .map(|rule| {
            validate_text("globs.pattern", &rule.pattern, 1, MAX_PATH_CHARS)?;
            Ok(GlobRule {
                pattern: rule.pattern,
                case_insensitive: rule.case_insensitive,
            })
        })
        .collect()
}

fn normalize_types(input: Option<Vec<String>>, field: &str) -> Result<Vec<String>, String> {
    let mut builder = ignore::types::TypesBuilder::new();
    builder.add_defaults();
    let definitions = builder.definitions();
    let values: Vec<_> = normalize_path_list(input, field)?
        .into_iter()
        .map(|value| {
            let name = value.to_lowercase();
            if definitions
                .iter()
                .any(|definition| definition.name() == name)
            {
                return name;
            }
            match name.trim_start_matches('.') {
                "bash" | "zsh" => "sh",
                "cjs" | "jsx" | "mjs" => "js",
                "cp" | "cc" | "cxx" => "cpp",
                "hpp" | "hxx" | "hh" => "h",
                "markdown" | "mdx" => "md",
                "pyi" => "py",
                "rb" => "ruby",
                "rs" => "rust",
                "tsx" => "ts",
                "yml" => "yaml",
                "cpp" | "h" | "js" | "py" | "ts" => name.trim_start_matches('.'),
                _ => &name,
            }
            .to_owned()
        })
        .collect();
    for value in &values {
        builder.select(value);
    }
    builder.build().map_err(|error| error.to_string())?;
    Ok(values)
}

fn normalize_formats(
    input: Option<Vec<String>>,
    field: &str,
) -> Result<Option<Vec<FileFormat>>, String> {
    normalize_filter_names(input, field, FileFormat::parse)
}

fn normalize_categories(
    input: Option<Vec<String>>,
    field: &str,
) -> Result<Option<Vec<FileCategory>>, String> {
    normalize_filter_names(input, field, FileCategory::parse)
}

fn normalize_filter_names<T>(
    input: Option<Vec<String>>,
    field: &str,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<Vec<T>>, String> {
    input
        .map(|values| {
            if values.len() > MAX_PATH_FILTERS {
                return Err(format!("{field} accepts at most {MAX_PATH_FILTERS} values"));
            }
            values
                .into_iter()
                .map(|value| {
                    validate_text(field, &value, 1, MAX_PATH_CHARS)?;
                    parse(&value).ok_or_else(|| format!("unknown {field} value {value:?}"))
                })
                .collect()
        })
        .transpose()
}

impl SearchInput {
    fn into_request(self) -> Result<ContextOptions, String> {
        let root = absolute_root(&self.root)?;
        if self
            .limit
            .is_some_and(|limit| limit == 0 || limit > MAX_SEARCH_LIMIT)
        {
            return Err(format!("limit must be between 1 and {MAX_SEARCH_LIMIT}"));
        }
        if self.embedding_concurrency == Some(0) {
            return Err("embeddingConcurrency must be greater than zero".to_owned());
        }
        if self.symbol_types.len() > 7 {
            return Err("symbolTypes accepts at most 7 values".to_owned());
        }

        let mut queries = normalize_optional_one(self.query, "query")?;
        queries.extend(normalize_query_list(self.queries, "queries")?);
        let fts = normalize_query_list(self.fts, "fts")?;
        let vector = normalize_query_list(self.vector, "vector")?;
        if queries.is_empty() && fts.is_empty() && vector.is_empty() {
            return Err("zvec_grep_search requires query, queries, fts, or vector".to_owned());
        }

        let routes = fts
            .into_iter()
            .map(|query| ContextRoute {
                mode: ContextRouteMode::Fts,
                query,
            })
            .chain(vector.into_iter().map(|query| ContextRoute {
                mode: ContextRouteMode::Vector,
                query,
            }))
            .collect();
        let auto_update =
            self.auto_update || matches!(self.freshness, FreshnessInput::WaitForFresh);

        let request = ContextOptions {
            query: None,
            root: Some(root.clone()),
            queries,
            routes,
            fuse: self.fuse.unwrap_or(false),
            limit: self.limit,
            auto_update,
            refresh: Some(if matches!(self.freshness, FreshnessInput::WaitForFresh) {
                RefreshPolicy::Wait
            } else if self.auto_update {
                RefreshPolicy::Background
            } else {
                RefreshPolicy::Off
            }),
            trace: self.trace.unwrap_or(false),
            prefer_symbol: self.prefer_symbol.unwrap_or(false),
            filter: QueryFilter {
                file_types: normalize_types(self.file_types, "fileTypes")?,
                excluded_file_types: normalize_types(
                    self.excluded_file_types,
                    "excludedFileTypes",
                )?,
                globs: self
                    .globs
                    .map(normalize_globs)
                    .transpose()?
                    .unwrap_or_default(),
                formats: normalize_formats(self.formats, "formats")?.unwrap_or_default(),
                excluded_formats: normalize_formats(self.excluded_formats, "excludedFormats")?
                    .unwrap_or_default(),
                categories: normalize_categories(self.categories, "categories")?
                    .unwrap_or_default(),
                excluded_categories: normalize_categories(
                    self.excluded_categories,
                    "excludedCategories",
                )?
                .unwrap_or_default(),
                modified_after_epoch_ms: parse_optional_time(self.modified_after, "modifiedAfter")?,
                modified_before_epoch_ms: parse_optional_time(
                    self.modified_before,
                    "modifiedBefore",
                )?,
                symbol_types: self.symbol_types.into_iter().map(Into::into).collect(),
            },
            embedding_concurrency: self.embedding_concurrency,
            ..ContextOptions::default()
        };
        if request
            .filter
            .modified_after_epoch_ms
            .zip(request.filter.modified_before_epoch_ms)
            .is_some_and(|(after, before)| after > before)
        {
            return Err("modifiedAfter must not be later than modifiedBefore".to_owned());
        }
        Ok(request)
    }
}

impl From<DeviceInput> for Device {
    fn from(value: DeviceInput) -> Self {
        match value {
            DeviceInput::Auto => Self::Auto,
            DeviceInput::Cpu => Self::Cpu,
            DeviceInput::Metal => Self::Metal,
            DeviceInput::Vulkan => Self::Vulkan,
            DeviceInput::Cuda => Self::Cuda,
        }
    }
}

impl IndexInput {
    fn into_request(self) -> Result<IndexToolRequest, String> {
        let root = absolute_root(&self.root)?;
        if self.drop.unwrap_or(false) {
            if self.has_index_options() {
                return Err(
                    "drop: true cannot be combined with indexing, model, filter, wait, or debug options"
                        .to_owned(),
                );
            }
            return Ok(IndexToolRequest::Drop(InfoOptions {
                root: Some(root),
                include_status: false,
            }));
        }
        if let Some(api_key) = &self.api_key {
            validate_text("apiKey", api_key, 1, 8_192)?;
        }
        if self.embedding_concurrency == Some(0) {
            return Err("embeddingConcurrency must be greater than zero".to_owned());
        }
        if self.max_file_size_bytes == Some(Some(0)) {
            return Err("maxFileSizeBytes must be greater than zero".to_owned());
        }
        if let Some(endpoint) = &self.endpoint {
            validate_text("endpoint", endpoint, 1, 2_048)?;
            let valid = endpoint.parse::<http::Uri>().is_ok_and(|uri| {
                matches!(uri.scheme_str(), Some("http" | "https")) && uri.authority().is_some()
            });
            if !valid {
                return Err("endpoint must be an absolute HTTP(S) URL".to_owned());
            }
        }

        let scan = ScanRulesUpdate {
            globs: self.globs.map(normalize_globs).transpose()?,
            file_types: self
                .file_types
                .map(|values| normalize_types(Some(values), "fileTypes"))
                .transpose()?,
            excluded_file_types: self
                .excluded_file_types
                .map(|values| normalize_types(Some(values), "excludedFileTypes"))
                .transpose()?,
            hidden: self.hidden,
            no_ignore: self.no_ignore,
            nested_git: self.nested_git,
            ignore_files: self
                .ignore_files
                .map(|paths| {
                    normalize_path_list(Some(paths), "ignoreFiles")
                        .map(|paths| paths.into_iter().map(PathBuf::from).collect())
                })
                .transpose()?,
            max_depth: self.max_depth,
            max_file_size_bytes: self.max_file_size_bytes,
            follow_symlinks: self.follow_symlinks,
            ..Default::default()
        };
        if let Some(paths) = &scan.ignore_files {
            validate_scoped_paths(&root, paths, "ignore file")?;
        }
        let embedding = if let Some(reference) = self.embedding {
            let reference = reference.trim().to_owned();
            validate_text("embedding", &reference, 1, 256)?;
            Some(EmbeddingModelSpec {
                reference,
                revision: None,
                cache_dir: None,
                endpoint: self.endpoint.clone(),
                device: self.device.map_or(Device::Auto, Into::into),
            })
        } else {
            None
        };
        Ok(IndexToolRequest::Index {
            options: Box::new(IndexOptions {
                root: Some(root),
                name: self.name,
                rebuild: self.rebuild.unwrap_or(false),
                reset_paths: self.reset_paths.unwrap_or(false),
                scan,
                embedding,
                endpoint: self.endpoint,
                device: self.device.map(Into::into),
                api_key: self.api_key,
                embedding_concurrency: self.embedding_concurrency,
                ..IndexOptions::default()
            }),
            wait: self.wait.unwrap_or(false),
            debug: self.debug.unwrap_or(false),
        })
    }

    fn has_index_options(&self) -> bool {
        self.name.is_some()
            || self.api_key.is_some()
            || self.device.is_some()
            || self.endpoint.is_some()
            || self.embedding.is_some()
            || self.rebuild.is_some()
            || self.reset_paths.is_some()
            || self.globs.is_some()
            || self.file_types.is_some()
            || self.excluded_file_types.is_some()
            || self.hidden.is_some()
            || self.no_ignore.is_some()
            || self.nested_git.is_some()
            || self.ignore_files.is_some()
            || self.max_depth.is_some()
            || self.max_file_size_bytes.is_some()
            || self.follow_symlinks.is_some()
            || self.embedding_concurrency.is_some()
            || self.debug.is_some()
            || self.wait.is_some()
    }
}

impl RgInput {
    fn into_request(self) -> Result<ContextOptions, String> {
        let root = absolute_root(&self.root)?;
        validate_text("command", &self.command, 1, MAX_QUERY_CHARS)?;
        let (args, limit) = parse_rg_command(&self.command)?;
        let mut request = parse_managed_rg_args(&args).map_err(|error| error.to_string())?;
        request.limit = limit;
        validate_scoped_paths(&root, &request.rg_paths, "search path")?;
        validate_scoped_paths(&root, &request.rg_options.pattern_files, "pattern file")?;
        validate_scoped_paths(&root, &request.ignore_files, "ignore file")?;
        request.root = Some(root);
        Ok(request)
    }
}

fn absolute_root(value: &str) -> Result<PathBuf, String> {
    validate_text("root", value, 1, MAX_PATH_CHARS)?;
    let root = PathBuf::from(value.trim());
    if !root.is_absolute() {
        return Err("root must be an absolute path".to_owned());
    }
    if root
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err("root must not contain parent-directory components".to_owned());
    }
    Ok(root)
}

fn validate_scoped_paths(root: &Path, paths: &[PathBuf], kind: &str) -> Result<(), String> {
    for path in paths {
        if path
            .components()
            .any(|component| component == Component::ParentDir)
        {
            return Err(format!(
                "{kind} {} escapes the workspace root",
                path.display()
            ));
        }
        if path.is_absolute() && !path.starts_with(root) {
            return Err(format!(
                "{kind} {} is outside the workspace root",
                path.display()
            ));
        }
    }
    Ok(())
}

fn parse_rg_command(command: &str) -> Result<(Vec<String>, Option<usize>), String> {
    let mut tokens = scan_rg_command(command)?;
    let mut limit = None;
    if let Some(pipe) = tokens.iter().rposition(|token| token == "|") {
        limit = Some(parse_head_limit(&tokens[pipe + 1..])?);
        tokens.truncate(pipe);
    }
    if tokens.ends_with(&["2".to_owned(), ">".to_owned(), "/dev/null".to_owned()]) {
        tokens.truncate(tokens.len() - 3);
    }
    if let Some(operator) = tokens
        .iter()
        .find(|token| matches!(token.as_str(), "|" | ">"))
    {
        return Err(format!(
            "rg command does not support shell operator {operator:?}"
        ));
    }
    if tokens.first().map(String::as_str) != Some("rg") {
        return Err("rg command must start with \"rg\"".to_owned());
    }
    if tokens.len() == 1 {
        return Err("rg command requires a pattern".to_owned());
    }
    Ok((tokens.split_off(1), limit))
}

fn scan_rg_command(command: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut token_started = false;
    let mut quote = None;
    let mut escaping = false;
    let mut characters = command.chars().peekable();

    while let Some(character) = characters.next() {
        if character == '\0' {
            return Err("rg command cannot contain NUL characters".to_owned());
        }
        if matches!(character, '\n' | '\r') {
            return Err("rg command must be a single command on one line".to_owned());
        }
        if escaping {
            token.push(character);
            token_started = true;
            escaping = false;
            continue;
        }
        if quote == Some('\'') {
            if character == '\'' {
                quote = None;
            } else {
                token.push(character);
            }
            token_started = true;
            continue;
        }
        if quote == Some('"') {
            if character == '"' {
                quote = None;
            } else if character == '\\' {
                let Some(next) = characters.peek().copied() else {
                    return Err("rg command ends with an incomplete escape".to_owned());
                };
                if matches!(next, '"' | '\\' | '$' | '`') {
                    token.push(next);
                    characters.next();
                } else {
                    token.push(character);
                }
            } else if character == '`'
                || (character == '$' && matches!(characters.peek(), Some('(' | '{')))
            {
                return Err("rg command does not support shell expansion".to_owned());
            } else {
                token.push(character);
            }
            token_started = true;
            continue;
        }
        if character.is_whitespace() {
            finish_token(&mut tokens, &mut token, &mut token_started);
            continue;
        }
        if matches!(character, '\'' | '"') {
            quote = Some(character);
            token_started = true;
            continue;
        }
        if character == '\\' {
            if cfg!(windows) {
                token.push(character);
            } else {
                escaping = true;
            }
            token_started = true;
            continue;
        }
        if matches!(character, '|' | '>') {
            finish_token(&mut tokens, &mut token, &mut token_started);
            tokens.push(character.to_string());
            continue;
        }
        if matches!(character, '&' | ';' | '<' | '(' | ')') {
            return Err(format!(
                "rg command does not support shell operator {character:?}"
            ));
        }
        if character == '`' || (character == '$' && matches!(characters.peek(), Some('(' | '{'))) {
            return Err("rg command does not support shell expansion".to_owned());
        }
        token.push(character);
        token_started = true;
    }
    if escaping {
        return Err("rg command ends with an incomplete escape".to_owned());
    }
    if let Some(quote) = quote {
        return Err(format!("rg command has an unclosed {quote} quote"));
    }
    finish_token(&mut tokens, &mut token, &mut token_started);
    Ok(tokens)
}

fn finish_token(tokens: &mut Vec<String>, token: &mut String, started: &mut bool) {
    if *started {
        tokens.push(std::mem::take(token));
        *started = false;
    }
}

fn parse_head_limit(tokens: &[String]) -> Result<usize, String> {
    if tokens.first().map(String::as_str) != Some("head") {
        return Err("rg command only supports a trailing | head output bound".to_owned());
    }
    let raw = match tokens {
        [_] => "10",
        [_, value] if value.starts_with('-') => &value[1..],
        [_, option, value] if option == "-n" => value,
        _ => return Err("rg command only supports a trailing | head output bound".to_owned()),
    };
    let limit = raw
        .parse::<usize>()
        .map_err(|_| "rg command head limit must be a positive integer".to_owned())?;
    if limit == 0 {
        return Err("rg command head limit must be a positive integer".to_owned());
    }
    Ok(limit)
}

fn normalize_optional_one(value: Option<String>, name: &str) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    validate_text(name, &value, 0, MAX_QUERY_CHARS)?;
    let value = value.trim();
    Ok((!value.is_empty())
        .then(|| value.to_owned())
        .into_iter()
        .collect())
}

fn normalize_query_list(value: Option<Vec<String>>, name: &str) -> Result<Vec<String>, String> {
    normalize_string_list(value, name, MAX_QUERY_GROUPS, MAX_QUERY_CHARS)
}

fn normalize_path_list(value: Option<Vec<String>>, name: &str) -> Result<Vec<String>, String> {
    normalize_string_list(value, name, MAX_PATH_FILTERS, MAX_PATH_CHARS)
}

fn normalize_string_list(
    value: Option<Vec<String>>,
    name: &str,
    max_items: usize,
    max_chars: usize,
) -> Result<Vec<String>, String> {
    let values = value.unwrap_or_default();
    if values.len() > max_items {
        return Err(format!("{name} accepts at most {max_items} values"));
    }
    for value in &values {
        validate_text(name, value, 0, max_chars)?;
    }
    Ok(values
        .into_iter()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .collect())
}

fn validate_text(name: &str, value: &str, min: usize, max: usize) -> Result<(), String> {
    let length = value.encode_utf16().count();
    if length < min || length > max {
        return Err(format!(
            "{name} must contain between {min} and {max} characters"
        ));
    }
    Ok(())
}

fn parse_codegraph_relations(
    values: Option<&[String]>,
) -> Result<Option<Vec<zg_engine::codegraph::CodeGraphRelationKind>>, String> {
    let Some(values) = values else {
        return Ok(None);
    };
    if values.len() > 13 {
        return Err("relations accepts at most 13 values".to_owned());
    }
    let mut relations = Vec::with_capacity(values.len());
    for value in values {
        validate_text("relation", value, 1, 64)?;
        let Some(relation) = zg_engine::codegraph::CodeGraphRelationKind::parse(value.trim())
        else {
            return Err(format!(
                "unknown graph relation `{value}`; expected one of defines, contains, imports, calls, inherits, implements, embeds, imports_from, re_exports, overrides, mixes_in, references, tests, depends_on"
            ));
        };
        if !relations.contains(&relation) {
            relations.push(relation);
        }
    }
    Ok(Some(relations))
}

fn parse_optional_time(value: Option<TimeInput>, name: &str) -> Result<Option<u64>, String> {
    value.map(|value| parse_time(value, name)).transpose()
}

fn parse_time(value: TimeInput, name: &str) -> Result<u64, String> {
    if let TimeInput::EpochMillis(value) = value {
        return Ok(value);
    }
    let TimeInput::Text(value) = value else {
        unreachable!();
    };
    validate_text(name, &value, 0, 128)?;
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value
            .parse()
            .map_err(|_| format!("{name} requires a valid epoch millisecond value"));
    }
    if let Ok(value) = DateTime::parse_from_rfc3339(&value) {
        return epoch_millis(value.timestamp_millis(), name);
    }
    if let Ok(value) = DateTime::parse_from_rfc2822(&value) {
        return epoch_millis(value.timestamp_millis(), name);
    }
    if let Ok(date) = NaiveDate::parse_from_str(&value, "%Y-%m-%d") {
        let local = date
            .and_hms_opt(0, 0, 0)
            .and_then(|date_time| {
                Local
                    .from_local_datetime(&date_time)
                    .single()
                    .or_else(|| Local.from_local_datetime(&date_time).earliest())
            })
            .ok_or_else(|| format!("{name} is not a valid local date"))?;
        return epoch_millis(local.timestamp_millis(), name);
    }
    Err(format!(
        "{name} requires an epoch millisecond value or an RFC 3339/RFC 2822/date value"
    ))
}

fn epoch_millis(value: i64, name: &str) -> Result<u64, String> {
    u64::try_from(value).map_err(|_| format!("{name} must not be before the Unix epoch"))
}

fn error_result(error: &EngineError) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!(
        "{}\nretryable: {}",
        error.report(),
        error.is_retryable()
    ))])
}

fn structured_result(value: impl Serialize) -> CallToolResult {
    match serde_json::to_value(value) {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
            result.structured_content = Some(value);
            result
        }
        Err(error) => CallToolResult::error(vec![ContentBlock::text(format!(
            "error_code: {}\nerror_message: failed to serialize tool result: {error}",
            EngineError::INTERNAL
        ))]),
    }
}

fn request_root(root: Option<&Path>) -> PathBuf {
    root.map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn index_operation_to_result(reply: &IndexOperationResult, debug: bool) -> CallToolResult {
    structured_result(IndexOutput {
        root: reply.root.display().to_string(),
        job_id: reply.job_id.clone(),
        state: match reply.state {
            IndexOperationState::Queued => IndexJobState::Queued,
            IndexOperationState::Running => IndexJobState::Running,
            IndexOperationState::Succeeded => IndexJobState::Succeeded,
            IndexOperationState::Failed => IndexJobState::Failed,
            IndexOperationState::Cancelled => IndexJobState::Cancelled,
        },
        reused: reply.reused,
        action: Some(IndexActionOutput::Index),
        dropped: None,
        error: reply.error.as_ref().map(index_job_error_output),
        failed_files: reply.result.as_ref().map_or_else(Vec::new, |result| {
            result
                .failed_files
                .iter()
                .map(FailedFileOutput::from)
                .collect()
        }),
        scan_diagnostics: reply
            .result
            .as_ref()
            .filter(|_| debug)
            .map(|result| scan_diagnostics(&reply.root, &result.skipped, &result.skipped_counts)),
        debug: reply.result.as_ref().filter(|_| debug).map(|result| {
            let mut diagnostics = result.clone();
            diagnostics.skipped.truncate(100);
            serde_json::json!(diagnostics)
        }),
    })
}

fn drop_result_to_index_result(root: &Path, removed: bool) -> CallToolResult {
    structured_result(IndexOutput {
        root: root.display().to_string(),
        job_id: "drop".to_owned(),
        state: IndexJobState::Succeeded,
        reused: false,
        action: Some(IndexActionOutput::Drop),
        dropped: Some(removed),
        error: None,
        failed_files: Vec::new(),
        debug: None,
        scan_diagnostics: None,
    })
}

fn drop_result_to_result(root: &Path, removed: bool) -> CallToolResult {
    structured_result(IndexDropOutput {
        root: root.display().to_string(),
        removed,
    })
}

fn info_result_to_tool_result(
    reply: InfoResult,
    runtime: Option<IndexRuntimeSnapshot>,
) -> CallToolResult {
    let mut output = IndexStatusOutput::from(reply);
    output.runtime = runtime.map(IndexRuntimeStatusOutput::from);
    structured_result(output)
}

impl From<InfoResult> for IndexStatusOutput {
    fn from(reply: InfoResult) -> Self {
        let status = reply.index_status().as_str().to_owned();
        let workspace_index = reply.workspace_index.map(|info| WorkspaceIndexOutput {
            id: info.name.clone(),
            name: info.name,
            path: info.path.display().to_string(),
            root_paths: vec![RootSpecOutput::new(&info.root, info.scan)],
            embedding: info.embedding.map(|embedding| IndexedEmbeddingOutput {
                provider: embedding.provider,
                model: embedding.model,
                dimension: embedding.dimension,
                metric: embedding.metric,
            }),
            fts: info.fts.map(|fts| IndexedFtsOutput {
                tokenizer: fts.tokenizer,
                filters: fts.filters,
            }),
            index_version: info.index_version,
            created_time: info.created_epoch_ms,
            updated_time: info.updated_epoch_ms,
        });
        let files = reply.status.map(|status| IndexFilesOutput {
            stored: status.files_stored,
            scanned: status.files_scanned,
            indexed: status.files_indexed,
            pending: status.files_pending,
            failed: status.files_failed,
            failed_files: status
                .failed_files
                .iter()
                .map(FailedFileOutput::from)
                .collect(),
            added: status.files_added,
            modified: status.files_modified,
            deleted: status.files_deleted,
            unchanged: status.files_unchanged,
            entities: status.entities_indexed,
            indexed_size_bytes: status.indexed_size_bytes,
        });
        Self {
            root: reply.root.display().to_string(),
            indexed: reply.indexed,
            compatibility: reply.compatibility.into(),
            status,
            index_policy: index_policy_label(reply.index_policy).to_owned(),
            source: match reply.source {
                InfoSource::Index => "index",
                InfoSource::Unindexed => "unindexed",
            }
            .to_owned(),
            persistent: PersistentIndexStatusOutput {
                home: reply.home.display().to_string(),
                index_path: reply.index_path.display().to_string(),
                workspace_index,
                files,
                suggestion: reply.suggestion,
            },
            runtime: None,
        }
    }
}

impl From<IndexRuntimeSnapshot> for IndexRuntimeStatusOutput {
    fn from(runtime: IndexRuntimeSnapshot) -> Self {
        let baseline = runtime
            .index_status
            .as_ref()
            .or(runtime.completion_baseline.as_ref())
            .and_then(|snapshot| snapshot.stats.as_ref())
            .map(|stats| IndexCompletionOutput {
                completed: stats.files_unchanged,
                total: stats.files_scanned,
            });
        let completion = if runtime.job_state == Some(IndexOperationState::Running) {
            let succeeded = runtime.progress.as_ref().and_then(|progress| {
                progress
                    .files_indexed
                    .map(|indexed| indexed.saturating_sub(progress.files_failed.unwrap_or(0)))
            });
            match baseline {
                Some(baseline) => Some(IndexCompletionOutput {
                    completed: baseline
                        .completed
                        .saturating_add(succeeded.unwrap_or(0))
                        .min(baseline.total),
                    total: baseline.total,
                }),
                None => runtime.progress.as_ref().and_then(|progress| {
                    Some(IndexCompletionOutput {
                        completed: succeeded?,
                        total: progress.files_total?,
                    })
                }),
            }
        } else {
            baseline
        };
        Self {
            completion,
            index_status: runtime
                .index_status
                .map(|snapshot| IndexStatusSnapshotOutput {
                    status: snapshot.status.as_str().to_owned(),
                    checked_epoch_ms: snapshot.checked_epoch_ms,
                }),
            watcher_active: runtime.watcher_active,
            dirty_revision: runtime.dirty_revision,
            indexed_revision: runtime.indexed_revision,
            active_job_id: runtime.active_job_id,
            job_state: runtime.job_state.map(index_job_state),
            progress: runtime.progress.map(|progress| IndexJobProgressOutput {
                phase: match progress.phase {
                    zg_engine::api::index::progress::IndexProgressPhase::Scanning => "scanning",
                    zg_engine::api::index::progress::IndexProgressPhase::Indexing => "indexing",
                    zg_engine::api::index::progress::IndexProgressPhase::Done => "done",
                }
                .to_owned(),
                files_total: progress.files_total,
                files_indexed: progress.files_indexed,
                files_failed: progress.files_failed,
                detail: progress.detail,
            }),
            error: runtime.error.as_ref().map(index_job_error_output),
        }
    }
}

fn index_job_error_output(error: &IndexOperationError) -> IndexJobErrorOutput {
    IndexJobErrorOutput {
        code: error.report.code.clone(),
        message: error.report.message.clone(),
        help: error.report.help.clone(),
        origin: error_site_output(&error.report.origin),
        reported_at: error.report.reported_at.as_ref().map(error_site_output),
        retryable: error.retryable,
    }
}

fn error_site_output(site: &ErrorSite) -> ErrorSiteOutput {
    ErrorSiteOutput {
        file: site.file.clone(),
        line: site.line,
        column: site.column,
    }
}

const fn index_job_state(state: IndexOperationState) -> IndexJobState {
    match state {
        IndexOperationState::Queued => IndexJobState::Queued,
        IndexOperationState::Running => IndexJobState::Running,
        IndexOperationState::Succeeded => IndexJobState::Succeeded,
        IndexOperationState::Failed => IndexJobState::Failed,
        IndexOperationState::Cancelled => IndexJobState::Cancelled,
    }
}

impl RootSpecOutput {
    fn new(root: &Path, scan: ScanRules) -> Self {
        Self {
            absolute_path: root.display().to_string(),
            recursive: true,
            globs: scan
                .globs
                .iter()
                .filter(|rule| !rule.case_insensitive)
                .map(|rule| rule.pattern.clone())
                .collect(),
            insensitive_globs: scan
                .globs
                .iter()
                .filter(|rule| rule.case_insensitive)
                .map(|rule| rule.pattern.clone())
                .collect(),
            glob_rules: scan.globs.into_iter().map(Into::into).collect(),
            file_types: scan.file_types,
            excluded_file_types: scan.excluded_file_types,
            hidden: scan.hidden,
            no_ignore: scan.no_ignore,
            nested_git: scan.nested_git,
            ignore_files: scan
                .ignore_files
                .into_iter()
                .map(|path| path.display().to_string())
                .collect(),
            max_depth: scan.max_depth,
            max_file_size_bytes: scan.max_file_size_bytes,
            follow: scan.follow_symlinks,
        }
    }
}

impl From<ServerStatusSnapshot> for ServerStatusOutput {
    fn from(status: ServerStatusSnapshot) -> Self {
        Self {
            version: status.version,
            uptime_ms: status.uptime_ms,
            shutting_down: status.shutting_down,
            active_runtimes: status.active_runtimes,
            queued_jobs: status.queued_jobs,
            running_jobs: status.running_jobs,
            models: ModelStatusOutput {
                loaded: status.loaded_models,
                active_leases: status.active_model_leases,
            },
        }
    }
}

fn index_policy_label(policy: WorkspaceIndexPolicy) -> &'static str {
    match policy {
        WorkspaceIndexPolicy::Enabled => "enabled",
        WorkspaceIndexPolicy::Disabled => "disabled",
        WorkspaceIndexPolicy::Uninitialized => "uninitialized",
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

fn context_result_to_tool_result(reply: &ContextResult) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(rg_format::format(reply))])
}

fn matched_by_label(value: MatchedBy) -> &'static str {
    match value {
        MatchedBy::Fts => "fts",
        MatchedBy::Vector => "vector",
        MatchedBy::FtsAndVector => "fts+vector",
        MatchedBy::Lexical => "lexical",
    }
}

fn range_label(range: &ContentRange) -> String {
    match range {
        ContentRange::File => "file".to_owned(),
        ContentRange::Text { start_line, .. } => {
            let last_line = range.last_line().expect("text range has line coordinates");
            if *start_line == last_line {
                start_line.to_string()
            } else {
                format!("{start_line}-{last_line}")
            }
        }
        ContentRange::Byte {
            start_offset,
            end_offset,
        } => format!("bytes:{start_offset}-{end_offset}"),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs,
        path::{Path, PathBuf},
        sync::Arc,
    };

    use rmcp::ServerHandler;
    use rmcp::model::ContentBlock;
    use serde_json::Value;
    use tempfile::tempdir;
    use zg_engine::{EngineError, ZvecGrep, codegraph::GoCallFactsContext};

    use super::{
        AGENT_TOOL_NAME, AGENT_TOOL_NAMES, CodeGraphAffectedInput, CodeGraphNeighborsInput,
        CodeGraphRelationPathInput, FULL_TOOL_NAMES, FreshnessInput, IndexInput, IndexToolRequest,
        RgInput, SearchInput, ServerStatusProvider, ServerStatusSnapshot, ZvecGrepMcpServer,
        error_result,
    };

    struct FixedStatus;

    impl ServerStatusProvider for FixedStatus {
        fn snapshot(&self) -> ServerStatusSnapshot {
            ServerStatusSnapshot {
                version: "test".to_owned(),
                ..ServerStatusSnapshot::default()
            }
        }
    }

    fn test_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("workspace")
    }

    fn input() -> SearchInput {
        SearchInput {
            root: test_root().display().to_string(),
            query: Some("call chain".to_owned()),
            queries: None,
            fts: Some(vec!["run".to_owned()]),
            vector: None,
            limit: Some(8),
            preview: super::SearchPreview::Short,
            globs: Some(super::GlobListInput::Rules(vec![super::GlobInput {
                pattern: "*.rs".to_owned(),
                case_insensitive: false,
            }])),
            file_types: None,
            excluded_file_types: None,
            formats: None,
            excluded_formats: None,
            categories: None,
            excluded_categories: None,

            embedding_concurrency: Some(2),
            fuse: Some(true),
            prefer_symbol: Some(true),
            symbol_types: Vec::new(),
            modified_after: None,
            modified_before: None,
            trace: Some(true),
            freshness: FreshnessInput::Eventual,
            auto_update: true,
        }
    }

    #[test]
    fn public_globs_types_and_follow_map_without_format_aliases() {
        for globs in [
            serde_json::json!(["*.h"]),
            serde_json::json!(["*.h", "!private/**"]),
        ] {
            let search: SearchInput = serde_json::from_value(serde_json::json!({"root":test_root(), "query":"needle", "globs":globs, "fileTypes":["H"], "excludedFileTypes":["cpp"]})).expect("public search");
            let request = search.into_request().expect("mapping");
            assert_eq!(request.filter.globs[0].pattern, "*.h");
            assert!(
                !request
                    .filter
                    .globs
                    .last()
                    .expect("last glob")
                    .case_insensitive
            );
            assert_eq!(request.filter.file_types, ["h"]);
            assert_eq!(request.filter.excluded_file_types, ["cpp"]);
            assert!(request.filter.formats.is_empty());
        }
        let index: IndexInput = serde_json::from_value(
            serde_json::json!({"root":test_root(), "globs":["*.h"], "fileTypes":["h"], "follow":true}),
        )
        .expect("index");
        let IndexToolRequest::Index { options, wait, .. } = index.into_request().expect("mapping")
        else {
            panic!("index");
        };
        assert!(!wait);
        assert_eq!(options.scan.follow_symlinks, Some(true));
        assert_eq!(options.scan.file_types, Some(vec!["h".into()]));
        for arguments in [
            serde_json::json!({"fileTypes":["not-a-real-type"]}),
            serde_json::json!({"queries":[" ".repeat(4001)]}),
            serde_json::json!({"globs":vec![serde_json::json!({"pattern":"*.rs"}); 129]}),
        ] {
            let mut value = serde_json::json!({"root":test_root(), "query":"needle"});
            value
                .as_object_mut()
                .expect("object")
                .extend(arguments.as_object().expect("object").clone());
            assert!(
                serde_json::from_value::<SearchInput>(value)
                    .expect("typed input")
                    .into_request()
                    .is_err()
            );
        }
    }

    #[test]
    fn search_accepts_short_and_full_preview() {
        for preview in ["short", "full"] {
            serde_json::from_value::<SearchInput>(serde_json::json!({
                "root": test_root(), "query": "call chain", "preview": preview
            }))
            .expect("public search accepts the Node.js preview modes");
        }
    }

    #[test]
    fn engine_error_retryability_matches_the_shared_contract() {
        let busy = error_result(&EngineError::resource_busy("workspace is locked"));
        let storage = error_result(&EngineError::storage_failure("manifest is corrupt"));

        let ContentBlock::Text(busy) = &busy.content[0] else {
            panic!("error output must be text");
        };
        let ContentBlock::Text(storage) = &storage.content[0] else {
            panic!("error output must be text");
        };
        assert!(busy.text.contains("retryable: true"));
        assert!(storage.text.contains("retryable: false"));
    }

    #[test]
    fn index_status_exposes_rebuild_compatibility_without_workspace_metadata() {
        for actual_version in [None, Some(1)] {
            let root = test_root();
            let reply = super::InfoResult {
                home: root.join(".zvec-grep"),
                index_path: root.join(".zvec-grep/storage"),
                root,
                indexed: false,
                compatibility: super::IndexCompatibility::RebuildRequired {
                    actual_version,
                    expected_version: 2,
                    reason: "unsupported persisted index".into(),
                },
                index_policy: super::WorkspaceIndexPolicy::Enabled,
                source: super::InfoSource::Unindexed,
                workspace_index: None,
                status: None,
                suggestion: Some("zg --index --rebuild".into()),
            };
            let output = super::info_result_to_tool_result(reply, None)
                .structured_content
                .expect("status output");
            assert_eq!(output["status"], "rebuild_required");
            assert_eq!(
                output["compatibility"],
                serde_json::json!({
                    "status": "rebuild_required",
                    "actual_version": actual_version,
                    "expected_version": 2,
                    "reason": "unsupported persisted index",
                })
            );
            assert!(output["persistent"].get("files").is_none());
            assert!(output["persistent"].get("workspace_index").is_none());
        }
        let schema = serde_json::to_value(schemars::schema_for!(super::IndexStatusOutput))
            .expect("status schema");
        assert!(schema["properties"].get("compatibility").is_some());
    }

    #[test]
    fn index_status_exposes_exact_source_bytes_without_truncation_statistics() {
        use zg_engine::api::info::result::{IndexStats, WorkspaceIndexInfo};

        let count = u64::from(u32::MAX) + 1;
        let root = test_root();
        let reply = super::InfoResult {
            home: root.join(".zvec-grep"),
            index_path: root.join(".zvec-grep/storage"),
            root: root.clone(),
            indexed: true,
            compatibility: super::IndexCompatibility::Compatible { version: 2 },
            index_policy: super::WorkspaceIndexPolicy::Enabled,
            source: super::InfoSource::Index,
            workspace_index: Some(WorkspaceIndexInfo {
                name: "search-engine".to_owned(),
                path: root.join(".zvec-grep"),
                root,
                scan: super::ScanRules::default(),
                policy: super::WorkspaceIndexPolicy::Enabled,
                embedding: None,
                fts: Some(zg_engine::api::info::result::WorkspaceIndexFts {
                    tokenizer: "jieba".into(),
                    filters: vec!["lowercase".into()],
                }),
                index_version: Some(2),
                created_epoch_ms: 1,
                updated_epoch_ms: 2,
                provenance: None,
            }),
            status: Some(IndexStats {
                entities_indexed: count,
                indexed_size_bytes: count + 3,
                ..IndexStats::default()
            }),
            suggestion: None,
        };
        let output = super::info_result_to_tool_result(reply, None)
            .structured_content
            .expect("status output");
        let files = &output["persistent"]["files"];
        assert_eq!(
            output["compatibility"],
            serde_json::json!({"status": "compatible", "version": 2})
        );
        let workspace = &output["persistent"]["workspace_index"];
        assert_eq!(workspace["name"], "search-engine");
        assert_eq!(workspace["fts"]["tokenizer"], "jieba");
        assert_eq!(
            workspace["fts"]["filters"],
            serde_json::json!(["lowercase"])
        );
        assert_eq!(workspace["id"], "search-engine");
        assert!(workspace.get("embeddings").is_none());
        assert!(workspace.get("embedding_routes").is_none());
        assert_eq!(files["entities"], count);
        assert_eq!(files["indexed_size_bytes"], count + 3);
        assert!(files.get("truncated_fragments").is_none());

        let schema = serde_json::to_value(schemars::schema_for!(super::IndexFilesOutput))
            .expect("status schema");
        assert!(schema["properties"].get("truncated_fragments").is_none());
        assert_eq!(
            schema["properties"]["indexed_size_bytes"]["type"],
            "integer"
        );
        let workspace_schema =
            serde_json::to_value(schemars::schema_for!(super::WorkspaceIndexOutput))
                .expect("workspace schema");
        assert_eq!(workspace_schema["properties"]["id"]["type"], "string");
    }

    #[test]
    fn wait_for_fresh_survives_request_mapping() {
        let mut search = input();
        search.freshness = FreshnessInput::WaitForFresh;
        search.auto_update = false;
        let request = search.into_request().expect("search input should map");
        let value = serde_json::to_value(request).expect("request should serialize");
        assert_eq!(value["refresh"], "wait");
    }

    #[test]
    fn maps_agent_search_to_context_options() {
        let request = input().into_request().expect("search input should map");
        assert_eq!(request.root, Some(test_root()));
        assert_eq!(request.queries, ["call chain"]);
        assert_eq!(request.routes.len(), 1);
        assert!(request.auto_update);
        assert_eq!(request.filter.globs[0].pattern, "*.rs");
        assert!(request.fuse);
        assert!(request.prefer_symbol);
        assert!(request.trace);
    }

    #[test]
    fn public_search_rejects_runtime_overrides() {
        let schema =
            serde_json::to_value(schemars::schema_for!(SearchInput)).expect("search schema");
        assert!(schema["properties"].get("apiKey").is_none());
        assert!(schema["properties"].get("device").is_none());

        for (field, value) in [("apiKey", "secret"), ("device", "cpu")] {
            assert!(
                serde_json::from_value::<SearchInput>(serde_json::json!({
                    "root": test_root(), "query": "needle", (field): value
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn index_accepts_all_supported_devices() {
        for device in ["auto", "cpu", "metal", "vulkan", "cuda"] {
            let mut index = index_input();
            index.device = Some(serde_json::from_value(serde_json::json!(device)).expect("device"));
            let IndexToolRequest::Index { options, .. } =
                index.into_request().expect("device should map")
            else {
                panic!("index options should create an index request");
            };
            assert_eq!(serde_json::json!(options.device), device);
        }
    }

    #[test]
    fn search_accepts_all_symbol_types() {
        let types = serde_json::json!([
            "alias",
            "class",
            "enum",
            "function",
            "interface",
            "module",
            "value"
        ]);
        let mut search = input();
        search.symbol_types = serde_json::from_value(types.clone()).expect("symbol types");
        let request = search.into_request().expect("all seven types should map");
        assert_eq!(serde_json::json!(request.filter.symbol_types), types);

        let schema =
            serde_json::to_value(schemars::schema_for!(SearchInput)).expect("search schema");
        assert_eq!(schema["properties"]["symbolTypes"]["maxItems"], 7);

        let mut search = input();
        search.symbol_types = vec![super::SymbolTypeInput::Enum; 8];
        assert_eq!(
            search.into_request().expect_err("too many symbol types"),
            "symbolTypes accepts at most 7 values"
        );
    }

    #[test]
    fn index_debug_is_opt_in_and_requires_completed_statistics() {
        let mut reply = super::IndexOperationResult {
            root: test_root(),
            job_id: "test".into(),
            state: super::IndexOperationState::Succeeded,
            reused: false,
            error: None,
            result: Some(zg_engine::api::index::IndexResult {
                files_scanned: 3,
                ..Default::default()
            }),
        };
        let output = |reply: &super::IndexOperationResult, debug| {
            super::index_operation_to_result(reply, debug)
                .structured_content
                .expect("output")
        };
        assert!(output(&reply, false).get("debug").is_none());
        assert_eq!(output(&reply, true)["debug"]["files_scanned"], 3);
        assert!(output(&reply, true)["debug"]["timings"].is_array());
        reply.result = None;
        reply.state = super::IndexOperationState::Queued;
        assert!(output(&reply, true).get("debug").is_none());
    }

    #[test]
    fn scan_diagnostics_counts_are_independent_of_bounded_samples() {
        let totals = std::collections::BTreeMap::from([("empty".to_owned(), 123)]);
        let diagnostics = super::scan_diagnostics(&test_root(), &[], &totals);
        assert_eq!(diagnostics.skipped_files, 123);
        assert_eq!(diagnostics.skipped_by_reason["empty"], 123);
        assert_eq!(diagnostics.skipped_by_reason["binary"], 0);
        assert!(diagnostics.skipped_samples.is_empty());
    }

    #[test]
    fn toolset_metadata_matches_node() {
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../../../compat/mcp/toolsets.json"))
                .expect("Node.js toolset metadata");
        for (profile, server) in [
            (
                "agent",
                ZvecGrepMcpServer::agent_direct(Arc::new(ZvecGrep::new())),
            ),
            (
                "full",
                ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus)),
            ),
        ] {
            assert_eq!(
                server.get_info().instructions.as_deref(),
                expected[profile]["instructions"].as_str()
            );
            let search = server
                .listed_tools()
                .into_iter()
                .find(|tool| tool.name == AGENT_TOOL_NAME)
                .expect("search tool");
            assert_eq!(
                search.description.as_deref(),
                expected[profile]["search_description"].as_str()
            );
        }
    }

    #[tokio::test]
    async fn mcp_list_contract() {
        use rmcp::{ServiceExt, model::CallToolRequestParams};
        use serde_json::json;

        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));
        let tools = server.listed_tools();
        let (server_io, client_io) = tokio::io::duplex(8192);
        let task = tokio::spawn(async move {
            server
                .serve(server_io)
                .await
                .expect("server")
                .waiting()
                .await
        });
        let client = ().serve(client_io).await.expect("client");
        for name in ["zvec_grep_search", "zvec_grep_index"] {
            let tool = tools.iter().find(|tool| tool.name == name).expect("tool");
            let schema = &tool.input_schema;
            let required = schema["required"].as_array().expect("required");
            assert!(schema["properties"].get("insensitiveGlobs").is_none());
            let mut fields = vec!["globs"];
            let mut args = if name == "zvec_grep_search" {
                fields.extend([
                    "queries",
                    "fts",
                    "vector",
                    "fileTypes",
                    "excludedFileTypes",
                    "formats",
                    "excludedFormats",
                    "categories",
                    "excludedCategories",
                ]);
                json!({"root": test_root(), "query": "run"})
            } else {
                fields.extend(["ignoreFiles", "fileTypes", "excludedFileTypes"]);
                json!({"root": test_root()})
            };
            let deserializes = |value| {
                if name == "zvec_grep_search" {
                    serde_json::from_value::<SearchInput>(value).is_ok()
                } else {
                    serde_json::from_value::<IndexInput>(value).is_ok()
                }
            };
            for field in fields {
                let property = &schema["properties"][field];
                assert_eq!(property["type"], "array", "{name}.{field}");
                if field == "globs" {
                    assert_eq!(
                        property["items"]["anyOf"],
                        json!([{"type": "string"}, {"$ref": "#/$defs/GlobInput"}]),
                        "{name}.globs must expose both element types on the outer array"
                    );
                    let shapes = property["anyOf"].as_array().expect("both array shapes");
                    assert_eq!(shapes.len(), 2);
                    assert!(shapes.iter().all(|s| s["type"] == "array"));
                    assert_eq!(shapes[0]["items"]["type"], "string");
                    assert_eq!(shapes[0]["items"]["maxLength"], 1024);
                    assert_eq!(shapes[1]["items"]["$ref"], "#/$defs/GlobInput");
                    let rule = &schema["$defs"]["GlobInput"];
                    assert_eq!(rule["required"], json!(["pattern"]));
                    assert_eq!(rule["properties"]["pattern"]["maxLength"], 1024);
                    assert_eq!(rule["properties"]["caseInsensitive"]["type"], "boolean");
                    assert_eq!(rule["additionalProperties"], false);
                } else {
                    assert_eq!(property["items"]["type"], "string");
                    assert!(property.get("anyOf").is_none());
                }
                assert!(property.get("oneOf").is_none());
                assert!(!required.contains(&json!(field)));
                let (count, length) = if matches!(field, "queries" | "fts" | "vector") {
                    (32, 4000)
                } else {
                    (128, 1024)
                };
                assert_eq!(property["maxItems"], count);
                if field != "globs" {
                    assert_eq!(property["items"]["maxLength"], length);
                }
                assert!(deserializes(args.clone()), "{name}.{field} omitted");
                let (valid, invalid) = if field == "globs" {
                    args[field] = json!(["src/**", "!src/tests/**"]);
                    assert!(deserializes(args.clone()), "{name}.globs string array");
                    (
                        json!([{"pattern":"*.rs","caseInsensitive":true},{"pattern":"!test.rs"}]),
                        json!(["src/**", {"pattern":"!tests/**"}]),
                    )
                } else {
                    (json!(["run"]), json!([{"pattern":"src/**"}]))
                };
                args[field] = valid;
                assert!(deserializes(args.clone()), "{name}.{field}");
                for bad in [
                    json!(null),
                    json!("src/**"),
                    json!(r#"["src/**"]"#),
                    invalid,
                    json!(["src/**", 1]),
                ] {
                    args[field] = bad;
                    if !args[field].is_null() {
                        assert!(!deserializes(args.clone()), "{name}.{field}");
                    }
                    let request = CallToolRequestParams::new(name)
                        .with_arguments(args.as_object().expect("arguments").clone());
                    let error = client.call_tool(request).await.expect_err("invalid list");
                    let rmcp::ServiceError::McpError(error) = error else {
                        panic!("expected an MCP parameter error, got {error:?}");
                    };
                    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
                    if args[field].is_null() {
                        assert_eq!(
                            error.message,
                            format!("{field} cannot be null; omit the field to use its default")
                        );
                    } else if field == "globs" {
                        assert!(error.message.starts_with(
                            "globs must be an array of strings or an array of rule objects"
                        ));
                    } else {
                        assert!(
                            error.message.starts_with(&format!(
                                "{field} must be an array of strings, e.g. ["
                            ))
                        );
                    }
                }
                args.as_object_mut().expect("arguments").remove(field);
            }
        }
        client.cancel().await.expect("close client");
        task.await.expect("server task").expect("server stop");
    }

    #[test]
    fn agent_server_exposes_search_and_graph_tools_without_admin_tools() {
        let server = ZvecGrepMcpServer::agent_direct(Arc::new(ZvecGrep::new()));
        let tools = server.listed_tools();
        let names = tools
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(names, AGENT_TOOL_NAMES);
        assert!(names.iter().all(|name| !name.contains("_index")));
        assert!(!names.contains(&"zvec_grep_rg"));
        assert!(server.get_info().instructions.is_some());
    }

    #[test]
    fn full_server_exposes_all_tools() {
        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));
        let names = server
            .listed_tools()
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, FULL_TOOL_NAMES);
        assert!(
            server
                .get_info()
                .instructions
                .is_some_and(|instructions| instructions.contains("zvec_grep_index"))
        );
    }

    #[tokio::test]
    async fn codegraph_cache_is_root_scoped_and_refreshes_current_source() {
        let first = tempdir().expect("first workspace");
        let second = tempdir().expect("second workspace");
        let first_source = first.path().join("module.py");
        fs::write(
            &first_source,
            "def target():\n    pass\ndef caller():\n    target()\n",
        )
        .expect("first Python source");
        fs::write(second.path().join("module.py"), "def target():\n    pass\n")
            .expect("second Python source");
        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));

        let first_index = server
            .codegraph_index(first.path().to_path_buf())
            .await
            .expect("first codegraph");
        assert_eq!(
            first_index
                .blast_radius("target", Some(1))
                .expect("first callers")
                .callers_by_depth,
            [vec!["module.py::caller".to_owned()]]
        );
        let second_index = server
            .codegraph_index(second.path().to_path_buf())
            .await
            .expect("second codegraph");
        assert!(
            second_index
                .blast_radius("target", Some(1))
                .expect("second callers")
                .callers_by_depth
                .is_empty()
        );

        fs::write(
            first_source,
            "def target():\n    pass\ndef caller():\n    pass\n",
        )
        .expect("updated first source");
        let refreshed = server
            .codegraph_index(first.path().to_path_buf())
            .await
            .expect("refreshed first codegraph");
        assert!(
            refreshed
                .blast_radius("target", Some(1))
                .expect("refreshed callers")
                .callers_by_depth
                .is_empty()
        );
        assert!(
            second_index
                .blast_radius("target", Some(1))
                .expect("second workspace remains isolated")
                .callers_by_depth
                .is_empty()
        );
    }

    #[tokio::test]
    async fn codegraph_capabilities_are_root_scoped_and_report_reserved_relations() {
        let workspace = tempdir().expect("workspace");
        fs::write(
            workspace.path().join("main.go"),
            "package main\n\nfunc main() {}\n",
        )
        .expect("Go source");
        fs::write(workspace.path().join("lib.rs"), "pub fn helper() {}\n").expect("Rust source");
        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));

        let result = server
            .zvec_grep_codegraph_capabilities(super::Parameters(super::RootInput {
                root: workspace.path().display().to_string(),
            }))
            .await
            .expect("capabilities tool call");
        let structured = result.structured_content.expect("structured capabilities");
        assert_eq!(
            structured["project_languages"],
            serde_json::json!(["go", "rust"])
        );
        assert_eq!(
            structured["relation_capabilities"]
                .as_array()
                .expect("relation capabilities")
                .iter()
                .find(|capability| capability["relation"] == "implements")
                .expect("implements capability")["status"],
            "supported"
        );
        assert_eq!(
            structured["relation_capabilities"]
                .as_array()
                .expect("relation capabilities")
                .iter()
                .find(|capability| capability["relation"] == "overrides")
                .expect("overrides capability")["status"],
            "reserved"
        );
    }

    #[tokio::test]
    async fn codegraph_relation_qrels_are_stable_through_mcp_tools() {
        let fixture_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../zg-codegraph/tests/fixtures/codegraph-relations-20260928");
        for language in ["go", "rust", "typescript", "python", "java"] {
            let fixture = fixture_root.join(language);
            let truth = read_relation_fixture_truth(&fixture);
            let workspace = copy_relation_fixture(&fixture, &truth);
            let root = workspace.path().display().to_string();
            let server =
                ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));

            for qrel in truth["topology_qrels"]["neighbors"]
                .as_array()
                .expect("neighbor qrels")
            {
                let result = server
                    .zvec_grep_codegraph_neighbors(super::Parameters(CodeGraphNeighborsInput {
                        root: root.clone(),
                        query: qrel["query"].as_str().expect("neighbor query").to_owned(),
                        relations: Some(relation_names(&qrel["relations"])),
                        include_possible: Some(false),
                    }))
                    .await
                    .expect("MCP neighbors tool call")
                    .structured_content
                    .expect("MCP neighbors structured output");
                assert_mcp_neighbors(&result, qrel);
            }

            for qrel in truth["topology_qrels"]["paths"]
                .as_array()
                .expect("path qrels")
            {
                let result = server
                    .zvec_grep_codegraph_relation_path(super::Parameters(
                        CodeGraphRelationPathInput {
                            root: root.clone(),
                            source: qrel["source"].as_str().expect("path source").to_owned(),
                            target: qrel["target"].as_str().expect("path target").to_owned(),
                            relations: Some(relation_names(&qrel["relations"])),
                            include_possible: Some(false),
                        },
                    ))
                    .await
                    .expect("MCP relation path tool call")
                    .structured_content
                    .expect("MCP relation path structured output");
                assert_eq!(result["path"], qrel["path"]);
                assert_eq!(result["relations"], qrel["edge_kinds"]);
                assert_eq!(
                    result["possible"].as_bool().unwrap_or(false),
                    qrel["possible"]
                );
            }

            for qrel in truth["affected_qrels"].as_array().expect("affected qrels") {
                let result = server
                    .zvec_grep_codegraph_affected(super::Parameters(CodeGraphAffectedInput {
                        root: root.clone(),
                        query: qrel["query"].as_str().expect("affected query").to_owned(),
                        depth: Some(
                            usize::try_from(qrel["depth"].as_u64().expect("affected depth"))
                                .expect("affected depth fits usize"),
                        ),
                        relations: Some(relation_names(&qrel["relations"])),
                        include_possible: Some(qrel["include_possible"].as_bool().unwrap_or(false)),
                    }))
                    .await
                    .expect("MCP affected tool call")
                    .structured_content
                    .expect("MCP affected structured output");
                assert_mcp_affected(&result, qrel);
            }
        }
    }

    fn read_relation_fixture_truth(fixture: &Path) -> Value {
        serde_json::from_slice(
            &fs::read(fixture.join("truth.json")).expect("relation fixture truth"),
        )
        .expect("valid relation fixture truth")
    }

    fn copy_relation_fixture(fixture: &Path, truth: &Value) -> tempfile::TempDir {
        let workspace = tempdir().expect("relation fixture workspace");
        for relative in truth["source_sha256"]
            .as_object()
            .expect("source hashes")
            .keys()
        {
            let source = fixture.join(relative);
            let target = workspace.path().join(relative);
            fs::create_dir_all(target.parent().expect("fixture target parent"))
                .expect("fixture target directory");
            fs::copy(source, target).expect("copy relation fixture input");
        }
        workspace
    }

    fn relation_names(value: &Value) -> Vec<String> {
        value
            .as_array()
            .expect("relation list")
            .iter()
            .map(|relation| relation.as_str().expect("relation name").to_owned())
            .collect()
    }

    fn assert_mcp_neighbors(actual: &Value, qrel: &Value) {
        assert_eq!(actual["relation_filter"], qrel["relations"]);
        for direction in ["outgoing", "incoming"] {
            let actual_edges = actual["neighbors"]
                .as_array()
                .expect("neighbors")
                .iter()
                .filter(|neighbor| neighbor["direction"] == direction)
                .map(|neighbor| {
                    (
                        mcp_node_label(&neighbor["node"]),
                        neighbor["relation"]["kind"]
                            .as_str()
                            .expect("relation kind")
                            .to_owned(),
                        neighbor["relation"]["target_name"]
                            .as_str()
                            .map(str::to_owned),
                    )
                })
                .collect::<BTreeSet<_>>();
            let expected_edges = qrel[direction]
                .as_array()
                .expect("expected neighbors")
                .iter()
                .map(|neighbor| {
                    (
                        neighbor["node"].as_str().expect("expected node").to_owned(),
                        neighbor["kind"]
                            .as_str()
                            .expect("expected relation kind")
                            .to_owned(),
                        neighbor["target_name"].as_str().map(str::to_owned),
                    )
                })
                .collect::<BTreeSet<_>>();
            assert_eq!(actual_edges, expected_edges);
        }
    }

    fn assert_mcp_affected(actual: &Value, qrel: &Value) {
        assert_eq!(actual["relation_filter"], qrel["relations"]);
        assert_mcp_affected_levels(&actual["affected_by_depth"], &qrel["definite"]);
        assert_mcp_affected_levels(&actual["possible_affected_by_depth"], &qrel["possible"]);
    }

    fn assert_mcp_affected_levels(actual: &Value, expected: &Value) {
        let actual_levels = actual.as_array().expect("affected levels");
        let expected_levels = expected.as_array().expect("expected affected levels");
        assert_eq!(actual_levels.len(), expected_levels.len());
        for (actual_level, expected_level) in actual_levels.iter().zip(expected_levels) {
            let actual_nodes = actual_level
                .as_array()
                .expect("affected level")
                .iter()
                .map(|neighbor| {
                    (
                        mcp_node_label(&neighbor["node"]),
                        neighbor["relation"]["kind"]
                            .as_str()
                            .expect("relation kind")
                            .to_owned(),
                    )
                })
                .collect::<BTreeSet<_>>();
            let expected_nodes = expected_level
                .as_array()
                .expect("expected affected level")
                .iter()
                .map(|neighbor| {
                    (
                        neighbor["node"].as_str().expect("expected node").to_owned(),
                        neighbor["kind"]
                            .as_str()
                            .expect("expected relation kind")
                            .to_owned(),
                    )
                })
                .collect::<BTreeSet<_>>();
            assert_eq!(actual_nodes, expected_nodes);
        }
    }

    fn mcp_node_label(node: &Value) -> String {
        node["path"].as_str().map_or_else(
            || node["name"].as_str().expect("node name").to_owned(),
            |path| format!("{path}::{}", node["name"].as_str().expect("node name")),
        )
    }

    #[tokio::test]
    async fn blast_radius_tool_consumes_source_pinned_go_callfacts() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../zg-codegraph/tests/fixtures/go-blast-radius");
        let workspace = tempdir().expect("Go fixture workspace");
        let context_sha256 = write_mcp_fixture_callfacts(&fixture, workspace.path());

        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));
        let result = server
            .zvec_grep_callgraph_blast_radius(super::Parameters(super::CallGraphBlastRadiusInput {
                root: workspace.path().display().to_string(),
                function: "app.Target".to_owned(),
                depth: Some(3),
            }))
            .await
            .expect("blast-radius tool call");
        let structured = result.structured_content.expect("structured tool result");
        assert_eq!(
            structured["callers_by_depth"],
            serde_json::json!([
                ["app/calls.go::Direct"],
                ["app/calls.go::Transitive"],
                ["app/calls.go::Deep"]
            ])
        );
        assert_eq!(structured["go_callfacts_context_sha256"], context_sha256);

        let possible = server
            .zvec_grep_callgraph_blast_radius(super::Parameters(super::CallGraphBlastRadiusInput {
                root: workspace.path().display().to_string(),
                function: "app.Worker.Execute".to_owned(),
                depth: Some(2),
            }))
            .await
            .expect("interface blast-radius tool call")
            .structured_content
            .expect("structured interface result");
        assert_eq!(possible["callers_by_depth"], serde_json::json!([]));
        assert_eq!(
            possible["possible_callers_by_depth"],
            serde_json::json!([
                ["app/calls.go::InterfaceCaller"],
                ["app/calls.go::InterfaceCallerOuter"]
            ])
        );

        fs::remove_file(workspace.path().join(".zvec-grep/go-callfacts-v2.json"))
            .expect("remove opt-in sidecar");
        let fallback = server
            .zvec_grep_callgraph_blast_radius(super::Parameters(super::CallGraphBlastRadiusInput {
                root: workspace.path().display().to_string(),
                function: "app.Worker.Execute".to_owned(),
                depth: Some(1),
            }))
            .await
            .expect("syntax fallback tool call")
            .structured_content
            .expect("structured fallback result");
        assert_eq!(
            fallback["callers_by_depth"],
            serde_json::json!([["app/calls.go::InterfaceCaller"]])
        );
        assert_eq!(fallback["possible_callers_by_depth"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn blast_radius_tool_omitted_depth_is_exhaustive() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../zg-codegraph/tests/fixtures/go-blast-radius");
        let workspace = tempdir().expect("Go fixture workspace");
        write_mcp_fixture_callfacts(&fixture, workspace.path());
        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));
        let result = server
            .zvec_grep_callgraph_blast_radius(super::Parameters(super::CallGraphBlastRadiusInput {
                root: workspace.path().display().to_string(),
                function: "app.Target".to_owned(),
                depth: None,
            }))
            .await
            .expect("omitted-depth blast-radius tool call")
            .structured_content
            .expect("structured result");
        assert_eq!(
            result["callers_by_depth"],
            serde_json::json!([
                ["app/calls.go::Direct"],
                ["app/calls.go::Transitive"],
                ["app/calls.go::Deep"]
            ])
        );
    }

    fn write_mcp_fixture_callfacts(fixture: &std::path::Path, root: &std::path::Path) -> String {
        for relative in ["go.mod", "app/calls.go", "dep/dep.go"] {
            let source = fixture.join(relative);
            let target = root.join(relative);
            fs::create_dir_all(target.parent().expect("fixture parent"))
                .expect("fixture directory");
            fs::copy(source, target).expect("copy Go fixture source");
        }

        let truth: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture.join("truth.json")).expect("fixture truth"))
                .expect("decode fixture truth");
        let files = truth["source_sha256"]
            .as_object()
            .expect("source digests")
            .iter()
            .filter(|(path, _)| {
                std::path::Path::new(path)
                    .extension()
                    .is_some_and(|extension| extension == "go")
            })
            .map(|(path, digest)| serde_json::json!({"path": path, "sha256": digest}))
            .collect::<Vec<_>>();
        let context_files = truth["source_sha256"]
            .as_object()
            .expect("source digests")
            .iter()
            .filter(|(path, _)| {
                matches!(
                    std::path::Path::new(path)
                        .file_name()
                        .and_then(|name| name.to_str()),
                    Some("go.mod" | "go.sum" | "go.work" | "go.work.sum")
                )
            })
            .map(|(path, digest)| zg_engine::codegraph::GoCallFactsFile {
                path: path.clone(),
                sha256: digest.as_str().expect("context digest").to_owned(),
            })
            .collect();
        let context = GoCallFactsContext {
            go_version: "go1.26.0".to_owned(),
            go_mod: "go.mod".to_owned(),
            go_work: String::new(),
            settings: fixture_context_settings(),
            context_files,
        };
        let context_sha256 = context.fingerprint();
        let sidecar = serde_json::json!({
            "schema": "zvec-grep.go-callfacts",
            "version": 2,
            "context": context,
            "context_sha256": context_sha256.clone(),
            "files": files,
            "calls": truth["calls"],
        });
        let sidecar_path = root.join(".zvec-grep/go-callfacts-v2.json");
        fs::create_dir_all(sidecar_path.parent().expect("sidecar parent"))
            .expect("sidecar directory");
        fs::write(
            sidecar_path,
            serde_json::to_vec_pretty(&sidecar).expect("serialize sidecar"),
        )
        .expect("write Go facts");
        context_sha256
    }

    fn fixture_context_settings() -> BTreeMap<String, String> {
        [
            "GO111MODULE",
            "GO386",
            "GOAMD64",
            "GOARCH",
            "GOARM",
            "GOARM64",
            "CGO_ENABLED",
            "GOEXPERIMENT",
            "GOFLAGS",
            "GOMIPS",
            "GOMIPS64",
            "GOOS",
            "GOPPC64",
            "GORISCV64",
            "GOTOOLCHAIN",
            "GOWASM",
        ]
        .into_iter()
        .map(|name| {
            let value = match name {
                "GOOS" => "darwin",
                "GOARCH" => "arm64",
                "CGO_ENABLED" => "1",
                _ => "",
            };
            (name.to_owned(), value.to_owned())
        })
        .collect()
    }

    #[test]
    fn index_input_accepts_one_model_and_rejects_model_routes() {
        let parsed: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(),
            "embedding": "local/potion-code-16m-v2",
            "device": "cpu"
        }))
        .expect("single model input");
        let IndexToolRequest::Index { options, .. } =
            parsed.into_request().expect("single model request")
        else {
            panic!("index");
        };
        let model = options.embedding.expect("selected model");
        assert_eq!(model.reference, "local/potion-code-16m-v2");
        assert_eq!(model.device, super::Device::Cpu);

        for patch in [
            serde_json::json!({"embeddingRoutes": {"text":"one"}}),
            serde_json::json!({"embeddingRoutes": {}}),
            serde_json::json!({"embedding":"one", "embeddingRoutes":{"text":"two"}}),
            serde_json::json!({"embedding":["one", "two"]}),
        ] {
            let mut value = patch;
            value["root"] = serde_json::json!(test_root());
            assert!(serde_json::from_value::<IndexInput>(value).is_err());
        }
        let schema =
            serde_json::to_value(schemars::schema_for!(IndexInput)).expect("index input schema");
        assert!(schema["properties"].get("embedding").is_some());
        assert!(schema["properties"].get("embeddingRoutes").is_none());
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn index_updates_preserve_omitted_empty_false_and_null_values() {
        let parsed: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(), "globs": [],
            "hidden": false, "followSymlinks": false, "nestedGit": false, "ignoreFiles": [],
            "maxDepth": null, "maxFileSizeBytes": null
        }))
        .expect("valid test fixture");
        let IndexToolRequest::Index { options, .. } =
            parsed.into_request().expect("valid test fixture")
        else {
            panic!("index");
        };
        assert_eq!(options.scan.globs, Some(Vec::new()));
        assert_eq!(options.scan.hidden, Some(false));
        assert_eq!(options.scan.follow_symlinks, Some(false));
        assert_eq!(options.scan.nested_git, Some(false));
        assert_eq!(options.scan.no_ignore, None);
        assert_eq!(options.scan.ignore_files, Some(Vec::new()));
        assert_eq!(options.scan.max_depth, Some(None));
        assert_eq!(options.scan.max_file_size_bytes, Some(None));
    }

    #[test]
    fn index_lists_preserve_saved_rules_and_replaced_globs_round_trip() {
        // Typed rules replace the complete saved list in order.
        let parsed: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(),
            "globs": [{"pattern": "*.MD", "caseInsensitive": true}, {"pattern": "secret/**"}],
        }))
        .expect("typed globs");
        let IndexToolRequest::Index { options, .. } = parsed.into_request().expect("request")
        else {
            panic!("index request expected");
        };
        let mut scan = super::ScanRules {
            globs: vec![super::GlobRule {
                pattern: "!secret/**".to_owned(),
                case_insensitive: true,
            }],
            ..Default::default()
        };
        options.scan.apply(&mut scan);
        assert_eq!(
            scan.globs,
            vec![
                super::GlobRule {
                    pattern: "*.MD".to_owned(),
                    case_insensitive: true
                },
                super::GlobRule::from("secret/**"),
            ]
        );

        // String arrays replace the complete saved list; empty clears it.
        let parsed: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(),
            "globs": ["*.go"],
        }))
        .expect("string globs");
        let IndexToolRequest::Index { options, .. } = parsed.into_request().expect("request")
        else {
            panic!("index request expected");
        };
        let mut saved = super::ScanRules {
            globs: vec![
                super::GlobRule::from("*.rs"),
                super::GlobRule {
                    pattern: "*.MD".to_owned(),
                    case_insensitive: true,
                },
            ],
            ..Default::default()
        };
        options.scan.apply(&mut saved);
        assert_eq!(saved.globs, vec![super::GlobRule::from("*.go")]);

        // Omitting globs preserves the saved list.
        let parsed: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(),
        }))
        .expect("no globs");
        let IndexToolRequest::Index { options, .. } = parsed.into_request().expect("request")
        else {
            panic!("index request expected");
        };
        let mut kept = super::ScanRules {
            globs: vec![super::GlobRule::from("*.rs")],
            ..Default::default()
        };
        options.scan.apply(&mut kept);
        assert_eq!(kept.globs, vec![super::GlobRule::from("*.rs")]);

        // An empty array clears the saved list.
        let parsed: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(),
            "globs": [],
        }))
        .expect("empty globs");
        let IndexToolRequest::Index { options, .. } = parsed.into_request().expect("request")
        else {
            panic!("index request expected");
        };
        let mut cleared = super::ScanRules {
            globs: vec![super::GlobRule::from("*.rs")],
            ..Default::default()
        };
        options.scan.apply(&mut cleared);
        assert_eq!(cleared.globs, Vec::new());

        // The status surface round-trips: glob_rules on the published root
        // spec preserve the mixed rule order and case sensitivity, and
        // replay as index globs without change.
        let mixed = super::ScanRules {
            globs: vec![
                super::GlobRule {
                    pattern: "*.MD".to_owned(),
                    case_insensitive: true,
                },
                super::GlobRule::from("!secret/**"),
                super::GlobRule {
                    pattern: "*.txt".to_owned(),
                    case_insensitive: true,
                },
            ],
            ..Default::default()
        };
        let root = test_root();
        let output = super::RootSpecOutput::new(&root, mixed.clone());
        let status = serde_json::to_value(&output).expect("status JSON");
        let rules = status["glob_rules"]
            .as_array()
            .expect("glob_rules round-trips");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0]["caseInsensitive"], true);
        assert_eq!(rules[1]["caseInsensitive"], false);
        assert_eq!(rules[2]["caseInsensitive"], true);
        // Replay the status rules as index globs.
        let replay: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(),
            "globs": rules,
        }))
        .expect("status rules replay as index globs");
        let IndexToolRequest::Index { options, .. } = replay.into_request().expect("request")
        else {
            panic!("index request expected");
        };
        let mut replayed = super::ScanRules::default();
        options.scan.apply(&mut replayed);
        assert_eq!(replayed.globs, mixed.globs);
    }

    #[test]
    fn running_index_completion_includes_the_unchanged_baseline() {
        use zg_engine::api::{
            index::progress::{IndexProgress, IndexProgressPhase},
            info::result::{IndexStats, IndexStatus, IndexStatusSnapshot},
        };
        let runtime = super::IndexRuntimeSnapshot {
            index_status: Some(IndexStatusSnapshot {
                status: IndexStatus::Stale,
                stats: Some(IndexStats {
                    files_scanned: 1001,
                    files_unchanged: 1000,
                    ..Default::default()
                }),
                checked_epoch_ms: 0,
            }),
            completion_baseline: None,
            watcher_active: false,
            dirty_revision: 0,
            indexed_revision: 0,
            active_job_id: None,
            job_state: Some(super::IndexOperationState::Running),
            progress: Some(IndexProgress {
                phase: IndexProgressPhase::Indexing,
                files_total: Some(1),
                files_indexed: Some(1),
                files_failed: Some(0),
                detail: None,
                embedding: None,
            }),
            error: None,
        };
        let output = super::IndexRuntimeStatusOutput::from(runtime.clone());
        let completion = output.completion.expect("running completion");
        assert_eq!((completion.completed, completion.total), (1001, 1001));

        let mut detached = runtime;
        detached.completion_baseline = detached.index_status.take();
        let output = super::IndexRuntimeStatusOutput::from(detached);
        assert!(output.index_status.is_none());
        let completion = output.completion.expect("retained completion baseline");
        assert_eq!((completion.completed, completion.total), (1001, 1001));
    }

    #[test]
    fn index_contract_rejects_query_only_format_and_category_filters() {
        let schema =
            serde_json::to_value(schemars::schema_for!(IndexInput)).expect("index input schema");
        let output_schema = serde_json::to_value(schemars::schema_for!(super::RootSpecOutput))
            .expect("scan status schema");
        for (input_field, output_field) in [
            ("formats", "formats"),
            ("excludedFormats", "excluded_formats"),
            ("categories", "categories"),
            ("excludedCategories", "excluded_categories"),
        ] {
            let mut value = serde_json::json!({ "root": test_root() });
            value[input_field] = serde_json::json!([]);
            assert!(serde_json::from_value::<IndexInput>(value).is_err());
            assert!(schema["properties"].get(input_field).is_none());
            assert!(output_schema["properties"].get(output_field).is_none());
        }
    }

    #[test]
    fn nested_git_is_index_only_and_status_preserves_both_boolean_values() {
        for value in [true, false] {
            let input: IndexInput = serde_json::from_value(serde_json::json!({
                "root": test_root(), "nestedGit": value
            }))
            .expect("index input");
            let IndexToolRequest::Index { options, .. } =
                input.into_request().expect("index request")
            else {
                panic!("index");
            };
            assert_eq!(options.scan.nested_git, Some(value));
            assert!(
                serde_json::from_value::<SearchInput>(serde_json::json!({
                    "root": test_root(), "query": "needle", "nestedGit": value
                }))
                .is_err()
            );
            let output = super::RootSpecOutput::new(
                &test_root(),
                super::ScanRules {
                    nested_git: value,
                    ..super::ScanRules::default()
                },
            );
            assert_eq!(
                serde_json::to_value(output).expect("status output")["nested_git"],
                value
            );
        }
        assert!(index_input().into_request().is_ok());
        let IndexToolRequest::Index { options, .. } =
            index_input().into_request().expect("omitted option")
        else {
            panic!("index");
        };
        assert_eq!(options.scan.nested_git, None);
    }

    #[test]
    fn search_accepts_ordered_globs_and_engine_formats_and_rejects_scan_options() {
        let parsed: SearchInput = serde_json::from_value(serde_json::json!({
            "root": test_root(), "query": "needle",
            "globs": [{"pattern": "*.RS", "caseInsensitive": true}, {"pattern": "!test.rs"}, {"pattern": " notes/** "}],
            "formats": ["rust"], "categories": ["code"],
            "modifiedAfter": 0, "modifiedBefore": 20, "symbolTypes": ["function"]
        }))
        .expect("valid test fixture");
        let request = parsed.into_request().expect("valid test fixture");
        assert_eq!(request.filter.globs[0].pattern, "*.RS");
        assert!(request.filter.globs[0].case_insensitive);
        assert!(!request.filter.globs[1].case_insensitive);
        assert_eq!(request.filter.globs[2].pattern, " notes/** ");
        assert_eq!(request.filter.formats[0].as_str(), "rust");
        assert_eq!(request.filter.categories[0].as_str(), "code");
        assert_eq!(request.filter.modified_after_epoch_ms, Some(0));
        assert_eq!(request.filter.modified_before_epoch_ms, Some(20));
        assert_eq!(
            request.filter.symbol_types,
            vec![super::SymbolType::Function]
        );
        assert_eq!(request.rg_options.modified_after_epoch_ms, None);
        assert!(request.globs.is_empty() && request.file_types.is_empty());
        assert!(
            serde_json::from_value::<SearchInput>(serde_json::json!({
                "root": test_root(), "query": "needle", "hidden": true
            }))
            .is_err()
        );
    }

    #[test]
    fn maps_full_index_to_index_request() {
        let request = index_input()
            .into_request()
            .expect("index input should map");
        let IndexToolRequest::Index {
            options: request,
            wait,
            debug,
        } = request
        else {
            panic!("index tool must create an index request");
        };
        assert!(wait);
        assert!(debug);
        assert_eq!(request.root, Some(test_root()));
        assert_eq!(
            request.scan.globs.as_ref().expect("valid test fixture")[0].pattern,
            "*.rs"
        );
        assert_eq!(request.name.as_deref(), Some("search-engine"));
        assert_eq!(
            request
                .embedding
                .as_ref()
                .map(|model| model.reference.as_str()),
            Some("potion-base-8M")
        );
    }

    #[test]
    fn index_name_is_optional_and_cannot_be_used_with_drop() {
        let input: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(),
        }))
        .expect("index input allows an omitted name");
        let IndexToolRequest::Index { options, .. } = input.into_request().expect("index input")
        else {
            panic!("index request");
        };
        assert!(options.name.is_none());

        let input: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(),
            "name": "search-engine",
            "drop": true,
        }))
        .expect("drop input");
        assert!(input.into_request().is_err());

        let schema = serde_json::to_value(schemars::schema_for!(IndexInput)).expect("index schema");
        assert!(schema["properties"].get("name").is_some());
        assert!(
            !schema["required"]
                .as_array()
                .expect("required properties")
                .iter()
                .any(|field| field == "name")
        );
    }

    #[cfg(windows)]
    #[test]
    fn rg_command_preserves_unquoted_windows_path_separators() {
        assert_eq!(
            super::scan_rg_command(r"rg needle src\cli").expect("managed rg command"),
            ["rg", "needle", r"src\cli"]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn rg_command_preserves_unquoted_shell_escapes() {
        assert_eq!(
            super::scan_rg_command(r"rg needle src\ cli").expect("managed rg command"),
            ["rg", "needle", "src cli"]
        );
    }

    #[test]
    fn maps_full_rg_without_using_a_shell_and_enforces_root_scope() {
        let request = RgInput {
            root: test_root().display().to_string(),
            command: "rg -n -F 'resident manager' src | head -5".to_owned(),
        }
        .into_request()
        .expect("managed rg should map");
        assert_eq!(request.root, Some(test_root()));
        assert_eq!(request.query.as_deref(), Some("resident manager"));
        assert_eq!(request.rg_paths, [PathBuf::from("src")]);
        assert_eq!(request.limit, Some(5));
        assert!(request.rg_options.fixed_strings);

        assert!(
            RgInput {
                root: test_root().display().to_string(),
                command: "rg needle ../secret".to_owned(),
            }
            .into_request()
            .is_err()
        );
        assert!(
            RgInput {
                root: test_root().display().to_string(),
                command: "rg $(whoami)".to_owned(),
            }
            .into_request()
            .is_err()
        );
    }

    #[test]
    fn rejects_relative_roots_and_empty_queries() {
        let mut relative = input();
        relative.root = PathBuf::from("workspace").display().to_string();
        assert!(relative.into_request().is_err());

        let mut empty = input();
        empty.query = Some("  ".to_owned());
        empty.fts = None;
        assert!(empty.into_request().is_err());
    }

    #[test]
    fn range_labels_show_covered_lines_and_preserve_empty_positions() {
        for (start_line, end_line, start_byte_offset, end_byte_offset, end_byte_column, label) in [
            (1, 2, 0, 4, 0, "1"),
            (1, 3, 0, 8, 0, "1-2"),
            (1, 3, 0, 9, 1, "1-3"),
            (3, 3, 8, 8, 0, "3"),
        ] {
            let range = super::ContentRange::Text {
                start_line,
                end_line,
                start_byte_offset,
                end_byte_offset,
                start_byte_column: 0,
                end_byte_column,
            };
            assert_eq!(super::range_label(&range), label);
        }
    }

    fn index_input() -> IndexInput {
        IndexInput {
            root: test_root().display().to_string(),
            name: Some("search-engine".to_owned()),
            api_key: None,
            device: None,
            endpoint: None,
            drop: None,
            embedding: Some("potion-base-8M".to_owned()),
            rebuild: Some(false),
            reset_paths: None,
            globs: Some(super::GlobListInput::Rules(vec![super::GlobInput {
                pattern: "*.rs".to_owned(),
                case_insensitive: false,
            }])),
            file_types: None,
            excluded_file_types: None,
            hidden: None,
            no_ignore: None,
            nested_git: None,
            ignore_files: None,
            max_depth: None,
            max_file_size_bytes: None,
            follow_symlinks: None,
            embedding_concurrency: Some(2),
            debug: Some(true),
            wait: Some(true),
        }
    }
}
