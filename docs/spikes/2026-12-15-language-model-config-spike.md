# Spike: configurable per-language embedding routing

Status: assessment complete — **do not build the config map as originally
scoped**. Two independent adversarial reviews of the first two drafts found that
the design's central mechanism is not representable in the manifest today and
that its "first step" misdiagnoses where resolution actually diverges. This
document records what is true, what is already possible, and the two shapes that
remain viable.

Stacked on `feat/go-mlx-route` (PR #152).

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

## Answer to question 1: not as scoped

### Why the map cannot simply be added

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

**A flat precedence table is wrong for implicit builds.** The global default is
supplied only when `!implicit` (`service.rs:1842-1844`), environment is emptied
for implicit builds (`:1845-1847`), and a *remote* default is ignored while
profiling applies (test `service.rs:2625-2628`, `config.rs:466-489`). So a remote
`defaults.embedding` sits *below* a local route and a local one *above* it —
one table cannot express both.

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
(issue #103), so that backend choice is speed-driven. It does **not** support a
claim that the two Go candidates are equal in speed; gte on CPU is much slower.

## The two shapes that remain viable

### Option A — no new routing config (recommended)

Ship nothing but documentation and one small ergonomic fix:

- document the per-repo workflow above in `docs/07-embedding.md` (that file's Go
  row is also stale: it still says gte, while `language_profile.rs:29-46`
  selects the MLX entry on macOS with the feature built);
- optionally add un-pin as `--embedding auto`, accepting that it needs the
  two-phase manifest transaction described above — schedule it as its own issue,
  not as a prerequisite for the map;
- fix the help/docs precedence inconsistency (`render.rs:458` versus
  `resolution.rs:25-62`).

Answers the per-repo need completely, adds no config surface, no scan cost, no
version/downgrade question.

### Option B — configurable routing, with its prerequisites

Only worth it if host-wide per-language defaults are a real requirement. Needs,
in order:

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

Take Option A now. The question that started this ("a slow Go repo on
model2vec") is already answered by `--embedding --rebuild`, and the question
that made the map attractive ("Go on the GPU") is answered by #152 plus a
one-line config choice on a host that wants no global pin.

Revisit Option B only with a concrete host-wide requirement, and start at
prerequisite 1 — the resolver's input contract — before writing any config
schema.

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
