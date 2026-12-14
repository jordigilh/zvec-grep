# CLI guide

[Documentation](./README.md) · [Agents](./01-agents.md) ·
[CLI](./02-cli.md) · [MCP](./03-mcp.md) · [Pipeline](./04-pipeline.md) ·
[Architecture](./05-architecture.md) · [Server](./06-server.md) ·
[Embedding](./07-embedding.md) · [Roadmap](./08-roadmap.md)

The `zg` command is a search interface first. Positional arguments are always
queries; maintenance operations use long action options so ordinary words such
as `index`, `install`, and `status` never collide with commands. Use the
installed CLI for version-specific help:

To expose accidental use of the old command shape without making it an alias,
a leading command-shaped word such as `query`, `index`, or `install` emits a
warning on stderr and is still parsed as search input. Use `zg -- query` (or
another literal word after `--`) to make that search intent explicit and
suppress the warning.

```bash
zg --help
zg --help search
zg --help models
zg --help file-types
zg --help environment
zg --index --help
```

## Interface overview

| Form | Purpose |
| --- | --- |
| `zg <query>` | Search an index or run managed ripgrep |
| `--index` | Build, update, rebuild, or drop a Workspace index |
| `--status` | Inspect Workspace and index state |
| `--install` / `--uninstall` | Manage agent integrations |
| `--config` | Configure provider credentials and model defaults |
| `--auth` | Manage Remote Embedding authorization |
| `--server` | Manage the shared MCP server |
| `--help` / `--version` | Show help or the installed version |

## `zg`

```text
zg <query> [options]
zg --hybrid <query> --fts <query> --vector <query> [--fuse]
zg --rg [rg-options] <pattern> [path...]
```

Search routes:

| Option | Meaning |
| --- | --- |
| positional query | Hybrid lexical and vector retrieval |
| `--hybrid <query>` | Add an explicit hybrid query group |
| `--fts <query>` | Add a ranked lexical query group |
| `--vector <query>` | Add a semantic-only query group |
| `--fuse` | Combine all groups into one ranked plan |
| `--rg` | Run exhaustive managed ripgrep without an index |

Result controls:

| Option | Meaning |
| --- | --- |
| `--limit <n>` | Maximum returned items per group |
| `--compact` | Force compact output intended for pipes |
| `--preview none\|short\|full` | Indexed source preview size; short previews include up to 320 characters of indexed code documentation, full previews include all available documentation |
| `--refresh background\|wait\|off` | Index refresh policy |
| `--mode direct\|server\|auto` | Execution transport |
| `--debug` | Print diagnostics to stderr |
| `--trace` | Add per-hit indexed search trace |
| `--prefer-symbol` | Prefer an exact indexed symbol |
| `--symbol-type <type>` | Restrict results to a symbol type |
| `--modified-after <time>` | Search files modified after a time |
| `--modified-before <time>` | Search files modified before a time |

For indexed code results, `--preview short` includes up to 320 characters of
extracted symbol documentation. `--preview full` includes the full documentation
text; `--preview none` omits it.

Indexed CLI results are separated by query group and preserve the rank assigned
inside that group. The CLI does not apply the MCP response's cross-group
coverage/global-fill presentation. A result recalled by several groups appears
under each of those groups. `--limit` continues to bound each group.

Valid symbol types are `module`, `class`, `interface`, `function`, `value`, and
`alias`.

Common scope options for indexed search are `-g/--glob`, `--iglob`, `-t/--type`,
and `-T/--type-not`. Managed rg additionally supports common ripgrep matching,
context, discovery, encoding, and regex-engine flags.

If no index exists, `zg` creates one with a local embedding model before the
first indexed search. A configured local model is respected; a configured
remote model is not used implicitly. Use `zg --index` when you want to choose a
remote model, narrow the indexed paths, rebuild, or drop the index.

Examples:

```bash
zg "theme preference persistence on startup"
zg --fts "loadTheme" -g "src/**" -t ts
zg --vector "where user preferences are restored" --limit 5
zg "plugin lifecycle" --preview full
zg --rg -i -C 2 -g "*.ts" "dark mode" src
```

See [Retrieval pipeline](./04-pipeline.md#3-query-through-one-search-layer) for
route selection and freshness behavior.

## `zg --graph` and `zg --graph-query`

Build a versioned codegraph snapshot for Go, Rust, TypeScript/TSX, Python, and
Java:

```bash
zg --graph [root]
zg --graph-query .zvec-grep/codegraph-v2.json.zst node src/main.rs::run
zg --graph-query .zvec-grep/codegraph-v2.json.zst neighbors src/main.rs::run --relation calls
zg --graph-query .zvec-grep/codegraph-v2.json.zst relation-path source target --relation calls --include-possible
zg --graph-query .zvec-grep/codegraph-v2.json.zst blast-radius library.Parse
zg --graph-query .zvec-grep/codegraph-v2.json.zst blast-radius library.Parse --depth 2
zg --graph-query .zvec-grep/codegraph-v2.json.zst affected src/main.rs::run --depth 2 --relation calls
zg --graph-query .zvec-grep/codegraph-v2.json.zst explain src/main.rs::run
```

The default graph sidecar is zstd-compressed. Existing
`.zvec-grep/codegraph-v2.json` artifacts remain readable; pass an output path
ending in `.json` when an uncompressed JSON artifact is required.

Generic graph queries accept bare or path-qualified names and exact node IDs.
For `blast-radius`, omit `--depth` for exhaustive reverse reachability; an
explicit value limits the number of call hops. Definite and possible callers
are reported separately by shortest-distance bucket. No observed static path
is not proof of safety: runtime configuration, feature flags, reflection,
generated code, unsupported build tags, dynamic dispatch, plugins, and
incomplete source/build context can change actual reachability.
Relation filters are `defines`, `imports`, `imports_from`, `re_exports`, `calls`,
`inherits`, `implements`, `embeds`, `overrides`, `mixes_in`, `references`,
`tests`, and `depends_on`. The `affected` query traverses incoming relations
and separates definite results from possible ambiguous candidates. Possible
ambiguous targets are excluded unless `--include-possible` is supplied. Query
results include the graph manifest and applied language call-facts context
fingerprints, project languages, and relation capability statuses. `implements`
is supported structurally for Rust, TypeScript/TSX, and Java; Go reports it as
unsupported because implicit interface satisfaction is not inferred. `depends_on`
is supported only from explicit package manifests (`go.mod`, `Cargo.toml`,
`pyproject.toml`, `package.json`, and Maven `pom.xml`); `overrides` and
`mixes_in` remain reserved.

### Java coverage boundary

Java graph extraction is syntax-only. Declarations (classes, records,
interfaces, annotation types, enums, enum constants, methods, constructors,
fields), `extends`/`implements`, field/parameter/return type references,
imports (including `static` and on-demand `.*` forms), method and constructor
invocations, JUnit-family `@Test` annotations, and Maven `pom.xml` dependencies
are extracted from tree-sitter parses. The boundary is deliberate:

- Call and reference resolution stays name-based. A single same-name candidate
  resolves as definite; multiple candidates are reported as `ambiguous` with
  their candidate list; misses are `unresolved`. No name match is promoted to a
  definite edge on any other basis.
- Late-bound invocation is never resolved: `ServiceLoader` (simple,
  fully qualified, or static-imported `load`), reflection
  (`Class.forName`, `Method.invoke`), dynamic proxies, and lambda dispatch
  remain `unresolved` or `ambiguous` with evidence, because the binding
  target is a runtime decision. Call sites proven late-bound carry
  `late_bound: true` on the edge. The detection is deliberately
  conservative: a business method sharing a reflection entry name (for
  example a registry `getMethods()`) is downgraded to `unresolved` rather
  than risk a false definite edge. Bindings inherit reflective evidence
  from their initializer or iterable within the same statement chain,
  following bare-identifier alias chains (including parenthesized aliases)
  across declarations and assignments in lexically enclosing method
  bodies; the same initializer evidence marks lambda-initialized bindings,
  bindings constructed through `Proxy.newProxyInstance`, and bindings whose
  initializer or iterable routes through `ServiceLoader.load` (qualified or
  statically imported) as late-bound for every call through them, following
  field-to-field aliases in any declaration order and receiver casts;
  `Method.invoke` through an untyped lambda
  parameter is late-bound because the receiver type is not declared at the
  call site. Method references (`Foo::bar`) name their
  target statically and are not late-bound. Conditional expressions over
  two known reflective bindings and interprocedural inference are out of
  scope for the syntax-only pass. Runtime DI/IoC container injection
  (Spring, Quarkus CDI, Guice) is not detected: annotations are not
  inspected, so calls through container-injected fields follow the
  ordinary name-based resolution above rather than being marked
  late-bound.
- Annotation-derived framework edges, semantic type resolution, and
  `overrides`/`mixes_in` are out of scope here; see the follow-up semantic
  overlay tracked in issue #130.
- `pom.xml` contributes project identity (`groupId:artifactId`) and direct
  `<dependencies>` only; `dependencyManagement`, plugin, and profile blocks are
  excluded. Multi-module inheritance and BOM imports are not resolved.
- Only single-type imports resolve to local files, via declared package plus
  the Java one-public-type-per-file convention. On-demand (`.*`) imports stay
  package-level edges.

## `zg --index`

```text
zg --index [root] [options]
zg --index [root] --rebuild [options]
zg --index [root] --drop [--yes]
```

Core options:

| Option | Meaning |
| --- | --- |
| `--embedding <model>` | Model for a new or rebuilt index |
| `--rebuild` | Recreate an existing index |
| `--drop` | Permanently remove the Workspace index |
| `--yes` | Confirm `--drop` without a prompt |
| `--reset-paths` | Replace stored file-selection settings |
| `--mode direct\|server\|auto` | Execution transport |
| `--api-key <key>` | One-command provider credential |
| `--endpoint <url>` | Remote provider endpoint |
| `--model-cache <path>` | Local model cache directory |
| `--device <device>` | `auto`, `cpu`, `metal`, `vulkan`, or `cuda` |
| `--index-embedding-concurrency <n>` | Concurrent Embedding tasks |
| `--allow-remote` | Authorize Remote Embedding for this command |

Local Potion embedding tasks run on worker threads. They default to two workers;
`--index-embedding-concurrencyy` can override that value for larger machines.

File discovery accepts `-g/--glob`, `--iglob`, `-t/--type`, `-T/--type-not`,
`--hidden`, `--no-ignore`, `--ignore-file`, `--max-depth`, `--max-filesize`, and
`-L/--follow`.

Examples:

```bash
zg --index --embedding local/potion-code-16m-v2
zg --index
zg --index --rebuild --embedding local/jina-embeddings-v2-base-code
zg --index --drop --yes
```

## `zg --status`

```text
zg --status [root] [--mode direct|server|auto] [--check-ready]
```

Status includes the selected root, index policy, stored schema and paths, file
counts, refresh state, and a suggested next action. `--check-ready` preserves
normal output and exits non-zero unless the index is ready, which is useful in
scripts.

## `zg --install` and `zg --uninstall`

```text
zg --install [--target codex|claude|qwen|qoder|opencode|cursor|copilot|vscode|grok|all|auto] [--mcp-transport stdio|http] [--mcp-toolset agent|full] [--yes] [--force]
zg --uninstall [--target codex|claude|qwen|qoder|opencode|cursor|copilot|vscode|grok|all|auto] [--yes]
```

`--target` is repeatable. `qoder` is the single Qoder target and configures
Qoder CLI and Qoder IDE together. `copilot` configures GitHub Copilot CLI and
Agent Host; `vscode` configures every detected VS Code profile and shares the
Copilot user instructions, so it also registers the server for Agent Host and
the Copilot CLI. `zg --install` also accepts:

| Option | Meaning |
| --- | --- |
| `--mcp-transport <stdio\|http>` | MCP connection mode; default `stdio` |
| `--mcp-toolset <agent\|full>` | Daemon MCP surface; default `agent` |
| `--mcp-tool-timeout <seconds>` | Codex, Qwen Code, both Qoder clients, OpenCode, and GitHub Copilot MCP timeout; default 600 seconds |
| `--mcp-token-env <name>` | Environment variable containing the server token |
| `--force` | Replace a conflicting unmanaged `zvec_grep` entry |

The `grok` target keeps Grok Build's own per-call timeout default, which is
already generous, and manages tool pre-approval through the `[permission]`
table instead.

See [Agent integrations](./01-agents.md) before using `--force`.

## `zg --config`

```text
zg --config provider set <provider> --api-key <key>
zg --config model set <model> [--endpoint <url> | --device <device>] [--default]
```

Examples:

```bash
zg --config provider set qwen --api-key "$DASHSCOPE_API_KEY"
zg --config model set qwen/text-embedding-v4 --default
zg --config model set local/potion-code-16m-v2 --device metal
```

Global configuration is stored in `~/.zvec-grep/config.json`. Existing indexes
continue to use their stored model until explicitly rebuilt.

## `zg --auth`

```text
zg --auth grant [root] --capability embedding --scope workspace [--embedding <model>]
zg --auth status [root]
zg --auth revoke [root]
```

Workspace grants are stored under `.zvec-grep/authorization.json` and shared by
the CLI and MCP server. `--allow-remote` is the non-persistent alternative for
one search or `--index` operation. `--embedding` selects the Remote Embedding model
to authorize; it does not run embedding. It may be omitted when the model can be
resolved from the existing Workspace index, `ZVEC_GREP_EMBEDDING`, or the global
default, in that order.

## `zg --server`

```text
zg --server on [--listen 127.0.0.1:7999] [--token-file <path>] [--mcp-toolset agent|full]
zg --server off [--token-file <path>]
zg --server status [--check-ready]
zg --server run [--listen 127.0.0.1:7999] [--token-file <path>] [--mcp-toolset agent|full]
```

`on` starts the background daemon; `run` keeps it in the foreground. The server
only accepts loopback listen addresses. The default public endpoint is
`http://127.0.0.1:7999/mcp` with the `agent` toolset.

See [Server and execution modes](./06-server.md) for mode selection, lifecycle,
refresh, authentication, and logs. See [MCP](./03-mcp.md) for the tool contract.

## Environment variables

| Variable | Purpose |
| --- | --- |
| `ZVEC_GREP_HOME` | Override zvec-grep state directory |
| `ZVEC_GREP_MODE` | Default `direct`, `server`, or `auto` transport |
| `ZVEC_GREP_SERVER_URL` | Override the MCP server URL used by clients |
| `ZVEC_GREP_SERVER_TOKEN` | Server/client Bearer token |
| `ZVEC_GREP_SERVER_TOKEN_FILE` | File containing the server/client token |
| `ZVEC_GREP_MCP_TOOLSET` | Default `agent` or `full` MCP surface |
| `ZVEC_GREP_WATCHER_IDLE_TIMEOUT_SECONDS` | Seconds of workspace inactivity before the server releases its watcher; default `14400`, `0` disables idle eviction |
| `ZVEC_GREP_EMBEDDING` | Default model for new indexes |
| `ZVEC_GREP_API_KEY` | Embedding provider API key |
| `ZVEC_GREP_ENDPOINT` | Remote Embedding endpoint |
| `ZVEC_GREP_MODEL_CACHE` | Local model cache directory |
| `ZVEC_GREP_DEVICE` | Local model device |
| `DASHSCOPE_API_KEY` | Qwen API-key fallback after `ZVEC_GREP_API_KEY` |
| `QWEN_API_KEY` | Qwen API-key fallback after `DASHSCOPE_API_KEY` |
| `QWEN_HOME` | Qwen Code configuration directory used by `zg --install` |
| `QODER_CONFIG_DIR` | Qoder CLI configuration directory used by `zg --install` |
| `QODER_IDE_MCP_PATH` | Full Qoder IDE `mcp.json` path used by `zg --install` |
| `QODER_IDE_EXECUTABLE` | Qoder IDE executable used for automatic install-target detection |

Run `zg --help environment` for advanced variables, agent integration paths,
scope, and detailed precedence. A new index selects its model in this order:
explicit `--embedding`, `ZVEC_GREP_EMBEDDING`, the global default, then the
built-in choice for the repository's dominant source language (see
[Embedding](./07-embedding.md#built-in-selection)). Existing indexes continue
to use their stored model unless `--embedding` and `--rebuild` explicitly
change it.

Embedding runtime values such as endpoint and device retain this order: explicit
command option, Workspace snapshot, global configuration, then environment.
`zg --index` forwards its `ZVEC_GREP_EMBEDDING` value in server and auto modes;
direct MCP calls use the environment inherited when the daemon started.
