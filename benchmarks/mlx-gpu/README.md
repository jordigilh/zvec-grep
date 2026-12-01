# MLX GPU backend preflight (issue #74)

Bounded spike for jordigilh/zvec-grep#74: measure the Apple-GPU ceiling for
the transformer embedding models before committing to a Rust backend, and
resolve the preflight questions (crate maturity, weight sources, local
buildability). This directory holds the measurement harness and the findings;
it does **not** run the #80 context-cap experiment.

## MiniLM BERT port (issue #103)

`minilm_mlx_spike.py` ports the same measurement to the standard BERT
architecture (`all-MiniLM-L6-v2`, 384 dims, 6 layers, 256-token cap) ahead of
the second MLX catalog entry. Measured 2026-11-30 on the same 12-core Apple
Silicon host, same corpus (`rust/crates/zg-engine/src`, 175 files truncated
to 6000 chars, 41,415 real tokens, longest-first batches of 4, padded 256):

| Engine | Wall | Throughput |
|---|---|---|
| MLX GPU fp16, `mx.compile` | 1.0 s | 40,335 tok/s |
| ORT CPU q4 (12 intra-op threads), production artifact | 74.4 s | 557 tok/s |

- **Engine-vs-engine speedup: ~72x same-run pair.** The honest ratio is
  engine-level (identical batches, identical tokenizer); the ORT q4 row is
  the production CPU artifact for the ONNX MiniLM entry. Even against the
  jina-slice's most conservative ORT measurement (1,780 tok/s) the ratio
  stays above 20x — the #74 ≥3x rule clears by an order of magnitude.
- **Numerics: cosine 0.9999990–0.9999993 vs the fp32 ONNX reference** from
  the pinned onnx-community mirror (3 texts), with the shared precision
  policy (fp16 weights/activations, fp32 layer-norm statistics, fp32
  attention scores/softmax). The fp16-vs-q4 gap is 0.971, the expected
  quantization distance.
- Weight source: the catalog entry pins
  `sentence-transformers/all-MiniLM-L6-v2` @ `1110a24` (fp32
  `model.safetensors`, cast to fp16 at load), because the onnx-community
  mirror the CPU entry uses publishes no `model.safetensors` and one catalog
  entry pins exactly one repository.
- `--dump-fixtures fixtures` writes `minilm_mlx_numerics.json`, the fp32
  reference replayed by the Rust `cached_minilm_mlx` gate.

### Go-lane acceptance (issue #103), measured 2026-11-30

`run_qeval.py` on `go-workflow-discovery-v1`, same debug binary
(sha256 `6461dfb6…`, MLX feature enabled), 8 queries, k=10:

| Row | nDCG@10 | MRR@10 | recall@10 | precision@10 |
|---|---|---|---|---|
| `local/all-minilm-l6-v2` (ONNX q4, cpu) | 0.6359 | 0.750 | 0.7271 | 0.2750 |
| `local/all-minilm-l6-v2-mlx` (fp16, metal) | 0.6299 | 0.750 | 0.7625 | 0.2875 |

Paired per-query nDCG@10 delta (MLX − ONNX): **−0.0060**, 10k bootstrap CI
**[−0.0787, +0.0403]**, 6 wins / 1 loss / 1 tie. The interval includes zero
with more wins than losses, so — under the same methodology issue #66 used
to judge the jina MLX row (−0.069, CI [−0.177, +0.006]) — there is **no
proven ranking regression from fp16**, and the aggregate stays within the
ONNX row's 0.636 measurement. Recall and precision are both higher on the
MLX row. Raw outputs:
`…/opencode/qeval-go/out-{minilm-mlx,minilm-q4}-go/`.

## Result

**MLX clears the issue's ≥3× decision rule at the engine level, the numerics
port is exact, and the Rust backend now builds and runs on Metal on this
host.** The blocker recorded earlier — `mlx-sys` compiles MLX from source
through CMake, and MLX's Metal backend needs the `metal` shader compiler, an
Xcode component absent from CommandLineTools (ml-explore/mlx#103,
ml-explore/mlx-swift#500) — was cleared on 2026-11-25 with Xcode 27.2 plus the
separate **Metal Toolchain 27B47** (`xcodebuild -downloadComponent
MetalToolchain`, 839 MB). Note that `xcrun -f metal` resolving proves nothing:
it returns a shim that only works once the component exists. The real check is
`xcrun -sdk macosx metal --version`.

A CPU-only `mlx-sys` build (`default-features = false`, `MLX_BUILD_METAL=OFF`)
also compiles, and is the basis for the Ubuntu CI lane. The Python MLX wheels
ship a prebuilt `libmlx` + `mlx.metallib`, which is how the spike below
measured the GPU ceiling on a CLT-only machine before Xcode was installed.

## Local build verification (2026-11-25, after the Metal Toolchain install)

```
$ xcode-select -p
/Applications/Xcode.app/Contents/Developer
$ xcrun -sdk macosx metal --version
Apple metal version 32023.922 (metalfe-32023.922.4)  Target: air64-apple-darwin27.2.0
$ cargo build          # mlx-rs 0.34 / mlx-sys 0.7, Metal enabled, cold debug
Finished `dev` profile [unoptimized + debuginfo] target(s) in 2m 28s
$ cargo run
default device = Device(gpu, 0)
matmul = [7.0, 10.0, 15.0, 22.0]      # [[1,2],[3,4]]^2
softmax = [0.047425877, 0.95257413, 0.000911051, 0.999089]
```

The Metal-enabled build and GPU execution are therefore reproducible on this
host; the implementation plan below is no longer environment-gated.

## Measurements (2026-11-25, 12-core Apple Silicon, CLT-only host)

Corpus: `rust/crates/zg-engine/src` (158 files, each pre-truncated to 6000
chars — below what the 1024-token cap already removes — giving 126k real
tokens after the cap), longest-first packing, padded 8 (default) or 16 x 1024
batches, single process. Every row below is reproducible with the committed
`jina_mlx_spike.py` (`--eager`, `--dtype bf16`, `--batch 16`, and
`--skip-checks` for the MLX-only RSS runs).

| Engine | Wall | Throughput | Files/s | Peak RSS |
|---|---|---|---|---|
| ORT CPU q8 (12 intra-op threads), production artifact | 58.4-70.8 s | 1 780-2 159 tok/s | 2.2-2.7 | not measured |
| MLX GPU fp16, eager | 18.1 s | 6 959 tok/s | 8.72 | 0.82 GB (MLX-only) |
| MLX GPU fp16, `mx.compile` | **13.7 s** | **9 226 tok/s** | **11.56** | 0.82 GB (MLX-only) |
| MLX GPU fp16, `mx.compile`, batch 16 | 13.5 s | 9 355 tok/s | 11.72 | 0.82 GB (MLX-only) |
| MLX GPU bf16, `mx.compile` | 14.6 s | 8 621 tok/s | 10.80 | 0.82 GB (MLX-only) |

- **Engine-vs-engine speedup: 3.7-5.2x** (identical batches, identical
  tokenizer, same-run pairs; the 3.7x lower bound pairs the best MLX wall
  with the best ORT wall across the spread noted below, the table's own
  rows give 4.0-5.2x). This is the honest ceiling number: it isolates the
  compute engine from batching policy.
- Against the **current production CPU path** (max_batch_size 2, token-budget
  sub-batching; #73 baseline 311 s wall / 0.78 GB RSS for 166 files) the same
  MLX configuration is ~20x faster wall-clock, because the GPU path also
  affords larger batches. Both numbers matter: the engine-level ratio
  survives a batching parity comparison; the ~20x is what a user would see.
- Memory stays at **0.82 GB MLX-only** (weights 0.32 GB fp16 + activations;
  measured in a process without the ONNX reference sessions), versus the
  measured CoreML regression (7.2 GB RSS, 3.1x slower than CPU) that closed
  the ORT-CoreML route in #74.
- Run-to-run spread on this host (MLX 13.5-14.6 s, ORT 49.7-70.8 s across
  sessions) is host load, not the engines; every ratio above uses same-run
  pairs.

## Numerics

The spike implements the full JinaBERT forward pass from the fp16
`model.safetensors` (no ONNX involved) and validates it against the fp32 ONNX
reference from the same revision:

- Embedding cosine (MLX fp16 vs ORT fp32, 3 short texts: Rust, Rust, SQL):
  **0.9999990-0.9999996** (printed by the committed script).
- Embedding cosine vs the shipped q8 artifact: 0.991-0.995 (the fp16-vs-q8
  gap, as expected; also printed by the committed script).

**Precision policy (measured, and binding for the Rust port):** fp16/bf16
weights and activations everywhere, except layer norms compute their
mean/variance in fp32, and attention scores + softmax run in fp32. Either
shortcut degrades embedding cosine to ~0.95 on some inputs: fp16 layer-norm
accumulation loses precision in the variance, and fp16 scores/softmax lose
it in the ALiBi-biased exponentials. With the policy above the port is exact
(cosine ~1.0) at the same throughput. `--dump-fixtures DIR` writes the
ids/mask/reference/MLX embedding set used by the Rust backend test (computed at
fp16, stored fp32); the fp32 references replayed by `cached_jina_mlx` are
committed at `benchmarks/mlx-gpu/fixtures/jina_mlx_numerics.json`.

The forward pass spec below was recovered from the shipped ONNX graph and
confirmed numerically, so the eventual Rust port does not need to rediscover
it.

## Weight sources (preflight question)

Both catalog targets publish `model.safetensors` at the pinned revisions
(`jinaai/jina-embeddings-v2-base-code`@516f4ba, `Alibaba-NLP/gte-modernbert-base`@e7f32e3),
so MLX entries reuse the existing `models/artifacts` pipeline by adding
`model.safetensors` to their artifact lists. Backends must not (and need not)
implement separate download paths. ONNX-to-MLX weight conversion is not
needed.

## Crate maturity (preflight question)

`mlx-rs` 0.34 / `mlx-sys` 0.7 (oxiglade/mlx-rs) is the only viable Rust MLX
binding: active (releases within the month, MLX 0.32.2), MIT/Apache-2.0,
~34k monthly downloads, MSRV 1.88. It exposes everything the forward pass
needs — matmul/softmax/erf, `fast` layer-norm helpers, safetensors loading
(behind the `safetensors` feature), and `transforms::compile` (the Rust
counterpart of `mx.compile`, verified in the 0.34 source), so the compiled
3.7-5.2x number is the target for the Rust backend, not just the Python
spike.
The constraint that shapes the design is `Array` being `!Send` (0.34):
arrays must be built and evaluated on one thread.

## JinaBERT forward spec (validated)

```
x  = LayerNorm(word_emb[ids] + token_type_emb[0])          # eps 1e-12
alibi[h,i,j] = slope_h * |i - j|                            # slopes below
mask_bias    = (1 - mask) * -FLT_MAX                        # additive
per layer (12x):                                            # fp32: LN stats,
  q,k,v = Wq/Wk/Wv x + b                                    # scores, softmax
  q = LN_q(q); k = LN_k(k)                                  # qk-LayerNorm
  s = (q @ k^T)/sqrt(64) + alibi + mask_bias
  a = reshape(softmax(s) @ v)
  a_ln = LN_attn(Wo a + bo + x)                             # post-norm
  x1  = x + a_ln
  h   = LN_1(x1)
  g,u = split(W_up_gated h, 3072)                           # fused GLU
  d   = W_down (g * gelu_erf(u)) + b_down
  x   = LN_2(h + d)
pool = mean over mask; L2-normalize
slopes = -(2^-1..2^-8, 2^-0.5, 2^-1.5, 2^-2.5, 2^-3.5)      # 12 heads
```

`gte-modernbert-base` (ModernBERT: rotary + alternating sliding/global
attention) was not ported in this spike; it needs its own forward spec and
numerics pair before any cap conclusions (#80 plan).

## Implementation plan

TDD plan for the jina slice. Estimated 3-4 days.

1. **Feature scaffold (test-first).** `zg-engine` optional cargo feature
   `mlx`; `backends/mlx/mod.rs` declarative; new catalog entry
   `local/jina-embeddings-v2-base-code-mlx` (same repo/revision, adds
   `model.safetensors` artifact, `max_batch_size` 8, dtype `fp16`).
   Pin the ModelScope fallback source and revision explicitly for the new
   entry (the existing entry falls back to a *different* revision,
   `91aa0a6a…`, and `model.safetensors` must be verified to exist at
   whichever revision is pinned — or drop the fallback for the MLX entry).
   Factory test: entry constructs and reports `backend: "mlx-gpu"`,
   `dtype: "fp16"` — a model-identity change, never mixed into an existing
   index, no automatic fallback to ONNX/model2vec. Refresh
   `models/tests/fixtures/catalog-main-oracle.json` (record its source
   revision, per `RUST_MAIN_PARITY.md`) and either mirror the entry in the
   TypeScript catalog or document the divergence.
2. **Worker-thread model (test-first).** `Array` is `!Send`, so the loaded
   model owns one dedicated worker thread; `embed` sends plain `Vec<u32>`
   token ids and receives `Vec<f32>`. Unit tests: order preservation,
   cancellation between sub-batches, worker survives a panicked forward,
   runtime execution budget still bounds concurrent callers (backend adds no
   scheduler of its own).
3. **Forward pass (numerics test-first).** Port the spec above with the
   measured precision policy (fp32 layer-norm internals and attention
   scores/softmax); wrap the layer stack in `mlx_rs::transforms::compile`
   (shapeless over batch size, recompiled per sequence length bucket if
   needed); ignored-tagged test `cached_jina_mlx` (mirrors `cached_minilm`)
   asserting embedding cosine >= 0.999 against the fixtures written by this
   spike's `--dump-fixtures`, plus dimension and finite-value checks through
   `validate_result`.
4. **Batching + pooling.** The MLX backend packs its own batches and reuses
   the tokenizer helpers next to it; promoting the token-budget packing and
   probe-encoding helpers out of `backends/transformers/model.rs` into a
   backend-neutral `models` module is **deferred**: upstream has no such
   module, so creating one now would widen the fork divergence this policy is
   trying to contain. Revisit when upstream grows a neutral home. Mean-pool
   with the attention mask, L2-normalize; packing edge cases are covered
   without the MLX feature.
5. **Gates.** `cargo fmt`, `cargo clippy -p zg-engine --all-targets
   -- -D warnings` with and without `--features mlx`, targeted `zg-engine`
   tests, `cached_minilm` real-model pair with same-cap invariance per the
   #80 README. The nine quality lanes are not re-run for existing models
   (new identity, existing indexes untouched); the new entry gets its own
   lane run before default promotion. CI gating is a merge blocker for the
   implementation PR — see the next section.
6. **gte-modernbert** is out of scope for the first slice; follow-up issue
   with its own spike (rotary + sliding-window attention port).

## CI gating (decided 2026-11-25, corrected 2026-11-26: macOS lane)

Decision (2026-11-25): the implementation ships CI lanes, and no
self-hosted runner is required unless the hosted macOS spike fails. This
repository has no macOS lane today; it was removed, and the workflows now
run on `ubuntu-latest` only, so this lane is new work.

1. **Linux lane — ruled out by the dependency.** `mlx-sys` 0.7 emits
   `-lobjc` and `-framework Foundation` unconditionally, so `--features mlx`
   fails to link on Linux even with MLX's CPU backend. The non-GPU logic
   (worker-thread design, token-budget packing, mean-pool/normalize, identity,
   cancellation, budget handling, cancellation/panic paths) is therefore
   covered by unit tests on the macOS runner, pinned to the CPU device so they
   do not need a GPU.
2. **Hosted macOS lane — builds the feature, runs the unit tests and a GPU
   parity gate.** `runs-on: macos-latest`. Standard GitHub-hosted runners are
   **free and unlimited on public repositories**, macOS included, so this lane
   costs nothing and needs no payment method. Steps: verify
   `xcrun -sdk macosx metal --version` and run
   `xcodebuild -downloadComponent MetalToolchain` when it fails (Xcode 26+
   ships Metal as a separate downloadable component; CommandLineTools alone
   never has it), check `mlx.metallib` exists, then clippy and
   `cargo test -p zg-engine --lib --features mlx`, and finally both ignored
   gates in one step (`-- --ignored cached_jina_mlx` matches both): the fp32
   reference replay (`cached_jina_mlx`) against
   `benchmarks/mlx-gpu/fixtures/jina_mlx_numerics.json`, and the Metal-vs-CPU
   parity gate (`cached_jina_mlx_gpu_matches_cpu`), where the same token ids
   must agree to cosine >= 0.9999. Both assert that the model runs on a
   **Metal** device, so a silent CPU fallback fails the lane.
3. **Hosted Metal must be proven, not assumed.** Metal does execute on
   hosted arm64 macOS VMs — actions/runner-images#14836 (Oct 2026) shows
   Metal command buffers running cleanly on `macos-15`/`macos-26` arm64,
   with GPU hangs confined to `macos-15-intel` — but MLX itself does not
   rely on it: upstream `ml-explore/mlx` runs its `mac_build` matrix
   (`cpu`, `metal`, `jit`) on `runs-on: [self-hosted, macos]`. The lane
   must therefore assert that an MLX **Metal device** was allocated (not a
   silent CPU fallback) before the numerics test counts as a GPU gate.
4. **Fallback.** If (3) fails, a self-hosted macOS runner on the
   maintainer's Mac replaces (2) with identical jobs; only the `runs-on:`
   label changes and the acceptance criteria stay the same.

**Acceptance criteria for the implementation PR:** the macOS lane is green
with `--features mlx` (unit tests, CPU-pinned where they do not need the GPU)
**and** both Metal gates pass on a hosted macOS runner: the fp32 numerics
replay and the Metal-vs-CPU parity check (which is also the smoke embedding).
Neither gate accepts a CPU fallback. Local-only verification does not satisfy
this requirement.

> **Linux correction (2026-11-26).** The Ubuntu CPU leg this section originally
> required cannot exist: `mlx-sys` 0.7 emits `-lobjc` and
> `-framework Foundation` unconditionally (`build.rs`), so `--features mlx`
> fails to link on Linux even though MLX itself has a CPU backend. The lane is
> therefore macOS-only, and the non-GPU logic is covered there by unit tests
> that pin the CPU device.

## Landing policy (decided 2026-11-25)

MLX ships **opt-in**; the ORT CPU path stays the default everywhere.

- One cargo feature `mlx` on `zg-engine`. On macOS the dependency builds with
  metal + accelerate; other targets declare it CPU-only, which keeps the
  feature resolvable but does not make it linkable there (`mlx-sys` always
  links Apple frameworks). Selecting `local/jina-embeddings-v2-base-code-mlx`
  is
  the only way to reach it: no automatic promotion, and no silent fallback in
  either direction — an MLX index never mixes with an ONNX one.
- Build it with `cargo build -p zg --features zg-engine/mlx`.
- Rationale: this fork already diverges from upstream (#73, #75, #77 are fork
  work), and upstream cannot adopt MLX without a second runtime for models it
  already runs through ORT. Keeping the *default* path upstream-compatible
  means normal users never carry the fork's dependency risk, while the 4-5x
  engine-level and ~20x wall-clock gains stay available to anyone who opts in.
- Promoting MLX to the macOS default is a separate, later decision with its
  own lane run. It is not part of the first slice.

**Exit criteria (recorded so the dependency risk is bounded).** If `mlx-rs`
publishes no release for six months, or stays broken against a new MLX release
for more than a week, the fallback order is:

1. Pin the last working `mlx-rs`. The backend uses ~8 primitives (matmul,
   softmax, erf, fast layer-norm, safetensors, `transforms::compile`), all
   stable across recent releases.
2. Bind `mlx-sys`'s C API directly — same primitives, same Apple mainline.
3. Delete the feature, `backends/mlx/`, and the catalog entry. The
   `EmbeddingModel` SPI and the factory need no change, so removal is a small
   revert rather than a refactor.

The numerics gate (cosine >= 0.999) makes breakage loud: a stale-but-correct
crate is tolerable, a wrong one fails CI.

**Confidence: 0.78** that the slice lands within the estimate and keeps
>= 3x over the CPU path in the shipped Rust backend (`transforms::compile`
is exposed, so the compiled 3.7-5.2x is the target). Deductions: `Array
!Send` forces the worker-thread design; the precision policy adds a
correctness surface (fp32 LN/scores are mandatory, measured); single-maintainer
crate; the numerics gate now runs in the macOS lane against the committed fp32
fixtures (the first hosted run also exposed two load/readiness defects, both
fixed). The
toolchain risk that dominated the earlier estimate is gone.
Numerics risk is low (spec validated here); scheduling/identity risk is low
(runtime rules already established in #73/#77).
