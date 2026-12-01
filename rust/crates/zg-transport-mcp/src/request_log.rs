//! Per-request tool-call records (issue #114).
//!
//! Every MCP `tools/call` that reaches [`super::ZvecGrepMcpServer::call_tool`]
//! produces one [`RequestRecord`] handed to the installed
//! [`RequestRecorder`]. The daemon installs a JSONL writer backed by the
//! rotated request log; direct (stdio) servers run without a recorder. The
//! recorder is observability only: it must never change the outcome of a
//! call, so implementations swallow their own failures and the hook itself
//! stays out of the response path's error handling.
//!
//! The record schema is stable and queryable (`sqlite3`/`duckdb`/`jq`):
//! `ts_ms` is Unix epoch milliseconds, `result_count` counts the compact
//! search-result lines (or content blocks), and `freshness` is the value the
//! search tools report in their text response.

use std::{sync::Arc, time::Instant};

use rmcp::model::{CallToolResponse, ContentBlock, JsonObject};
use serde::Serialize;

/// Current record schema version. Bump on any field change and document the
/// migration in the daemon request-log docs.
pub const REQUEST_RECORD_SCHEMA_VERSION: u8 = 1;

/// One completed (or failed) MCP tool call.
#[derive(Clone, Debug, Serialize)]
pub struct RequestRecord {
    pub schema_version: u8,
    /// Unix epoch milliseconds.
    pub ts_ms: u64,
    pub tool: String,
    /// Workspace root the call targeted, when the tool takes one.
    pub root: Option<String>,
    /// Primary positional argument (`query`, `function`, `command`, ...),
    /// when the tool takes one.
    pub arg: Option<String>,
    pub latency_ms: u64,
    pub is_error: bool,
    /// Error message for failed calls (`is_error`).
    pub error: Option<String>,
    /// Compact result lines for search-style responses, content-block count
    /// otherwise; `None` when the response carries no result yet (elicitation
    /// or task responses).
    pub result_count: Option<u64>,
    /// Freshness the search tools reported, when present.
    pub freshness: Option<String>,
    /// Total response content size in bytes (non-text blocks count a nominal
    /// 64). The field name predates the bytes clarification; rename at the
    /// next schema bump.
    pub response_chars: u64,
}

/// Sink for [`RequestRecord`]s. Implementations must not panic and must not
/// block the caller: the daemon's writer buffers through a mutex-guarded
/// append of one pre-serialized line.
pub trait RequestRecorder: Send + Sync {
    fn record(&self, record: &RequestRecord);
}

/// Argument fields that carry a call's primary intent, in priority order.
/// The query-list fields (`queries`, `fts`, `vector`) accept a single string
/// or an array; arrays are joined with ` | ` so the record stays a string.
const PRIMARY_ARG_FIELDS: &[&str] = &[
    "query", "queries", "fts", "vector", "function", "command", "source", "target",
];

/// Extracts the recordable fields from a tool call's arguments. Allocation is
/// bounded by the argument values themselves; unknown tools record only what
/// they share.
pub(crate) fn extract_request_fields(
    arguments: Option<&JsonObject>,
) -> (Option<String>, Option<String>) {
    let Some(arguments) = arguments else {
        return (None, None);
    };
    let root = arguments
        .get("root")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let arg = PRIMARY_ARG_FIELDS.iter().find_map(|field| {
        let value = arguments.get(*field)?;
        match value {
            // Empty or whitespace-only scalars are absent, mirroring the
            // search normalizer: `{"query":"","queries":["q"]}` records the
            // query list, not the empty string.
            serde_json::Value::String(text) => (!text.trim().is_empty()).then(|| text.clone()),
            serde_json::Value::Array(items) => {
                let joined = items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .filter(|item| !item.is_empty())
                    .collect::<Vec<_>>()
                    .join(" | ");
                (!joined.is_empty()).then_some(joined)
            }
            _ => None,
        }
    });
    (root, arg)
}

/// The first text block of a response, for tool-level error messages.
fn first_text(response: &CallToolResponse) -> Option<String> {
    let rmcp::model::CallToolResponse::Complete(result) = response else {
        return None;
    };
    result.content.iter().find_map(|block| {
        if let ContentBlock::Text(text) = block {
            Some(text.text.clone())
        } else {
            None
        }
    })
}

/// Summarizes a completed tool response: compact result lines (or block
/// count), reported freshness, and total content size.
pub(crate) fn summarize_response(
    response: &CallToolResponse,
) -> (Option<u64>, Option<String>, u64) {
    let rmcp::model::CallToolResponse::Complete(result) = response else {
        // Elicitation and task responses carry no result yet.
        return (None, None, 0);
    };
    let mut result_count = 0_u64;
    let mut freshness = None;
    let mut chars = 0_u64;
    let mut saw_result_line = false;
    let mut saw_empty_marker = false;
    for block in &result.content {
        if let ContentBlock::Text(text) = block {
            chars += text.text.len() as u64;
            for line in text.text.lines() {
                if let Some(rest) = line.strip_prefix('#') {
                    // Compact search results are `#N ... matchedBy=...`; the
                    // `matchedBy` marker keeps markdown-style headings out.
                    if rest.starts_with(|character: char| character.is_ascii_digit())
                        && rest.contains("matchedBy=")
                    {
                        saw_result_line = true;
                        result_count += 1;
                    }
                } else if freshness.is_none()
                    && let Some(value) = line.strip_prefix("freshness: ")
                {
                    freshness = Some(value.trim().to_owned());
                } else if matches!(line, "No matches." | "No searchable files.") {
                    // The formatter's empty-search markers: the block count
                    // would record 1 for a search that found nothing.
                    saw_empty_marker = true;
                }
            }
        } else {
            // Non-text blocks (images, resources) are counted by a nominal
            // size; only their presence matters for the usage questions the
            // log answers.
            chars += NON_TEXT_BLOCK_NOMINAL_CHARS;
        }
    }
    let count = if saw_result_line {
        Some(result_count)
    } else if saw_empty_marker {
        Some(0)
    } else {
        (!result.content.is_empty()).then_some(result.content.len() as u64)
    };
    (count, freshness, chars)
}

/// Nominal size credited to a non-text content block in `response_chars`.
const NON_TEXT_BLOCK_NOMINAL_CHARS: u64 = 64;

/// Wraps one tool execution with recording. The recorder's failure is not
/// the caller's failure: a panicking or erroring recorder is a `warn!`, and
/// the tool result passes through untouched.
pub(crate) fn record_tool_call(
    recorder: Option<&Arc<dyn RequestRecorder>>,
    tool: &str,
    root: Option<String>,
    arg: Option<String>,
    started: Instant,
    outcome: &Result<CallToolResponse, rmcp::model::ErrorData>,
) {
    let Some(recorder) = recorder else {
        return;
    };
    let (result_count, freshness, response_chars, is_error, error) = match outcome {
        Ok(response) => {
            let (count, freshness, chars) = summarize_response(response);
            let is_error = match response {
                rmcp::model::CallToolResponse::Complete(result) => result.is_error == Some(true),
                _ => false,
            };
            // A tool-level error carries its message in the response content
            // (the engine's error_result path); protocol errors carry it in
            // ErrorData. Record it either way so failed calls are
            // diagnosable from the log alone.
            let error = if is_error { first_text(response) } else { None };
            (count, freshness, chars, is_error, error)
        }
        Err(error) => (None, None, 0, true, Some(error.message.to_string())),
    };
    let record = RequestRecord {
        schema_version: REQUEST_RECORD_SCHEMA_VERSION,
        ts_ms: unix_millis(),
        tool: tool.to_owned(),
        root,
        arg,
        latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        is_error,
        error,
        result_count,
        freshness,
        response_chars,
    };
    // The hook must never take the call down with it.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        recorder.record(&record);
    }));
    if result.is_err() {
        tracing::warn!(tool, "request recorder panicked; record dropped");
    }
}

/// Unix epoch milliseconds without a time-formatting dependency: `sqlite3`
/// renders it via `datetime(ts_ms/1000, 'unixepoch')`.
fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SearchPreview;
    use rmcp::model::{CallToolResult, TextContent};
    use serde_json::json;

    fn arguments(value: serde_json::Value) -> JsonObject {
        serde_json::from_value(value).expect("tool arguments")
    }

    #[test]
    fn extracts_root_and_the_primary_argument_in_priority_order() {
        let (root, arg) = extract_request_fields(Some(&arguments(json!({
            "root": "/repo",
            "query": "workflow discovery",
            "limit": 10
        }))));
        assert_eq!(root.as_deref(), Some("/repo"));
        assert_eq!(arg.as_deref(), Some("workflow discovery"));

        let (root, arg) = extract_request_fields(Some(&arguments(json!({
            "root": "/repo",
            "function": "SelfCorrectSelection",
            "depth": 2
        }))));
        assert_eq!(root.as_deref(), Some("/repo"));
        assert_eq!(arg.as_deref(), Some("SelfCorrectSelection"));

        let (root, arg) = extract_request_fields(Some(&arguments(json!({}))));
        assert_eq!(root, None);
        assert_eq!(arg, None);

        assert_eq!(extract_request_fields(None), (None, None));
    }

    #[test]
    fn summarizes_search_results_freshness_and_size() {
        let response = CallToolResponse::Complete(CallToolResult::success(vec![
            ContentBlock::Text(TextContent::new(
                "freshness: fresh\nresults: served_from_current_index\n\
                               #1 [g1] matchedBy=fts+vector src/a.go:1-2\n\
                               #2 [g1] matchedBy=vector src/b.go:3-4\n",
            )),
            ContentBlock::Text(TextContent::new("auditor notes")),
        ]));
        let (count, freshness, chars) = summarize_response(&response);
        assert_eq!(count, Some(2));
        assert_eq!(freshness.as_deref(), Some("fresh"));
        assert_eq!(
            chars,
            ("freshness: fresh\nresults: served_from_current_index\n\
               #1 [g1] matchedBy=fts+vector src/a.go:1-2\n\
               #2 [g1] matchedBy=vector src/b.go:3-4\n"
                .len()
                + "auditor notes".len()) as u64
        );
    }

    #[test]
    fn non_search_text_counts_content_blocks_instead_of_lines() {
        let response =
            CallToolResponse::Complete(CallToolResult::success(vec![ContentBlock::Text(
                TextContent::new("{\"callers\": []}"),
            )]));
        let (count, freshness, _) = summarize_response(&response);
        assert_eq!(count, Some(1));
        assert_eq!(freshness, None);
    }

    #[test]
    fn empty_and_non_complete_responses_carry_no_result_count() {
        let empty = CallToolResponse::Complete(CallToolResult::default());
        assert_eq!(summarize_response(&empty).0, None);
    }

    /// Boundary test against the real formatter: the summarizer's line
    /// heuristics must track `format_search_result`'s actual output, not a
    /// hand-written approximation of it — across every captured fixture
    /// case, including the empty-result and multi-group presentations.
    #[test]
    fn the_summarizer_reads_the_real_search_format() {
        let cases = zg_testkit::load_mcp_search_cases(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../compat/mcp/search-presentation.json"),
        )
        .expect("captured Node.js MCP fixtures");
        assert!(
            cases.len() > 1,
            "the boundary test must cover several cases"
        );
        for case in cases {
            let result: zg_engine::api::context::ContextResult =
                serde_json::from_value(case.result).expect("context");
            let items = result.items.len() as u64;
            let text = crate::search_format::format_search_result(&result, SearchPreview::Short);
            let response =
                CallToolResponse::Complete(CallToolResult::success(vec![ContentBlock::Text(
                    TextContent::new(text),
                )]));
            let (count, recorded_freshness, chars) = summarize_response(&response);
            assert_eq!(
                count,
                Some(items),
                "case {}: the summarizer must count the formatter's result lines",
                case.id
            );
            assert!(
                recorded_freshness.as_deref() == Some("fresh")
                    || recorded_freshness.as_deref() == Some("possibly_stale"),
                "case {}: unexpected freshness {recorded_freshness:?}",
                case.id
            );
            assert!(chars > 0, "case {}", case.id);
        }
    }

    #[derive(Default)]
    struct PanickingRecorder;
    impl RequestRecorder for PanickingRecorder {
        fn record(&self, _record: &RequestRecord) {
            panic!("recorder is broken");
        }
    }

    #[derive(Default)]
    struct CapturingRecorder(std::sync::Mutex<Vec<RequestRecord>>);
    impl RequestRecorder for CapturingRecorder {
        fn record(&self, record: &RequestRecord) {
            self.0.lock().expect("capture lock").push(record.clone());
        }
    }

    #[test]
    fn a_panicking_recorder_never_fails_the_call() {
        let recorder: Arc<dyn RequestRecorder> = Arc::new(PanickingRecorder);
        let ok: Result<CallToolResponse, rmcp::model::ErrorData> =
            Ok(CallToolResponse::Complete(CallToolResult::default()));
        record_tool_call(
            Some(&recorder),
            "zvec_grep_search",
            None,
            None,
            Instant::now(),
            &ok,
        );
    }

    #[test]
    fn records_success_and_error_outcomes_with_latency() {
        let recorder = Arc::new(CapturingRecorder::default());
        let ok: Result<CallToolResponse, rmcp::model::ErrorData> =
            Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                ContentBlock::Text(TextContent::new(
                    "freshness: stale\n#1 matchedBy=fts src/x.go:1\n",
                )),
            ])));
        let (root, arg) = extract_request_fields(Some(&arguments(json!({
            "root": "/repo", "query": "q"
        }))));
        record_tool_call(
            Some(&(Arc::clone(&recorder) as Arc<dyn RequestRecorder>)),
            "zvec_grep_search",
            root,
            arg,
            Instant::now(),
            &ok,
        );
        // Multi-group searches record their joined query list; the path
        // tools record their source node.
        let (root, arg) = extract_request_fields(Some(&arguments(json!({
            "root": "/repo",
            "queries": ["workflow discovery", "retry backoff"],
            "fts": "exact match"
        }))));
        assert_eq!(root.as_deref(), Some("/repo"));
        assert_eq!(
            arg.as_deref(),
            Some("workflow discovery | retry backoff"),
            "the first present query-list field wins, arrays joined"
        );
        let (_, arg) = extract_request_fields(Some(&arguments(json!({
            "root": "/repo", "queries": "single group"
        }))));
        assert_eq!(arg.as_deref(), Some("single group"));
        // An all-empty array is absent, not a bare separator.
        let (_, arg) = extract_request_fields(Some(&arguments(json!({
            "root": "/repo", "queries": ["", ""]
        }))));
        assert_eq!(arg, None);
        // An empty scalar falls through to the next present field, mirroring
        // the search normalizer.
        let (_, arg) = extract_request_fields(Some(&arguments(json!({
            "root": "/repo", "query": "", "queries": ["retry backoff"]
        }))));
        assert_eq!(arg.as_deref(), Some("retry backoff"));
        let (_, arg) = extract_request_fields(Some(&arguments(json!({
            "root": "/repo", "query": "   "
        }))));
        assert_eq!(arg, None);
        let (_, arg) = extract_request_fields(Some(&arguments(json!({
            "root": "/repo", "source": "FunctionA", "target": "FunctionB"
        }))));
        assert_eq!(arg.as_deref(), Some("FunctionA"));
        let error: Result<CallToolResponse, rmcp::model::ErrorData> = Err(
            rmcp::model::ErrorData::invalid_params("root is missing", None),
        );
        record_tool_call(
            Some(&(Arc::clone(&recorder) as Arc<dyn RequestRecorder>)),
            "zvec_grep_search",
            None,
            None,
            Instant::now(),
            &error,
        );
        // A tool-level error (valid call, failed execution) is recorded as an
        // error outcome too, distinct from a protocol error only by the
        // presence of response content.
        let tool_error: Result<CallToolResponse, rmcp::model::ErrorData> =
            Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                ContentBlock::Text(TextContent::new("query returned no rows")),
            ])));
        let (root, arg) = extract_request_fields(Some(&arguments(json!({
            "root": "/repo", "query": "empty"
        }))));
        record_tool_call(
            Some(&(Arc::clone(&recorder) as Arc<dyn RequestRecorder>)),
            "zvec_grep_search",
            root,
            arg,
            Instant::now(),
            &tool_error,
        );
        let captured = recorder.0.lock().expect("capture lock");
        assert_eq!(captured.len(), 3);

        assert_eq!(captured[0].tool, "zvec_grep_search");
        assert_eq!(captured[0].root.as_deref(), Some("/repo"));
        assert_eq!(captured[0].arg.as_deref(), Some("q"));
        assert!(!captured[0].is_error);
        assert_eq!(captured[0].result_count, Some(1));
        assert_eq!(captured[0].freshness.as_deref(), Some("stale"));
        assert_eq!(captured[0].schema_version, REQUEST_RECORD_SCHEMA_VERSION);

        assert!(captured[1].is_error);
        assert_eq!(captured[1].error.as_deref(), Some("root is missing"));
        assert_eq!(captured[1].result_count, None);

        assert!(captured[2].is_error, "a tool-level error must be recorded");
        assert_eq!(
            captured[2].error.as_deref(),
            Some("query returned no rows"),
            "the tool-level error message must be captured from the content"
        );
        assert_eq!(captured[2].result_count, Some(1));
        assert_eq!(
            captured[2].response_chars,
            "query returned no rows".len() as u64
        );
    }

    /// A cancelled call still emits exactly one record, with `is_error`
    /// (issue #114 acceptance). Uses the real request-scoped cancellation
    /// plumbing (`request::run`) and the same wrapper
    /// `ZvecGrepMcpServer::call_tool` applies, over a real rmcp client/server
    /// pair — the JSON-RPC cancellation is delivered by the protocol, not
    /// simulated.
    #[test]
    fn a_cancelled_call_still_emits_one_error_record() {
        use rmcp::{
            ClientHandler, RoleServer, ServerHandler, ServiceExt,
            model::*,
            service::{PeerRequestOptions, RequestContext},
        };
        use std::sync::Arc as StdArc;
        use tokio::sync::Notify;

        struct CancellingServer {
            recorder: StdArc<CapturingRecorder>,
            finished: StdArc<Notify>,
        }

        impl ServerHandler for CancellingServer {
            fn get_info(&self) -> ServerInfo {
                ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            }

            async fn call_tool(
                &self,
                request: CallToolRequestParams,
                context: RequestContext<RoleServer>,
            ) -> Result<CallToolResponse, rmcp::ErrorData> {
                assert_eq!(request.name, "wait");
                // The same wrapper the real server applies: record the
                // outcome, whatever it is.
                let started = Instant::now();
                let outcome = crate::request::run(&context, |_reporter, signal| async move {
                    signal.cancelled().await;
                    Err(zg_engine::EngineError::cancelled("cancelled"))
                })
                .await
                .map_err(|error| rmcp::ErrorData::internal_error(error.message().to_owned(), None))
                .map(CallToolResponse::Complete);
                record_tool_call(
                    Some(&(StdArc::clone(&self.recorder) as StdArc<dyn RequestRecorder>)),
                    "wait",
                    None,
                    None,
                    started,
                    &outcome,
                );
                self.finished.notify_one();
                outcome
            }
        }

        struct TestClient;
        impl ClientHandler for TestClient {}

        let recorder = Arc::new(CapturingRecorder::default());
        let recorder_for_server = Arc::clone(&recorder);
        let finished = Arc::new(Notify::new());
        let finished_for_server = Arc::clone(&finished);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let server = CancellingServer {
                    recorder: recorder_for_server,
                    finished: finished_for_server,
                };
                let (server_io, client_io) = tokio::io::duplex(4096);
                let task = tokio::spawn(async move {
                    server
                        .serve(server_io)
                        .await
                        .expect("server")
                        .waiting()
                        .await
                });
                let client = TestClient.serve(client_io).await.expect("client");
                let handle = client
                    .send_cancellable_request(
                        ClientRequest::CallToolRequest(Request::new(CallToolRequestParams::new(
                            "wait",
                        ))),
                        PeerRequestOptions::no_options(),
                    )
                    .await
                    .expect("request sent");
                handle
                    .cancel(Some("test cancellation".into()))
                    .await
                    .expect("cancel");
                // The record is emitted before the (error) response returns,
                // so the server's completion notification bounds the wait.
                finished.notified().await;
                let captured = recorder.0.lock().expect("capture lock").clone();
                client.cancel().await.expect("close client");
                task.await.expect("server task").expect("server stop");
                assert_eq!(captured.len(), 1, "one record for the cancelled call");
                assert!(captured[0].is_error, "a cancelled call is an error record");
                assert_eq!(captured[0].tool, "wait");
                assert_eq!(captured[0].result_count, None);
            });
    }
}
