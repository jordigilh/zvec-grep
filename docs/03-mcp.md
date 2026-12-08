# MCP guide

[Documentation](./README.md) · [Agents](./01-agents.md) ·
[CLI](./02-cli.md) · [MCP](./03-mcp.md) · [Pipeline](./04-pipeline.md) ·
[Architecture](./05-architecture.md) · [Server](./06-server.md) ·
[Embedding](./07-embedding.md) · [Roadmap](./08-roadmap.md)

zvec-grep exposes its local search layer over Streamable HTTP MCP. The normal
endpoint is:

```text
http://127.0.0.1:7999/mcp
```

Run `zg --install` to configure a supported agent automatically. Use this page
when building another MCP client or when you need the exact boundary between
the default and compatibility toolsets. See
[Server and execution modes](./06-server.md) for lifecycle, mode selection,
refresh, authentication, and logs.

## Default agent toolset

The default `agent` toolset exposes indexed semantic search and root-scoped
callgraph queries. It omits index deletion and other workspace administration.

Agents first decide whether the requested answer should be grounded in the
current indexed workspace, then choose exact or semantic retrieval. The same
rules apply to source code and non-code material such as documentation, books,
research material, meeting notes, knowledge-base exports, manuals,
configuration, and data.

Workspace relevance requires a request to inspect, search, or ground the answer
in local material, prior context that established local material as the intended
source, or a question about whether relevant local material exists. Negative,
incidental, or comparative workspace mentions do not establish relevance.

| Tool | Use it when | Index required |
| --- | --- | --- |
| `zvec_grep_search` | The answer is workspace-grounded and wording or location is unknown, or semantic, fuzzy, relationship, chronology, causality, comparison, or cross-file synthesis is required | Yes |
| `zvec_grep_callgraph_blast_radius` | Finding direct and transitive callers of a function | No |
| `zvec_grep_callgraph_shortest_path` | Checking whether one function can call another and how | No |
| `zvec_grep_callgraph_cluster` | Inspecting the callgraph community around a function | No |
| `zvec_grep_callgraph_communities` | Listing all callgraph communities | No |
| `zvec_grep_codegraph_capabilities` | Reporting root-specific languages and relation support | No |
| `zvec_grep_codegraph_node` | Inspecting any file, package, or declaration node and its relations | No |
| `zvec_grep_codegraph_neighbors` | Listing incoming/outgoing neighbors with optional relation filters | No |
| `zvec_grep_codegraph_relation_path` | Finding paths across selected codegraph relations | No |
| `zvec_grep_codegraph_affected` | Finding definite and possible reverse dependencies of any codegraph node | No |
| `zvec_grep_codegraph_explain` | Explaining a node with relation counts and snapshot provenance | No |

Agents use native grep or rg when locating an exact word, quotation, name, date,
key, filename, path, source fragment, or regex is sufficient. For mixed tasks,
start with `zvec_grep_search`, then use native grep or rg for focused follow-up.
For an exact callers, shortest-call-path, or callgraph-community question, use
the corresponding `zvec_grep_callgraph_*` tool with the intended worktree root.
For `zvec_grep_callgraph_blast_radius`, omit `depth` to traverse the complete
reverse reachable callgraph; an explicit `depth` value limits traversal to
that many hops. Definite and possible callers remain separate at each shortest
distance, and cycles are deduplicated safely. This supports tracing a function
through multiple source-present packages or libraries to application flows.
`callers_by_depth` is definite static reachability;
`possible_callers_by_depth` is ambiguous or dynamic-dispatch reachability; and
`unresolved_calls`/`ambiguous_calls` expose incomplete or uncertain evidence.
An empty bucket means no observed static path, not proof of safety.

The graph does not establish runtime or deployment reachability. Paths may be
absent when runtime configuration or feature flags, reflection, generated code,
unsupported build tags, dynamic dispatch, function values, plugins, or
incomplete source/build context affect execution. Validate those conditions
separately.
For source-file, package, declaration, neighbor, relation-path, or provenance
questions, use the corresponding `zvec_grep_codegraph_*` tool. Call
`zvec_grep_codegraph_capabilities` first when relation support is material to the
answer. Relation filters are `defines`, `imports`, `calls`, `inherits`,
`imports_from`, `re_exports`, `implements`, `embeds`, `overrides`, `mixes_in`,
`references`, `tests`, and `depends_on`;
possible ambiguous targets are excluded unless `includePossible` is requested.
The capabilities result reports `supported`, `unsupported`, or `reserved` for
each relation at the selected root. MCP discovery remains static; tools are not
hidden based on the languages found in one project.
`depends_on` is supported only when an explicit package manifest declares the
dependency; it is not inferred from source import names.
When semantic discovery is selected because no sufficient exact anchor is
available and the user asks whether conceptually related material exists
locally, agents make at most one focused search probe and stop when its results
are not relevant. The probe does not apply to exact quotations, configuration
keys, filenames, regexes, or exhaustive occurrence requests. Unrelated
open-world knowledge, current external facts, and web content that does not
depend on local evidence use the appropriate external source instead.

Every workspace tool input uses an absolute `root` visible to the daemon.
Graph operations refresh a sidecar from current Go, Rust, TypeScript/TSX,
Python, and Java source before querying. The sidecar and in-memory query cache
are scoped
to the canonical root, so separate worktrees do not share graph state. Added,
modified, deleted, and uncommitted source changes are reflected incrementally.
Go, Rust, TypeScript, and Python callgraph queries can additionally consume
explicitly generated call-facts sidecars when their complete source hashes,
recorded analysis context, context-file hashes, and call-site ranges match.
Results include the applied language context fingerprints. Facts are scoped to
the environment in which they were generated; regenerate a sidecar after
changing the relevant compiler/analyzer, target, build flags, workspace, or
dependency configuration. Go interface-dispatch and Rust trait-dispatch
callers are reported as possible, not definite. TypeScript `any`/`unknown`,
unions, structural calls, and unsupported declarations, plus Python `Any`,
dynamic imports, monkey patching, decorators, and unbound calls, remain
non-definite. Missing, stale, malformed, or inconsistent facts fall back to
syntax-derived edges, which may use name matching and are not
compiler-verified.

## `zvec_grep_search`

The indexed tool supports hybrid, lexical, and vector query groups. At least one
of `query`, `queries`, `fts`, or `vector` is required.

Minimal conceptual search:

```json
{
  "root": "/absolute/path/to/workspace",
  "query": "decision history behind the launch date",
  "limit": 5
}
```

Explicit query routes and scope:

```json
{
  "root": "/absolute/path/to/workspace",
  "query": "authentication flow",
  "fts": ["AuthService", "ForbiddenError"],
  "globs": ["src/**", "!src/generated/**"],
  "fileTypes": ["ts"],
  "fuse": true,
  "limit": 10
}
```

For a composite question, keep the original query as the primary hybrid group
and add one focused supplemental group. Leave `fuse` unset when the agent needs
to inspect each facet's own ranked results:

```json
{
  "root": "/absolute/path/to/workspace",
  "query": "Where is discovery state validated after list_workflows?",
  "vector": ["Where is discovery state created and attached to context?"],
  "limit": 5
}
```

Important inputs:

| Input | Meaning |
| --- | --- |
| `query` | One hybrid natural-language or exact query |
| `queries` | One or more hybrid query groups |
| `fts` | Supplemental lexical retrieval groups, not hard constraints or exhaustive occurrence lookup |
| `vector` | Semantic-only query groups |
| `fuse` | Combine every group into one ranked plan |
| `limit` | Maximum items per group, up to 50 |
| `preview` | `short` (default) for bounded snippets, or `full` for all available retrieved-item content; affects display only |
| `globs` / `insensitiveGlobs` | A string or list of ordered path rules; insensitive rules follow globs |
| `fileTypes` / `excludedFileTypes` | ripgrep file-type filters |
| `symbolTypes` / `preferSymbol` | Indexed symbol controls |
| `modifiedAfter` / `modifiedBefore` | File modification-time bounds |
| `freshness` | `eventual` or `wait_for_fresh` |
| `autoUpdate` | Allow an eventual search to schedule a background update |

`preview: "full"` preserves all available source lines and line lengths of each
retrieved item, plus its available outline. It does not read the entire file,
change retrieval or ranking, or recover content omitted during extraction.
Both the default `agent` and compatibility `full` toolsets accept this parameter;
the preview value is independent of the toolset name.

The response is text designed for agent context. It begins with index
state and then groups ranked results by file:

```text
freshness: fresh
src/theme/use-theme.ts:12-36
matched: 16-18
source:
15  export function useTheme() {
16    const [theme, setTheme] = useState("light");
17    useEffect(() => saveTheme(theme), [theme]);
```

When `freshness` is `possibly_stale`, the response may also include current
indexing state. Agents can use sufficient results immediately rather than
running a status preflight.

Remote models may cause the tool to request explicit Remote Embedding
authorization. See
[Embedding models](./07-embedding.md#remote-embedding-and-authorization).

## `zvec_grep_rg`

This tool is retained in the optional `full` MCP toolset and is not registered
in the default `agent` toolset. The CLI equivalent, `zg --rg`, remains
available without changing the MCP toolset.

Pass the ripgrep command you would otherwise run. The command is parsed into
arguments and is never executed by a shell:

```json
{
  "root": "/absolute/path/to/workspace",
  "command": "rg -n -F 'loadTheme' -g '*.ts' src"
}
```

The tool is exhaustive by default. Append `| head -N` only when intentionally
requesting bounded output:

```json
{
  "root": "/absolute/path/to/workspace",
  "command": "rg -n 'TODO|FIXME' src | head -50"
}
```

Scope broad searches with command paths, `-g/--glob`, or `-t/--type`. Managed rg
supports common ripgrep matching, context, type, glob, ignore, encoding, and
regex-engine options while preserving zvec-grep's compact result format.

## Full compatibility toolset

The CLI owns index lifecycle and diagnostics, so agents normally do not need
administrative MCP tools. Clients that require them can restart the server with:

```bash
zg --server off
zg --server on --mcp-toolset full
```

The `full` toolset exposes fifteen tools:

| Tool | Purpose |
| --- | --- |
| `zvec_grep_search` | Indexed retrieval |
| `zvec_grep_callgraph_blast_radius` | Root-scoped callers and impact radius |
| `zvec_grep_callgraph_shortest_path` | Root-scoped call path between two functions |
| `zvec_grep_callgraph_cluster` | Callgraph community for a function |
| `zvec_grep_callgraph_communities` | All callgraph communities |
| `zvec_grep_codegraph_capabilities` | Root-specific languages and relation support |
| `zvec_grep_codegraph_node` | Any codegraph node and attached relations |
| `zvec_grep_codegraph_neighbors` | Relation-filtered incoming/outgoing neighbors |
| `zvec_grep_codegraph_relation_path` | Relation-filtered shortest path |
| `zvec_grep_codegraph_explain` | Node explanation and snapshot provenance |
| `zvec_grep_rg` | No-index exhaustive search |
| `zvec_grep_index` | Create, update, rebuild, or explicitly drop an index |
| `zvec_grep_index_drop` | Explicitly delete an index |
| `zvec_grep_index_status` | Inspect persisted and active index state |
| `zvec_grep_server_status` | Inspect daemon, queue, runtime, and model-pool state |

`zvec_grep_index` requires an absolute root. Its `wait` input defaults to
`false`, returning a background job identifier. Poll `zvec_grep_index_status`
only when completion, progress, failure diagnosis, or explicit monitoring is
needed. An agent must never silently create, rebuild, or delete a persistent
index.

Set `ZVEC_GREP_MCP_TOOLSET=full` as an environment fallback. An explicit
`--mcp-toolset` flag takes precedence.

## Transport security

The MCP endpoint is loopback-only. Optional Bearer authentication protects the
local Server but remains independent of Embedding provider credentials and
Remote Embedding authorization. Configuration examples are in
[Server authentication](./06-server.md#bearer-authentication).

## Rust compatibility notes

Rust uses the same search routing, preview and freshness rules in `agent` and
`full`. Search credentials and device selection come from the configured runtime;
public search does not accept `apiKey` or `device`. Index accepts runtime overrides,
`follow`, ordered globs and native ripgrep type filters, and defaults to `wait: false`.
Completed debug indexing returns `scan_diagnostics` alongside extended diagnostics.

The Rust indexed-search API rejects scanning options (`hidden`, `noIgnore`,
`ignoreFiles`, `maxDepth`, `maxFileSizeBytes`, `follow`); change these through index.
The Node indexed-search implementation currently ignores them. Rust also rejects
unknown search/index fields rather than silently discarding them. Retained extensions
and review conditions are listed in
[the compatibility registry](../rust/compat/allowed-differences.toml).

With protocol `2026-07-28`, remote permission returns `input_required`; resend the
same tool arguments and `requestState`, with the accepted decision under
`inputResponses.remote_embedding_authorization.content.decision`. Decisions are
`allow_once`, `allow_workspace`, `use_local_search` (search only), or `cancel`.
States expire after ten minutes and cannot be replayed. A daemon restart requires
a new prompt. Older clients use reverse elicitation. No protected data is sent
before consent, and FTS-only disables both vectors and refresh.

HTTP discovery and tool lists advertise a one-hour private cache. Older HTTP
sessions have a 256-session limit and a 30-minute idle expiry by default;
`ZVEC_GREP_MCP_SESSION_IDLE_SECONDS` changes the expiry, and active requests
remain protected. Closing stdio leaves the shared daemon running. Both transports are
covered by the normal Rust workspace tests and the three-platform Rust CI matrix.
