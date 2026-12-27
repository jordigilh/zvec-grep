# Plan of record — issue #171: seed the post-restart dirty set from the manifest diff

Status: pre-implementation, round 2. Spec of record: the issue body, verified
against 0b2e796d. Round-1 adversarial findings are dispositioned inline
(marked R1-n).

## 1. Verified cold-start chain (findings, grounded)

- After a restart the `runtimes` map is empty; the first request per root builds
  a fresh `WorkspaceRuntime` with `DirtySet::default()` (empty) and
  `Freshness::default()` (`probe_required: true`, `reconciled_epoch: 0` vs
  `required_epoch: 1` ⇒ `probe_clean = false`)
  — `rust/crates/zg-daemon/src/workspace_runtime.rs:1029-1032`,
  `rust/crates/zg-daemon/src/workspace_runtime/freshness.rs:160-168`.
- Strict `wait_for_fresh` path (`refresh_index`): the narrow gate
  (`narrow_eligible`, freshness.rs:115-120) fails on the empty set, so the probe
  branch runs; when the engine status is `Stale` (any file changed during the
  restart gap) the probe returns not-ready and the code submits
  `options.changes = vec![IndexChange::Rescan]`
  (workspace_runtime.rs:618-674) — an O(repo) whole-tree job through the 2-slot
  queue.
- Implicit manual index (`submit_index`, the gateway's dominant call shape):
  `plan_implicit_drain` returns `None` on the empty set
  (freshness.rs:284-300), so the request submits a full-scan job
  unconditionally — even when the manifest is compatible and the delta is tiny
  (workspace_runtime.rs:320-413).
- The engine's full pass is already diff-driven for embedding
  (`compute_diff` skips unchanged, pipeline.rs:498-500); the O(repo) cost is the
  whole-tree discovery/classification/hash scan that a scoped pass avoids via
  `ChangeScope::Paths` (`run_index_pass`, pipeline.rs:460-496).
- The status probe the daemon already runs on the strict path
  (`probe_freshness` → `engine.info` → `get_workspace_index_status`,
  service.rs:1119-1170) performs exactly that whole-tree scan and the diff —
  but throws the paths away and returns a boolean
  (workspace_runtime.rs:227-237). Seeding reuses this scan; nothing new walks
  the tree.

## 2. Design (extend, never redesign #169/#165/#163)

### 2.1 Engine: expose the manifest delta (`zg-engine`)

New typed `ZvecGrep` method mirroring `workspace_needs_refresh`
(service.rs:1090-1117):

```rust
pub enum WorkspaceDeltaProbe {
    /// Index exists and nothing is pending.
    Ready,
    /// Index exists, is compatible, and the pending delta is representable
    /// as paths (added / modified / pending / deleted), workspace-relative.
    Stale(Vec<WorkspaceChange>),
    /// No seedable manifest: missing, unbuilt, disabled, or unknown status.
    NotSeedable,
}
```

- Implementation: same preamble as `info` (nearest workspace, manifest
  inspect; `Missing` ⇒ `NotSeedable`; `RebuildRequired` ⇒ the same
  `ensure_compatible`-equivalent error today's probe raises); then a
  path-returning variant of `get_workspace_index_status`. Refactor
  `get_workspace_index_status` (pipeline.rs:287-352) to build
  `(IndexStats, Vec<WorkspaceChange>)`: candidates (Added/Modified/Pending)
  map to `Upsert(relative_path)`, `diff.deleted` maps to
  `Delete(relative_path)`; the existing bool/counts callers drop the paths.
  `resolve_status_modifications` stays in the path (mtime re-check) so the
  seeded set is exact — it must also drop same-content candidates from the
  path list, not just fix the counts.
- R2-F2/R2-F3: the read lock is `LockWait::new(Some(signal), None)` under a
  distinct lock name (`"probe"`), so a cancelled caller never hangs behind a
  running index write lock, and diagnostics do not conflate with `info`.
- `Stale` is returned whenever the manifest is compatible and indexed —
  including `Failed` deltas (failed/pending files are `Upsert` paths, the
  same repair a full scan would perform) — and a `Current` manifest whose
  storage directory was deleted maps to `NotSeedable` (mirroring `info`'s
  `indexed = metadata_indexed && storage_exists`), so the strict path keeps
  today's self-healing Rescan instead of hard-failing (post-impl review
  finding 1). The lock name is diagnostics only (mutual exclusion comes from
  the shared home lock); the signal-aware wait is what bounds a cancelled
  caller.
- Path form: workspace-relative `SourcePath`, the form `ChangeScope::
  from_changes` accepts directly (pipeline.rs:2328-2346).

### 2.2 Daemon: port shape and seeding (`zg-daemon`)

Replace the port method (job_scheduler.rs:28-45) — R1-7: no dual enum, the
port returns the engine type directly:

```rust
async fn probe_freshness(&self, root: &Path, signal: Option<CancellationToken>)
    -> Result<Option<WorkspaceDeltaProbe>, EngineError>   // default: Ok(None)
```

`ZvecGrepIndexExecutor` returns the engine probe verbatim (`Ready` / `Stale`
/ `NotSeedable`); compatibility errors propagate exactly as today. R1-1: the
port gains the caller's `CancellationToken` so the scan is cancellable —
`get_workspace_index_status` already accepts a signal (pipeline.rs:291).

R1-5 invariant, corrected twice by review (OCR round 7, then round 11 for the
CodeRabbit clean-proof regression): the probe resolves the workspace the way
SEARCH does (`find_nearest_workspace` — the clean-proof must match what
serving reads), and the delta carries the resolved workspace's root. The
daemon seeds only when the resolved root equals the request root — the
round-7 path-joining hazard stays closed, and a subdirectory request keeps
its pre-#171 clean-proof semantics (reconcile against the parent, no
pointless child build).

R1-6 precision: a seeded (scoped) job costs O(changed + pending +
stored-records) — `list_files()` and `include_unfinished` (pipeline.rs:470,
2353-2368) are linear in stored records, bounded by what a full scan would
repair anyway; discovery itself is pruned by scope. The issue's
"O(changed-files)" claim holds for the discovery/embedding cost, which is the
saturating part.

Hook sites (both are would-be-full REPAIR submits — the exact surfaces
`narrow_eligible`'s doc names):

- **Strict `refresh_index`, `!narrow` branch** (workspace_runtime.rs:658-674),
  R1-2/R1-4: the branch's probe call becomes a probe-and-optionally-seed step
  with these mappings, probed at most once per branch entry:
  - `None` (port unavailable): today's flow — fall to `is_reconciled` →
    `Rescan` submit.
  - `Ready`: today's `complete_reconciliation_probe` flow; reconciled ⇒
    return, else fall through to `Rescan`.
  - `Stale(changes)` with `needs_reconciliation_probe()` true: seed
    (below) and `continue`; the next iteration either drains narrowly
    (template matches) or falls through to `Rescan` — the seed marks the
    debt cleared, so a second `Stale` observation on a later entry maps to
    today's not-ready flow (`require_reconciliation` + `Rescan` submit).
    No jobless spin: every cycle either submits a job or returns.
  - `Stale(changes)` with the seed gate already spent: exactly today's
    `Some(false)` mapping (`require_reconciliation` → `Rescan`).
  - `NotSeedable`: exactly today's `Some(false)` mapping — never an error
    (R1-4: first-index roots keep the `Rescan` fallback).
  The post-wait site (line 608) keeps today's bool `prove_clean_reconciliation`
  semantics (`Stale`/`NotSeedable` ⇒ not-ready); it never seeds — the `!narrow`
  branch converges there in one extra pass at worst.
- **Implicit `submit_index`** (workspace_runtime.rs:357-362), R1-3, revised
  during implementation: when `implicit && template_matches` and the set is
  empty and `needs_reconciliation_probe()`, probe FIRST — the watcher is
  only started once the probe proves the root seedable, because
  `failed_index_keeps_the_runtime_visible_without_starting_a_watcher` pins
  that a failed first index must not leave a watcher behind. On a seedable
  probe: `ensure_watching` + `flush_watcher`, then a SECOND probe — the
  seeded delta must reflect disk state after the watcher covers the tree, so
  a change landing between the first scan and activation is captured by the
  second, never lost. **Every failure degrades to today's full-scan submit**
  (warn + fall through). R1-1 trade-off, accepted: the inline read-only
  scans (two on the seed path, once per debt epoch per runtime) replace a
  queued O(repo) job; the caller's signal bounds them for wait=true callers.
  R2-F1 residual, accepted and documented: a wait=false implicit cold-start
  pays the scans inline per restart per root — bounded, and the queue-drain
  win dominates on multi-runtime hosts.
  The strict path keeps its single probe: `refresh_index` already activates
  the watcher at loop top, before the branch's probe, so the scan is
  already post-barrier there.
- R2-F5: the port reshape touches exactly one overriding fake
  (`RecordingExecutor`, probe field `Mutex<Option<bool>>` → the new probe
  type) and five post-construction mutation sites in
  `workspace_runtime/tests/freshness.rs`; all other executors keep the
  default.

Seeding step (freshness.rs), lock discipline R1-8 — non-nested lock
acquisition matching the existing `capture_dirty` /
`complete_reconciliation_probe` precedents (dirty lock, released → freshness
lock, released → dirty lock):

- `record_watcher_batch(&changes)` — the SAME path watcher batches take:
  entries under the dirty lock, revision bump, cap/overflow discipline
  (freshness.rs:184-215). A delta past `DIRTY_SET_CAP` overflows and the
  next submit degrades to a full scan automatically.
- Mark the freshness state debt-free (`probe_required = false`,
  `reconciled_epoch = required_epoch`) and stamp
  `last_full_scan = now` / `narrow_jobs_since_full = 0`: the probe verified
  the whole tree against storage — the same precedent
  `complete_reconciliation_probe` sets (freshness.rs:361-375) — with the
  one difference that the seeded entries stay pending (they ARE the debt).
- Callers then re-enter their existing narrow gates; the seeded set drains
  through the unchanged #169 machinery (peek → drain → `submit_tracked`
  with `CapturedDrain`, covered-epoch proof, priority lane, budget).
- R1-9: no cleanup logic around a panic between the steps — the next
  caller re-probes and re-seeds; duplicates dedup in `ChangeScope`.

### 2.3 Interleaving threat model (Tier-2 pass)

- Seed races first watcher events: both go through `record_watcher_batch`
  under the dirty lock; entries union, revisions order; the draining job
  carries both. Events during the scan: recorded at receipt; the file appears
  in both the delta and the set — duplicate `Upsert`, deduped by
  `ChangeScope::from_paths` sort/dedup. A change missed by the scan (file
  rewritten mid-scan, classified unchanged) is covered by its watcher entry.
- Strict search during seeding: the refresh mutex serializes strict
  refreshes; the implicit path re-checks `needs_reconciliation_probe()`
  before probing. Worst case is a duplicate scan, never a lost delta.
- Seeding vs manifest reads: probe is read-only (`ReadOnly` storage, read
  lock) — the same guarantees today's probe has.
- Cancellation: seeding is memory-only after the scan; an aborted caller
  leaves the entries in the set for the next flush/submit — the same
  restore-dirty contract #169 established.
- `covered_epoch`: seeded jobs earn it only via the drain's `probe_clean`,
  honored only when no epoch bump arrived mid-run — untouched machinery.
- Priority lane (#165): seeded jobs submit through `submit_tracked` with the
  same `strict` flag as the path they replace; strict promotion unchanged.
- Debounce (#163): untouched — the watch loop is not on the seeding path.

## 3. Acceptance cells (discriminating, RED-first)

Cell prefix: `cold_seed_*` (daemon), `delta_probe_*` (engine).

| ID | Scenario | Named defect caught | RED? |
|----|----------|---------------------|------|
| cold_seed_changed_files_submit_the_manifest_delta_not_a_rescan | restart-shaped runtime, delta = 1 changed file ⇒ strict refresh submits `[Upsert(p)]`, never `Rescan` | the empty-set full-scan re-baseline (the issue) | yes |
| cold_seed_unchanged_files_submit_no_job | probe `Ready` ⇒ reconcile, zero jobs queued | a seeded path that fabricates work | guard |
| cold_seed_missing_manifest_falls_back_to_full_scan | `NotSeedable` ⇒ today's full-scan submit | lost first-index semantics | guard |
| cold_seed_delta_overflows_to_a_full_scan | delta > `DIRTY_SET_CAP` ⇒ overflow ⇒ `Rescan` | unrepresentable delta silently narrowed | yes |
| cold_seed_implicit_manual_index_seeds_and_stays_narrow | implicit `submit_index` cold-start ⇒ narrow job, watcher activated | the gateway-dominant path left unseeded | yes |
| cold_seed_implicit_seed_degrades_when_the_watcher_cannot_start | `ensure_watching` fails ⇒ warn + today's full submit, no error (R1-3) | implicit submit newly failing on watcher-less roots | yes |
| cold_seed_watcher_event_racing_the_seed_unions_into_one_job | seed + concurrent watcher batch ⇒ one narrow job carrying both | lost watcher receipts | yes |
| cold_seed_template_mismatched_strict_refresh_terminates | foreign-template strict refresh + `Stale` probe ⇒ a job is submitted, no spin (R1-2) | livelock in the probe branch | yes |
| cold_seed_rebuild_required_error_propagates | probe error (the RebuildRequired carrier) ⇒ strict refresh errors, never silently rescans — landed as `cold_seed_strict_probe_error_propagates`, which pins the same `?` propagation for every probe error class | swallowed engine errors | yes |
| strict-priority + debounce suites | existing #165/#163 cells green | regression | suite |
| delta_probe_paths_match_compute_diff | engine: added/modified/pending/deleted mapping, `Ready`, missing manifest | mapping defects | yes |
| delta_probe_subdirectory_root_returns_workspace_relative_paths | probe a nested root ⇒ paths relative to the workspace root, job-processable (R1-5) | probe/job workspace-root skew | yes |
| delta_probe_mtime_only_modifications_recheck | `resolve_status_modifications` retained in the delta path | stale-mtime false delta | yes |
| delta_probe_excluded_pending_file_deletes | stored-not-indexed + scan-excluded ⇒ delta delete, so the seeded narrow job ends deleting it like a full scan (R2-F4; pinned at the `compute_diff` level — `pending_stored_records_missing_from_the_scan_are_delta_deletes` — the same sweep a full pass runs; the full seeded-job integration fixture was deferred with receipt: reviewer code-walk confirmed the `include_unfinished` interplay converges) | seeded delta diverging from full-scan repair | yes |
| cold_seed_implicit_window_changes_are_captured_by_the_second_probe | probe1 → activation → probe2: the seed uses the post-activation delta | single-probe seed losing the activation window | yes |
| cold_seed_implicit_probe_first_never_starts_a_watcher | unseedable probe1 ⇒ no watcher, probe2 never runs | pre-submit watcher on a failed first index | yes |
| cold_seed_strict_probe_error_propagates | probe error ⇒ strict refresh errors, never silently rescans | swallowed engine errors | yes |

RED strategy: commit 1 lands the engine probe + port shape + fakes with the
daemon still treating `Stale` as not-ready (today's `Rescan`). Cells run RED
against commit 1. Commit 2 lands the seeding hooks ⇒ GREEN receipts.

## 4. Gates

From `rust/`: `cargo fmt --all --check`, `cargo check --workspace --all-targets`,
`cargo clippy --workspace --all-targets -- -D warnings`,
`cargo test --workspace`, `RUSTDOCFLAGS="-D warnings" cargo doc -p zg-engine
--no-deps` (or `bash scripts/check.sh`). Full tails quoted in the PR.

## 5. Out of scope / residuals

- Restart triggers (engram#365), queue capacity, manifest format — per issue.
- Rollout: the resident daemon (22 runtimes) is NOT restarted by this work;
  the PR proposes the owner-run rollout.
- OCR pass runs after the execution layer is green; PR only after the OCR
  gate records 0 open findings and the owner approves PR creation.
