# Cross-tool evaluation workspace (issue #116, M1)

Working area for the zvec-grep vs ast-grep evaluation defined in
[jordigilh/zvec-grep#116](https://github.com/jordigilh/zvec-grep/issues/116),
executed against the
[cross-tool evaluation standard](../quality-lanes/CROSS_TOOL_EVALUATION.md).

Files here are **not** hash-pinned yet: per the standard, the fixture tree is
pinned once, in the change that lands the CI lane (M3), after qrels are final
(M2). This directory therefore lives outside `benchmarks/quality-lanes/` so the
existing lanes keep passing while evaluation artifacts are drafted.

Layout:

- `fixtures/<fixture>/truth-cross-tool-v1.json` — new query suites
  (categories `(a)` exact-text/regex and `(b)` structural pattern) with
  draft source-authored judgments. `judgment_status: "draft"` until M2
  adjudication; qrels are produced from these after pooling + blind audit.
- `arms/` — per-arm idiom expressions, one file per fixture per arm.
  Arm files record, per query id, whether the query is expressible in that
  arm (`expressible: false` entries are lane gaps, per the standard).
- `tools/` — the ast-grep→unit-ID normalizer and pooled candidate collection.

The `(c)` semantic lane reuses the existing adjudicated qrels in
`benchmarks/quality-lanes/fixtures/*/qrels.json` unchanged.
