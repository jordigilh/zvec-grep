# Blind adjudication evidence (M2)

Three combined files, keyed by fixture id:

- `grades.json` — the raw output of the 10 independent blind graders
  (source-only, labels withheld). The only record of what was judged.
- `reports.json` — draft-vs-blind agreement statistics (threshold
  agreement, exact agreement, quadratic weighted kappa, disagreement
  lists) computed by `tools/adjudicate.py`. The drafts were overwritten
  by the final truths, so these are the only surviving record of the
  pre-adjudication state.
- `reconciliations.json` — every adjudication decision (draft / blind /
  final + rationale), plus residual-disclosure blocks for sub-threshold
  adjustments beyond the itemized lists.

Re-deriving the chain: `tools/make_blind_package.py` regenerates the
label-free grading packages from the quality-lanes truths + manifests;
`tools/adjudicate.py --truth <truth> --blind blind/grades.json` recomputes
the agreement stats. The grading packages themselves are not committed
(regenerable, and their integrity function is served by the pinned
grades/reports/reconciliations above).

Authority: the final qrels are the `fixtures/*/truth-cross-tool-v1.json`
files; these three files are the evidence that they were arrived at
blindly and reconciled honestly.
