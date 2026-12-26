# Issue #171 resolution record — cold-start dirty-set seed

Round-by-round review record for the plan at `docs/plans/171-coldstart-dirty-seed.md`
(fix branch `fix/171-coldstart-dirty-seed`). The plan is the spec; this file is
the history.

## Commits

- `526ae157` — engine probe reshape (behavior unchanged), plan of record.
- `0496f15d` — RED cells: 3 discriminating daemon cells fail on the exact
  cold-start defect (`[Rescan]`/`[]` instead of the seeded delta); 5 guard
  cells pin the fallback semantics; 2 engine cells pin the delta mapping.
- `a3083a1d` — GREEN: the seeding fix (strict `!narrow` branch + implicit
  `seed_cold_start_delta` + `seed_manifest_delta`).
- `6bf8fad4` — REFACTOR: extraction of the implicit hook into
  `seed_cold_start_delta` (behavior-identical, green under the full suite).

## Review rounds

### Round 1 — pre-implementation (fresh subagent)

3 majors (implicit-path inline probe cost unbounded/uncancellable; strict-hook
livelock construction with a spent template gate; unspecified ensure-watch
failure handling), 3 minors, 2 nits. All dispositioned by amending the plan
(R1-1..R1-9 markers): signal-plumbed probe, seed gated on
`needs_reconciliation_probe()` with today's not-ready mapping when spent,
best-effort degradation on the implicit path, no dual enum, non-nested lock
order.

### Round 2 — pre-implementation (fresh subagent)

Majors confirmed closed. 2 minors + 2 nits: lock-wait cancellation (F2 →
`LockWait::new(Some(signal), None)`), distinct `"probe"` lock name (F3),
excluded-pending-file cell (F4 → pinned at `compute_diff` level, integration
fixture deferred with receipt), five fake-mutation sites reshaped (F5).

### Execution layer

- The full daemon suite exposed `failed_index_…_without_starting_a_watcher`:
  the implicit hook ensured the watcher before probing, breaking the
  no-watcher-on-failed-first-index contract. Fix: probe-first ordering; the
  watcher starts only after a seedable probe, and a second post-activation
  probe keeps the delta exact w.r.t. the activation window. Plan amended in
  place.

### Round 3 — post-implementation (fresh subagent, cumulative diff)

All §2.3 threat-model claims hold; convergence, false-reconcile, delta
exactness, lock discipline, port reshape, and line economy verified green.
Findings and dispositions:

| # | Finding | Disposition |
|---|---------|-------------|
| 1 | Deleted storage under a Current manifest made the strict path hard-fail where `info` self-healed | Fixed: `IndexStore::exists` gate → `NotSeedable` (mirror of `info`'s `indexed` derivation) |
| 2 | Three plan-promised cells unpinned | Fixed: subdir-Stale path form, strict probe-error propagation, `compute_diff`-level excluded-pending delete; the seeded-job integration fixture deferred with receipt (reviewer code-walk confirmed `include_unfinished` convergence) |
| 3 | Two-probe design undiscriminable (static fake) | Fixed: one-shot `next_probe` + window-capture cell + probe-first-ordering cell |
| 4 | Concurrent seeds double-count toward `DIRTY_SET_CAP` | Fixed: `seeding` AtomicBool admits one recorder; contention skips (conservative Rescan) |
| 5 | Watcher-start failures returned silently | Fixed: both points `warn!` |
| 6 | `last_full_scan` stamped while entries pending | Accepted: same precedent as `complete_reconciliation_probe`, bounded, self-correcting |

## Deferred residuals (owner-visible)

- `delta_probe_excluded_pending_file_deletes` integration fixture: the
  seeded-Delete-through-`include_unfinished` convergence is pinned at the
  `compute_diff` level and verified by code walk; a full engine integration
  fixture (failing-file stub + scan-rule exclusion) was judged past the
  surgical cap for this PR.
- wait=false implicit cold-start pays the seed scans inline (once per restart
  per root) instead of queueing them — accepted trade-off; the queue-drain
  win dominates on multi-runtime hosts.
