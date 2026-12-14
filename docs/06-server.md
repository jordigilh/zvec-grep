# Server and execution modes

[Documentation](./README.md) · [Agents](./01-agents.md) ·
[CLI](./02-cli.md) · [MCP](./03-mcp.md) · [Pipeline](./04-pipeline.md) ·
[Architecture](./05-architecture.md) · [Server](./06-server.md) ·
[Embedding](./07-embedding.md) · [Roadmap](./08-roadmap.md)

The zvec-grep Server is a local daemon shared by agents and terminal commands.
It keeps the MCP endpoint available, coordinates active Workspace runtimes,
supports background index refresh, and can reuse loaded Embedding models across
requests.

You do not need the Server for every use of zg. Exact managed ripgrep and
indexed operations can also run directly in the current process.

## Choose an execution mode

Indexed CLI commands accept `--mode auto|server|direct`.

| Mode | Use it when | Behavior |
| --- | --- | --- |
| `auto` | Almost all terminal use | Use a ready Server; otherwise run Direct before submitting the operation |
| `server` | A script requires the daemon, shared state, or background refresh | Require the Server and fail if it is unavailable |
| `direct` | One-off use, CI, foreground debugging, or no daemon is desired | Run entirely in the current process |

`auto` is the default and the recommended mode for people. It does not start a
missing Server; it simply chooses the Server when one is already ready.

Use Server mode when:

- an Agent connects through MCP;
- indexed searches happen repeatedly across sessions;
- background refresh should keep an active Workspace current;
- multiple requests can benefit from a shared loaded model;
- operational tooling needs an explicit ready/not-ready contract.

Use Direct mode when:

- a command is an isolated one-off operation;
- a CI job should not leave a daemon running;
- you want foreground failures and resource lifetime tied to one process.

Managed `zg --rg` does not need an index or loaded Embedding model. It
runs locally regardless of whether a Server is available.

## Agent setup

`zg --install` configures the selected Agent and starts the Server when possible:

```bash
zg --install
```

Most Agent users therefore never need to run `zg --server on` manually. Restart
the Agent or open a new session after installation so it discovers the MCP
endpoint.

Set `ZVEC_GREP_INSTALL_SKIP_SERVER=1` only when another process manager will
start the Server separately.

See [Agent integrations](./01-agents.md) for managed configuration and
[MCP](./03-mcp.md) for the exposed tools.

## Server lifecycle

Start the background daemon:

```bash
zg --server on
```

Inspect process readiness, endpoint, PID, and MCP toolset:

```bash
zg --server status
zg --server status --check-ready
```

`--check-ready` preserves normal output and exits non-zero unless the Server is
ready, making it suitable for scripts and health checks.

Stop the daemon gracefully:

```bash
zg --server off
```

The shutdown endpoint accepts native clients without an `Origin` header. When
`Origin` is present, its scheme, hostname, and port must match the request's
loopback authority, and that authority must use the daemon's actual listening
port. Pages on other local ports cannot request shutdown. Opaque (`null`), empty,
duplicate, and malformed origins are rejected before shutdown runs. Optional
Bearer authentication still applies to every shutdown request when configured;
native CLI and agent clients need no additional configuration.

MCP endpoints retain support for other HTTP loopback origins. Both MCP and
shutdown reject malformed origins and invalid or duplicate Host authorities.

Run it in the foreground for logs or process supervision:

```bash
zg --server run
```

Only one Server instance can own a given zvec-grep home. If a running Server
uses the wrong MCP toolset, stop it before restarting with the new profile:

```bash
zg --server off
zg --server on --mcp-toolset full
```

The Server releases a Workspace watcher and its lightweight runtime after four
hours without a client request or a relevant file-system change. Periodic
reconciliation does not extend this idle deadline. To select another timeout,
set the number of seconds before starting or restarting the Server:

```bash
export ZVEC_GREP_WATCHER_IDLE_TIMEOUT_SECONDS=7200
zg server off
zg server on
```

Set the value to `0` to keep activated watchers until the Server stops.

## Configure the mode

Choose a mode for one command:

```bash
zg --mode direct "root-local index discovery"
zg --status --mode server --check-ready
```

Set an environment default:

```bash
export ZVEC_GREP_MODE=auto
```

Or set `client.mode` in `~/.zvec-grep/config.json`:

```json
{
  "version": 1,
  "client": {
    "mode": "auto"
  }
}
```

An explicit `--mode` wins over the environment and global configuration.

## Refresh behavior

The execution mode changes the default indexed-search refresh policy:

| Policy | Server | Direct |
| --- | --- | --- |
| Default | `background` | `off` |
| `--refresh background` | Return current results and schedule an update | Warn and behave as `off` |
| `--refresh wait` | Wait for a fresh index | Update and wait in the current process |
| `--refresh off` | Search without updating | Search without updating |

Server searches return `freshness: possibly_stale` only with evidence of index
drift. The first refresh after activation may use this conservative status; an
hourly reconciliation remains `fresh` until its probe finds a mismatch. Use
`--refresh wait` only when the latest file state is required.

Watcher-reported path updates skip workspace-wide status scans. Because
file-system watchers can silently miss events, the Server schedules an hourly
full reconciliation probe; the next search uses it to scan the Workspace and
repair index drift.

Large bursts of exact watcher events are compacted into directory-scoped
updates. A full reconciliation is reserved for watcher errors, missing event
paths, resume drift, and other cases where events may have been lost.

## Endpoint and toolset

The default endpoint is:

```text
http://127.0.0.1:7999/mcp
```

The Server only accepts loopback listen addresses. Change the loopback address
or port with:

```bash
zg --server on --listen 127.0.0.1:8999
```

Set `ZVEC_GREP_SERVER_URL` when a client should use a non-default configured
endpoint.

The default `agent` MCP toolset exposes `zvec_grep_search` and the four
root-scoped callgraph tools. Use `--mcp-toolset full` or
`ZVEC_GREP_MCP_TOOLSET=full` to additionally expose managed rg, index, and
status tools. See [MCP](./03-mcp.md) for the tool contract.

## Bearer authentication

Authentication is disabled by default because the Server is loopback-only. To
require a token, provide at least 32 characters through the environment or a
file:

```bash
export ZVEC_GREP_SERVER_TOKEN="replace-with-a-long-random-token"
zg --server on
```

```bash
zg --server on --token-file /secure/path/zvec-grep.token
```

Clients can use `ZVEC_GREP_SERVER_TOKEN` or `ZVEC_GREP_SERVER_TOKEN_FILE`.
Supported Agent integrations can reference an environment-backed token:

```bash
zg --install \
  --target codex \
  --mcp-token-env ZVEC_GREP_SERVER_TOKEN \
  --yes
```

The MCP Bearer token protects the local Server. It does not configure an
Embedding provider or authorize remote data transfer.

## Logs and state

The default daemon directory is `~/.zvec-grep/daemon/`. Its structured JSON
Lines log is written to:

```text
~/.zvec-grep/daemon/logs/server.log
```

Credential, authorization, token, API-key, and query fields are filtered from
daemon log records. Repository identities are logged opaquely rather than as
raw paths where identity is sufficient.

Use `ZVEC_GREP_HOME` to relocate Server state. Check `zg --server status` before
reading logs; routine searches do not need a status preflight.

## Daemon logs

The daemon writes JSON lines to `~/.zvec-grep/daemon/logs/server.log`.
Size-based rotation is enabled by default: 10 MiB per file and five backups,
numbered `server.log.1` (newest) through `server.log.5` (oldest). A file is
rotated before an incoming record would push it past the limit, so no file
exceeds `maxBytes` unless a single record is itself larger (such a record is
written intact — dropping records is worse — and moved aside). The retained
backups together stay within a `keep × maxBytes` configured byte budget —
except that the newest backup is always retained, so a single oversized
backup can exceed it until the next rotation displaces it. Older backups are
expired once the total exceeds the budget, so oversized records can occupy
several backups but only while their combined size fits within it — the
retained total never grows past the budget plus that one newest backup.
File writes and rotation use `rotating-file-stream`.
Surplus numbered backups are removed when the logger opens after reducing `keep`.
Existing logs are checked on the first write
following a restart. Each JSON record is kept intact across rotation.
An age window also applies to `server.log` exactly as to the request log:
a file is rotated out once it has been accumulating records for
`maxAgeDays` days, and an aged file is also rotated out when the log opens
after a restart.

Configure logging in `~/.zvec-grep/config.json`, preserving your other settings:

```json
{
  "version": 1,
  "log": {
    "maxBytes": 10485760,
    "keep": 5,
    "level": "info",
    "maxAgeDays": 30,
    "requests": true
  }
}
```

`maxBytes` must be a positive safe integer; `keep` must be a non-negative safe
integer and counts backups in addition to the active file. `maxBytes` and
`keep` together must stay within a 150 MB per-log budget — the daemon keeps
two logs under a 300 MB configured budget, subject to the
oversized-record exception below; configurations beyond the budget are
clamped at load rather than rejected. Setting `keep` to
`0` removes the temporary backup after rotation completes. `maxAgeDays` must
be an integer from 1 to 36_500 (a century) and bounds how long any log file —
`server.log` or `requests.log` — may accumulate records before it is rotated
out. `requests` must be a boolean and toggles the request log.
Restart the daemon after changing these settings.

Successful `GET /healthz` completion events have level `debug` and are omitted
at the default `info` level. Set `level` to `debug` to include them for diagnostics.
Unsuccessful health checks and other requests continue to be logged at `info`.
Each record includes a `level` field alongside the existing event fields.

## Request log

The daemon additionally writes one JSON line per MCP tool call to
`~/.zvec-grep/daemon/logs/requests.log` (issue #114), so usage questions —
which roots are searched, with which query shapes, at what latency — are
answerable from the product itself. Rotation and retention match the server
log's size limits and add an age window that applies per file: a log file is
rotated out once it has been accumulating records for `maxAgeDays`
(default 30) — measured from the file's first record, not its last write, so
a file receiving small daily writes still expires its oldest records. The
accumulation start persists across restarts in a `.since` sidecar next to
the log (the file's last write is the fallback when the sidecar is missing;
a sidecar that cannot be written degrades restart resilience loudly, never
silently). The rotated backup is stamped with the file's accumulation start
and is pruned once its oldest record is at least that old — newer records
in it may be pruned early, the conservative direction for a retention
window. Expiry does not depend on appends: the daemon runs a maintenance
pass at half the window, so an idle request log still sheds old records —
with up to half a window of scheduling slack beyond `maxAgeDays` (with the
default 30 days, up to about 15 days; run a tighter `maxAgeDays` when the
bound must be exact). The pass runs whether or not `requests` is enabled,
so records from an earlier run still expire when recording is off.
A file is rotated before an incoming record would push it past `maxBytes`
and the retained backups stay within a `keep × maxBytes` configured byte
budget — with the oversized-record exception that the newest backup always
survives, so the runtime footprint is bounded by the configured limits
plus at most one oversized record per log while rotations succeed. A
failed rotation can transiently leave oversized records in both the active
file and the newest backup; the failure is surfaced on the append, and the
rotation is retried by the next append — plus, for `requests.log` only, the
scheduled maintenance pass (`server.log` has no maintenance schedule; it
retries on its next write or a restart). Under the
default limits the daemon's whole log footprint (request log plus server
log, active files plus backups) stays around 120 MB; `maxBytes`/`keep`
configurations beyond a 150 MB per-log budget (300 MB across the two logs,
again subject to the oversized-record exception) are clamped down to the
budget at load, not rejected. Invalid `log` values are different: an
out-of-range `maxAgeDays` or a non-boolean `requests` fails the
configuration read, and commands that load the configuration — including
indexed search, indexing, and authorization — then fail too.

Only MCP `tools/call` traffic is recorded. CLI commands that talk to the
same daemon over its HTTP control endpoint (`zg --server context`, `info`,
`index`, and the authorization commands) are not recorded; the schema is
tool-shaped and the daemon's programmatic clients — the usage this log
exists to answer — are MCP consumers.

Unlike `server.log`, the request log intentionally records the queried root
and the call's primary argument (`query`, the joined `queries`/`fts`/`vector`
groups, `function`, `command`, or a path tool's `source`/`target`) in
clear: the files are `0600` and local-only, and the text is the data the log
exists to keep. Error messages may also echo call input such as paths. Set
`"requests": false` under `log` in `~/.zvec-grep/config.json` to disable the
request log entirely.

Record schema (`schema_version` 1):

| Field | Meaning |
|---|---|
| `schema_version` | Record schema version (currently `1`) |
| `ts_ms` | Unix epoch milliseconds |
| `tool` | MCP tool name |
| `root` | Workspace root, when the tool takes one |
| `arg` | Primary argument (`query`, joined `queries`/`fts`/`vector` groups, `function`, `command`, or a path tool's `source`/`target`), when present |
| `latency_ms` | Server-side execution time |
| `is_error` | Whether the call failed |
| `error` | Error message for failed calls (may echo call input such as paths) |
| `result_count` | Compact result lines for search-style responses (0 for empty searches), content-block count otherwise; `None` for responses with no result yet. For `zvec_grep_rg` this is 0 for an empty search and 1 otherwise — the match count is not extracted from rg output |
| `freshness` | Freshness the search tools reported, when present |
| `response_chars` | Total response content size in bytes (non-text blocks count as a nominal 64; 0 for responses with no result yet) |

Example queries:

```sh
# Top query roots in the last 7 days. The find selects the active log and
# numbered backups only — the bare requests.log* glob would also feed the
# .since sidecar (a bare integer) to jq and fail.
find ~/.zvec-grep/daemon/logs -name 'requests.log*' ! -name '*.since' -print0 |
  xargs -0 jq -r 'select(.ts_ms > now*1000 - 7*86400*1000) | select(.root != null) | .root' |
  sort | uniq -c | sort -rn | head

# Latency and call counts per tool (sqlite3; jq converts the JSONL to CSV).
sqlite3 :memory: <<'SQL'
.mode csv
CREATE TABLE r(tool TEXT, latency_ms INTEGER, root TEXT);
.import "|jq -r '[.tool, .latency_ms, .root] | @csv' ~/.zvec-grep/daemon/logs/requests.log" r
SELECT tool, count(*) AS calls, round(avg(latency_ms), 1) AS avg_ms
FROM r GROUP BY tool ORDER BY calls DESC;
SQL
```

The recorder is observability only: it cannot change a tool call's outcome,
and a request log that fails to open leaves the daemon serving without
request records (the failure is logged to `server.log`). One limitation: a
call that crashes the tool handler itself (a panic rather than an error
return) emits no record — panic containment for handlers belongs to the MCP
runtime, not the recorder.
