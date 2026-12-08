# Cross-tool evaluation workspace (issue #116, M1)

## Grading policy

Judgments follow one uniform criterion across all fixtures:

- A unit is judged for an exact-text/regex query when the query text appears
  in the unit's own span — excluding text arriving only through a nested
  unit (the container rule below). Qualifier-only or incidental occurrences
  are graded 1 with an honest rationale.
- A unit is judged for a structural query when its span contains the
  pattern's site; enclosing container units are graded only when they add a
  declaration-level relation (they declare the guarded fields, the key type,
  the exception type). Mere span nesting — the text appearing in a container
  only through a nested unit — is NOT judged.
- Grade 3 requires a declaration-level or sole-site justification.

## Provenance note

The quality artifacts were collected on macOS/arm64 (disclosed per
artifact in `provenance.host`) — they are reference-platform artifacts.
CI regenerates them on ubuntu and drift-checks under a two-scope rule
(`run_lane.py --drift-scope`):

- **reference scope** (default; the local regeneration gate): byte-exact
  JSON equality, platform-dependent provenance excluded. This is the
  only gate for candidate order (`ranked_units`) and for per-query
  rank metrics of any model config.
- **ci scope** (what the workflow passes): byte-exact everywhere the
  ubuntu-vs-reference diff proved stability (ast-grep rows, rg-mode
  text/regex zvec rows, non-metric sections); measured tolerances
  only where cross-platform re-embedding instability is documented
  (per-query set metrics ±0.01 and routing counts ±1 of re-embedded
  rows, per-fixture summaries ±0.2, rollups ±0.05). Per-query rank
  metrics and candidate order of re-embedded zvec rows have no CI
  gate — the classification originally covered only best-per-language
  (PR #121 measurements), and eroded in issue #134 when the default
  arm (and smaller model2vec deltas) began drifting flakily on
  ubuntu with identical inputs. The reference-scope run remains the
  gate for those fields.
  Unclassified fields are compared byte-exact — differences fail,
  never silently skip.

Stated plainly: per-query rank metrics and candidate order have no CI
gate; the reference-scope run is the gate for them. Per-fixture
summary regressions up to 0.2 (rollup 0.05) also pass the ci scope —
the local reference-scope run is the only gate that catches them;
rg-mode (text/regex) zvec rows and everything ast-grep stay
byte-exact in both scopes. That gate is a
**local discipline, not an automation**: every CI invocation of the
lane passes `--drift-scope ci`, and no workflow, schedule, or required
check runs the reference scope — a contributor who skips the local
byte-exact run leaves rank-metric and candidate-order regressions
unreviewed by machinery. Reviewers of changes touching the collectors,
scorer, or arms should require the reference-scope output in the PR.
See the CI drift-scope comment block in `run_lane.py` for the measured
deltas behind each tolerance and the #134 re-classification evidence.

## Adjudication outcome (M2)

All 10 truths are adjudicated (blind grader + reconciliation; see each
file's `adjudication` block and `blind/reconciliation-*.json`). The
2-vs-3 boundary showed adjudicator variance across fixtures (multi-site
structural queries); within-query uniformity is enforced — all sites of
the same relation shape in one query carry the same grade. The M3 scorer
uses the grade>=2 threshold for P/R/SetP/SetR and binary-gain nDCG;
graded gains above the threshold are recorded but not scored on.


Working area for the zvec-grep vs ast-grep evaluation defined in
[jordigilh/zvec-grep#116](https://github.com/jordigilh/zvec-grep/issues/116),
executed against the
[cross-tool evaluation standard](../quality-lanes/CROSS_TOOL_EVALUATION.md).

Inputs here are hash-pinned by `baselines-cross-tool.json` (verify with
`tools/pin_cross_tool.py`; re-pin only via `--regenerate` in a reviewed
change). Generated `out/` artifacts are drift-checked by `run_lane.py`
instead of pinned. The directory lives outside `benchmarks/quality-lanes/`
so the gate baselines there are unaffected by evaluation-input changes.

Layout:

- `fixtures/<fixture>/truth-cross-tool-v1.json` — new query suites
  (categories `(a)` exact-text/regex and `(b)` structural pattern) with
  draft source-authored judgments. `judgment_status: "draft"` until M2
  adjudication; qrels are produced from these after pooling + blind audit.
- `arms/` — combined per-arm files (`astgrep.json`, `zvec.json`) with
  shared pins and per-fixture sections; `expressible: false` entries are
  lane gaps, per the standard.
  Arm files record, per query id, whether the query is expressible in that
  arm (`expressible: false` entries are lane gaps, per the standard).
- `tools/` — the ast-grep→unit-ID normalizer and pooled candidate collection.
- `records/` — measurement records not regenerable by the lane (helios08
  performance, kubernaut scaling, the OCI index manifest). Never
  drift-checked.
- `out/` — lane-regenerable artifacts (candidates, pools, score report),
  committed as pooling provenance and drift-checked on every lane run.
  They carry a provenance block (arm version, binary sha, host). They are
  regenerated by the collect tools; a regenerate-and-diff guard becomes part
  of the M3 CI lane, which owns this tree's hash pinning. The guard must
  exclude `provenance.host` (or pin generation to one host) so the artifact
  stays byte-comparable across the macOS dev box and the linux CI runner.
- Pool provenance `sources` lists the pooling arms (ast-grep + zvec default
  + best-per-language per the #116 amendment); model2vec candidate files are
  scored; all four arm configurations are pooled per the standard's
  every-arm rule (the pooling pair distinction was superseded there).
  Because manifest units are always pooled in, every
  pool is the full unit universe and the source list is informational — no
  arm's recall is capped by the pooling pair choice.

The `(c)` semantic lane reuses the existing adjudicated qrels in
`benchmarks/quality-lanes/fixtures/*/qrels.json` unchanged.
