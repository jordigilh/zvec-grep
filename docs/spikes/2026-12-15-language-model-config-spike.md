# Spike: configurable per-language embedding routing

Status: proposal, revised after an adversarial code review of the first draft.
Stacked on `feat/go-mlx-route` (PR #152).

## Question

The language table in
`rust/crates/zg-engine/src/pipelines/indexing/language_profile.rs` names one
model per dominant language. Should it be configurable, so a language can be
repointed for an experiment or for host availability without a rebuild and a
PR?

Secondary question from the same discussion: can one repository be overridden
from the CLI (for example a Go repo that is slow to index, forced onto
model2vec) and later returned to the default?

## What exists today, and what the first draft got wrong

| Lever | Behaviour | Sticky? |
| --- | --- | --- |
| `--embedding <ref>` | model choice for this workspace | **requires `--rebuild` on an existing index** (`render.rs:469-470`, `docs/07-embedding.md:121-122`, `embedding.rs:108-121`) |
| `--device <auto\|cpu\|metal\|vulkan\|cuda>` | runtime device | yes, without a rebuild (`service.rs:1911-1939`, test at `service.rs:2401-2449`) |
| `ZVEC_GREP_EMBEDDING` | environment | no |
| `models.<ref>.device` | config, per model | yes |
| `defaults.embedding` | config, one global pin | yes |
| language table | compiled fallback | not configurable |

The first draft claimed `--embedding` was a one-command, no-rebuild override.
That is wrong: it needs `--rebuild`. `--device` is the option that persists
without one.

**Precedence is not a defect.** `defaults.embedding` outranking the compiled
table is documented in `docs/02-cli.md:352-357`,
`docs/07-embedding.md:39-40`, `render.rs:500`, and enforced by tests in
`implicit_index.rs:559-608`. The user's global pin is a user choice; the table
is compiled inference. The real code order is explicit > stored > environment >
global default > fallback (`resolution.rs:29-66`), which differs from the help
text (`render.rs:458`) — that inconsistency is its own documentation bug, not a
reason to invert the contract.

Two things the first draft missed entirely:

1. **The map would be inert on existing workspaces.** `dominant_language_model`
   returns early when a stored model exists (`service.rs:1564-1567`), and
   `embedding_reference` returns the stored model first (`service.rs:1839-1841`).
   A rebuild alone keeps the stored model. Without an un-pin operation, a
   configured route changes nothing on a repo that already has an index — which
   is the main use case.
2. **Routing is a first-build decision, frozen in the manifest.** A dominant
   language can flip later, or a route can be edited, and nothing re-resolves.

## Findings that constrain the design

### F1. Authorization preflight and indexing must share one resolver

`authorization.rs:82-94` resolves the embedding with
`embedding_reference(existing, options.embedding, None, false, false)` — no
language default, never implicit — and then calls `remote_endpoint`
(`authorization.rs:109-123`). That preflight is used by the CLI
(`zg/src/main.rs:891`), the daemon (`zg-daemon/src/runtime.rs:381`) and MCP
consent (`zg-transport-mcp/src/consent.rs:29`).

Add a route layer in only one of those places and the preflight can demand
remote authorization for a model the build will not use, or the reverse: a
remote `defaults.embedding` with a local route fails a non-interactive index on
authorization it never needed. Any change here needs a single resolver used by
both paths, plus a regression test for "remote default + local route + no
`--allow-remote`".

### F2. Device is a runtime setting, not part of the index identity

`BackendIdentity` is backend + dtype (`embedding.rs:35-38`, `:89-96`), and
compatibility checks ignore the device (`embedding.rs:126-145`). Device lives in
`ModelConfig` / `embedding_runtimes` (`domain/model/mod.rs:19-28`,
`manifest.rs:30`). MLX folds the device into the backend string
(`mlx/model.rs:52-72`), while ONNX maps Metal/Auto to CPU on macOS
(`transformers/model.rs:985-1002`), so a device change can keep the same
`onnx-cpu` identity and need no reindex.

Therefore: **per-language device is the wrong axis.** Availability is a host
property, not a language property, and a dotfile-synced `device: metal` per
language breaks on a Linux host. Precise rules:

- device stays where it is: `--device` (CLI), then workspace, then
  `models.<ref>.device`, then `ZVEC_GREP_DEVICE` (`config.rs:495-511`);
- the route map names a **model reference only**;
- the catalog has no device field (`catalog/types.rs`, `catalog/entries.rs`), so
  the first draft's "the entry's own preference" does not exist.

### F3. Seed adoption has two separate gates

- **Donor model adoption** happens only when the target has no model signal,
  before profiling (`service.rs:1564-1590`, `seed.rs:289-297`). A configured
  route *is* a signal and belongs in that gate.
- **Vector seeding** filters donors by model capsule
  (`service.rs:658-672`, `:763-772`) and backend identity
  (`seed.rs:615-630`).

So a route that matches the donor's model still seeds; a different model does
not. "Each worktree pays a full build" is wrong — only mismatched workspaces do.
The engine already reports the refusal (`SeedReport.refusal`,
`service.rs:665-680`); surface that instead of inventing a preflight lookup.
Seed selection also requires a Git repo identity (`seed.rs:55`, `:73-79`,
`:399-401`), so the warning does not apply to non-Git or aggregate roots.

### F4. Config validation failure is global, not per workspace

`parse_global_config` requires version 1 and rejects unknown fields
(`config.rs:96-118`, `:144-145`, `:301-313`) with `INVALID_ARGUMENT` carrying the
field path (`config.rs:355-357`). `config::read()` is called unconditionally in
`embedding_reference` (`service.rs:1821`) and `acquire_model`
(`service.rs:1721`), so one bad row fails **every** index and refresh, not only
the affected language. An older binary reading a config that contains the new
field rejects the whole file.

Open: version bump versus a forward-compatible reader; whether validation is
eager (fails everything) or lazy (fails the mapped language only); and whether
the daemon's config or the client's applies for implicit builds, given the
daemon deliberately ignores client environment
(`config.rs:466-472`).

### F5. Language keys are new vocabulary

`CodeLanguage` has no serde/`FromStr`/`Display` (`language_profile.rs:12-18`).
`go`, `python`, `rust`, `typescript`, `java` become config strings for the first
time. C++, JavaScript, Ruby and the rest are deliberately unmapped
(`language_profile.rs:55-82`) but count as source-like; they can never be
configured and always fall to the generalist. Define one canonical mapping
shared with `language_for_path`, decide case sensitivity, and reject unknown
keys inside a row.

### F6. `--embedding auto` is an operation, not a model reference

`authorization.rs:86-94` resolves `options.embedding` before indexing and
`authorization.rs:356-365` raises the remote-model error, so passing a sentinel
through `EmbeddingModelSpec.reference` is unsafe (with `--device` the error even
differs, `service.rs:1719-1726`). Un-pin must be a distinct operation: set
`embedding = None`, record that the stored route is cleared, require
`--rebuild`, and perform the manifest mutation before resolution. It must
preserve workspace name, scan rules and grants, and state what happens to
`embedding_runtimes` entries.

## Proposed design

### Config

```json
"defaults": {
  "embeddingsByLanguage": {
    "go":   "local/all-minilm-l6-v2-mlx",
    "java": "local/qwen3-embedding-0.6b"
  },
  "embedding": "local/gte-modernbert-base"
}
```

Model reference only; no device, no runtime, no dtype. Unknown language key, or
an unresolvable/remote reference, is a config error. A remote reference in the
map is rejected in this slice: remote models need `--allow-remote` per command.

### Precedence

```
CLI --embedding (needs --rebuild on an existing index)
  > stored workspace model
  > ZVEC_GREP_EMBEDDING
  > defaults.embeddingsByLanguage[dominant language]   ← new, user layer
  > defaults.embedding                                 ← user, unchanged
  > built-in language table                            ← compiled fallback
  > compiled default
```

The map is a user layer above the existing user default, not a replacement for
it. **Table-over-default is not part of this proposal.** If it is ever wanted,
it is an explicit opt-in key (`defaults.routing: "table-first"`), because
flipping it by default changes what a host that pinned a model produces, and
that behaviour is documented and tested.

### Un-pin

`zg --index --rebuild --embedding auto` clears the stored model and re-resolves
through the chain above. Without this, the map only affects new workspaces.

### Status

The useful surface is the workspace's effective route and its **source**
(`stored`, `environment`, `config`, `built-in`), not a table dump:
`zg --status` per workspace, since the map itself is only a default.

## Cost of a switch

Measured on different corpora, so they are not a comparable pair:

- model2vec `local/potion-code-16m-v2`: ~0.9 s to embed a 120-file corpus
  (`seed.rs:309-315`, seed break-even calibration).
- `all-minilm-l6-v2-mlx` fp16 GPU: 1.0 s for 175 files / 41,415 tokens in the
  Python spike (`benchmarks/mlx-gpu/README.md:15-20`), against ORT CPU q4 at
  74.4 s for the same corpus.
- Whole-index wall times, cross-tool report
  (`benchmarks/cross-tool-eval/REPORT.md:138-149`): model2vec 1.7 s, gte 15.8 s,
  best-per-language 19.8 s; that report also states embedding dominates
  transformer indexing (`:194-195`).

What this supports: on an MLX-capable macOS host the two Go candidates are close
enough that the choice is quality-driven, not speed-driven. It does **not**
support a general "model2vec is as fast as a transformer" claim — the non-MLX Go
route is gte on CPU, which is much slower.

Every model or device change is a new identity for matching purposes: full
reindex, and no vector seeding from differently-identified siblings.

## Revised recommendation

1. **One shared route resolver** used by both `authorization_for_manifest` and
   indexing, with no behaviour change (map absent). This is the prerequisite;
   it closes the F1 divergence before it can bite.
2. **Un-pin** (`--embedding auto` as an operation, F6). Without it the map is
   inert on the real use case.
3. **`defaults.embeddingsByLanguage`** (model reference only) with fail-closed
   validation, eager-vs-lazy decided (F4), and the seed-signal gate updated
   (F3).
4. **Docs**: correct the stale Go row in `docs/07-embedding.md:27`, reconcile the
   help text precedence (`render.rs:458`) with `resolution.rs:29-66`, and add the
   seed-adoption note.

Explicitly out of scope: table-over-default as the shipped default, per-language
device, runtime/dtype knobs, remote references in the map, and re-routing
existing workspaces without an explicit un-pin + rebuild.

## Open questions

1. Config versioning: bump to 2, or keep 1 with a forward-compatible reader?
2. Validation radius: fail every command on a malformed row, or lazily fail the
   mapped language only?
3. Server-mode ownership: does the daemon's config decide implicit builds, or
   the client's?
4. Should the map be limited to the five mapped languages, or should C++/JS/Ruby
   become configurable by introducing keys the dominance check can attribute?
5. Does `--embedding auto` also clear `embedding_runtimes`, or only the model
   reference?

## Evidence index

- `service.rs:1564-1590` signal gate and donor model adoption
- `service.rs:1624-1626` `configured_default_wins`
- `service.rs:1630-1657` `profile_model` returning `Option<&'static str>`
- `service.rs:1814-1856` `embedding_reference` fallback chain
- `service.rs:1911-1939` device persistence; `:2401-2449` its test
- `authorization.rs:82-94`, `:109-123`, `:356-365`
- `embedding.rs:35-38`, `:89-96`, `:108-121`, `:126-145`
- `config.rs:96-118`, `:144-145`, `:301-313`, `:355-357`, `:466-511`
- `seed.rs:55`, `:73-79`, `:289-297`, `:309-315`, `:399-401`, `:615-630`
- `docs/07-embedding.md:27`, `:39-40`, `:121-122`, `:129-139`
- `docs/02-cli.md:352-357`, `render.rs:458`, `:469-470`, `:500`
- `implicit_index.rs:559-608`
- `benchmarks/mlx-gpu/README.md:15-20`, `benchmarks/cross-tool-eval/REPORT.md:138-149`, `:194-195`
