# Spike: configurable per-language embedding routing

Status: proposal (spike). Stacked on `feat/go-mlx-route` (PR #152), which makes
Go resolve to `local/all-minilm-l6-v2-mlx` on macOS when the `mlx` feature is
built.

## Question

The built-in language table in
`rust/crates/zg-engine/src/pipelines/indexing/language_profile.rs` names one
model per dominant language. Three pressures argue for moving it into
`~/.zvec-grep/config.json`:

1. **Experiments.** Comparing two models on one language should not need a
   rebuild and a PR.
2. **Availability.** A host without a working `metal` device, or without a
   validated MLX entry, wants the CPU route for the same language.
3. **Precedence.** Today a single `defaults.embedding` pin silently outranks the
   whole table, so on any host where a default is configured the table never
   runs (`service.rs::embedding_reference` puts the global default ahead of
   `language_default`).

## What exists today

| Lever | Where | Sticky? |
| --- | --- | --- |
| `--embedding <ref>` | CLI, per run | yes — saved in the workspace manifest |
| `--device <auto\|cpu\|metal\|vulkan\|cuda>` | CLI, per run | yes — "Explicit `--device` and `--model-cache` values are saved after successful indexing" (`zg --help index`) |
| `ZVEC_GREP_EMBEDDING` | environment | no |
| `models.<ref>.device` | config, per model | yes |
| `defaults.embedding` | config, one global pin | yes — but **outranks the language table** |
| language table | code, `language_profile.rs` | not configurable |

Documented precedence (`zg --help index`): `CLI > Environment > Workspace >
Global config > Backend default`. The language table is not in that list at
all; it is the last `fallback` argument in `embedding_reference`.

Two consequences worth recording:

- **The per-repository override the user asked for already exists.** `zg --index
  --embedding local/potion-code-16m-v2` on a slow Go repository pins model2vec
  for that workspace only, and every later refresh keeps it because the stored
  model outranks config. Cost: one reindex, since the model reference changes
  the index identity.
- **There is no way back.** No flag clears the stored model and returns the
  workspace to routing. `--embedding auto` is parsed as a remote model name and
  fails with `Authorization requires a supported remote embedding model`
  (reproduced on 2026-12-15). Returning to the default currently means `--drop`
  plus a reindex.

## Proposed config shape

```json
"defaults": {
  "embeddingsByLanguage": {
    "go":   { "model": "local/all-minilm-l6-v2-mlx", "device": "metal" },
    "java": { "model": "local/qwen3-embedding-0.6b", "device": "cpu" }
  },
  "embedding": "local/gte-modernbert-base"
}
```

A bare string (`"go": "local/all-minilm-l6-v2-mlx"`) is accepted as shorthand;
the device then resolves from `models.<ref>.device`, else the entry's own
preference.

Precedence becomes:

1. `--embedding` (and `--device`) on the command line
2. the workspace's stored model — never churn an existing index implicitly
3. `ZVEC_GREP_EMBEDDING`
4. `defaults.embeddingsByLanguage[<dominant language>]`
5. built-in measured table
6. `defaults.embedding` — fallback for even splits, C++, unmapped languages
7. compiled default

Ranks 4 and 5 outranking 6 is the fix for the "pin kills the table" defect; it
is the whole of option 2 from the earlier discussion, with rank 4 added.

## What must stay out of the config

- **runtime/backend** (`model2vec`, ONNX, ggml, MLX) and **dtype**: both are
  part of `backend_identity` and are pinned per catalog entry. MLX is a distinct
  reference (`…-mlx`) on purpose (issue #103: no automatic fallback, no identity
  laundering). Choosing the reference is choosing the runtime.
- **silent device fallback.** If `metal` is requested and unavailable, fail and
  name the device. The manifest records the device as part of the identity, so a
  quiet CPU build would mislabel the artifact.

Device stays a per-model/per-language knob precisely because it is recorded:
the config decides the intent, the manifest records what ran.

## CLI surface for the spike

- Already works: per-repository override via `--embedding` / `--device`.
- Missing: **un-pin**. Add `--embedding auto` (or `--keep-routing`) meaning
  "drop the stored model reference and let ranks 3-6 decide", requiring a
  rebuild (the vectors change).
- Optional, for discoverability: `zg --config model route <language> <ref>
  [--device <d>]` and `zg --config model route --unset <language>` so the map is
  editable without hand-writing JSON. `--config model list-routes` prints the
  effective table with the source of each row (`config`, `built-in`).

## Interaction to design for: seed adoption

`docs/07-embedding.md` (seed donor model adoption) lets a brand-new worktree
adopt a sibling's index only when model and backend identity match, and it
adopts the donor's model when the target has "no model signal of its own".
A configured per-language map *is* a model signal. So once the map is set:

- worktrees of the same repo share the configured model and keep seed adoption;
- a worktree that was overridden by hand (e.g. model2vec on one slow Go repo)
  can no longer seed from, or donate to, siblings on the MLX route — each pays a
  full build. That is the correct identity behaviour, but the CLI should say so
  when the override is applied (`--embedding` on a workspace whose siblings use
  a different model), otherwise the cost looks like a regression.

## Cost of a switch

Every model/device change is a new embedding identity: full reindex of that
workspace, no seed reuse from differently-identified siblings. Measured cost of
the two candidate Go models on one corpus (`benchmarks/mlx-gpu/README.md`):
model2vec ~0.9 s vs MiniLM MLX ~1.0 s of embedding time — at this size the
choice is a quality decision, not a speed one; the indexing wall time is
dominated by scan/parse in both cases.

## Open questions

1. Language key spelling: `go`, `python`, `rust`, `typescript`, `java` — these
   are the engine's identifiers, not file extensions. Unknown keys must be a
   parse error, not a silent skip.
2. Does `embeddingsByLanguage` apply to explicit (`--mode direct`) builds, or
   only to implicit ones? Proposal: both, since it replaces a built-in that
   already applies to both.
3. Should a configured row name a remote model? Proposal: no — remote models
   require `--allow-remote` per command; the map accepts local references only
   in the first slice.
4. `--embedding auto` name: `auto` already means "device chosen by the backend"
   in `--device auto`, and was rejected as a model name. Accepting it here is
   consistent but needs a clear error when a remote model is meant.

## Recommendation

Implement in one PR, in this order:

1. precedence fix (built-in table outranks `defaults.embedding`) with a test per
   rank — this alone fixes the silent override for every host;
2. `defaults.embeddingsByLanguage` (string | `{model, device}`) with
   fail-closed validation and the `--config model route` writer;
3. `--embedding auto` to un-pin a workspace back to routing;
4. a note in `docs/07-embedding.md` and the seed-adoption section about the
   override cost.

Out of scope: runtime/dtype as knobs, remote models in the map, per-language
device matrices beyond one device per row.
