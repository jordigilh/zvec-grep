# zvec-grep Rust rewrite

This directory contains the Rust implementation of zvec-grep. The TypeScript /
Node.js implementation remains at the repository root; the [main README](../README.md)
and [user documentation](../docs/README.md) describe that implementation.

The Rust catalog includes `local/bekko-256-int8`.
Select it with `zg --index --embedding local/bekko-256-int8 --device cpu`.
Mean pooling and the 256-dimensional normalized output remain FP32.
Queries and documents have no prefix or special tokens, with a 32,768-token limit.
The Rust Bekko backend (`bekko`) reads the quantized table and per-token scales
directly from the pinned ONNX file; inference runs on the shared CPU pool
without an ONNX session or padded batches. It retains unknown tokens and
matches the ONNX FP32 multiply, accumulation and mean before normalization.
Batch rows tokenize and aggregate in parallel within the shared compute pool;
each row retains its sequential arithmetic, and output order is preserved.
Single-input requests stay on the current compute worker.
The real Bekko CI smoke compares all 256 output components against the ONNX
reference, including empty inputs, unknown tokens, truncation boundaries and
concurrent batches.
The maximum batch size is 32 and default indexing concurrency is 1.
`ZVEC_GREP_BEKKO_PARITY_INPUTS` optionally adds a JSON array of corpus texts to
that smoke test for local differential validation.
Existing indexes must be rebuilt when switching embedding models, even when
their vector dimensions match. The legacy TypeScript catalog is unchanged.

Run the development commands below from `rust/` (`cd rust` from the repository
root). See the [contributor guide](CONTRIBUTING.md) for checks and conventions.

This workspace preserves its own crates, scripts, compatibility fixtures, and
benchmarks. The application API is centered on one reusable `ZvecGrep` engine
value:

```rust,ignore
use zg_engine::{
    ZvecGrep,
    api::context::ContextOptions,
};

let zg = ZvecGrep::new();
let reply = zg.context(ContextOptions {
    root: Some(root.into()),
    rg: true,
    query: Some("needle".to_owned()),
    ..ContextOptions::default()
}).await?;
zg.close();
```

`zg --install --target opencode` respects a nonempty `OPENCODE_CONFIG` override.
Otherwise it selects an existing `opencode.jsonc` before `opencode.json` under
`${XDG_CONFIG_HOME:-~/.config}/opencode`, creating `opencode.json` when neither
exists. Installation reports the selected path and explains when both files
exist. JSONC comments, trailing commas, unrelated settings and other MCP entries
are preserved. Uninstall removes managed entries from both global files, or only
from the explicit override, and removes managed guidance from the adjacent
`AGENTS.md`.

`zg --install --target copilot` configures the user-level Copilot MCP server and
CLI instructions under `${COPILOT_HOME:-~/.copilot}`. `--target vscode` updates
every detected Stable and Insiders user profile, using `VSCODE_USER_DIR`,
`VSCODE_PORTABLE`, or `VSCODE_APPDATA` when set. It also registers the server in
Copilot's home because the shared instructions are read by both clients.
Uninstall preserves that shared server until both integrations are removed.

`ZvecGrep` is normally shared for the lifetime of a process. Workspace root is
request state, so the same instance can serve multiple workspaces. It exposes
typed `context`, `index`, `info`, and `drop_index` methods. It
calls its private services directly; there is no public command dispatcher,
operation envelope, adapter registry or Core layer between a method and its
implementation.

Request and reply types are grouped under the matching method name in
`zg_engine::api` (`context`, `index`, and `info`). Each group exposes its primary
`Options` and `Result` types directly and keeps secondary types under `options`,
`result`, or `progress`.

The engine owns a private process-level model runtime manager. Workspaces using
the same model configuration share one runtime and its loaded weights/tokenizer;
embedding calls may execute concurrently against those shared resources.
Idle model runtimes expire 15 minutes after their final lease is released, even
without another request. The cache has a soft capacity of one runtime: it evicts
the least recently used idle models on acquisition and final release, while
active models may temporarily exceed the limit. Reacquiring a model resets its
idle period. Maintenance stops when the engine is closed or its last owner is
dropped, and native model destruction runs outside the cache lock.

`IndexOptions::on_progress` accepts an in-process `IndexProgressReporter` and
surfaces model downloads through `IndexProgress::embedding`. The reporter is
runtime-only and is omitted from serialized daemon requests.

Model artifact downloads send a `zvec-grep/<version>` User-Agent, including after
CDN redirects. A transient connection failure or header/read timeout retries the
same artifact once over IPv4 before trying the next source (Hugging Face, then
ModelScope). Failed partial files are discarded and the retry is cancellable.
HTTP status errors, certificate errors, and integrity failures do not trigger an
IPv4 retry. Proxy settings remain in effect; with a proxy, the IPv4 constraint
applies to the connection to the proxy, which may resolve the destination itself.

The two live-source download suites are ignored by ordinary `cargo test` runs.
Run both explicitly from `rust/`:

```sh
cargo test --locked -p zg-engine --lib models::artifacts::downloader::tests::live_sources:: -- --ignored --nocapture --test-threads=1
```

Each suite dynamically enumerates every local catalog model and fully downloads
its pinned artifacts from the selected source (Hugging Face or ModelScope), using
a fresh temporary cache for every model/source pair and verifying artifact
integrity. Remote API models are excluded. The current catalog has 11 local
models and 34 artifacts, requiring about 2.48 GB per source (4.96 GB combined).
The suites require live network access, never fall back to the other source, and
do not run inference. They emit a catalog manifest and a JSON result for every
model/source pair. The normal Linux CPU CI job runs both suites using its existing
test binary, allows up to one hour, and requires passing results for every
model/source pair in both catalog manifests; CUDA and Windows-only manual runs
skip this gate.

To recheck one model from one source after a failure, set
`ZVEC_GREP_TEST_DOWNLOAD_MODEL` to its local catalog reference and select the exact
source suite, for example:

```sh
ZVEC_GREP_TEST_DOWNLOAD_MODEL=local/potion-multilingual-128m cargo test --locked -p zg-engine --lib models::artifacts::downloader::tests::live_sources::downloads_all_local_models_from_hugging_face -- --ignored --exact --nocapture
```

An unknown model reference fails the test. Without this variable, both suites
cover the full local catalog. Filtered runs still emit the complete catalog
manifest, so CI rejects partial coverage and continues to require every
model/source pair.

The daemon enables an index read-session cache with a 60-second idle timeout.
Sequential and concurrent queries reuse the same generation's native storage
handles. Each request still reads current workspace metadata and resolves its
own model settings. Standalone engine instances can opt in with
`ZvecGrep::enable_read_session_cache()`; `close()` retires the cache while
in-flight queries retain their handles until completion.

Native open and close run under a per-workspace slot; the cache map lock only
manages entries, so a cold open or retirement cannot block another workspace's
cache hit.

Workspace reads and writes queue asynchronously. A cross-process writer-intent
lock prevents new reads from overtaking waiting writers while active readers
drain. Writers then retire cached handles before opening writable storage.
`ContextOptions::lock_timeout_ms` and `IndexOptions::lock_timeout_ms` bound lock
waits (30 seconds by default), including idle-cache draining; their cancellation
tokens interrupt waiting. Cache maintenance checks for writers every 50 milliseconds,
independently of the async executor. Cancelled, timed-out and aborted waiters
release admission without leaving pending writer markers.

Within one engine, queries using `Off` or `Background` refresh may borrow an active
incremental writer when the effective model configuration matches (including
credentials, endpoint, device and model cache). Borrowed queries keep storage,
models and the home lock alive; publication waits for them to finish. `Wait` and
legacy synchronous auto-update queries never borrow partial writer state. A
rebuild's unpublished generation remains private. The daemon preserves the refresh
policy when invoking the engine and also bounds cancellable waits for scheduled jobs.

The daemon retires workspace runtimes and watchers after four hours without a
foreground operation. Maintenance runs once per minute and does not renew the
idle deadline. Active queries, inspections, watcher setup, queued indexing and
running indexing prevent retirement; background changes and job completion do
not restart the four-hour timer. Retirement forgets the workspace's finished job
history and prevents old callbacks from restarting its watcher. A later request
can activate a new runtime without deleting the persisted index. Model runtimes
remain shared at engine scope and follow their own lease lifetime.

The native engine supports indexing, indexed FTS and vector search, `zg --rg`,
workspace discovery, `info`, and idempotent `drop_index`.

### Jieba FTS dictionary resolution

Indexed FTS tokenizes with jieba, whose dictionary (`jieba.dict.utf8` and
`hmm_model.utf8`) the native library loads at FTS time; an unreadable
dictionary aborts the process inside cppjieba. The engine therefore resolves
and stages the dictionary itself, in this order:

1. `ZVEC_JIEBA_DICT_DIR` — explicit configuration. When set, the directory
   must contain both files; an unusable value fails startup with an
   actionable error instead of being silently ignored.
2. Install layouts beside the executable: `<exe>/../lib/data/jieba_dict`,
   `<exe>/../data/jieba_dict`, and `<exe>/data/jieba_dict` (npm packages,
   the `NATIVE_MACOS` prefix, and the container image all stage it there).
3. The staged runtime copy under `<home>/jieba_dict` — it outlives the
   sources it was copied from, so a fresh process whose sources are gone
   (for example an installed daemon after build-worktree deletion) still
   resolves a dictionary and boots. A digest manifest recorded at stage
   time rejects a drifted copy even with no source reachable; copies
   staged before the manifest existed (or hand-placed) are validated only
   as openable and non-empty.
4. The build-time dictionary directory — a last resort so `cargo test` and
   dev builds work; it can never shadow a stable install location or the
   staged copy.

Without `ZVEC_JIEBA_DICT_DIR`, the resolved dictionary is copied into
`<home>/jieba_dict/` (`ZVEC_GREP_HOME`, default `~/.zvec-grep`) with
per-file atomic replacement (content-verified against the source), and the
copy is what the process registers — deleting the source (a cleaned build
worktree, a wiped `node_modules`) cannot strand a running daemon whose home
is writable. When the staged copy already resolves — including when
restaging is impossible, such as a read-only home — it is registered
directly with no staging attempt. If staging fails on a fresh resolution
(for example a read-only home with no staged copy yet), the process
registers the validated source directly and prints a warning.
`zg --server run` preflights this before binding; a broken dictionary
fails boot with an actionable message. If the registered copy becomes
unreadable at runtime, the FTS route degrades with an engine error and an
attempted re-stage instead of aborting; if it becomes unreadable with no
repairable source at collection-open time, the open fails with the same
actionable error rather than walking into a native abort (upstream
alibaba/zvec#1027) — the store returns once the dictionary is restored. A
corrupted staged copy is repaired at the next registration by the content
comparison, but a non-empty corruption that survives until a native open
can still abort until then. When no valid dictionary can be resolved at
all, engine-using commands fail at startup with an actionable message
rather than aborting later — FTS cannot start without it, and this failure
is cached for the process lifetime.

Search directly with `zg "where authentication is validated"`, `zg --fts
"AuthService"`, or `zg --rg -F "AuthService" src`. Management uses flags:
`zg --index`, `zg --status`, `zg --server`, `zg --config`, `zg --auth`,
`zg --install`, and `zg --uninstall`. Bare words such as `query`, `index`, and
`help` are literal search text, not commands. Use `zg --help [topic]` (for example,
`zg --help search`) and `zg --version` for help and version information.

The resident daemon writes JSON Lines to `<home>/daemon/logs/server.log`.
It rotates at 10 MiB and keeps five numbered backups by default. The global
`~/.zvec-grep/config.json` accepts `log.maxBytes`, `log.keep`, and `log.level`
(`info` or `debug`); restart the daemon after changing them. Bootstrap failures
are written to `<home>/daemon/bootstrap.log`.

The instance record at `<home>/daemon/instance.lock` carries
`daemonProtocolVersion: 1`. Status checks and daemon-backed CLI requests reject
live legacy daemons without this field, including Node.js daemons; `auto` mode
does not silently fall back to direct execution. Run `zg --server on` with the
same home and any required token file to stop the legacy daemon and start Rust.
The stdio bootstrap performs the same replacement automatically. Concurrent
starts serialize shutdown and startup. Automatic migration only requests graceful
shutdown: an unreachable endpoint, HTTP rejection, or exit timeout preserves the
process instead of sending termination signals. OS process start times are checked
against the instance record to reject reused PIDs. When changing listening addresses,
the target is checked before stopping the old service. Legacy `localhost` endpoints
are probed on both IPv4 and IPv6; ambiguous healthy endpoints block migration.
Other protocol versions are rejected without replacement;
use a compatible client or explicitly stop that daemon first. Index format
compatibility remains separate and may require `zg --index --rebuild`.

Terminal searches default to human-readable output with full source previews;
piped output is compact. `--compact` forces compact output, and
`--preview=full` explicitly requests full previews even in compact output.
The former `--human` option is no longer accepted.

This version indexes text with one embedding model per workspace. Choose it with
`zg --index --embedding <model>` or set a default with
`zg --config model set <model> --default`. Code, documents and structured text use
that same model. Images and other unsupported sources are reported as skipped;
multimodal content and per-content model routing are not supported. Changing the
model requires `zg --index --rebuild --embedding <model>`.

Each entity stores one complete source content object, its location in the source
file, metadata, and its fragments. Each text fragment has a unique ID and selects
either full content or UTF-8 byte offsets relative to the entity's content. Source
locations, including line and column numbers, are calculated when needed;
fragments do not duplicate content or source coordinates.
Model collections store the text and vectors needed for retrieval, with entity
metadata included in search projections. Index format 5 uses this layout.

Lexical search runs in-process with ripgrep's `grep` and `ignore` crates; the
binary and ordinary CI jobs do not require a system `rg` executable.

Managed `zg --rg` preserves literal pattern whitespace and supports empty
patterns with `-e ''`. Matching options include fixed strings (`-F`), case
selection (`-i`, `-s`, `-S`, with the last option winning), word/whole-line
matching (`-w`, `-x`), inversion (`-v`), multiline search (`-U`),
`--multiline-dotall`, `--crlf`, and text search through NUL bytes (`-a`).
Case-sensitive and insensitive glob rules (`-g`, `--iglob`) retain command-line
order. `-m` bounds matches per file and reports truncated coverage when additional
matches are omitted; `--limit` bounds the final result list. `-j 0` selects the
automatic thread count. Ignore controls include `-u`/`-uu`/`-uuu`,
`--no-ignore-dot`, `--no-ignore-files`, `--no-ignore-global`,
`--no-ignore-parent`, and `--no-ignore-vcs`. Managed search still excludes its
internal directories. The full MCP toolset uses the same argument parser and
engine. PCRE2, compressed-file search, explicit encoding selection, and native
ripgrep output-format switches are rejected; Unicode BOM decoding is automatic.

## Remote embedding authorization

In an interactive terminal, `zg --index` prompts before sending data to an
unauthorized remote embedding destination. Choose `1. Allow once`,
`2. Allow for this workspace`, or `3. Cancel`. Direct and server modes show the
same prompt; server mode resolves the destination and saves workspace consent
using the server's configuration. Invalid input, EOF, or cancellation stops
before indexing. Existing consent and `--allow-remote` skip the prompt.
Non-interactive commands require existing consent or `--allow-remote`.

You can also authorize a workspace explicitly:

```sh
zg --auth grant /path/to/workspace --capability embedding --scope workspace --embedding qwen/text-embedding-v4
zg --auth status /path/to/workspace
zg --auth revoke /path/to/workspace
```

Granting consent does not send data, load a model, or build an index. Subsequent
remote indexing and semantic search may send workspace content and query text
to the selected endpoint and incur provider charges. API credentials remain
separate: use `ZVEC_GREP_API_KEY` or `--api-key` for actual operations.

Without `--embedding`, grant uses the existing index model, then
`ZVEC_GREP_EMBEDDING`, then the configured default model. `--endpoint` overrides
the stored index endpoint, per-model endpoint configuration, `ZVEC_GREP_ENDPOINT`,
and provider default. The signed grant at
`.zvec-grep/authorization.json` binds the canonical workspace root, model, and
endpoint. Changing any of them requires a new grant. The signing key lives at
`$ZVEC_GREP_HOME/authorization.key` (default `~/.zvec-grep/authorization.key`),
or the path selected by `ZVEC_GREP_AUTHORIZATION_KEY_FILE`.

Prepare the outer directory before initializing a custom signing-key location.
For example, with `ZVEC_GREP_HOME=/data/apps/zg`, `/data/apps` must already exist;
the engine creates `zg`. For an explicit key-file path, the engine can create its
direct parent directory, but that directory's parent must already exist.

Direct CLI, server CLI, and MCP read the same authorization on each operation;
configure them to use the same signing key. Revocation takes effect for new
operations without restarting the server. `--allow-remote` on `zg --index` or
`zg <query>` grants consent for that operation only, including its synchronous
refresh, and never authorizes later watcher jobs. MCP reuses existing workspace
grants and otherwise asks form-capable clients for explicit consent before index
or search sends data remotely. The form discloses the root, source roots, model,
endpoint and data categories. Choose `once` for this operation, `workspace` for a
signed persistent grant, or `cancel` to deny transmission. Search also offers
`fts_only`, which disables vector retrieval and refresh. Unsupported clients,
invalid responses, declined forms, cancellation and timeouts never grant consent.
Cancelling the originating request also sends a cancellation notification for its
pending consent form; clients control how that notification is presented.

Daemon freshness checks reuse successful reconciliation proofs while the watcher
is active and all observed revisions are indexed. `Wait` drains delivered watcher
events and queued successors; concurrent waiters share one refresh. A clean
`Background` query reports `idle` without submitting another job. Initial watcher
installation, recovery, overflow, rejected batches, and failed indexing require a
full reconciliation. Proofs retain their original revision and recovery epoch so
an older completion cannot clear newer changes; partial file failures are never
cached as fresh. Native `flush_pending` drains delivered events without forcing a
scan, while explicit `flush` and periodic/recovery checks retain full rescans.
Explicit `info` inspection still reads current disk status.

For protocol `2026-07-28`, remote consent uses `input_required`. Echo the exact
`requestState` and unchanged tool arguments with
`inputResponses.remote_embedding_authorization = {"action":"accept","content":{"decision":"allow_once"}}`.
Other choices are `allow_workspace`, `use_local_search` (search only), and `cancel`.
The opaque state is kept in bounded daemon memory, expires after ten minutes,
binds the caller, tool, arguments and disclosed targets, and is consumed once.
Restarting the daemon invalidates pending prompts; request a new prompt. Older
clients retain reverse form elicitation. Consent is rechecked before execution.

## MCP request lifecycle

Search accepts `preview: "short"` (the default) or `preview: "full"` in both
toolsets. Short preview shows up to ten source lines around the matched range
and seven available outline lines. Full preview preserves all available source
and outline content of each retrieved item; it neither reads whole files nor
changes retrieval or ranking. Responses include query groups, selection reasons,
matched ranges, source line numbers, and available code or Markdown metadata.
The current engine supplies source snapshots without generated outlines; the
optional outline is displayed only when provided with a result.

The engine provides `content_range` for the exact source coordinates of returned
content, independently of the entity `range` and matched `excerpt_range`. CLI and
MCP use these coordinates for source numbering; preview never infers a range from
the number of content lines. The engine also interprets half-open line bounds.
The required field changes the internal daemon reply contract. Version 13 also
adds native ripgrep type filters to query and persisted scan rules. Version 14
separates case-sensitive and case-insensitive glob updates on the daemon wire.
Version 15 distinguishes complete ordered glob replacement from category updates.
Restart older resident daemons when updating the CLI; replies without
`content_range` are rejected during deserialization. Direct and server rendering
consume the same engine contract.

Public search reports `freshness: fresh` or `freshness: possibly_stale`.
`results: served_from_current_index` describes where results came from, with
`background_refresh` reported separately. A provider that only reports current
index provenance without verified freshness is conservatively shown as
`possibly_stale`; a successful waited refresh reports `fresh`.

Legacy HTTP MCP sessions are capped at 256 and expire after 30 idle minutes; a
standalone notification stream does not count as activity. Long-lived clients
that keep a stream open but do not reinitialize on the resulting `404` can raise
the TTL with `ZVEC_GREP_MCP_SESSION_IDLE_SECONDS` (seconds, default `1800`,
range `1`-`2147483`). Invalid values fall back to the default and log a warning.
A longer TTL keeps abandoned sessions in the cap longer. Under launchd,
`kickstart -k` reuses the loaded job definition; reload the job with
`launchctl bootout` followed by `launchctl bootstrap` after editing a plist.

Search and index accept `globs` and `insensitiveGlobs` as a string or list;
case-insensitive string rules follow case-sensitive string rules. Index string
parameters update only the supplied case category. Typed glob lists and CLI glob
arguments replace the complete ordered list. `fileTypes` and
`excludedFileTypes` use the embedded ripgrep catalog, including `h`, `cpp`, `ts`
and `py`, independently of extractor `formats`. Index also accepts `follow`.
Search never changes persisted scan policy: `hidden`, `noIgnore`, `ignoreFiles`,
`maxDepth`, `maxFileSizeBytes` and `follow` belong on index requests. Node's
indexed-search path ignores these options; Rust rejects them explicitly.
Unknown search/index fields and public nulls are rejected, except index
`maxDepth: null` / `maxFileSizeBytes: null`, which clear saved limits.
Existing typed globs, `formats/categories`, `enum`, `name`, `nestedGit`, diagnostic
extensions and their compatibility boundaries are recorded in
[`allowed-differences.toml`](compat/allowed-differences.toml).

Managed rg uses a file/line/context presentation and preserves all requested
matches and context. Only an explicit trailing `head` bounds output, with an
omission notice. Commands are parsed as arguments and never passed to a shell.
Legacy HTTP sessions are capped at 256 and expire after 30 idle minutes; active
request streams are protected. Discovery and tools/list advertise a one-hour
private cache lifetime. The stdio bridge tolerates unreadable daemon state while
the connected process is alive, and closes when that process exits or a new
instance replaces it.

Both HTTP and stdio expose the same tools. Public search rejects per-request
`device` and `apiKey` overrides. Index accepts `device` and `debug: true` to return
completed statistics, timings and at most 100 skipped files. Use `wait: true` to
obtain these diagnostics in the index response; background submissions return job
state instead of pretending that indexing has completed.

Index and search requests carrying `_meta.progressToken` receive coalesced MCP
progress notifications during indexing, synchronous refresh and model download.
The progress number is a monotonic event sequence; `message` describes the phase
and file/download counters in readable text. Structured counters remain in status.

Cancellation stops waiting and signals request-owned work cooperatively. An
exclusive synchronous index job can be cancelled; shared jobs, watcher refreshes
and already-submitted `wait: false` jobs continue under daemon ownership. Native
operations already executing may finish their current non-interruptible step.

## Crates

- `zg-engine`: `ZvecGrep`, engine errors, and method-grouped types under `api`;
  lexical search, source extraction and embedding model implementations are
  private to this crate.
- `zg-cli`: CLI parsing and terminal rendering.
- `zg`: production binary.
- `zg-daemon`: process lifecycle, loopback HTTP server and stdio bootstrap.
- `zg-transport-mcp`: MCP schemas and direct translation to typed `ZvecGrep`
  calls.
- `zg-daemon-protocol`: daemon-only wire DTOs. These types are not part of the
  in-process engine API.
- `zg-host-native`: standalone native scanner and watcher implementation.
- `zg-testkit`: compatibility fixture readers.

Run the complete local gate with:

```sh
bash scripts/check.sh
```

## Local npm installation

Build the release binary with the same script name used by the TypeScript
project:

```sh
npm run build
```

Stage only the current native platform and link the local package into the
active npm global prefix:

```sh
npm run install:local
zg --version
```

The local install remains linked to `dist/npm/zvec-grep-local`; rerun the command
after cleaning `dist/`. To generate a self-contained tarball without installing
it:

```sh
npm run pack:local
```

Generated packages are written under `dist/npm/`. Run the isolated install
smoke test with:

```sh
npm run test:package
```

The build uses the published `zvec-rust` and `zvec-rust-build` 0.7.2 crates,
without a local wrapper patch. Their bundled native library tracks upstream zvec
at [`1ab7975`](https://github.com/alibaba/zvec/commit/1ab7975dfc2d2160054bafff614831b7099cd930)
(53 commits after v0.7.0). The build stages the shared library and
`data/jieba_dict` resources beside the executable. Both local and release
packages include these SDK assets; the engine uses the bundled dictionary.

Pass `--no-build` after `--` to reuse an existing `target/release/zg`, or pass
`--prefix <path>` to install or smoke-test under a custom npm prefix:

```sh
npm run install:local -- --no-build --prefix /tmp/zvec-grep-npm
```

## npm release packaging

The registry distribution is prepared as one meta package plus exact-version
native optional dependencies declared in `npm/platforms.json`. The meta package
uses Node only during `postinstall` to verify and materialize the native
executable; running `zg` enters that executable directly. Published installs
support Node.js 14.14 and newer.

Validate the release manifest and build the current platform dry-run packages:

```sh
npm run release:verify
npm run release:pack
```

The release tarballs are written under `dist/npm/release/tarballs/`. Run a real
two-tarball install in an isolated npm prefix and verify the materialized binary
with:

```sh
npm run release:smoke
```

CI can package a previously built target artifact without rebuilding it:

```sh
node scripts/npm-release.mjs pack-platform \
  --target linux-x64-gnu \
  --binary /path/to/zg \
  --lib-dir /path/to/runtime-libs \
  --no-build
```

The runtime library directory must include zvec's shared library and its
`data/jieba_dict` directory. Without `--lib-dir`, these assets are read from
the binary's directory.

All native platform packages must be published and smoke-tested before the meta
package. The release script intentionally does not run `npm publish` or move a
dist-tag.
