# SCIP Java indexer: runner + ingestion (issue #206, tickets 3.3.1 / 3.3.2)

Status: ratified on the implementation approval for #206 (owner, composite
confidence 0.913). Scope: exactly two components — the scip-java index runner
(3.3.1) and SCIP proto → SQLite ingestion (3.3.2). The 5-tool read adapter
(3.3.3), freshness hooks (3.3.4), parity gates (3.3.5) and SLO validation
(3.3.6) are out of scope; `zg-scip` ends at serving a verified SQLite
artifact keyed by `(worktree, HEAD sha, language)` and returning typed
errors (`WorkspaceFlushing`, `ToolchainBypassed`) — the read path consumes
both in 3.3.3.

Evidence base: the five helios08 spikes (`~/spikes/scip-206*`), the de-risk
axis artifacts (real failure examples), and the owner's adopted-policy comment
(github.com/jordigilh/engram/issues/206#issuecomment-8285831436). Amendments
from the pre-implementation adversarial review are folded in and marked (R#).

## Requirements

R1 — Pinned indexer. Run scip-java v0.14.2 only. The pinned artifact is the
`scip-java-v0.14.2` release asset (84,813,734 bytes, GitHub digest
`sha256:6620a8f2af822ccfa23fbf8a852560edd05c3834dc8cf779ca507abce71586dc`).
Install verifies the sha256 before first use; a binary that fails verification
is never executed, and a corrupt cached copy self-heals through the verified
re-download instead of wedging future jobs (OCR round-1 finding on
install.rs:134). A per-artifact lock serializes concurrent installs,
crash-leaked `.download-*` temps are swept on entry, and a removal failure on
the heal path is logged and surfaced by the fall-through rename (OCR round-2
findings). `--version` output must report the pinned version as an
exact whitespace token (cell).

R2 — Per-workspace run shape. `scip-java index --output <served>.tmp.scip
--targetroot <dir outside the reactor>`, with `JAVA_TOOL_OPTIONS=-Xmx1024m`.
The tmp siblings carry the job's uuid: two jobs for one worktree (possible
only through distinct path spellings — the queue requires canonical roots,
which the runner supplies) cannot stomp each other's in-progress files;
stale tmp files are reaped by age like the targetroot (OCR round-2 finding
on pipeline.rs:167). A stale output file can never satisfy the
index-exists predicate. The targetroot
is a per-job unique directory under the cache root
(`<cache>/zvec-grep/scip-targetroots/<worktree-slug>/<job-uuid>`) so two
concurrent worktrees never mix shards, and it is removed when the job ends
on EVERY exit path — success, failure, timeout, cancellation, panic — via
an armed guard disarmed at publish (R#F11, finding M2); a hard crash that
skips the guard is healed by a sweep at each job start that reaps this
worktree's targetroot entries older than the run timeout (R#N4).

R3 — Failure predicate. A run fails when: exit status != 0, OR the output
`.scip` is missing, OR any error marker appears in stdout OR stderr, matched
as a case-sensitive substring over the full streams. Markers, each receipted
from a real spike failure and each verified absent from every healthy spike
run log (6 logs checked, zero hits): `No SCIP shards found` (axis 4a: stderr
only, exit may be 0), `BUILD FAILURE` and `[ERROR]` (fleet quarkus compile
failure: stdout), `error: cannot find symbol` (javac fork output).

R4 — Doc-set check (gate). Expected documents are computed AFTER the
scip-java run (generated sources exist only post-Maven; R#F6), by one
recursive walk of the worktree root using the `ignore` crate's `WalkBuilder`
with ALL gitignore-family handling disabled (`git_ignore(false)`,
`ignore(false)`, `parents(false)`, `git_global(false)`, `git_exclude(false)`;
hidden entries stay skipped, which excludes `.git`) — Maven `target/` is
gitignored everywhere AND excluded via machine-global config and
`.git/info/exclude` just as often, so any of those doors would silently
kill the generated-sources arm of this check (R#N1; post-implementation
finding M1). Symlinks are not followed,
matching the schema's regular-file constraint. Every `*.java` file whose
path contains a `src` component is expected, minus files under any
`src/<…>/resources` component sequence (resource trees are copied verbatim
and never compiled — the spike's `src/test/resources` exclusion generalized
to every resources tree; DD amendment posted to the ratifying issue,
ensemble round-15); plus every `*.java` under a
`target/generated-sources` component sequence. Component predicates (not
literal prefixes) make nested modules (`module-a/src/…`,
`module-a/target/generated-sources/…`) work from the reactor root. DD
amendment (CodeRabbit r4): a file whose content is ONLY comments and
whitespace is declaration-less — scip-java writes no document for it
(javac emits no ANALYZE event) — so it is EXCLUDED from the expected
set by a lexical comment-strip scan (no Java parsing; a leading UTF-8
BOM counts as content and keeps the file required; any read error also
keeps it required, fail-closed). Bounded residuals of the lexical scan:
javac preprocesses `\uXXXX` escapes before comment recognition, so a
line comment containing `\u000A` followed by real code is a false
EXCLUSION — the omission is caught by the gate ONLY when the index
still carries the document (it then lands in the extra set → warning;
if the indexer omits it too, the path is in neither set and the gate
passes silently — the exact false-exclusion corner) — and an escape
that DECODES to a line break (`// \u000a …`) terminates the comment
under javac while the byte-level scanner does not, making the tail look
like content: a false REQUIRED — the gate fails the run LOUDLY
(recoverable by fixing or removing the file; never wrong data), same
class as the `\u002F\u002A`-escaped delimiters corner (the
pre-existing permanent-fail direction). An escape-translation pre-pass
was evaluated and DECLINED per the addition budget: a JLS-3.3-faithful
translator (even-backslash rule, `\uuXXXX` forms) is subtle machinery
whose mis-implementation would create new SILENT-EXCLUSION corners —
the worse class — for an adversarial-adjacent input. Stated
assumption: a non-compiled directory literally named `src` that is not
gitignored (vendored examples) over-reports; accepted because the policy
walk is deliberately gitignore-blind (R#N6). Receipt: scip-java indexes
`src/test/java` (130 documents in the 352-doc spike index), so only
`src/test/resources` is excluded. Any expected document missing from
the index fails the run (the axis-2 MapStruct false-positive and the
build-spike silent-skip both require exactly this amended set). Indexed
documents outside the expected set are recorded in the job result as a
warning, not a failure (the expected set is policy-fixed; scip-java may
legitimately index more, e.g. `target/generated-test-sources`) (R#F13).

R5 — Compiler-identity check (gate). Distinct JDK majors are extracted from
index symbols whose package name is `jdk` (e.g.
`scip-java maven jdk 25 java/util/Set#`). If the caller supplies an expected
toolchain major and the index's JDK set does not contain it, the run is
flagged `ToolchainBypassed` and the artifact is never served (axis 3: Maven
toolchains are silently bypassed by the scip-java javac shim — the build log
still shows `BUILD SUCCESS`). An empty observed set with an expected value
supplied fails the run fail-closed (identity unverifiable → not served)
(R#F7). No expected value supplied = the observed set is recorded in the
job's log line and the check passes (finding m5).

R6 — Atomic swap. Work happens on `<language>.tmp.<job>.scip` and
`<language>.tmp.<job>.sqlite` siblings; the SQLite result is renamed into
its GENERATION-suffixed served path (`<language>.<head>.<gen>.sqlite`, one
immutable file per publish) only after R3–R5 pass, and the supersede
removes every other served artifact for the language — older generations
of the same head and other heads' files — so a served claim can never
have data swapped under it: a retained path either keeps its snapshot
(open handle) or goes missing; the failure mode degrades to a loud
missing-file error, never wrong data (finding M4; generation paths
strengthen the same-HEAD refresh case).
Cancellation, timeout, panic and abort kill the scip-java process group (the
shim spawns a forked `javac` and an `mvn` child that a direct-child kill
would orphan) via the `command-group` crate's `AsyncGroupChild::kill` —
safe Rust under the workspace's `unsafe_code = "forbid"`, and on Windows it
uses Job Objects, so both platforms get group semantics (R#F1). Stale tmp
files are unlinked at job start. Cancellation after the gates may still
publish: the artifact is fully verified and immutable per key, so serving
it is always safe. The served SQLite is a read-only artifact from the
reader's perspective — `journal_mode=OFF` is a per-connection build-time
setting, not a property persisted in the file (finding m6: only WAL
persists); the read path must open it read-only (`SQLITE_OPEN_READ_ONLY`,
finding n11).

R7 — Keying. The served index is keyed by `(worktree, HEAD sha, language)`.
The HEAD sha is caller-supplied and must be a lowercase 40- or 64-hex git
object id — anything else is rejected with a typed error before the value
reaches the filesystem.
The key is durable: the served SQLite's `meta` table records the canonical
worktree path, the HEAD sha captured when the job starts executing (not at
submit), the language, the creation time (R#F8), and the observed JDK
majors. A lookup whose HEAD does not match the served artifact's returns a
typed `WorkspaceFlushing` error while regeneration runs; a matching HEAD
whose artifact does not satisfy the CURRENT `expected_jdk` (against the
persisted observed set) ALSO flushes — a cached artifact cannot serve
under an expectation it was never verified against. HEAD is re-verified at
publish, together with a checkout-stability marker (the COMPLETE HEAD
reflog state, captured at job start and re-read at publish): a checkout
mid-job fails the run loudly rather than publishing changed-revision
contents under the captured HEAD — including the leave-and-return shape
(A→B→A) where the sha comparison alone sees no change, and the
repeated-arrival shape where even the reflog's top entry renders
byte-identically (the full state still grows). The marker is
deliberately conservative and fail-closed: unavailable or empty reflog
output fails the run (no reflog, no revision-stability proof), and
same-commit symref touches or reflog pruning also fail it (bounded
false-fail, never wrong data — see Residuals). Uncommitted working-tree
edits during a run are not checkouts and stay outside this check. On
the REQUEST side, a lookup for a HEAD that is no longer the checked-out
HEAD is never scheduled — a build captures the checkout and could not
serve the request — and returns a typed `CheckoutMoved` error so the
caller re-reads HEAD (the guard declines only on a positive mismatch;
an indeterminate rev-parse proceeds and the build fails loudly at its
own capture). Served paths are
generation-suffixed (`<language>.<head>.<gen>.sqlite`, one immutable file
per publish): lookup serves the newest generation for the head, and a
superseded generation goes missing rather than silently changing content
under a retained path. Runner queue state is memory-only; a restart
re-reads keys from the served artifacts, so a matching HEAD serves without
reindexing, and the memory-only idle clock resets on restart (eviction is
delayed, never violated) (R#N3).

R8 — Adopted admission policy. Max-concurrent scip-java builds = 2,
memory-gated: host available memory < 8 GiB → 1 slot, < 4 GiB → 0 slots
(jobs defer, never drop). The gate is re-evaluated at every dispatch attempt
and on a periodic tick (default 30 s) while deferred jobs wait, so a
deferred job resumes when memory recovers without any external trigger
(R#F3). Debounce 15 s quiet window, 60 s max wait from the first queued
event. Latest-wins: at most one pending job per worktree (a newer request
replaces the pending one). Each run has a timeout (default 15 min,
configurable); timeout kills the process group and fails the job — a late
completion after the kill can only surface as exit != 0 (R#F2). Served
artifacts, runner state AND the cached scip-targetroot directories for a
worktree idle ≥ 24 h are evicted (the job-start sweep is the crash-heal
backstop; eviction is the steady-state one); "idle" is runner-side activity
(last lookup or regeneration), since the read path arrives only in 3.3.3
(R#F18), and idleness is re-validated under the activity lock immediately
before the cancel/delete so a concurrently re-activated root is skipped
(OCR round-1 finding on runner.rs:192). Shutdown (`close`): pending jobs are
cancelled, running jobs are group-killed, the queue rejects new submissions
(closed-queue rejection), and the close waits for slots to drain. A panic or
abort mid-job finalizes the job and group-kills via a drop guard (the daemon
scheduler's `FinishOnDrop` invariant) (R#F4). All durations, the clock and
the memory probe are injectable (`SchedulerConfig`-style config + trait
seams), so the debounce/eviction/timeout cells run in seconds, not CI
hours (R#F9) — with deliberate exceptions, all fixed constants whose
cells discriminate AT the real value: the install-lock staleness
threshold and the download-sweep age gate (both 15 minutes — the lock
cells discriminate via the mtime-anchored steal and the fresh-lock
observe window, the sweep cells via touch-aging; an injected small
value would let arrival-anchored code pass green), the checkout-marker
git calls' 10-second timeout, and the request-consistency guard's
rev-parse bound (their fail-closed shape is the contract, not their
speed) — OCR round-2 plan review.

R9 — Ingestion. SCIP proto (the scip-code schema as emitted by v0.14.2,
including BOTH typed-range oneofs — `typed_range` (`single_line_range` /
`multi_line_range`) and `typed_enclosing_range`
(`single_line_enclosing_range` / `multi_line_enclosing_range`) — and the
`scip-java maven <package-name> <version> <symbol>` scheme with `jdk <major>`
and `.` placeholder packages) converts to SQLite with no JVM in the process.
Occurrences normalize both typed forms to
`(start_line, start_character, end_line, end_character)` — a
`multi_line_range` whose range happens to fit one line is accepted and
normalized, per the schema's consumer-MUST (R#F14). The deprecated packed
`repeated int32 range`/`enclosing_range` fields decode in both packed and
unpacked wire forms (prost accepts both; fixtures cover both). All rows —
documents, symbols, relationships, occurrences, definitions, aliases, meta —
land in ONE transaction (finding m8). Occurrences without a usable range are
counted and warned, never dropped silently (finding n16). Tables and
their key layout (R#N2):

- `symbols` (rowid; `UNIQUE(symbol)`) — the uniqueness constraint serves
  exact interning lookups; pattern/substring `find_symbol` queries scan the
  (small) table. The scip-java descriptor tail (`normalized`) is NOT
  stored: it is a pure suffix of `symbol`, and the P1 size ceiling forced
  the subtraction — 3.3.3 derives it by parsing (R#N2, applied at P1). A
  symbol appearing in both a document's `symbols` and `external_symbols`
  keeps its first-seen metadata and gains the external flag — the lists are
  not guaranteed disjoint. `local <id>` symbols are document-scoped
  (`local 0#<document id>`, the compact id — the P1 ceiling rejects
  path-suffixed locals): scip-java restarts the local counter per file,
  so same-id locals from different files are distinct rows, never merged.
  The `enclosing_symbol` field is not stored as a column: it exists only
  for locals in the wire schema, and the enclosing definition is derived
  from the occurrence rows' `enc_*` ranges WHERE PRESENT — an occurrence
  without an enclosing range (locals included) stores NULL `enc_*`, so
  the derivation covers only occurrences that carry one and an adapter
  must fall back (e.g. a document-scoped lookup) for the rest — a ~3.9
  MB saving on the real corpus that the ceiling demanded.
- `documents` (rowid; `UNIQUE(relative_path)`).
- `definitions` — `WITHOUT ROWID`, PK
  `(document_id, start_line, start_character, end_line, end_character,
  symbol_id, roles)` — the end coordinates are in the key, so
  definitions sharing a start but differing in their end stay distinct
  rows: `get_symbols_overview` reads per-document, position-ordered;
  `roles` is in the PK because the axis-1 index emits duplicate (symbol,
  document, range) definition rows with differing roles (R#D-new-1).
  Exact duplicates (identical in every key column) are deduped and
  warned rather than failing the conversion — the sibling occurrences
  table tolerates them by design (OCR round-1 finding on ingest.rs:506).
- `occurrences` — ordinary rowid table (the axis-1 index emits duplicate
  (symbol, document, range) occurrence pairs with differing roles; a
  clustered PK would silently drop them — R#D-new-1) with ONE index
  `(symbol_id, document_id, start_line, start_character)`:
  `find_referencing_symbols` (the highest-traffic read tool) is symbol-led
  and index-served. P1 blew the 20 MB ceiling with the second
  (document-led) index present (24.65 MB), so the R9-recorded fallback was
  applied: the doc-side position-containment queries (`find_declaration`)
  scan the ≤ 20 MB table — projected within the latency envelope 3.3.6
  will measure (projected, not measured here — P1 measures conversion time
  + size only) (R#D-new-2).
- `relationships` — `WITHOUT ROWID`, PK `(symbol_id, related_symbol_id)`,
  carrying all of `is_reference`, `is_implementation`, `is_type_definition`,
  `is_definition` (find-references semantics need `is_reference`; storing
  all four now avoids a format change in 3.3.3) (R#F10). The same
  (subject, related) pair emitted from several documents with differing
  flags OR-merges — never first-wins (OCR round-1 finding on ingest.rs:412).
- external symbol metadata — `is_external` flag on `symbols` (R#D5).
- `meta` — the durable `(worktree, HEAD sha, language)` key (R#F8).
- `constructor_alias` (PK `method_symbol_id`) + `union_occurrences` VIEW —
  the constructor-union rule (class symbol ↔ its `` #`<init>`(). `` method
  symbol, including disambiguated `` (+1) `` constructors), replicating
  jdtls reference semantics.

The whole-index decode and the SQLite writes run inside `spawn_blocking` —
they are CPU/IO-blocking work and must stay off Tokio's async workers
(R#F5).

R10 — Performance. A 352-file / 29 MB `.scip` index (the issue's "34 MB" is
the textproto rendering; the binary artifact is 28,992,030 bytes) converts
in ~2 s and the resulting SQLite is ≤ 20 MB. P1 receipt (debug build,
M1-class host): decode 184 ms, convert 1.27 s, 352 documents, 228,862
occurrences, 12,924 symbols, 1,647 relationships, 780 constructor aliases;
SQLite 19,345,408 bytes (18.4 MiB) with the R9 layout after the recorded
fallback was applied; refreshed after the OCR round-1 WITHOUT ROWID fix at
18,677,760 bytes (17.8 MiB) — a busy-host run measured decode 503 ms /
convert 4.62 s, within the probe's 5 s bound.

## Design

One new sibling crate: `rust/crates/zg-scip` (pure library; the daemon wiring
is 3.3.3/3.3.4). Modules:

- `proto.rs` — hand-written `prost` message definitions for the SCIP schema
  fields we consume (unknown fields are skipped by prost, so adding fields
  upstream is safe). No `protoc` at build time: `prost`'s derive macros on
  explicit field numbers keep CI free of a protoc dependency (a past miss
  class in this repo: CI lanes that cannot build on their target).
- `symbol.rs` — the scip-java v0.14.2 symbol scheme: parse the
  `scheme manager package-name version descriptor+` head (space-separated,
  `local ` prefix for locals). The head split assumes scip-java v0.14.2
  emits no escaped spaces in the head (Maven coordinates, `jdk`, `.` and
  versions cannot contain spaces in its output); the descriptor tail is kept
  verbatim as the normalized string, and that tail is where backtick-escaped
  identifiers, `<init>` and `(+1)` disambiguators live and where the
  constructor-union suffix rule operates (R#F15). Also: JDK-major
  extraction, and the union suffix rule (`` …#`<init>`(). `` → `…#`).
- `ingest.rs` — decode the whole `Index` with prost and write SQLite
  (`rusqlite`, bundled feature — already a workspace dependency in
  `zg-graph-projection`, so the CI build-time cost is already paid): the
  tables and key layout of R9, split into named ingest passes
  (documents → symbol information → relationships →
  occurrences/definitions/aliases) with one interner over explicit rowids.
  `PRAGMA journal_mode=OFF, synchronous=OFF` during build; all inserts in
  one transaction.
- `error.rs` — typed errors incl. `WorkspaceFlushing`, `ToolchainBypassed`.
- `runner.rs` — the lookup/eviction facade (`ScipJavaRunner`,
  `ScipRunnerConfig`, `ServedIndex`), keyed by `(worktree, HEAD sha,
  language)`.
- `runner/` — `install.rs` (pin + verify), `process.rs` (the command seam:
  `command-group` spawn, concurrent pipe reads, group kill via an explicit
  drop guard — the crate's builder `kill_on_drop` is honored on Windows job
  objects only, so unix group-kill is the guard's job), `checks.rs`
  (R3/R4/R5), `queue.rs` (R8), `pipeline.rs` (the per-job pipeline R2/R6,
  split into named steps: pinned install → workspace preparation → indexer
  run → checks+convert → publish).

Design decisions with rationale:

D1 — Sibling crate, not a `zg-daemon` module. The daemon's
`IndexJobScheduler` is `pub(crate)` and hard-wired to `IndexOptions` /
`EngineError` (embedding-index jobs with a large options-merge surface).
Genericizing it would rewrite the daemon's most concurrency-sensitive file in
a PR whose subject is two new components. `zg-scip` implements the same
proven invariants — per-root serialization, latest-wins pending slot
(replace, not the daemon's options-merge), bounded concurrency, debounce
quiet-window + hard cap (implemented, as in the daemon, in the submit loop
that feeds the queue), plus shutdown/drain, closed-queue rejection and
panic/drop repair (`FinishOnDrop` analogue) — against a `ScipJobExecutor`
seam. That seam carries one production implementation and real test doubles
(the daemon's `IndexExecutor` is the precedent for exactly this shape; the
doubles are genuine second implementations, satisfying ARCHITECTURE.md's
two-real-implementations rule). Residual: 3.3.4 (freshness hooks) decides
whether the two schedulers unify.

D2 — Whole-index prost decode, not streaming. The schema recommends
field-at-a-time consumption for huge indexes; the target corpus is 29 MB
(352 files) and the decode is a one-shot conversion step inside
`spawn_blocking`, not the resident query path (the <500 MB budget applies
to the resident layer). Memory note: a whole-index decode peaks a few
hundred MB transiently on the 29 MB corpus, and with max-concurrent=2 two
decodes plus two 1 GiB JVM heaps can coexist — the memory gate (R8) admits
them only with ≥ 8 GiB free.

D3 — Process-group lifecycle via `command-group` (`with-tokio` feature):
`tokio::process::Command::group_spawn()` → `AsyncGroupChild`; `kill()`
signals the whole group on unix and the Job Object on Windows. No `unsafe`
anywhere (workspace `unsafe_code = "forbid"`), no `libc` dependency, and
the Windows gap the draft carried is retired. Note: command-group is in
successor-maintenance mode (`process-wrap` is its declared successor);
pinned 2.1.0 is fine for this slice, recorded so the successor swap is a
deliberate later decision, not a surprise (R#N5).

D4 — `position_encoding` is stored per document as present in the index
(scip-java emits unspecified, contrary to the schema's own guidance). The
de facto encoding is JVM UTF-16 code units; positions were validated
byte-identical only on the ASCII parity corpus. Interpreting positions for
non-ASCII sources is the adapter's (3.3.3) concern; recorded as residual
(R#F20).

D5 — External symbols live in the interned `symbols` table with an
`is_external` flag (the brief's "external symbol metadata" table; one
interning point keeps the schema minimal).

D6 — The perf probe (R10) runs as an `#[ignore]`d test reading the index
path from `ZG_SCIP_TEST_INDEX` — the 29 MB spike artifact is not committed.
A synthetic-corpus size cell (committed fixture) guards the interning
regression in CI.

## Acceptance cells

Discriminating tests; each names the line-level defect it catches.

| Cell | Defect it catches |
| --- | --- |
| `proto_decodes_typed_and_deprecated_ranges` | typed-range oneof ignored, or deprecated `range` preferred when both set; packed and unpacked wire forms of the deprecated field |
| `proto_both_enclosing_range_oneofs` | `typed_enclosing_range` (10/11) confused with `typed_range` (8/9) |
| `proto_multi_line_range_fits_one_line` | schema's consumer-MUST violated by rejecting single-line multi_line encodings |
| `proto_unknown_fields_are_skipped` | forward-compat broken by strict decoding |
| `symbol_scheme_parses_scip_java_maven_head` | `scip-java maven maven/<group>/<artifact> <ver> <sym>` head misparsed (slashes/`.` placeholders) |
| `symbol_jdk_major_extracted` | `jdk 25` package missed → R5 check blind |
| `symbol_constructor_union_suffix` | `` #`<init>`(+1). `` not mapped to its class symbol |
| `ingest_counts_and_positions_exact` | occurrences/definitions dropped or positions rounded |
| `ingest_relationships_carry_all_flags` | `is_reference` dropped → find-references broken in 3.3.3 |
| `ingest_external_symbols_flagged` | external symbols dropped (no hover metadata later) |
| `ingest_union_view_both_directions` | constructor-union only one direction |
| `ingest_overlapping_external_symbol_gains_the_flag` | external flag dropped on a document/external overlap (OCR r1) |
| `ingest_relationship_flags_or_merge_across_documents` | first-wins drops differing relationship flags (OCR r1) |
| `ingest_duplicate_identical_definitions_do_not_fail_convert` | duplicate definitions crash the conversion (OCR r1) |
| `ensure_installed_heals_a_corrupt_cache` | corrupt cache wedges every future job (OCR r1) |
| `ensure_installed_sweeps_crash_leaked_downloads` | crash-leaked partial downloads accumulate (OCR r2) |
| `runner_rejects_non_hex_head` | caller-supplied head_sha escapes the artifact directory (OCR r2) |
| `runner_head_drift_fails_before_publish` | a checkout mid-job publishes changed-revision contents under the captured HEAD (the cell asserts the index ran and rev-parse was read twice — CodeRabbit r2) |
| `runner_publish_refuses_leave_and_return_checkout` | an A→B→A checkout passes the HEAD re-verify and publishes the detour's contents under the returning HEAD (CodeRabbit r2) |
| `runner_publish_refuses_repeated_checkout_entries` | a repeated-arrival checkout renders a byte-identical reflog TOP entry and publishes under a colliding marker (CodeRabbit r3) |
| `runner_real_git_leave_and_return_is_refused` | the full-state marker misses a real leave-and-return when the top entry collides (real-git regression, CodeRabbit r3) |
| `runner_stale_head_declines_then_serves` | a lookup for a HEAD the checkout has left schedules a provably futile rebuild instead of declining (CodeRabbit r3); the checked-out request still flushes then serves |
| `runner_lookup_poll_does_not_duplicate_work` | a lookup poll during an active build schedules a duplicate full run; a post-failure poll stops submitting (CodeRabbit r2) |
| `install_lock_wait_honors_cancellation` | a cancelled job waits out the install lock, blocking close()'s slot drain (CodeRabbit r2) |
| `install_lock_staleness_anchored_to_lock_mtime` | lock staleness anchored to the waiter's arrival: an hours-old leaked lock costs the full wait, and a fresh lock is stolen (CodeRabbit r2) |
| `ensure_installed_sweeps_before_cache_hit` | the crash-leaked temp sweep skips the cache-hit path (CodeRabbit r2) |
| `ingest_pipeline_serves_queryable_union_view` | the end-to-end pipeline drops constructor occurrences before conversion (CodeRabbit r2) |
| `symbol_constructor_union_rejects_non_constructors` (nested case) | a method of a named class declared inside a constructor body unions to the WRONG class (`C#`<init>`().Local#run().` accepted by a tail-only check — CodeRabbit r4) |
| `check_docset_excludes_declaration_less_java` | the doc-set walk requires a document for a comments-only .java file that scip-java never writes → permanent false-fail (CodeRabbit r4) |
| `ingest_size_under_ceiling` (synthetic corpus, CI) | interning regression → DB over R10 ceiling |
| `ingest_meta_records_key` | served key not durable → post-restart lookups always flushing |
| `check_failure_predicate_stderr_only_marker` | exit 0 + `No SCIP shards found` on stderr served as healthy |
| `check_failure_predicate_stdout_markers` | `[ERROR]`/`BUILD FAILURE` on stdout with a stale index file present |
| `check_failure_predicate_missing_index` | stale `.scip` from a previous run satisfies existence |
| `check_docset_generated_sources_and_test_resources` | MapStruct false-positive (axis 2) or `src/test/resources` over-report; fixture's `.gitignore` ignores `target/`, so a gitignore-respecting walk passes for the wrong reason |
| `check_docset_ignores_machine_global_excludes` | `.git/info/exclude` (and core.excludesFile) kills the generated-sources arm (finding M1) |
| `runner_publish_supersedes_other_heads` | a served (worktree, HEAD, language) claim has data swapped under it (finding M4); fixtures cover both SHA-1 (40-hex) and SHA-256 (64-hex) heads (finding B) |
| `check_docset_extra_indexed_docs_warn_not_fail` | `target/generated-test-sources` docs fail a healthy run |
| `check_compiler_identity_toolchain_bypassed` | axis-3 shape: JDK 25 indexed, JDK 17 required, served anyway |
| `check_compiler_identity_empty_set_fails_closed` | identity unverifiable yet served |
| `check_compiler_identity_no_expected_passes` | check fails healthy runs when the caller gave no toolchain |
| `install_pin_verification` | unverified binary executed |
| `runner_version_reports_pinned` | wrong version executed despite correct hash (exact token match — finding m9) |
| `runner_latest_wins_single_pending` | two pending jobs per worktree stack up |
| `runner_memory_gate_slots` | OOM host still granted 2 slots; deferred job resumes when memory recovers |
| `runner_debounce_and_max_wait` | debounce never fires or never caps |
| `runner_eviction_24h` | idle artifacts retained forever |
| `runner_run_timeout_kills_group` | hung Maven run holds a slot forever; grandchildren orphaned |
| `runner_atomic_swap_and_stale_tmp` | partial DB visible; stale tmp reused |
| `runner_head_mismatch_flushing_then_serves` | HEAD mismatch served stale symbols silently |
| `runner_restart_serves_without_reindex` | restart reindexes a matching HEAD instead of serving the durable key |
| `runner_targetroot_isolation_and_sweep` | two worktrees share a targetroot; a crashed job's targetroot never reaped |
| `runner_shutdown_cancels_and_drains` | shutdown strands pending/running jobs or accepts new submits |
| `runner_panic_finalizes_job` | panic mid-job wedges a slot forever |
| `runner_process_group_kill` | cancel leaves forked javac/mvn orphaned |

## Probes

- P1 — Real-index perf probe (D6) against the spike's 29 MB
  `java-analysis-adapter/index.scip`: conversion time and SQLite size.
- P2 — The fabricated failure fixtures are derived from the axis/silent-skip
  spike artifacts (stderr text quoted from `run-axis4a-forkconflict-app.err`,
  the silent-skip shape from `scip-206-build/silent-*`).

## Gates

`cargo fmt --all --check`; per-package `cargo check --locked --all-targets`
(the CI package loop gains `zg-scip`);
`cargo clippy --locked --workspace --all-targets -- -D warnings`;
`cargo test --locked --workspace --all-targets`.

## Residuals

- Windows: `std::fs::rename` is not an atomic overwrite there, and no
  Windows build exists or is planned — deployment scope is macOS/Linux per
  D3. Registered as jordigilh/zvec-grep#180 on the owner's ruling
  (registered residual, no cfg(windows) code: never-executed, untestable
  lines with no named demand).
- Anonymous classes missing from `is_implementation` (parity gap, ticket 3.3
  known gap; unchanged by this slice).
- Flat multi-module layouts / orphan poms need per-pom orchestration
  (ticket 3.3 known gap); the doc-set check reports them as failures rather
  than serving a partial index. Nested-module walks are covered (R4).
- Non-ASCII position encoding (D4).
- Scheduler unification decision (D1) deferred to 3.3.4.
- Install-lock staleness: a holder slower than the 15-minute ageout has its
  lock stolen; the consequence is a duplicate verified download, never an
  unverified binary. The release's ownership check and removal are not
  atomic (a TOCTOU window in the same class): a slow holder can remove a
  successor's freshly recreated lock in one narrow interleaving — same
  bounded consequence.
- The doc-set walk's component predicates over-match adversarial package
  names: a compiled package literally named `src` re-triggers the
  `src/<scope>/resources` exclusion window (owner-dispositioned residual —
  bounded warning-path consequence; registered as
  jordigilh/zvec-grep#181).
- `ensure_installed` has no overall deadline; the `Downloader` seam carries
  no timeout parameter. The production downloader (3.3.3/3.3.4 wiring)
  must enforce its own deadline.
- Checkout-stability marker, reflog-disabled worktrees: repos with
  `core.logAllRefUpdates=false` (or a git shim without reflog support)
  fail every job at the marker capture — fail-closed by design (the
  OCR-r2 thread's instruction); the deployment boundary excludes
  reflog-disabled worktrees.
- Checkout-stability marker, conservative false-fails: same-commit
  symref touches (`git checkout -b` at the same commit, `update-ref` to
  the same sha) and mid-run `git gc` reflog pruning change the marker
  while HEAD and content are identical — the run fails loudly. Bounded
  false-fail, never wrong data: any mid-job HEAD-symref touch fails
  rather than risking wrong-revision content.
- Two same-language runner instances over one worktree can annihilate
  each other's served artifacts at publish (the supersede removes every
  other served file for the language). Within one runner the queue
  serializes per root, so the shape requires duplicate same-language
  runners — outside the contemplated one-runner-per-language deployment
  — and the consequence is the dispositioned supersede family: zero
  artifacts remain, the next lookup misses loudly and regenerates;
  never wrong data.
- Eviction removes this runner's `{language}.*` artifacts and its own
  targetroot cache for an idle worktree — language-scoped since ensemble
  round-14, so a future one-runner-per-language deployment against a shared
  worktree cannot cross-evict.
