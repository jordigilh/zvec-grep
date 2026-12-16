# Spike: configurable per-language embedding routing

Status: assessment complete. Two adversarial reviews rejected the **full-scope**
map (which would also re-route existing workspaces) because un-pin is not
representable in the manifest today. The stated need turned out to be narrower —
*new* repositories should pick the right model for this host without hardcoding
it — and at that scope the map is small and safe. This document records the
probe, the narrowed design, and why the wider scope stays out.

Stacked on `feat/go-mlx-route` (PR #152).

Implementation status: Option A below is implemented in PR #154
(`feat/language-routes`) — the config field, the guarded profiling gate, and a
resolver precedence split (`ModelSignal::{Configured, Measured}` +
`language_precedence` in `service.rs`) that gives a matching route its own slot
above `defaults.embedding`. Two divergences this spike identified were declared
out of scope there and remain open: CLI first-search routing and the
authorization preflight (both recorded under "Option A"). This document is the
design record; where #154 made a claim below obsolete, the text says so.

## Questions this spike had to answer

1. Should the compiled per-language model table be overridable from
   `~/.zvec-grep/config.json`, for experiments and host availability?
2. Can a single repository be overridden from the CLI — e.g. a slow Go repo
   forced onto model2vec — and later returned to its default?

## Answer to question 2: yes, today, with no code

Both directions are already plain commands:

```bash
# this workspace only
zg --index --rebuild --embedding local/potion-code-16m-v2

# back to any specific model
zg --index --rebuild --embedding local/gte-modernbert-base
```

Facts behind that: a model *change* on an existing index requires `--rebuild`
(`service.rs:1875-1885`), and the chosen model is then the workspace's stored
model, which outranks every config layer (`service.rs:1564-1567`,
`:1839-1841`). `--device` alone persists with no rebuild, but only for
`--index`; a `--device` on a search does not persist (test
`search_device_override_does_not_persist_in_manifest`, `service.rs:2401-2452`).

The only ergonomic gap is that returning to "whatever routing would pick"
requires naming the target model, because `--embedding auto` is not a thing:
it falls through as a remote reference and fails
(`authorization.rs:356-365`). That gap is a convenience, not a blocker — no
correctness problem follows from naming the model explicitly.

## Probe result (2026-12-15, this host)

The compiled table already does the right thing on a new workspace — the only
thing defeating it was the single `defaults.embedding` pin.

1. `~/.zvec-grep/config.json` had `"defaults": { "embedding":
   "local/gte-modernbert-base" }`.
2. A fresh Go repository indexed with **no flags** produced
   `gte-modernbert-base`, backend `onnx-cpu/ort-1.28.0`, 768 dimensions.
3. With the pin removed (`{ "version": 1 }`) and the same fresh repository
   indexed with no flags: `all-minilm-l6-v2-mlx`, backend **`mlx-gpu`**, 384
   dimensions, 6 s including model load.

So on this host, new Go repos reach the GPU with no per-repo flags and no config
entry at all. The compiled table is already host-aware (`language_profile.rs`
gates the MLX row on `feature = "mlx"` + `target_os = "macos"`), which is
exactly the "correct embedding for this host, not hardcoded" requirement.

Two consequences:

- the immediate fix for this host is a one-line config change, already applied;
- a per-language map only adds value when the *compiled* row is wrong for a
  host — an experiment, or a model the table has not been re-measured for.

## Narrowed scope: map for new workspaces only

```json
"defaults": {
  "embeddingsByLanguage": { "go": "local/all-minilm-l6-v2-mlx" },
  "embedding": "local/gte-modernbert-base"
}
```

Semantics, and what each buys:

| Rule | Reason |
| --- | --- |
| consulted only when the workspace has **no stored model** | that is the only point where routing runs (`service.rs:1564-1567`); existing indexes are untouched, so no reindex and no un-pin |
| ranks **above** `defaults.embedding` where the global default is consulted (explicit builds) | both are user settings; this keeps the documented "user wins over compiled" contract while letting a route be more specific than the global pin. On implicit builds the global default never occupies the remote-capable slot; the route enters the fallback slot and ranks first there — ahead of the local global default and the environment override. The original #154 draft had the local default winning that slot; the reorder to route → local default → donor → measured landed in #154 (`language_precedence`, test `an_implicit_build_takes_the_route_over_a_local_global_default`) |
| model reference only — no device, no runtime, no dtype | device is runtime state (`embedding.rs:34-38`); runtime/dtype are identity and live in the catalog entry |
| profiling runs before the early-return gate **only when the map is non-empty** | otherwise the scan cost the current gate avoids would be paid on every host |
| structural validation at parse, reference resolution at use | matches `config.rs:144-152`; a bad row must not silently skip |

Prerequisites: the extra config field and its parser branch, the gate reorder
guarded by "map non-empty", **resolver precedence** — the language result must
not enter `embedding_reference` as a plain fallback, because the resolver picks
`defaults.embedding` before that slot (`service.rs:1837-1851`,
`resolution.rs:60-62`); a matching map entry needs its own slot above the
global default, with explicit and stored models unchanged — a test per rank for
a **new** workspace, and the docs update. #154 implements the precedence split
by tagging the profile result `Configured` (a user route) or `Measured` (the
compiled table) and mapping each to the right resolver slot. Explicitly out of
scope: re-routing existing workspaces, un-pin, table-over-default as a default,
per-language device, and remote references in the map.

Worth stating plainly: a map entry can only name a model that already has a
catalog entry (artifact pin, dtype/backend, identity). Adding a genuinely new
model is still a code change with a lane measurement — config selects among
measured models, it does not create them.

### Why the full-scope map cannot be added

These findings apply to a map that would also re-route **existing** workspaces or
replace the compiled table as the default. The narrowed scope above avoids all
of them; they are recorded so the boundary is not lost.
**The stored model wins, so the map is inert on every existing workspace**
(`service.rs:1564-1567`, `:1839-1841`). That is what a *default* means, but it
is fatal to the stated use case: changing a route would do nothing to the repos
that already have indexes.

**Un-pin is not a field write.** `manifest.embedding()` derives from an enabled
`IndexDescriptor`, which must contain exactly one embedding
(`manifest.rs:164-169`, `domain/workspace.rs:91-96`), and an enabled index
requires `storage_generation` (`manifest.rs:182-199`). "Set the embedding to
`None`" therefore either disables the index — losing search and storage — or
needs a manifest state that does not exist. Doing the mutation before the
rebuild also means a failed build (offline, model missing, auth) leaves the
workspace un-pinned with a dead index. Un-pin has to be a two-phase rebuild
transaction through the existing publisher (`service.rs:487`, `:1256`), and that
design work is bigger than the feature it unblocks.

**One shared resolver is not the fix it looked like.** Authorization already
calls `service::embedding_reference` (`authorization.rs:87-93`) — the same
function indexing uses. The divergence is in the *arguments*: authorization
passes `None, false, false`, indexing passes the profiled language and the real
`implicit`/`suppress_environment` (`service.rs:1715-1721`); query preflight
synthesizes default `IndexOptions` (`authorization.rs:190-199`); and CLI
first-search resolves the model itself and hands it over as **explicit**
(`main.rs:568-587`), which short-circuits engine routing entirely. A "behaviour-
preserving extraction" would leave that divergence in place; closing it requires
deciding who profiles the repo and who owns config for implicit builds.

**The first-search divergence also affects the narrowed scope.** A CLI first
search on a new workspace passes the configured local model
(`ZVEC_GREP_EMBEDDING` or a local `defaults.embedding`) as an *explicit*
request with `implicit: true` (`main.rs:564-587`), so the engine skips
profiling and the map can never apply on that path — a route for the dominant
language loses to the global local default on the very first search, and that
search *stores* its model, so the stored-model rule then keeps the route out of
the workspace permanently. #154 declared folding the CLI's explicit
first-search resolution into the engine out of scope; until it is folded in,
first-search keeps the client environment precedence and simply does not honor
routes.

**A flat precedence table is wrong for implicit builds.** The global default is
supplied only when `!implicit` (`service.rs:1842-1844`), environment is emptied
for implicit builds (`:1845-1847`), and a *remote* default is ignored while
profiling applies (test `service.rs:2625-2628`, `config.rs:466-489`). So a remote
`defaults.embedding` sits *below* a local route and a local one *above* it —
one table cannot express both. (#154's implementation splits the slots rather
than flattening them, and its reorder makes a route outrank even a *local*
default on implicit builds, so the table's implicit row now reads route first.)

**Ranking the map above `defaults.embedding` adds a scan to a path that avoids
it.** The current gate returns before profiling when a configured default wins
(`service.rs:1567-1571`, scan at `:1586`). Any per-language route needs the
dominant language first, so every new workspace with a global default would pay
a full discovery pass.

**Donor adoption currently runs before profiling** (`service.rs:1578-1588`), so
"a configured route is a model signal" cannot be evaluated at that point.
Treating "any map entry exists" as the signal would suppress donor adoption in a
Rust repo because someone mapped Java.

**Config validation has no free lunch.** `parse_defaults` copies only known keys
(`config.rs:144-152`) and rejects unknown fields eagerly (`:301-311`);
`config::read()` is reached from query preflight via `embedding_reference`
(`service.rs:1821`), so one malformed row fails every command, including
searches. Bumping the schema version fails old binaries exactly like an unknown
field (`config.rs:102-106`); tolerating unknown fields is downgrade-safe but
gives up typo detection. Catalog-level validation of a model reference is not
available to the config parser at all.

**Two smaller corrections to earlier drafts.** A device change is *not* always a
new identity: `BackendIdentity` is backend + dtype (`embedding.rs:34-38`,
`:126-144`), and ONNX maps Metal/Auto to CPU on macOS, keeping `onnx-cpu`
(`transformers/model.rs:958-1002`). And routing is not strictly frozen forever —
an incompatible manifest is dropped on rebuild (`manifest.rs:233-242`) — though
nothing re-routes a healthy index by itself.

### Cost, stated correctly

- `local/potion-code-16m-v2` (model2vec): ~0.9 s to embed a 120-file corpus
  (`seed.rs:309-315`, seed break-even calibration).
- `all-minilm-l6-v2-mlx` vs `all-minilm-l6-v2` ONNX q4: **the same model** on
  two backends, 1.0 s vs 74.4 s for 175 files / 41,415 tokens
  (`benchmarks/mlx-gpu/README.md:15-20`).
- Whole-index wall times on a different host and corpus
  (`benchmarks/cross-tool-eval/REPORT.md:130-146`): model2vec 1.7 s, gte 15.8 s,
  best-per-language 19.8 s.

What this supports: MiniLM's *quality* is within noise across MLX and ONNX
(issue #103), so that backend choice is speed-driven — that is the only
same-workload comparison in this document. The gte figures come from a
different host and corpus, so they establish nothing about gte's speed relative
to MLX MiniLM; a same-host, same-corpus measurement would be needed before
making that claim.

## Option A — narrowed map (recommended, implemented in #154)

Ship the map with the "new workspaces only" semantics above. Small: one config
field, one guarded gate reorder, a resolver precedence split so a route is not
buried in the fallback slot, tests per rank, docs. It makes a route
changeable without a rebuild, which is the stated requirement, and it changes
nothing for indexes that already exist.

Two prerequisites the original draft of this section omitted:

1. **The authorization preflight must resolve the same model as indexing for a
   mapped language.** Index preflight receives the caller's `IndexOptions` but
   calls `embedding_reference` with `None, false, false` instead of the
   profiled language and the real indexing flags (`authorization.rs:87-93`), so
   with a remote `defaults.embedding` and a local Go route it asks for consent
   to the *remote* model — the one indexing will not use — and a declined
   prompt stops `zg --index` before indexing starts. (Query preflight diverges
   further: it synthesizes default `IndexOptions`, `authorization.rs:190-199`.)
   Closing this requires deciding who profiles the repository before preflight
   runs, which is prerequisite 1 of Option B. #154 implements Option A without
   this change, so the divergence stands as a follow-up; a mapped-language
   workspace with a remote global default still prompts for the wrong model on
   first index. Both divergences in this list are tracked in #155.
2. **First-search routing** (see the previous section): the CLI passes a local
   global default as explicit, so the map does not apply on the first search of
   a new workspace. Also declared out of scope in #154 and tracked in #155.

## Option B — full-scope routing

Only if re-routing **existing** workspaces becomes a requirement. Needs, in
order:

1. **A route resolver with a stated input contract.** Who computes the dominant
   language, who owns `implicit`/`suppress_environment`, whether query preflight
   may scan, and whether `main.rs`'s explicit resolution is folded in or
   declared out of scope.
2. **An un-pin state** (two-phase rebuild, explicit recovery path) so the map can
   reach existing workspaces.
3. **A precedence split**, not a flat table: explicit vs implicit, local vs
   remote, and map-vs-default decided per case.
4. **Semantic validation at use**, structural validation at parse, and a
   documented downgrade story.
5. **The scan cost** stated and tested: a per-language route means profiling
   before the current early-return gate.

Until 1 and 2 exist, a map is a host-wide default that no existing workspace
ever sees — the worst of both worlds.

## Recommendation

Build Option A — done, in #154. The immediate host problem was already gone
(probe above: new Go repos land on `mlx-gpu` with the pin removed), so the map
was never urgent — but it is the right way to keep experiments and host
differences out of compiled code, and at "new workspaces only" it cost one
field, one guarded reorder, a precedence split and a handful of tests.

Leave Option B out until re-routing existing workspaces is an actual
requirement; when it is, start at prerequisite 1 (the resolver's input contract)
and 2 (an un-pin state), not at the config schema. The preflight and
first-search divergences recorded under Option A are the first two entries of
that prerequisite 1.

Separately, and worth fixing regardless: `docs/07-embedding.md` routed Go to
gte (stale against `language_profile.rs:29-46`) and `render.rs:458` described a
precedence order that `resolution.rs:25-62` does not implement. The first is
fixed in #154; `render.rs:458` is still open.


## Evidence index

`resolution.rs:25-62` fallback order; `service.rs:1564-1600` signal gate and
profiling; `:1624-1626` `configured_default_wins`; `:1715-1728` implicit model
acquisition; `:1814-1856` `embedding_reference`; `:1875-1885` model change needs
rebuild; `:1940-1951` device persistence, test `:2401-2452`; `:2614-2633`
implicit remote-default test; `authorization.rs:87-93`, `:97-113`, `:190-199`,
`:356-365`; `main.rs:568-587` CLI first-search; `manifest.rs:164-199`, `:233-242`;
`domain/workspace.rs:91-96`; `embedding.rs:34-38`, `:126-144`;
`transformers/model.rs:958-1002`; `mlx/model.rs:85-87`; `config.rs:96-119`,
`:144-152`, `:301-311`, `:355-357`, `:466-511`; `seed.rs:55`, `:73-79`,
`:289-297`, `:309-315`, `:399-401`, `:615-630`; `language_profile.rs:15-21`,
`:29-46`, `:55-112`; `docs/07-embedding.md:27`, `:39-40`, `:121-122`, `:129-139`;
`docs/02-cli.md:352-357`; `render.rs:458`, `:469-470`, `:500`;
`benchmarks/mlx-gpu/README.md:15-20`; `benchmarks/cross-tool-eval/REPORT.md:130-146`.
