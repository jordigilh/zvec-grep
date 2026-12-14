# Cross-tool evaluation report — zvec-grep vs ast-grep (issue #116)

Scope: 10 fixtures × (9 cross-tool queries + 8 semantic queries), adjudicated
qrels (blind grader + reconciliation; κ 0.788–0.966), pooled candidates,
grade≥2 threshold, binary-gain nDCG. Metrics are like-for-like and never
mixed in one cell: ast-grep is an unordered set (SetP/SetR); zvec-grep is a
ranker on hybrid queries (P@10/R@10/MRR/nDCG@10; ranked metrics are null
for rg-mode — scan order is not a relevance ranking) plus an exhaustive
set view (SetP/SetR at
limit = manifest unit count — the set view therefore reflects zvec's
inability to produce a bounded set, and SetP ≈ graded/universe is an
artifact of that mode, not a retrieval defect).

## Rollup (macro-average over fixtures)

"zvec best-of-configs" columns are the per-metric maximum across the three
model configs. *R@10 for category (a) reflects set recall at the exhaustive
limit, not a ranked cut. Ranked metrics are null for rg-mode queries
(scan order is not a relevance ranking), shown against ast-grep's single arm — see the per-config
table for each configuration's own numbers. P@10 divides by k=10 even when
an exhaustive result list is shorter than k, so single-answer queries score
below 1.0 by convention.

| Category | Queries | ast-grep SetP | ast-grep SetR | zvec best-of-configs P@10 | zvec best-of-configs R@10 | zvec best-of-configs MRR | zvec best-of-configs nDCG@10 |
|---|---|---|---|---|---|---|---|
| (a) exact-text/regex | 40 | 0.896 | 0.988 | — | 0.988* | — | — |
| (b) structural | 50 | **0.987** | 0.786 | 0.260 | 0.770 | 0.850 | 0.676 |
| (c) semantic | 80 | lane gap | lane gap | 0.263 | 0.674 | 0.708 | 0.563 |

Per-config zvec detail (macro-averages):

| Category | Config | P@10 | R@10 | MRR | nDCG@10 |
|---|---|---|---|---|---|
| (a) | all three | — | — | — | — |
| (b) | default (gte-modernbert) | 0.198 | 0.583 | 0.595 | 0.489 |
| (b) | model2vec (potion-code) | **0.260** | **0.770** | **0.850** | **0.676** |
| (b) | best-per-language (per-lang transformers) | 0.218 | 0.638 | 0.659 | 0.537 |
| (c) | default | 0.263 | 0.674 | **0.708** | **0.563** |
| (c) | model2vec | 0.246 | 0.620 | 0.589 | 0.502 |
| (c) | best-per-language (per-lang transformers) | 0.253 | **0.655** | 0.685 | 0.553 |

Category (a) zvec numbers are identical across model configs because the
exact/regex lane runs through managed ripgrep and never invokes the
embedding model.

## Sibling expansion (issue #118, PR #126) — before/after

Post-ranking sibling expansion (confident-anchor gate, symbol-type
sibling relation, both-leg promotee bars, evidence-based displacement
guard) merged at `d38bcea` was re-evaluated on this lane (old
`6952818`, new `d38bcea`, both reference-platform direct mode;
category (a) rows are byte-identical — single-answer queries
untouched, as verified independently on the multilanguage lanes):

| Category | Config | R@10 before | R@10 after | nDCG@10 before | nDCG@10 after |
|---|---|---|---|---|---|
| (b) structural | model2vec (potion) | 0.737 | **0.770** | 0.660 | **0.676** |
| (b) structural | default | 0.526 | **0.583** | 0.466 | **0.489** |
| (b) structural | best-per-language | 0.587 | **0.638** | 0.517 | **0.537** |
| (c) semantic | model2vec | 0.581 | **0.620** | 0.484 | **0.502** |
| (c) semantic | default | 0.626 | **0.674** | 0.541 | **0.563** |
| (c) semantic | best-per-language | 0.629 | **0.655** | 0.541 | **0.553** |

Per-query (model2vec, structural): 7 wins / 1 loss / 42 unchanged on
R@10; set recall unchanged on all 50. The one loss
(java-inventory-audit `state-from-context`: R@10 1.0 → 0.5) is a
graded unit displaced from the top-10 by a promoted sibling while
remaining in the result set (set recall 1.0 preserved) — the
displacement guard's bounded trade, not an unguarded regression. The
cross-tool idiom query set shows a wider win/loss spread than the
multilanguage-lane verification (9W/0L at limit 45, 3W/0L at limit 10)
because these 50 structural queries are different (idiom-shaped,
pooled-universe scoring at the exhaustive limit); the aggregate deltas
reconcile (+0.033 R@10 here vs +0.017/+0.053 there, same direction,
semantic +0.039 vs +0.044).

## Findings

1. **Exact-text/regex (a): a tie with different shapes.** Recall is
   effectively identical (both ≥ 0.98); ast-grep's whole-identifier
   matching yields higher set precision (0.90 vs 0.82 — zvec's substring
   text mode also returns units where the text appears only inside an
   accessor name); zvec rg-mode scan order was previously scored as ranking (MRR 0.95); ranked metrics are now correctly nulled for rg-mode.
2. **Structural (b): ast-grep wins precision, loses recall by design.**
   SetP 0.987 (patterns match exactly what they express) vs SetR 0.786:
   the recall gap is dominated by the declarer/container grade-2 units
   (innermost-span mapping credits the method, not the declaring type).
   zvec's structural numbers depend heavily on the embedding model: the
   code-domain Model2Vec potion beats BOTH the general-purpose default
   (MRR 0.850 vs 0.595) AND the dedicated per-language transformers from
   the #66 sweep routing (MRR 0.659) on structural natural-language
   queries — confirmed with the corrected per-language configurations
   (e5-small/jina-code/qwen3/gte-modernbert, verified in provenance).
3. **Semantic (c): zvec-only.** ast-grep cannot express natural-language
   queries (query-level lane gap on all 80). The default model leads
   MRR/nDCG (0.708/0.543) with the corrected per-language transformers
   close behind (0.685/0.541) — the model choice is a genuine per-lane
   trade, and the #66 per-language routing helps recall-led uses while
   the default helps ranking-led uses.
4. **zvec set-view SetP is mostly an artifact, with a real recall caveat.**
   At the exhaustive limit most hybrid queries return (nearly) the full
   unit universe, so SetP ≈ graded/universe (~0.10). The meaningful zvec
   set numbers are R@10 (top-10 recall) and SetR. Caveat: the default
   config shows a real set-recall deficit on some structural queries
   (cat-b SetR 0.977 macro; as low as 0.817 on typescript-inventory,
   where hybrid queries returned 28 of 43 units and missed graded units)
   — unmatched-hit normalization losses, not an artifact. Only
   model2vec reaches cat-b SetR 1.0 macro; best-per-language and the
   rebuilt default both reach 0.977 and share the default's dropped-unit losses on the typescript
   fixtures — see finding 5.
5. **Dropped-units normalization loss is config-dependent.** The
   gte-modernbert default returned fewer resolvable units on several
   fixtures (cat-b SetR 0.977); model2vec reaches 1.0 macro, while
   best-per-language (0.977) drops the same units as the default on the
   typescript fixtures — see #123.
6. **Lane gaps (recorded, not scored):** ast-grep — 80 semantic queries
   (cannot express), MRR/nDCG@10 (unordered set); zvec — ranked metrics unavailable for rg-mode queries (scan order, not relevance).

## Verdict

The tools do not compete head-to-head on most of this corpus: ast-grep is
the precision instrument for expressible structural and identifier
queries; zvec-grep is the only option for semantic queries and provides
ranking on hybrid queries. Where they do compete — exact text and identifier
lookup — recall is equivalent and the difference is precision shape
(exact-identifier matching vs substring text). zvec-grep's structural and
semantic quality is model-dependent enough that any zvec-grep quality
claim must name its model configuration.

## Performance (M4, secondary — never overrides quality)

Measured on helios08 (linux/amd64, zg @ 321b86b6… built from the 0ed2da9
rust/ pin via the PyPI onnxruntime 1.28.0 wheel route), 10 fixtures x 3
model configs. Every query runs as a fresh direct-mode process, so cold
and warm latencies both include model load and differ little; the
meaningful comparison is across model configs.

| Config | Index build (avg) | Hybrid query (avg) | Peak RSS (max) |
|---|---|---|---|
| model2vec (potion-code) | **1.7s** | **1.05s** | **376MB** |
| default (gte-modernbert) | 15.8s | 1.88s | 752MB |
| best-per-language | 19.8s | 2.08s | 2,298MB |

Per-language detail under best-per-language: jina (rust) ~10-12s / 1.7s /
~600MB; e5 (python) ~7-9s / 2.6-2.8s / ~1,020MB; qwen3 (java) **54-57s
index / 2.2s / ~2,290MB**; gte (go/ts) matches the default config.

The quality/quality-cost trade is stark: the Model2Vec potion
configuration is ~9x faster to index, ~1.8x faster per query, and ~2-6x
lighter than the transformer configs — and on the structural lane it was
also the quality leader (MRR 0.850). The transformer configs win only
the semantic lane, where the default leads MRR/nDCG. qwen3's 55s index
build and 2.3GB RSS for the Java fixtures is the heaviest arm in the
evaluation.

## Scaling with corpus size (kubernaut, perf-only — quality discarded)

The fixtures (8–10 files) cannot discriminate corpus-size scaling, so the
same measurements ran against a real mid-size repository (kubernaut:
6,036 files, 3,524 Go, 139MB source) on helios08, results discarded.

| Measurement | 10-file fixtures | kubernaut (6k files) |
|---|---|---|
| ast-grep per query | 12–20ms | **1.15s median** (3 reps of one representative query: 1.13/1.15/1.21s; per-query spread across the 9 expressions: 0.78–2.03s) |
| zvec direct-mode query | 1.0–1.1s | 1.19–1.24s (model reload dominates) |
| zvec server-mode query | — | **0.45–0.56s** after 1.97s first query |
| zvec index build (potion) | 1.7s | **106.6s**, 1.35GB RSS, 5,851 files |
| zvec freshness scan | — | 1.62s (all 6k files verified, no change) |

Findings:

- **Between the two measured corpus sizes** (8–10 files per fixture vs
  6,036 files — roughly 600–750x the files), ast-grep per-query time grew
  from 12–20ms to a 1.15s median (0.78–2.03s spread across the nine
  expressions), roughly 60–95x on the median basis. Only two corpus sizes
  were measured; no scaling law is claimed beyond them. The measured
  scans were warm-cache and repeated; warm-cache timing does not by
  itself separate parse CPU from IO cost, so no attribution between the
  two is claimed.
- **zvec's per-query cost was stable across the two measured corpus
  sizes** (1.0–1.1s vs 1.19–1.24s direct mode), but direct mode is
  dominated by per-process model reload (~1.0–1.2s across both measured
  sizes).
  Server mode — the intended session shape — loads the model once and
  settles at ~0.45s per hybrid query, roughly 2.05–2.6x faster than
  ast-grep at this scale while searching by meaning rather than pattern.
- **The crossover is real and quantifiable**: at 6k files, zvec's 106s
  index build amortizes against ast-grep's 1.15s measured scans after
  roughly 90 one-off ast-grep queries — or immediately for any session
  of mixed semantic and structural questions, where ast-grep cannot
  answer the semantic half at all. Below that query count, or for
  one-shot/CI usage on cold caches, ast-grep's zero setup wins outright.
- Transformer index builds at scale were not re-measured here (hours);
  prior measurements put e5 at 29min/1,301 files — embedding cost, not
  corpus IO, dominates transformer indexing.



- Arms: ast-grep 0.51.3 (official 0.51.3 release binary, per-platform
  shas in every arm file), zvec-grep built from origin/main at rebase (6952818, sha dd3bfdad…);
  artifacts regenerated post-rebase — default-config rollups shifted
  within the engine's accepted 2e-3 cross-build drift (nDCG deltas
  0.0016/0.0022; category a and the model2vec/best-per-language configs
  byte-identical), models gte-modernbert-base / potion-code-16m-v2
  / per-language transformers, all device=cpu. Quality numbers were
  collected on macOS/arm64 with the reference binary sha; M4 performance
  on helios08 (linux/amd64) with zg @ 321b86b6… built from the same
  source pin via the PyPI onnxruntime wheel route. The macOS-collected
  quality artifacts are CI-referenceable because the ubuntu lane
  regenerates and drift-checks them byte-identically. best-per-language uses the engine's language_profile.rs
  routing: gte-modernbert (go/ts), multilingual-e5-small (python),
  jina-embeddings-v2-base-code (rust), qwen3-embedding-0.6b (java).
- Qrels: adjudicated (blind grader, κ 0.788–0.966, all disagreements
  reconciled with recorded rules; see each truth's adjudication block).
- Pools: full-universe (arms ∪ manifest units); candidate_pool_complete
  true on all 90 cross-tool queries.
- Normalization counts: every per-query arm row in out/score-report.json
  carries match_count and unmatched_count (raw_match_count where the arm
  records pre-dedup hits), for ast-grep and zvec alike, so normalization
  losses are distinguishable from retrieval misses in the published
  artifact.
