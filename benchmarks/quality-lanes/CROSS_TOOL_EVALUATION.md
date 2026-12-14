# Cross-tool evaluation standard

This document is the standing standard for evaluating zvec-grep result quality
against another system (ast-grep, rgctl, CocoIndex, a future zvec-grep version,
or any other search/retrieval tool). It extracts the methodology agreed in
[jordigilh/zvec-grep#116](https://github.com/jordigilh/zvec-grep/issues/116)
into a reusable procedure. Any new evaluation follows this standard instead of
re-deriving rules per issue.

The companion regression-gate contract for zvec-grep itself (baselines,
no-retries determinism, hash pinning) is [README.md](./README.md); this
document covers what changes when a **second tool** enters the comparison.

## Principles

1. **System-independent truth.** Qrels are adjudicated against the source, never
   taken from one tool's output. Full-universe source-authored judgments
   (`source_truth: true`, `candidate_pool_complete: true` in `qrels.json`) are
   the gold standard; where they do not exist, build them with pooling (below).
2. **Like-for-like metrics, never mixed in one cell.** Tools are only compared
   on metrics both can produce. A tool with no ranking gets set metrics; a tool
   with no semantic lane gets a lane gap.
3. **Lane gaps are reported, not scored failures.** A query or metric a tool
   cannot express is recorded in the lane-gap list (query-level and
   metric-level) and excluded from that tool's scores.
4. **Quality is the verdict; performance is context.** Performance numbers
   never override quality results.
5. **Reproducible or it did not happen.** Pinned arms, pinned fixtures, frozen
   configurations, recorded provenance, byte-comparable reruns.

## Procedure

### 1. Corpus and query sets

- Reuse existing fixtures (`fixtures/*-workflow-discovery-v1`,
  `fixtures/go-inventory-audit-v1`) where the language is supported by every
  arm. New fixtures follow the same layout: frozen sources, `manifest.json`
  (stable unit IDs `<path>::<name>` / `<path>::<Scope>.<name>`), `truth.json`,
  `qrels.json`.
- **Query sets are tool-agnostic.** Queries carry a category tag:
  - `(a)` exact-text/regex
  - `(b)` structural pattern
  - `(c)` semantic/natural-language
- Qrels are keyed to manifest unit IDs, never to a tool's output format,
  segmentation, or ranking. This is what makes the corpus reusable by future
  evaluations without re-adjudication.
- Each query is expressed in each arm's native idiom; inexpressible queries are
  lane gaps for that arm.

### 2. Qrels adjudication

- **Pooling (when full-universe judgment is infeasible):** TREC-style — merge
  candidate units from **every arm's** output plus manifest units into the
  adjudication pool, per query. No arm's recall may be capped by another arm's
  output. Declare `candidate_pool_complete` honestly per arm and state
  judged-pool provenance in the report.
- **Blind audit:** a second grader receives sources and query texts with labels
  withheld, grades independently, then results are compared. Report threshold
  agreement (grade >= 2) and quadratic weighted kappa; record every reconciled
  disagreement. (Precedent: Java lane, 88.4% threshold agreement, κ=0.648.)
- Existing qrels adjudicated from a single tool's candidate pool are **not**
  reused for cross-tool recall claims.

### 3. Metrics

- Tools with ranking: P@10/R@10, MRR, nDCG@10.
- Tools returning an unordered set (e.g., ast-grep): SetPrecision/SetRecall
  over the full match set, in **separately named columns** — never compared
  cell-to-cell with @k metrics.
- For a true set-vs-set comparison, run ranked tools additionally in a
  set-comparison mode: a pinned, explicit large `--limit` (at least the
  manifest unit count for the fixture), recorded in the lane config. The same
  mode feeds candidate pooling so the pool matches the scored configuration.
  Comparisons must never truncate rankings at different unstated points.
- Ranking metrics for a tool that cannot rank are metric-level lane gaps. A
  frozen, documented linearization (file path, then position) may be used for
  diagnostics only — never for scored metrics.

### 4. Normalization

- Each non-zvec arm needs an arm→unit-ID normalizer mapping its raw output
  (e.g., tree-sitter node spans) to manifest unit IDs, with tie and
  partial-overlap policies documented.
- Contract (same as `run_qeval.py`): unmatched hits are counted and reported,
  never silently dropped. Results reduce to a unit-ID set (many matches inside
  one unit dedup to that unit) with pre-dedup match counts reported alongside.

### 5. Arms and hosts

- Every arm is pinned: version, model, flags, and — for downloaded binaries —
  a checksum-verified release binary at a pinned version, checksum recorded in
  the lane config. The zvec-grep arm follows the recorded-binary-sha convention.
- CI-referenceable numbers come from helios08 (linux/amd64) or the ubuntu CI
  runner, never macOS. Binary shas are recorded alongside results.

### 6. Reproducibility and CI

- The full fixture tree (sources, manifest, final qrels) is hash-pinned
  **once**, in the change that lands the lane, **after** qrels are final — via
  `check_fixture_hashes.py --regenerate` in the same reviewed change. Pinning
  earlier pins a tree whose qrels are still changing.
- Reproducibility is enforced by the lane's drift check: every artifact
  is regenerated and compared against the committed version (JSON-parse
  equality with platform-dependent provenance excluded); any mismatch
  aborts the lane.
- A new cross-tool lane starts **report-only** (no baselines exist on first
  run) and is promoted to a pinned gate only after baselines are reviewed and
  committed to the baselines file. (Precedent: the multilanguage lane.)

### 7. Report

Every evaluation reports:

- per-category scores (a/b/c), not just aggregates
- the lane-gap list, query-level and metric-level
- pooling provenance and `candidate_pool_complete` per arm
- unmatched-hit and pre-dedup match counts
- a verdict on where each tool wins and where they do not compete — no overall
  "winner" across non-overlapping lanes

## Review loop (how methodology documents themselves get written)

Methodology drafts (issues, standards, evaluation plans) in this repo are
reviewed by an adversarial reviewer grounded in repo facts, Engram project
memory, and primary sources, then revised and re-reviewed **until a round
returns CLEAN**. Findings carry severity (BLOCKING/MAJOR/MINOR), evidence, and
a concrete fix. Precedent: issue #116 went 8 → 4 → 2 → 0 findings over four
rounds, with each round reviewing the full document, not just the diffs.

## Checklist for a new evaluation

- [ ] Fixtures selected or authored (tool-agnostic, manifest unit IDs)
- [ ] Query sets authored with category tags, per-arm idioms, lane gaps recorded
- [ ] Qrels: full-universe source-authored, or pooled from all arms + manifest
- [ ] Blind second grader; agreement + kappa reported; reconciliations recorded
- [ ] Metrics chosen like-for-like; set-vs-set mode pinned where needed
- [ ] Arm→unit-ID normalizer with unmatched-hits-counted contract
- [ ] Arms pinned (version/model/flags/checksums); host = helios08 or ubuntu CI
- [ ] Report-only CI lane; hash pinning once, after qrels final
- [ ] Report with per-category table, lane gaps, provenance, verdict
- [ ] Draft adversarially reviewed to CLEAN before execution
