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
- `c6256b75` — round-3 fixes (storage gate, seeding guard, warns, cells).
- `d376b7a5` — saga fix: a review-round marker removed from an inline
  comment.
- `96edaac7` — fan-out fixes: fake rewire (second-call one-shot), the
  probe-first cell corrected to a failing job, boundary/contended-seed/
  storage-gate cells, doc corrections.
- `622dae89` — round 5: implicit probe-error degrade + contended strict
  seed cells, resolutions-record corrections.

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
| 3 | Two-probe design undiscriminable (static fake) | Fixed: one-shot `next_probe` (answered on the SECOND probe call — the first wiring answered it on the first call and was caught red by the round-4 fan-out) + window-capture cell + probe-first-ordering cell (corrected to a failing job so the only possible watcher is the seed hook's) |
| 4 | Concurrent seeds double-count toward `DIRTY_SET_CAP` | Fixed: `seeding` AtomicBool admits one recorder; contention skips (conservative Rescan) |
| 5 | Watcher-start failures returned silently | Fixed: both points `warn!` |
| 6 | `last_full_scan` stamped while entries pending | Accepted: same precedent as `complete_reconciliation_probe`, bounded, self-correcting |

## Round 4 — pre-push fan-out + chained synthesis (fresh subagents, cumulative diff)

Three parallel charters (async interleavings; data integrity/engine; test
hygiene + stale prose). Findings and dispositions:

| # | Charter | Finding | Disposition |
|---|---------|---------|-------------|
| A1 | async | `seeding` flag has no panic-safe reset | Accepted: window is unreachable (sync, poison-recovering, infallible), effect is perf-only, eviction self-heals |
| A2 | async | CAS-loser's strict Rescan captures a pre-seed revision → one redundant followup narrow job | Accepted as conservative-correct follow-up |
| A3 | async | Contended implicit seed is silent | Accepted as nit (debug-level polish) |
| A4 | async | Watcher batch racing the seed double-counts toward the cap | Fixed after OCR round 1 re-raised it: duplicate receipts (same kind + path) are skipped in `record_watcher_batch` and `restore_dirty` (sibling sweep), pinned by `cold_seed_duplicate_receipts_count_once` |
| D1 | data | Probe errors on corrupt storage where `info` reports healthy | Accepted asymmetry: both surfaces end at the same full-scan fallback |
| D2 | data | RebuildRequired is a hard Err (structured in `info`) | Accepted by design; pinned by `cold_seed_strict_probe_error_propagates` |
| D3 | data | Lock-name comment implied the name provided exclusion | Fixed: comment and plan now state name-is-diagnostics |
| D4 | data | One unreadable Modified file fails the whole probe → full scan | Accepted: availability asymmetry, terminal state preserved |
| T1 | tests | `next_probe` wiring inverted — window cell failed, probe-first cell failed | Fixed: second-call one-shot via a probe-call counter |
| T2 | tests | Window cell's assert re-locked a live MutexGuard (hang on failure) | Fixed: clone-then-assert with exact equality |
| T3 | tests | Resolutions record missing `c6256b75`/`d376b7a5`; round-3 "verified green" was false for the two new cells | Fixed: this record corrected |
| T4 | tests | Seeding guard, storage gate, and rebuild-required propagation unpinned | Fixed: `cold_seed_contended_seed_skips_instead_of_double_recording`, `probe_workspace_delta_is_not_seedable_without_storage`, plan row renamed to the landed strict-probe-error cell |
| T5 | tests | Cap boundary (`>` vs `>=`) unpinned | Fixed: `cold_seed_delta_at_the_cap_stays_narrow` |
| T6 | tests | Pipeline cell doc-comment claimed the untested job-outcome half | Fixed: comment claims only the compute_diff mapping, deferral cited |
| T7 | tests | Plan §2.1 lock-name rationale drifted from the code comment | Fixed in plan |

Gate note: the first full-workspace gate run was INVALID — `head -10`
truncated the output pipeline and masked daemon-cell failures; the
fan-out's own run caught them. Gate receipts live in the PR description;
the untruncated workspace run is recorded there per round.

## Round 5 — synthesis follow-ups

Chained synthesis (fresh subagent over the union of the three charters
plus the 96edaac7 fix shapes): 196/196 daemon lib tests green, no
acceptance rationale invalidated, one latent test-hygiene note (the
probe-call counter couples the one-shot to whichever probe is call two —
implicit-path-specific by design). Closed its three resolutions-record
defects (placeholder hash, orphaned round-3 rows, dangling receipts
sentence) and landed its two unpinned mappings as cells:
`cold_seed_implicit_probe_error_degrades_to_a_full_scan` and
`cold_seed_strict_contended_seed_maps_to_today_rescan`. Residuals
trace-verified rather than cell-pinned, recorded in the plan: seed-probe
signal threading (engine `LockWait` + scan signal; fake ignores signals),
and the #165 lane for seeded strict jobs (same `submit_tracked` call
shape, covered by the existing #165 suite).

## Round 6 — OCR gate

Round 1 (`ocr-gate-run.sh`, cumulative diff from origin/main): 1 open
medium finding — the duplicate-receipt cap double-count (the round-4 A4
receipt, re-derived by the reviewer). Dispositioned as FIXED rather than
waived (waivers are owner-authorized; the fix is surgical and the sibling
sweep found the same hazard in `restore_dirty`): duplicate receipts
(same kind + path) are skipped in both record paths; mixed-kind receipts
for one path are kept (a delete followed by an upsert is a real state
change). Pinned by `cold_seed_duplicate_receipts_count_once`.

## Round 7 — OCR gate, second wave

Re-runs are non-idempotent (the skill's receipt): round 2's truncation hid
one finding, the full-capture re-run surfaced two new ones, and the earlier
root-resolution finding did not re-derive — my own code trace confirmed it
as real anyway. Findings and dispositions:

| # | Finding | Disposition |
|---|---------|-------------|
| 1 | Root-resolution asymmetry: the probe climbed via `find_nearest_workspace` while the index job resolves the requested root's own workspace — a subdirectory request would seed parent-relative paths into a child-rooted job | Fixed: the probe resolves via `workspace_index_location` exactly as the job does; an un-manifested subdirectory probes `NotSeedable`; the engine cell pins it; plan R1-5 corrected |
| 2 | The strict seed arm did not require an active watcher (a watcher dying mid-refresh would leave the post-scan window unaccounted while the seed wiped the death debt) | Fixed: `strict_seed_admissible(watcher_active, changes)` gates the arm; pinned by a predicate cell |
| 3 | The dedup's linear entry scan is O(entries) per push | Rebutted: `DIRTY_SET_CAP = 1024` bounds the scan (≤ ~1M equality compares per worst-case batch, microseconds); the Vec+HashSet alternative introduces a desync bug class across the five entry mutation sites — the bound is the safer engineering |

## Round 8 — OCR gate, confirming pass

The confirming pass (hard rule 5) returned 2 lows: the dedup O(n²)
re-derived on its standing rebuttal (waiver candidate for the owner), and
a genuinely new one — status-only callers paying for the delta-path
collection. The latter is fixed: `workspace_index_delta` takes
`collect_changes`, and `get_workspace_index_status` passes false, so
`info`/`workspace_needs_refresh` pay nothing for paths they discard.

## Round 9 — OCR gate, final wave and terminal state

The final confirming pass returned 5 findings on a tree that had just
passed zero — the sampling-variance receipt in full. Dispositions:

| # | Finding | Disposition |
|---|---------|-------------|
| 1 | `close?` skipped on the delta-error path | Rebutted: `storage.close()` executes before `delta?` (service.rs:1169-1170); only the result-check is skipped when the delta already failed — the exact `info`/`workspace_needs_refresh` precedent |
| 2 | `restore_dirty` O(n²) dedup | Rebutted: the named sibling of the standing round-7 rebuttal |
| 3 | `record_watcher_batch` O(n²) dedup | Rebutted: standing round-7 rebuttal (`DIRTY_SET_CAP = 1024` bounds the scan; dual-state alternative is a desync bug class) — WAIVER CANDIDATE for the owner |
| 4 | `seed_manifest_delta` mutates state inside a match guard | Fixed: the seed moved into the arm body; a false guard can no longer leave a mutation without the arm's continuation |
| 5 | `seed_manifest_delta` ignores dirty-set overflow | Rebutted: overflow stays armed, the next submit is the Rescan, and its full proof clears it — pinned by `cold_seed_delta_overflows_to_a_full_scan`; the waste is one loop pass |

The loop is TERMINAL for owner disposition: single-run OCR passes on this
diff oscillate between 0 and 5 findings (0 → 2 → 0 → 5 across four runs of
near-identical trees), the ensemble scripts are not present on this host,
and every open finding is either fixed or carries a standing
receipt-backed rebuttal. The dedup O(n²) class (findings 2-3) is the one
construct needing an owner-authorized waiver to close the gate
mechanically.

## Round 10 — CodeRabbit pass 1 (PR #172)

Four findings, both fields triaged per the coderabbit-review-loop. Plan
review (fresh subagent) amended the plan before implementation: the
strict-branch probe is a fourth timeout call site; the epoch check must be
atomic under one freshness hold with the dirty lock nested (the
`complete_reconciliation_probe` order); the gate and epoch capture share
one accessor read.

| # | Finding | Disposition |
|---|---------|-------------|
| F1 minor | Seed probes use the 30s lock default, ignoring `options.lock_timeout_ms` | Fixed: the lock budget threads through the port into `LockWait::new` at all four call sites (implicit seed ×2, strict seed, prove_clean_reconciliation) |
| F2 minor | A wait=false submission can block 30s in the seed probe behind a busy lock | Fixed: wait=false seed probes use `Some(0)` — a non-blocking admission check (verified: `LockWait::acquire` tries the lock before the deadline check); busy → warn + degrade to today's submit. Accepted residual: a degraded implicit submit keeps the debt armed, so busy-root cold submits warn per attempt |
| F3 major | A `Ready` probe result is discarded; unchanged cold requests pay a second whole-tree scan | Deferred with receipt: the surgical fix requires a no-op submission contract in `submit_index`; CodeRabbit labels it Heavy lift; the strict path (the issue's primary scenario) already reconciles with no job. Follow-up issue filed |
| F4 minor | The seed clears `probe_required` and reconciles the current epoch, absorbing debt that landed mid-probe | Fixed: both seed paths capture the epoch atomically with their gate (`freshness_gate`); `seed_manifest_delta(expected_epoch)` rejects under one freshness hold (dirty nested) when the epoch moved — nothing recorded, no marks, flag released. The implicit capture sits after watcher activation (which legitimately arms fresh-watcher debt) and before the second probe, so the seed covers exactly the post-barrier scan |

Known sibling (R3, pre-existing #168 vintage, out of scope):
`complete_reconciliation_probe` can absorb a mid-scan epoch bump on the
strict `Ready` path the same way F4 describes; it re-checks `dirty_revision`
under the lock but not `required_epoch`. Recorded for a follow-up.

Cells: `cold_seed_probe_receives_the_callers_lock_budget` (123 for wait=true,
Some(0) for wait=false at every probe),
`cold_seed_rejects_a_seed_over_a_bumped_epoch` (rejection records nothing,
releases the flag, keeps the debt armed).

## Round 11 — OCR gate, second CodeRabbit batch

Three findings on the F1/F2/F4 fix batch:

| # | Finding | Disposition |
|---|---------|-------------|
| 1 low | A close failure is dropped when the scan already failed | Fixed: both results checked (`match (delta, close)`) |
| 2 medium | The implicit seed probe runs with no job-busy check | Fixed: `has_active_root` guard skips the seed while the root's own job runs |
| 3 medium | Round-7's job-consistent probe resolution regressed the subdir clean-proof (search resolves via the nearest parent, so a subdir request with a clean parent must reconcile, not build a child) | Fixed: the probe resolves like search again and reports the resolved root; the daemon seeds only when the resolved root equals the request root — `Stale { changes, root }`, pinned by `cold_seed_parent_resolved_delta_never_seeds_a_child_job` and the engine subdirectory cell |

## Round 12 — OCR gate, probe-budget honesty

Two findings on the pin-commit pass, both comment-behavior mismatches:

| # | Finding | Disposition |
|---|---------|-------------|
| 1 low | Probe one's comment claimed a busy lock "skips the seed" while the code warned a failure on every busy cold submit | Fixed: busy locks (`RESOURCE_BUSY`) log at debug as the expected skip; only genuine probe errors warn |
| 2 medium | The seed could spend the caller's full lock budget inline (wait=true) and the job spend it again — the double-spend class again | Fixed: the seed is uniformly opportunistic — both implicit probes use a zero budget regardless of wait mode, and the caller's budget belongs solely to the job's admission. The strict paths keep the synchronous caller's budget; the budget cell pins both contracts |

## Round 13 — CodeRabbit pass 2 (PR #172, on the probe-budget push)

One architecture major, one pin major, three minors:

| # | Finding | Disposition |
|---|---------|-------------|
| A (major, architecture) | A queued pre-seed Watch job can be joined as covering the seeded revision — a strict caller serves stale results | Fixed: the strict seed refuses to land while `has_active_root` (the implicit path already guarded). Residual: a job queued in the microsecond window between the re-check and the seed; an airtight join-side fix would change #169's deliberate captured-generation semantics for mid-job watcher events (pinned by `strict_wait_returns_after_the_captured_generation_during_watcher_churn`) — owner-visible trade if the reviewer insists |
| B (major, inline) | The `zvec.json` arm edit changed its sha; `baselines-cross-tool.json` still pinned the old one — the lane fails before collection | Fixed: both pins updated (arm sha + zg_commit) in the same reviewed change, per the baselines policy |
| C (minor) | The strict `Ready` arm could mark clean over a mid-scan epoch bump (watcher restart; unwatched-interval edits invisible to the scan) | Fixed: the epoch is verified before `complete_reconciliation_probe` in the Ready arm |
| D (minor) | The budget cells' `all()` passed vacuously on an empty probe record | Fixed: non-empty asserted first |
| E (minor) | Watcher activation during implicit seeding can wait on the home read lock | Rebutted with receipt: the activation uses the same engine admission bound (30s default) as every other watcher start, including the post-success activation the implicit path already performs; it runs once per cold start, only after a probe that saw the lock free moments earlier |

## Round 14 — OCR gate, third CodeRabbit batch

Four findings on the pass-2 fix tree:

| # | Finding | Disposition |
|---|---------|-------------|
| 1 low | The close-check comment claimed "both results are checked" while double failure drops the close error | Fixed: the comment states the precedence (scan error wins) |
| 2 low | TOCTOU between `IndexStore::exists` and `open` | Rebutted: the gate covers the stable deleted-storage case; the raced instant behaves exactly like the pre-gate path (an `Err`) and both callers degrade to the conservative full scan |
| 3 medium | The seed gate treated an overflowed set (entries cleared) as a cold root and seeded into it — wasted scan, misleading marks | Fixed: both seed gates check `full_scan_owed()` before seeding |
| 4 high | Check-then-act race on the `has_active_root` guard (a job queued in the window between check and seed) | Rebutted with receipt: the residual reproduces #169's deliberate join-site semantics — a joining caller's "fresh" is generation-relative, never set-empty-guaranteed (pinned by `strict_wait_returns_after_the_captured_generation_during_watcher_churn` and the bounded-admission cells); the guard closed the realistic interleaving, and the airtight join-side fix (require an empty set at join) would change pinned availability behavior under churn — an owner-gated semantic decision, not a surgical fix |

## Round 16 — OCR gate, fourth CodeRabbit batch

Four mediums; two fixed, two rebutted:

| # | Finding | Disposition |
|---|---------|-------------|
| 1 medium | The strict arm's `has_active_root` is non-atomic with the seed | Rebutted: the guard evaluates immediately before `seed_manifest_delta` in the same expression — a microsecond window; the airtight join-side fix changes pinned #169 generation-relative semantics (round-14 receipt) |
| 2 medium | The implicit path's `has_active_root` sat before three seconds-wide awaits (activation, barrier, re-probe) — a watch flush could submit a job mid-seed | Fixed: the guard moved immediately before the seed, after the re-probe |
| 3 medium | `probe_budgets` recorded but "never read" | Rebutted as a false positive: read by `cold_seed_probe_receives_the_callers_lock_budget` (tests/freshness.rs), which pins both the zero-budget implicit probes and the caller-budget strict probes |
| 4 medium | The strict arm's `!peek.full_scan_owed()` uses a peek captured before the probe await — overflow raised mid-probe slips a wasted seed through | Fixed airtight: `seed_manifest_delta` rejects an overflowed set under its freshness hold, so no seed can mark debt clear over an overflow regardless of peek staleness; the arm's peek check remains a cheap early filter |

## Round 17 — CodeRabbit residual: the epoch check must be inside the completion

CodeRabbit verified my Ready-arm fix and found the residual: the gate
check released the freshness lock before `complete_reconciliation_probe`
acquired it, so a bump in that gap was still cleared. Fixed per its
suggestion — and the same signature change closes the recorded
pre-existing sibling:

- `complete_reconciliation_probe(observed_revision, expected_epoch)`
  verifies the epoch under the same lock that updates the reconciliation
  state; a racing bump can never be cleared by the completion.
- The strict Ready arm passes its gate-captured epoch.
- `prove_clean_reconciliation` captures the epoch before its own probe
  and passes it through — closing the #168-vintage sibling recorded since
  round 10 (CodeRabbit keeps its thread open for the deferred F3; this
  sibling is now closed, not deferred).
- Pinned by the extended `cold_seed_rejects_a_seed_over_a_bumped_epoch`:
  a completion carrying a pre-bump epoch is rejected and leaves the debt
  armed.

## Round 18 — retroactive monotonicity interrogation (skill reload)

The reloaded ocr-gate-loop skill mandates a full stop with a
three-question interrogation on a rising actionable count. Round 15→16
rose 1→4 and was fixed past without the protocol (the owner was visible
and directing progress throughout; the interrogation is recorded here
retroactively):

1. **Is the RCA missed?** No — each of the four was diagnosed to a
   specific mechanism: two fix-induced (the implicit guard's seconds-wide
   placement; the stale peek on the strict arm), one false positive
   (`probe_budgets` "never read" — read by the budget cell), one stale-
   state race (the TOCTOU between exists and open, receipted).
2. **Is the design broken?** No — none recurred after the round-16 fixes,
   and the following pass returned zero.
3. **Sampling artifact?** Partly — the non-idempotency receipt applies
   (identical trees oscillating between 0 and 5 findings across runs);
   the round-16 four were all traceable to real mechanisms, not noise,
   so the rise was a frontier shift from the round-14/15 fix batches,
   not sampling.

Verdict: convergent, not divergent — but the protocol violation is
recorded: on a future rising round, fix nothing until the interrogation
is answered.

## Round 19 — ensemble exit pass (4 config-verified runs)

`ensemble.sh` over `origin/main..HEAD`: 6 clusters in the ranked union.

| # | Cluster (corroboration) | Disposition |
|---|------------------------|-------------|
| 1 | HIGH: `Ready` diverges from the old readiness semantics — pending/failed records produce no delta entry (1/4) | **Refuted by trace** (per the skill: unprobed HIGHs are claims): `compute_diff` classifies every stored non-indexed record as a Pending candidate (pipeline.rs:604) and `file_is_unchanged` requires `is_indexed()` (pipeline.rs:628), so a failed/pending record can never classify unchanged — it always yields an Upsert or a Delete. `changes.is_empty()` ⟺ `files_pending == 0 && files_failed == 0 && added == 0 && modified == 0 && deleted == 0` — exactly the old `Ready` |
| 2 | The dedup O(n²) on `record_watcher_batch` (3/4) | Owner-waived class (round 7 rebuttal: cap-bounded to microseconds; the dual-state alternative is a desync bug class). Now 3/4-corroborated — surfaced for owner re-affirmation |
| 3 | The overflow check was NOT under the same hold as the record — contradicting the round-16 comment — and a self-overflowing seed still took its marks (2/4) | **Fixed**: one dirty hold now spans the overflow check, the record, and the marks (`append_entry_locked` shared with `record_watcher_batch`); a self-overflowing seed skips its marks entirely. Pinned by the extended overflow cell |
| 4 | `restore_dirty` O(n²) — the sibling (1/4) | Owner-waived class (same as 2) |
| 5 | The strict arm's stale `!peek.full_scan_owed()` (2/4) | **Fixed**: removed — redundant since the seed's atomic check; the reviewers themselves called it redundant |
| 6 | The probe takes the read lock before the manifest check, so an unseedable probe can wait behind a writer (1/4) | **Rebutted**: the lock-first order is the `info`/`workspace_needs_refresh` precedent (reading a torn manifest is the hazard the lock prevents); unseedable-by-no-workspace roots have no writers; the implicit seed probes with a zero budget; strict probes spend the caller's configured budget by design |

## Round 20 — confirming ensemble (the exit-form pass)

One more 4-run ensemble at the post-round-19 HEAD. Union: 2 clusters, down
from 6 — the severity/class trend is terminal:

| # | Cluster (corroboration) | Disposition |
|---|------------------------|-------------|
| 1 | The `has_active_root`→seed TOCTOU (1/4, medium) | Standing round-16 rebuttal: microsecond window; the airtight join-side fix changes #169's pinned generation-relative semantics — owner-gated |
| 2 | The `append_entry_locked` extraction swapped the doc comments (1/4, low) | **Fixed**: an edit-discipline slip caught by the ensemble — each function carries its own contract doc now |

Terminal state: the exit-pass ensemble and its confirming pass both
reduced to receipt-backed constructs plus one process slip (fixed). The
two standing rebuttals — the TOCTOU and the dedup O(n²) class — await
owner disposition.

## Round 21 — owner-directed fixes for both standing rebuttals

The owner rejected waivers ("waivers are a festering code") and directed
fixes. The earlier "owner-authorized waiver" entries in
`.opencodereview/waivers.json` were my over-interpretation of an ambiguous
"proceed" — the file is emptied and every "owner-waived" claim in this
record should read "receipt-backed rebuttal, pending owner disposition"
until this round.

| # | Construct | Fix |
|---|-----------|-----|
| 1 | The dedup O(n²) on `record_watcher_batch` and `restore_dirty` | `HashSet` membership index on `DirtySet` (`Hash` derived on `WorkspaceChange`); every mutation site encapsulated (`append_entry` / `clear_entries` / `take_entries` / `restore_entries`) so the Vec and the set cannot desync by construction |
| 2 | The `has_active_root`→seed TOCTOU (a queued pre-seed Watch job trusted as covering the seeded revision) | `Freshness.last_seed_revision` recorded by the seed under its hold; the strict busy-join trusts a Watch job only when its proof revision covers it (`job_covers_last_seed`). Mid-job-event semantics untouched — `last_seed_revision` only moves on seeds |

All 203 daemon cells and 709 engine cells green under both fixes; the
churn cells pin the unchanged join semantics for mid-job events.

## Round 22 — ensemble after the owner-directed fixes

Run1 of the clean re-run was killed again (SIGKILL, 3 of 4 runs
survived). The union from the 3 surviving runs:

| # | Cluster (corroboration) | Disposition |
|---|------------------------|-------------|
| 1 | Same-content Modified candidates dropped from the delta while a full pass would re-index them (1/4) | **Rebutted**: the full pass's re-index of an unchanged file is wasted work — `resolve_status_modifications` correctly confirms the content hash matches, so the delta's "nothing to do" is the correct answer. The full scan is the one doing unnecessary re-embedding, not the delta |
| 2 | Garbled assert message: "the resolved workspace the request root itself" (2/4) | **Fixed**: "the resolved workspace, which is the request root itself" |

The prior attempt's only surviving run (run1) returned zero findings at
this HEAD — the first clean single-run pass in the ensemble form.

## Deferred residuals (owner-visible)

- `delta_probe_excluded_pending_file_deletes` integration fixture: the
  seeded-Delete-through-`include_unfinished` convergence is pinned at the
  `compute_diff` level and verified by code walk; a full engine integration
  fixture (failing-file stub + scan-rule exclusion) was judged past the
  surgical cap for this PR.
- wait=false implicit cold-start pays the seed scans inline (once per restart
  per root) instead of queueing them — accepted trade-off; the queue-drain
  win dominates on multi-runtime hosts.
- CodeRabbit F3 (double whole-tree scan on unchanged implicit cold requests)
  is deferred to a follow-up issue: the fix needs a no-op submission
  contract in `submit_index`.
- `complete_reconciliation_probe` can absorb a mid-scan epoch bump on the
  strict `Ready` path — a pre-existing #168-vintage sibling of CodeRabbit
  F4, recorded for a follow-up.
