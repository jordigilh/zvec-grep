# Quality lanes

Retrieval-quality and graph-quality regression gates for the fork. Implements
[jordigilh/zvec-grep#49](https://github.com/jordigilh/zvec-grep/issues/49).

For evaluating zvec-grep against another tool (ast-grep, rgctl, CocoIndex, …),
follow the [cross-tool evaluation standard](./CROSS_TOOL_EVALUATION.md).

Four lanes run on every PR whose diff touches their trigger paths (see
[`.github/workflows/quality-lanes.yml`](../../.github/workflows/quality-lanes.yml)):

| Lane | Gates | Trigger paths (in addition to `benchmarks/quality-lanes/**`) |
|---|---|---|
| `retrieval-quality` | hybrid semantic-search retrieval metrics vs adjudicated qrels (Go; nDCG within cross-platform tolerance) | `rust/crates/zg-engine/**`, `src/engine/**`, `src/index.ts`, `src/index-progress.ts`, `rust/Cargo.lock`, `rust/rust-toolchain.toml` |
| `retrieval-quality-multilanguage` | same metrics for Go, Python, Rust and TypeScript, equal-or-better per language and metric vs `baselines-multilanguage.json` | same as `retrieval-quality` |
| `cross-tool-eval` | zvec-grep vs ast-grep evaluation (issue #116): rebuild + frozen-index passes, drift-checked, report-only | the zg build closure, `benchmarks/cross-tool-eval/**` |
| `graph-quality` | native codegraph call-edge quality vs compiler truth | `rust/crates/zg-codegraph/**`, `rust/crates/zg-graph-projection/**`, `rust/Cargo.lock`, `rust/rust-toolchain.toml` |

Beyond PR gating, the workflow also runs on **pushes to `main`** — this
mechanizes the standing belt-and-suspenders rule of byte-identically
confirming the final merged state, not just the proposed diff — and on
**`workflow_dispatch`**, a manual lever for maintainers to re-verify any
checkout on demand. Both are deliberate deviations from the original plan's
"PR-triggered only" scope, kept because they cannot weaken the gate.

## Fixtures

| Fixture | Role | Retrieval truth | Graph truth |
|---|---|---|---|
| `fixtures/go-workflow-discovery-v1` | tuning | qrels.json (adjudicated) | `graph-truth.json` — 18 RTA edges |
| `fixtures/go-inventory-audit-v1` | holdout | qrels.json (adjudicated) | `graph-truth.json` — 17 RTA edges |
| `fixtures/python-workflow-discovery-v1` | multi-language (no regression) | qrels.json (adjudicated) | — |
| `fixtures/rust-workflow-discovery-v1` | multi-language (no regression) | qrels.json (adjudicated) | — |
| `fixtures/typescript-workflow-discovery-v1` | multi-language (no regression) | qrels.json (adjudicated) | — |
| `fixtures/java-workflow-discovery-v1` | multi-language (no regression) | qrels.json (adjudicated) | — |

## Multi-language lane (no regression)

`run_qeval_multilanguage.py` is the four-language variant of `run_qeval.py`.
It reads the non-compact `--preview full` output and maps each hit from its
`symbol: <kind> <name> [scope: <Scope>]` line to the manifest unit ID
(`<path>::<name>` or `<path>::<Scope>.<name>`), falling back to manifest source
spans for hits that carry no resolvable symbol (class fields, module
declarations, file-level chunks). Unmatched hits are counted and reported,
never silently dropped. One warmup index build and two frozen-index repeats per
fixture; a ranking that differs between repeats aborts the run.

`baselines-multilanguage.json` pins one floor per language and metric.
`check_baselines_multilanguage.py` enforces **equal or better** for every
metric: a regression fails, an improvement passes and is printed (re-pin it in
a reviewed change so the floor cannot silently rot). There is no cross-language
average and no quality tolerance. nDCG is compared within `2e-3` for
cross-platform inference drift (Ubuntu CI measured an identical ranked set
9.5e-4 apart from macOS); MRR, recall and precision are compared exactly, and
their pins are stored to 12 decimal places, which is the only reason the
`1e-12` representation epsilon exists. The pinned values were measured on
macOS/arm64 and reproduced on the `ubuntu-24.04` CI runner before the label
corrections below, so the floor is not host-specific.

The Rust and TypeScript truth/qrels were corrected in Engram commit
`9032f43` (direct membership-rejection path graded consistently with
`interactive-selection-guard`; unsupported parameter-validation positives
demoted; marker-synthesis rationales aligned with the source) and re-vendored
here. Source files and snapshot digests are unchanged.

The Python lane carried the same defects and was corrected in `7752ae9`.
The Java lane was adjudicated in Engram `ca6231c` after a blind audit (labels
withheld; 88.4% threshold agreement), with six boundary corrections applied.
Its measured floor is materially lower than the other four lanes (nDCG@10
0.325 vs 0.46-0.62). That is the current Java retrieval result, not a fixture
defect: class-level Javadoc makes container units strong lexical matches, and
the floor is intentionally kept rather than tuning labels to raise it. Treat
the Java floor as its own regression baseline and never as a cross-language
comparison.

Each gated Go fixture directory holds the frozen Go source, `manifest.json`
(stable unit IDs), `qrels.json` (adjudicated retrieval judgments),
`truth.json` (the retrieval query suite read by `run_qeval.py`), and
`graph-truth.json` (the compiler truth read by `adjudicate_graph.py` —
schema `go-graph-truth-v1`, produced by `tools/go-graph-truth`). The two
truth files are deliberately distinct, non-colliding names: they are
different files with different hashes (e.g. holdout query suite
`360bb826…` vs compiler truth `f32935fa…`), and the Go lanes copy only
`*.go` source files into their work roots, so neither lane can clobber the
other's input. The multi-language runner copies the sources selected by each
fixture's own `manifest.source` include/exclude list.
`baselines.json` pins the sha256 of **every file in this tree** — fixture
sources, query suites, compiler truth, all scripts, READMEs, and the
regeneration tool — except `baselines.json` itself (it holds the pins).
`check_fixture_hashes.py` fails the lane if any pinned file changes, and
also if a file appears without a pin; re-pinning happens only through
`check_fixture_hashes.py --regenerate` as part of a reviewed change.

`tools/go-graph-truth` is the Go tool (go/packages + SSA + RTA) that
regenerates the compiler truth. It is committed for regeneration only — the
truth JSON is committed, so **the graph lane needs no Go toolchain at CI
time**; it only adjudicates the produced codegraph against static truth.

## The contract: pinned values, no retries

`baselines.json` is the machine-checked acceptance reference. The lanes use
**no retries** — determinism is the contract, a flake is a finding. Graph
measurements and every retrieval metric except nDCG compare with **exact
equality**; nDCG allows `2e-3` for cross-platform inference drift. Any other
deviation fails the lane:

- **Retrieval lane** (`run_qeval.py`): copies a fixture's sources into a
  fresh work root, builds the index once (`--refresh wait` warmup), runs the
  measured pass with `--refresh off`, normalizes compact CLI output to
  manifest unit IDs, and scores nDCG/MRR/Recall/Precision@10 against qrels
  via the vendored `evaluate_semantic_search.py`. The upstream runner has no
  in-runner repetition concept, so CI runs **two independent runner
  invocations per fixture** (separate work roots and outputs), checks BOTH
  against `baselines.json`, and byte-compares the two `normalized-runs.json`
  artifacts — 2 fixtures × 2 reps × (1 warmup + 8 queries) = 36 zg
  invocations. The model cache is warmed by the rust CLI itself (the warmup
  query passes `--model-cache`), not by any npm/node path.
- **Graph lane** (`adjudicate_graph.py`): runs `zg --graph` on a fresh copy
  of the fixture, normalizes the `calls` edges to (fixture-relative file,
  symbol) endpoints, and adjudicates every edge against the committed
  compiler truth (endpoint identity = file + manifest symbol; bare names
  resolved per-file by exact match, else a unique `Receiver.name` suffix).
  Verdict counts, direction flips, recall, the missed-pair list, and the
  **full verdict sets** must all match the baseline exactly: the comparator
  pins the exact confirmed-pair set, the exact refuted-pair set, and the
  exact pending-external list (source + unresolved target name), so a change
  in the composition of any verdict class fails even when aggregate counts
  are unchanged.

**Improvements fail the lane too.** A better number is still a behavior
change that was not reviewed against the qrels/truth. Improvements and
acknowledged regressions are re-baselined by a reviewed PR that edits
`baselines.json` (and, if fixtures change, their sha256 references) in the
same commit as the causing change.

## Build identity (issue #127)

Both retrieval gates assert, **before any metric is compared**, that the run's
`binary_sha256` is one of the pinned `provenance.binary_identities` in the
baselines file. A mismatch fails with `BUILD IDENTITY MISMATCH` and exit code
3 — distinct from a metric regression (exit 1) — and the metric comparison is
skipped, so the 2e-3 nDCG cross-platform tolerance can never absorb an
artifact swap. The same-commit rebuild drift that motivated this (issue #75:
Java nDCG 0.5348 → 0.4663 with no retrieval code change) is an order of
magnitude larger than that tolerance.

The gates fail closed: a baselines file without `binary_identities`, or a
results payload without a recorded `binary_sha256` (a runner older than this
gate), is an identity failure. A pin entry may also pin `model`,
`model_backend` (the ORT provider/version the engine recorded, e.g.
`onnx-cpu/ort-1.22.0`), `model_dtype` or `device`; each is enforced only when
pinned, so a pin names exactly the artifact closure it asserts. On the Go
lane the recorded `model` is `"auto"` unless `--model` was passed; CI passes
`--model auto` to the multilanguage runner explicitly. Note the runner's
default when `--model` is omitted is `local/gte-modernbert-base`, which
records that concrete model and would fail a `model: "auto"` pin — manual
runs against such a pin must pass `--model auto` themselves. (The historical
`normalized-runs.json` / `raw-runs.json` payloads keep their old
`requested_device` key; only the metrics-payload provenance uses `device`.)
A fixture entry may pin `resolved_model` to catch a lane that silently
resolved a different embedding model than the one the floors measured.

### Build fingerprint: the full artifact closure (issue #127 item 3)

The runners record the complete closure a pin can name, in the metrics
payload's `provenance`:

- `binary_sha256` — the zg binary;
- `model_backend` / `model_dtype` — the embedding runtime identity the
  engine wrote into the index manifest (e.g. `onnx-cpu/ort-1.28.0`, which
  embeds the ONNX Runtime version reported through the `zg-ort-version`
  FFI path, or `llama-cpp-cpu`). These are read from `embeddings[0]` in the
  manifest, where the engine serializes them; an earlier version of the
  reader looked inside the `model` sub-dict and always recorded `None`;
- `model_artifacts_sha256` and `model_artifacts` — the model **files**: a
  digest over every non-hidden file of the run's model artifacts, computed
  from the runner's `--model-cache` (`model_cache_identity`).

`model_backend`, `model_dtype` and `model_artifacts_sha256` are **per-fixture
pins**: they live in each fixture's baselines entry (beside `resolved_model`)
and never in the shared `binary_identities` list, because one binary serves
fixtures whose backends differ (`onnx-cpu` vs `llama-cpp-cpu`), whose dtypes
differ (`q4` vs `q8`), and whose model files differ. A re-pin must therefore
never copy these keys into a shared identity entry.

The model-artifacts matcher identifies the run's model by the bare name
split from `resolved_model`, matched case-insensitively as a substring of a
cache directory's basename (at any depth — transformers models sit at
`<owner>/<repo>/<revision>`) or of a flat cache-root file (the llama_cpp
layout, `hf_Qwen_Qwen3-Embedding-0.6B-Q8_0.gguf`). Exactly one candidate
yields the digest; zero or multiple candidates (a dev cache holding both
MiniLM repos, or HuggingFace plus ModelScope fallback directories for one
model) leave the key absent and record `model_artifacts_candidates` instead,
so the miss is visible. Coverage is honest: transformers, mlx, model2vec and
llama_cpp caches match; **bekko does not** (`bekko-256-int8` is not a
substring of its `hotchpotch/bekko-static-embedding-v1` cache path) and no
CI lane resolves it. A pinned `model_artifacts_sha256` whose recorded value
is absent fails the pin — absence is a mismatch, not a pass.

**Re-baselining a new artifact.** Cargo release builds are not byte-reproducible
across environments, so any new binary — including a rebuilt one at the same
commit — requires a reviewed change that adds its measured `binary_sha256` to
`binary_identities` and re-measures any drifted floor. Run the lane, take the
`binary_sha256` (and `resolved_model`) from the uploaded metrics artifact or
the runner's summary line, and record them in the baselines file next to the
re-measured numbers. The per-fixture closure keys (`model_backend`,
`model_dtype`, `model_artifacts_sha256`) are re-pinned into each fixture's
entry from the same artifacts — **never** into a shared `binary_identities`
entry, where they would reject every fixture whose model differs from the
one the entry pinned.

### Historical floor sources

`baselines.json`'s Go floors were measured at the PR #67 reviewed head on
macOS (binary `eca0565e…`, full hash never recorded — see
`provenance.historical_floor_source`); the pinned identity is instead the
ubuntu-24.04 CI binary from the build-identity change's own pipeline run,
which reproduced the go-workflow floors exactly.
`baselines-multilanguage.json`'s floors were measured by the native macOS
release binary of the #75 re-pin (`57568fb9…`, commit `5eb89ade`);
`provenance_checks.ubuntu_24_04_multilanguage` is a **historical** record of
the pre-re-pin PR #67 ubuntu run (binary `07d02ece…`) and no longer
corroborates the current pins.

## Rebuild parity (issue #127 item 2)

The experiment that quantifies same-commit rebuild drift: build the same
checkout with **two ONNX Runtime linkage modes** and compare the ranked
sets. The `ort` crate stays pinned to `download-binaries` — `load-dynamic` /
`ORT_DYLIB_PATH` is **not** adopted. The second linkage comes from ort-sys's
system-library path: building with `ORT_LIB_PATH` (a directory containing
`libonnxruntime`) and `ORT_PREFER_DYNAMIC_LINK=1` makes the same pinned
crate link `-lonnxruntime` dynamically instead of the downloaded static
archive. The dynamic library comes from the `onnxruntime==1.28.0` PyPI wheel
— the same version number as the pyke static dist, from a different
distribution channel.

CI runs this on every retrieval-relevant change (the `rebuild parity
(static vs dynamic ORT)` job in `.github/workflows/quality-lanes.yml`):
it builds both modes, verifies with `verify_ort_linkage.py` that exactly one
build dynamically links onnxruntime (so the job can never report a
two-linkage comparison that measured one mode twice), checks both runs
record the same ORT version (a version confound would conflate version
drift with linkage drift), then compares the ranked sets of the
`go-workflow-discovery-v1` lane with `compare_ranked_sets.py` and fails on
any reorder.

`compare_ranked_sets.py` exits 0 when every query ranks identically and 1
when any query reorders (naming the swapped units and top-1 flips), so the
parity number is bounded and machine-checkable. A manual toolchain-
environment comparison (two builds that both link the crate-static ORT) is
still possible and useful; it is a toolchain comparison, not a linkage
comparison:

```bash
# Build A: default cargo build (ort crate download-binaries, static ORT)
cargo build --manifest-path rust/Cargo.toml --release --locked -p zg
cp rust/target/release/zg /tmp/zg-a

# Build B: the native/CLT macOS build per rust/NATIVE_MACOS.md (a different
# toolchain environment; copy to /tmp/zg-b)

LANES=benchmarks/quality-lanes
TMP=$(mktemp -d)
for build in a b; do
  python3 $LANES/run_qeval_multilanguage.py \
    --fixture $LANES/fixtures/java-workflow-discovery-v1 \
    --binary /tmp/zg-$build \
    --work-root "$TMP/work-$build" --output "$TMP/out-$build" \
    --model auto
done
python3 $LANES/compare_ranked_sets.py "$TMP/out-a/metrics.json" "$TMP/out-b/metrics.json"
```

A manual two-linkage run mirrors the CI job:

```bash
# Build A (crate-static ORT)
cargo build --manifest-path rust/Cargo.toml --release --locked -p zg

# Build B (dynamic ORT): stage the wheel's library under the plain name
python3 -m venv /tmp/ortvenv && /tmp/ortvenv/bin/pip install onnxruntime==1.28.0
mkdir /tmp/ortlib
CAPI=$(/tmp/ortvenv/bin/python -c \
  'import onnxruntime, pathlib; print(pathlib.Path(onnxruntime.__file__).parent / "capi")')
# Linux: the wheel ships libonnxruntime.so.1.28.0
ln -sf "$CAPI"/libonnxruntime.so.* /tmp/ortlib/libonnxruntime.so
ln -sf "$CAPI"/libonnxruntime.so.* /tmp/ortlib/libonnxruntime.so.1
# macOS: the wheel ships libonnxruntime.1.28.0.dylib — stage instead
#   ln -sf "$CAPI"/libonnxruntime.1.28.0.dylib /tmp/ortlib/libonnxruntime.dylib
#   ln -sf "$CAPI"/libonnxruntime.1.28.0.dylib /tmp/ortlib/libonnxruntime.1.dylib
ORT_LIB_PATH=/tmp/ortlib ORT_PREFER_DYNAMIC_LINK=1 \
  CARGO_TARGET_DIR=target-parity-dynamic \
  cargo build --manifest-path rust/Cargo.toml --release --locked -p zg

python3 $LANES/verify_ort_linkage.py rust/target/release/zg \
  target-parity-dynamic/release/zg
# then run one lane with each binary (unique work-root basenames; the
# dynamic run needs the library directory on its loader path, e.g.
# LD_LIBRARY_PATH=/tmp/ortlib on Linux) and compare the ranked sets.
```

On macOS the wheel's dylib has the versioned install name
(`libonnxruntime.1.28.0.dylib`); the staging directory needs a
`libonnxruntime.dylib` symlink for `-lonnxruntime` at build time and a
`libonnxruntime.1.dylib` symlink resolvable at run time (the binary's
rpath includes `@executable_path`). On Linux, stage `libonnxruntime.so`
and `libonnxruntime.so.1` and export `LD_LIBRARY_PATH` for the dynamic
run — no rpath is emitted.

## Running locally

Use **CPython 3.12**, the version CI uses. Earlier versions can sum
floating-point scores differently (the `sum()` of floats changed in 3.12)
and fail the exact baseline check. Run every command from the repository
root:

```bash
cargo build --manifest-path rust/Cargo.toml --release --locked -p zg
LANES=benchmarks/quality-lanes
ZG=rust/target/release/zg

# fixture integrity
python3 $LANES/check_fixture_hashes.py

# fresh temp parent per invocation, so reruns cannot reuse stale metrics
TMP=$(mktemp -d)

# retrieval lane (needs the local potion model cache)
python3 $LANES/run_qeval.py --fixture $LANES/fixtures/go-workflow-discovery-v1 \
    --binary $ZG --work-root "$TMP/tuning-work" --output "$TMP/tuning-out" \
  && python3 $LANES/check_baselines.py --baselines $LANES/baselines.json \
    --lane retrieval --fixture go-workflow-discovery-v1 \
    --results "$TMP/tuning-out/metrics-k10.json"

# graph lane (no model needed; requires the Python `zstandard` package
# or the `zstd` executable to decompress the codegraph artifact)
python3 $LANES/adjudicate_graph.py --fixture $LANES/fixtures/go-workflow-discovery-v1 \
    --binary $ZG --work-root "$TMP/graph-work" --output "$TMP/graph-out.json" \
  && python3 $LANES/check_baselines.py --baselines $LANES/baselines.json \
    --lane graph --fixture go-workflow-discovery-v1 --results "$TMP/graph-out.json"
```

Run each checker only after its producer succeeds (`&&` above). Repeat
with `go-inventory-audit-v1` for the holdout, using a fresh `TMP` parent. `run_qeval.py` reads the
model cache from `--model-cache` or `ZVEC_GREP_MODEL_CACHE` (default
`~/.engram/zvec-grep/model`); CI caches the `local/potion-code-16m-v2`
download like the existing local-model smoke jobs.

## Provenance and scope

### Vendor deltas (run_qeval.py vs upstream-sync-t1)

The runner is vendored from the engram upstream-sync Tier-1 runner with these
documented deltas (everything else — warmup semantics, zg invocation flags,
normalization, scoring — is unchanged):

1. `sys.path` points at this directory (repo-relative) instead of hardcoding
   the engram checkout; imports come from the vendored
   `evaluate_semantic_search.py` / `replay_normalization.py`.
2. Added `--model-cache` (default: `ZVEC_GREP_MODEL_CACHE`, else
   `~/.engram/zvec-grep/model`) so CI can point at the cached potion model —
   the upstream hardcodes the home-directory constant.
3. Dropped the unused `--label` argument and the stale `--warmup` docstring
   mention (argparse never defined it upstream).

### Holdout fixture lock and baseline reconciliation

`go-inventory-audit-v1` was **user-locked on 2026-11-16** after adversarial
review (fixes applied and re-verified); its qrels/manifest/compiler-truth
hashes are pinned in `baselines.json`. The vendored `REPORT.md` originally
carried a stale "DRAFT (not locked)" title, corrected in the vendored copy.

The holdout REPORT.md records an **older** baseline
(`0.5946 / 0.7875 / 0.725 / 0.275`) measured on engine `214ba02` with a
different harness driver (`run-lane.mjs`) before the promotion/fusion retune.
The lanes pin the **Step 0** post-retune numbers
(`0.6308114991329224 / 0.78125 / 0.7833333333333333 / 0.3`), measured with
this vendored `run_qeval.py` harness on locked fixtures — that is the lane
reference; the REPORT figure is historical context only.

### Other vendored pieces

- `evaluate_semantic_search.py` and the normalization subset in
  `replay_normalization.py` are vendored from
  `jordigilh/engram` (`scripts/evaluate_semantic_search.py`,
  `scripts/replay_synthetic_semantic_search.py`, 2026-11-18) so this fork is
  self-contained and deliberately diverged. Re-vendor by reviewed copy.
- These lanes are the **PR gate** with exact pinned baselines. They are
  distinct from `.github/workflows/retrieval-only.yml`, the existing
  maintainer-gated manual benchmark harness (workflow_dispatch, candidate
  refs, SWE-QA/BEIR/Quarry suites) — do not conflate the two.
- The graph lane covers the **native** zg codegraph (`zg --graph`).
  Projection-reader adjudication stays manual: it requires an
  upstream-built store and is documented in the projection-reader spike
  evidence (see the PR that added these lanes).
- The holdout fixture was rescued from a temp directory after an
  environment reboot and hash-verified on commit; its original build report
  is `fixtures/go-inventory-audit-v1/REPORT.md`.
