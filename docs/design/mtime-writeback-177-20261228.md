# DD-001: mtime write-back for content-confirmed-unchanged files

| Field | Value |
|---|---|
| Issue | jordigilh/zvec-grep#177 |
| Status | Implemented — review round 1 findings dispositioned (see §10); awaiting owner ratification |
| Spec of record | #177 body + adversarial-review comment (the comment supersedes the body's steps 1-4) |
| Branch | `fix/177-mtime-writeback` (from `origin/main` @ dc7469ca, 0.5.1) |
| Date | 2026-12-28 |

## 1. Context

When a Modified candidate is hashed and found content-identical to its stored
record, the freshly observed `modified_epoch_ms` is never written back:

- **Drop site 1** — `resolve_status_modifications`
  (`rust/crates/zg-engine/src/pipelines/indexing/pipeline.rs:696-731`): the
  hash confirms unchanged, the candidate is dropped from the delta, and the
  fresh mtime is discarded. All production callers of its only caller
  `workspace_index_delta` (`pipeline.rs:297`) open the store ReadOnly —
  `workspace_needs_refresh` (`service.rs:1104`),
  `probe_workspace_delta` (`service.rs:1167`), `info` (`service.rs:1228`) —
  so this site's write-back fires only on writable (test) stores today; in
  production, stale mtimes persist until a writable index operation whose
  scope includes the files runs (see D2's declined-alternative note).
- **Drop site 2** — `prepare_candidate` returns `PreparedCandidate::Unchanged`
  (`pipeline.rs:1148-1155`), consumed at `pipeline.rs:810-814`, which skips the
  record upsert entirely.

Consequence: a touched or git-checkout-rewritten file is re-hashed on every
scan forever — the `file_is_unchanged` pre-filter (`pipeline.rs:673-679`)
compares stored vs discovered mtime and the stored value never advances.

Compounding case: #105 seeded worktrees adopt the donor's file records
wholesale (`workspace/build.rs:142-178` copies the generation storage), so
their records carry the **donor's** mtimes while the target files have fresh
`git worktree add` mtimes.

Production receipts (engram ops session, Dec 22-28): 13-23 registered
runtimes, all seed-adopted, daemon restarted 2-3x/day under memory kills on a
32GB shared host; each restart pays a full-tree read+hash per runtime (daemon
at 86-170% CPU for minutes; Dec 25 incident: 18 queued re-hash jobs, HTTP
unresponsive, on a quiet host).

## 2. Requirements

| ID | Requirement |
|---|---|
| R1 | `resolve_status_modifications`: when a Modified candidate's hash confirms it unchanged, persist the freshly observed `modified_epoch_ms` to the stored record so the next scan's stat pre-filter absorbs the file (no read, no hash). |
| R2 | Index pass: when `prepare_candidate` classifies a Modified candidate as `Unchanged`, persist the fresh mtime before skipping the upsert. |
| R3 | Seed adoption (`workspace/seed.rs`): refresh adopted records' mtimes to the target worktree's actual mtimes at adoption time, so the first scan after adoption is already stat-only for content-matched files. |
| R4 | The write-back never clobbers a concurrently replaced record, never touches entities/fragments/index_status, and never fails a scan or index pass when the store is read-only (all status-probe callers open read-only). |
| R5 | Non-goals: no manifest format change, no version bump, no fix to the double cold-start probe (`workspace_runtime.rs:534`/`592` — follow-up only), no daemon transport / engram gateway / OpenCode plugin changes, no re-implementation of the existing stat pre-filter or mtime+size+hash storage. |

## 3. Design decisions

### D1 — CAS-guarded single-field storage seam (new)

`refresh_file_mtime(file_id, size_bytes, content_hash: Option<&str>,
modified_epoch_ms)` on the `IndexStorage` trait and `IndexStore`:

- Read-only store → no-op `Ok(())`. This requires an explicit
  `is_read_only()` branch **before** entering `write()`: the standard write
  gate (`storage/store/mod.rs:253-257`) hard-errors on read-only stores,
  which would break `probe_workspace_delta`/`info`. Absent fresh mtime
  (`None`) → no-op everywhere (the pre-filter requires `Some`; writing
  `None` only loses information).
- Writable store, as ONE `write()` closure (in-process atomicity) with the
  CAS kept as defense-in-depth for site 2's genuinely stale fingerprint:
  fetch the record by id; update only `snapshot.modified_epoch_ms`, and only
  if the stored `size_bytes` + `content_hash` still equal the verified
  fingerprint and the mtime differs; `validate()`; re-encode and put the doc.
- The re-encode MUST go through the store layer's
  `state.directories.ensure(&file.relative_path)` +
  `encode_file_doc(file, &directories)` — membership projections
  (`ancestor_directory_ids`, `file_name`) demand the directories slice, and
  the projected `modified_epoch_ms` field plus payload are upserted as one
  doc, which is exactly what keeps the `decode_file_doc`
  (`storage/files/mod.rs:245-256`) cross-check consistent. The literal
  `mark_deleting` shape (mutating the payload on the fetched doc only) is
  FORBIDDEN here: it would desync the projected mtime and corrupt every
  later fetch.
- Missing record or fingerprint mismatch → no-op.

**Rationale:** `replace_file` (`storage/store/mod.rs:409-430`) deletes and
rewrites entities and fragments — unusable for a metadata-only touch.

**Declined alternative:** batching refreshes — `replace_file` is also
per-file; per-file writes match existing write cadence and lock hold times.

### D2 — Site 1 wiring (R1)

`resolve_status_modifications` gains a `&dyn IndexStorage` parameter (its only
caller `workspace_index_delta` (`pipeline.rs:297`) already holds one). On
hash-confirmed unchanged with an existing record, call
`refresh_file_mtime(existing.id, existing.snapshot.size_bytes, hash,
discovered.modified_epoch_ms)`. Errors propagate on writable stores; read-only
stores no-op inside the seam.

**Declined alternative:** opening the cold-start probe writable so the probe
itself persists mtimes. The probe holds a Read workspace lock with
non-blocking admission and serves `probe_freshness`; changing its lock/write
semantics is outside this slice. Note the steady-state consequence (per
review): the read-only probe drops content-identical mtime-only files from
the delta (`resolve_status_modifications`), so it seeds no job for them and
their stored mtimes stay stale. Reaching stat-only for such files requires a
writable index operation whose scope includes them — a full-scan job (the
periodic full-scan debt or an explicit rebuild), or a future writable probe.
D4 removes the first-cycle hash for new seed adoptions.

### D3 — Site 2 wiring (R2)

In the `PreparedCandidate::Unchanged` branch (`pipeline.rs:810-814`), after
`resolve_modified_as_unchanged()`, when `candidate.existing` is present, call
`refresh_file_mtime(existing.id, existing.snapshot.size_bytes,
existing.snapshot.content_hash.as_deref, candidate.scanned.discovered.modified_epoch_ms)`.
The existing record's size/hash were just verified equal to the freshly
hashed content (`pipeline.rs:1148-1155`), so they are the exact CAS
fingerprint — no enum-shape change needed.

**Error semantics (pinned per review):** a refresh failure on a writable
store propagates and fails the index pass, exactly like
`mark_file_failed`/`commit_file` failures — the content was verified
unchanged, but a broken store must not be silently tolerated; the job's
retry re-runs the write-back. Fingerprint mismatch and missing records
remain silent no-ops (a concurrently replaced record owns its snapshot).

### D4 — Site 3 wiring: seed-adoption mtime refresh (R3)

- `TargetFile` (`workspace/seed.rs:117-128`) gains `modified_epoch_ms`,
  captured in `snapshot_target` (`seed.rs:335-369`) from `DiscoveredFile`.
- New `refresh_seeded_mtimes(staged_storage, embeddings, snapshot)`: the
  staged store must be opened with
  `WorkspaceIndexStorageOptions::ReadWrite { storage_path, embeddings }` —
  the embeddings list comes from the adopted manifest (`adopted.embeddings()`
  before `adopted` moves into the build) — and closed on both the success and
  error paths before `run_index` reopens the same path. It refreshes, for
  each stored record with `index_status` indexed whose path is in the
  snapshot, whose size equals the target's, and whose content hash equals
  the snapshot's lazily-measured hash (already filled by `measure_divergence`
  / `remeasure_donor` against this exact donor — no new file reads), the
  record's mtime to the target's via the D1 seam.
- Called in `adopt_seed` inside the `Ok(build)` arm of the
  `prepare_adopted_build` match, after `seed.close()`; failure warns and
  continues (adoption is an optimization, and each attempt copies a fresh
  stage, so the refresh is idempotent per attempt).

**Declined alternative:** re-hashing target files at adoption when the
snapshot's hash is unset — doubles adoption I/O; unset hashes only occur for
records the divergence measurement never matched, which the first index pass
re-hashes anyway.

## 4. Acceptance cells

RED confirmed pre-fix; GREEN post-fix. All runnable via `cargo test -p
zg-engine` plus the full workspace gates (§6). Cell homes: A, B, G in the
pipeline test module; C in the seed tests (`adoption_mtimes`); D, E in
`storage/store/tests.rs`.

| ID | Cell | Expectation |
|---|---|---|
| A | R2, RED | Stored record `{size S, mtime 1, hash H, Indexed}`; file unchanged on disk, mtime 2. Index pass → stored mtime becomes 2, `index_status`/entities/fragments untouched; a second pass performs no read (scanner read counter unchanged). |
| B | R1, RED | Same fixture through `workspace_index_delta` with a writable store → `files_unchanged == 1`, `changes` empty, stored mtime becomes 2. |
| C | R3, RED | Adopted-stage store holds a donor record `{size S, mtime D, hash H}`; snapshot has the same path `{size S, hash H (measured), mtime T}` → after `refresh_seeded_mtimes`, stored mtime is T. Size-mismatch, hash-unknown, and non-indexed records keep the donor mtime. |
| D | R4 | CAS guard: refresh with a stale/mismatched fingerprint leaves the record untouched; missing id and `None` mtime are no-ops; the refreshed record keeps `index_status`, entities and fragments; the mtime survives a reopen. |
| E | R4 | Read-only store: refresh is `Ok(())` and changes nothing; `probe_workspace_delta` behavior unchanged. |
| G | R2, error semantics | A refresh failure on a writable store fails the index pass (propagate, like `mark_file_failed`), so the retry re-runs the write-back. |
| H | R2, drain-on-error | A refresh failure with an active embedding batch settles the batch before the pass returns (the `HangingModel` cell); the permit is never released while the compute still runs. |
| F | no-regression | Pre-filter fast path (mtime+size+hash match → unchanged, zero reads), #172's seeded dirty-set (same-content candidates seed no job), and the existing pipeline suite stay green. |

## 5. Probes

| ID | Probe | Expected (pre-fix) |
|---|---|---|
| P1 | One `workspace_index_delta` call on a writable store with a touched-but-unchanged file; count `read_source` invocations via the scanner read counter | 1 read; stored mtime stays stale (= cell B's RED run) |

## 6. Gates

From `rust/`:

```
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## 7. Residuals / follow-ups

- Cold-start double probe (`seed_cold_start_delta` probes twice:
  `rust/crates/zg-daemon/src/workspace_runtime.rs:534`, `:592`) — noted in
  the PR, not fixed here.
- Probe-path write-back (needs a writable probe or a separate mtime-sync
  pass) — declined this slice; mtime-only files stay stale until a writable
  index operation whose scope includes them runs (a full-scan job or an
  explicit rebuild).
- Pre-existing early-error returns in `index_candidates` that bypass
  `drain_embedding_futures` with futures active (`prepare`-arm
  `to_record()?`/`mark_file_failed?`, `commit_file?`,
  `ensure_model_prepared?`, the loop-top cancellation check) — same hazard
  class the CodeRabbit round flagged on the new refresh site, but outside
  this diff's delta; named for a follow-up sweep.

## 8. Rollout note (PR description material)

- Resident daemon: launchd `io.vectorize.zvec-grep-native`, 127.0.0.1:7999,
  running 0.5.1 (dc7469ca). Never restart it from this work — propose:
  build merged HEAD → back up the installed binary
  (`cp ~/.local/zvec-grep-native/bin/zg zg.bak-<timestamp>`) → install the
  new build at the installed path (`cp <built-zg>
  ~/.local/zvec-grep-native/bin/zg`) → re-sign the copied file ad hoc
  (`codesign --force --sign - ~/.local/zvec-grep-native/bin/zg` — a manual
  replacement invalidates the installed signature and AMFI kills the
  service with exit 137 on first exec, `rust/NATIVE_MACOS.md:188-202`,
  issue #111; re-sign the dylib too if it was replaced) → `launchctl
  kickstart -k gui/501/io.vectorize.zvec-grep-native`. No config change;
  indexes persist on disk across restarts.

## 9. References

- Issue #177 and its adversarial-review comment (spec of record).
- Issue #105 (seed adoption), #172 (cold-start dirty-set seeding).
- `dd` convention: `docs/design/README.md`.

## 10. Review round 1 disposition (fresh-context adversarial subagent)

15 findings; disposition summary:

- Fixed in DD + code (major): #1/#14 site-1 read-only disclosure (§1, D2
  note); #2/#7 store-layer seam with `directories.ensure`, literal
  `mark_deleting` shape forbidden (D1); #3 `is_read_only()` branch before
  `write()` (D1, implemented); #5 embeddings arg + close-on-both-paths +
  call-site pinning (D4, implemented); #4/#11 site-2 error semantics pinned
  to propagate (D3) with cell G added, None-mtime no-op added to cell D.
- Folded as one-line notes: #6 (single-closure requirement + CAS as
  defense-in-depth, D1), #9 (call site inside `Ok(build)` arm, D4), #10
  (staleness window is the pre-filter's existing risk class — no change).
- Citation fixes: #12 (`rust/crates/zg-daemon/src/workspace_runtime.rs`),
  #13 (adopted-build ownership at `build.rs:155`), #15 (cell homes, §4).
- Verified-good as claimed: #7's cross-check closure, #8's site-3 premise
  (`remeasure_donor` always fills the adopted donor's hashes).

## 11. Review round 2 disposition (CodeRabbit on PR #178)

3 findings; all verified against current code and fixed:

- **Major, stability — refresh error bypasses `drain_embedding_futures`:**
  the Unchanged branch's `?` returned while embedding futures could still
  be active in `running`, releasing operation permits with compute still
  submitted. Fixed: explicit error handling that drains `running` before
  returning (the embedding-outcome error path's pattern), cell H pins it.
  Sibling sweep: the pre-existing early-error returns in the same loop
  (`to_record()?`/`mark_file_failed?` in the prepare-error arm,
  `commit_file?`, `ensure_model_prepared?`, the loop-top cancellation
  check) share the hazard class but predate this diff — receipted in §7 as
  a follow-up sweep, not silently expanded into this PR.
- **Minor, documentation — steady-state claim wrong:** the read-only probe
  drops content-identical mtime-only files from the delta, seeds no job for
  them, and their mtimes stay stale; stat-only requires a writable index
  operation whose scope includes the files. Fixed in §1 and D2.
- **Minor, documentation — rollout missing the install step:** the
  sequence backed up and restarted but never installed the new binary.
  Fixed in §8.

Baseline receipts (unmodified tree, reviewer-run): fmt `FMT_OK`; full
workspace clippy clean in 2m07s; `cargo test -p zg-engine --lib` 709 passed,
0 failed, 14 ignored.
