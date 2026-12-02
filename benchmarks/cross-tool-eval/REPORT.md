# Cross-tool evaluation report — zvec-grep vs ast-grep (issue #116, M3 draft)

Scope: 10 fixtures × (9 cross-tool queries + 8 semantic queries), adjudicated
qrels (blind grader + reconciliation; κ 0.788–0.966), pooled candidates,
grade≥2 threshold, binary-gain nDCG. Metrics are like-for-like and never
mixed in one cell: ast-grep is an unordered set (SetP/SetR); zvec-grep is a
ranker (P@10/R@10/MRR/nDCG@10) plus an exhaustive set view (SetP/SetR at
limit = manifest unit count — the set view therefore reflects zvec's
inability to produce a bounded set, and SetP ≈ graded/universe is an
artifact of that mode, not a retrieval defect).

## Rollup (macro-average over fixtures)

| Category | Queries | ast-grep SetP | ast-grep SetR | zvec best P@10 | zvec best R@10 | zvec best MRR | zvec best nDCG@10 |
|---|---|---|---|---|---|---|---|
| (a) exact-text/regex | 40 | 0.896 | 0.988 | 0.195 | 0.988 | 0.950 | 0.961 |
| (b) structural | 50 | **0.987** | 0.786 | 0.246 | 0.737 | 0.850 | 0.660 |
| (c) semantic | 80 | lane gap | lane gap | 0.255 | 0.663 | 0.708 | 0.543 |

Per-config zvec detail (macro-averages):

| Category | Config | P@10 | R@10 | MRR | nDCG@10 |
|---|---|---|---|---|---|
| (a) | all three | 0.195 | 0.988 | 0.950 | 0.961 |
| (b) | default (gte-modernbert) | 0.180 | 0.526 | 0.589 | 0.464 |
| (b) | model2vec (potion-code) | **0.246** | **0.737** | **0.850** | **0.660** |
| (b) | best-per-language (minilm) | 0.230 | 0.651 | 0.660 | 0.545 |
| (c) | default | 0.245 | 0.629 | **0.708** | **0.543** |
| (c) | model2vec | 0.231 | 0.581 | 0.589 | 0.485 |
| (c) | best-per-language | **0.255** | **0.663** | 0.585 | 0.515 |

Category (a) zvec numbers are identical across model configs because the
exact/regex lane runs through managed ripgrep and never invokes the
embedding model.

## Findings

1. **Exact-text/regex (a): a tie with different shapes.** Recall is
   effectively identical (both ≥ 0.98); ast-grep's whole-identifier
   matching yields higher set precision (0.90 vs 0.82 — zvec's substring
   text mode also returns units where the text appears only inside an
   accessor name); zvec's ranking is near-perfect (MRR 0.95).
2. **Structural (b): ast-grep wins precision, loses recall by design.**
   SetP 0.987 (patterns match exactly what they express) vs SetR 0.786:
   the recall gap is dominated by the declarer/container grade-2 units
   (innermost-span mapping credits the method, not the declaring type).
   zvec's structural numbers depend heavily on the embedding model: the
   code-domain Model2Vec potion beats the general-purpose default
   (MRR 0.850 vs 0.589) on structural natural-language queries.
3. **Semantic (c): zvec-only.** ast-grep cannot express natural-language
   queries (query-level lane gap on all 80). best-per-language (MiniLM)
   leads P@10/R@10; the default model leads MRR/nDCG — the model choice
   is a genuine per-lane trade, confirming the issue #66 sweep.
4. **zvec set-view SetP is not a retrieval defect.** At the exhaustive
   limit every hybrid query returns the full unit universe, so SetP ≈
   graded/universe (~0.10). The meaningful zvec set numbers are R@10
   (top-10 recall) and SetR.
5. **Lane gaps (recorded, not scored):** ast-grep — 80 semantic queries
   (cannot express), MRR/nDCG@10 (unordered set); zvec — none.

## Verdict (draft, pre-review)

The tools do not compete head-to-head on most of this corpus: ast-grep is
the precision instrument for expressible structural and identifier
queries; zvec-grep is the only option for semantic queries and provides
ranking everywhere. Where they do compete — exact text and identifier
lookup — recall is equivalent and the difference is precision shape
(exact-identifier matching vs substring text). zvec-grep's structural and
semantic quality is model-dependent enough that any zvec-grep quality
claim must name its model configuration.

## Provenance

- Arms: ast-grep 0.51.3 (sha-pinned per arm file; release-binary swap
  tracked for M3 CI), zvec-grep @ 493f0fd (rust/ identical to origin/main
  0ed2da9), models gte-modernbert-base / potion-code-16m-v2 /
  all-minilm-l6-v2, all device=cpu, macOS/arm64 (M4 re-measures on
  helios08).
- Qrels: adjudicated (blind grader, κ 0.788–0.966, all disagreements
  reconciled with recorded rules; see each truth's adjudication block).
- Pools: full-universe (arms ∪ manifest units); candidate_pool_complete
  true on all 90 cross-tool queries.
