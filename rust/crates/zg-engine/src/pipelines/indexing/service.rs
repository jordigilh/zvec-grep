use std::{
    collections::{BTreeMap, HashMap},
    env, fmt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use std::sync::Arc;

use zg_host_native::{NativeScanner, ScanRequest, TaskControl, WorkspaceScannerPort};

use crate::{
    EngineError,
    api::{
        index::{
            IndexOptions, IndexResult, options::EmbeddingModelSpec, result::SeedRelation,
            result::SeedReport,
        },
        info::{
            InfoOptions, InfoResult,
            result::{IndexCompatibility, InfoSource, WorkspaceIndexInfo, WorkspaceIndexPolicy},
        },
    },
    domain::{
        IndexDescriptor, IndexState, Workspace,
        model::{Device, ModelConfig},
    },
    models::{
        ModelError, ModelRuntimeLease, ModelRuntimeManager, ModelRuntimeRequest,
        ResolveEmbeddingReferenceOptions, resolve_embedding_reference,
    },
    storage::{IndexStore, types::WorkspaceIndexStorageOptions},
    workspace::{
        CURRENT_INDEX_VERSION,
        build::{
            WorkspaceBuild, discard_build, has_build, has_generation_storage, prepare_build,
            publish_build, read_build_registration, recover_build, recover_build_for_rebuild,
        },
        layout::{
            WorkspaceIndexLocation, find_nearest_workspace, reset_workspace_index,
            workspace_index_location,
        },
        lock::{FileLock, LockMode, LockWait},
        manifest::{
            ManifestState, WorkspaceManifest, inspect_workspace_manifest, read_workspace_manifest,
            write_workspace_manifest,
        },
        registry::WorkspaceRegistry,
    },
};

use super::pipeline::{
    IndexEmbeddingRuntime, IndexingContext, RunIdentityObservation, get_workspace_index_status,
    index_workspace_observing,
};

const DEFAULT_LOCAL_EMBEDDING: &str = "local/gte-modernbert-base";

#[derive(Clone)]
pub(crate) struct WorkspaceIndexService {
    pub(crate) writers: crate::pipelines::indexed_search::writer::WriterContexts,
    scanner: NativeScanner,
    registry: Option<WorkspaceRegistry>,
    #[cfg(test)]
    _registry_directory: Option<Arc<tempfile::TempDir>>,
    #[cfg(test)]
    fail_index_completion: bool,
    /// Test hook: fail the seed copy after the seed's storage was opened,
    /// exercising the full-build fallback (issue #72).
    #[cfg(test)]
    fail_seed_copy: bool,
    /// Test hook: mutate the selected donor between selection and adoption,
    /// exercising the copy-time freshness check (issue #105 failure matrix).
    #[cfg(test)]
    donor_mutation_after_selection: Option<DonorMutationAfterSelection>,
    /// Test hook: park adoption between selection and the copy-time re-check
    /// so a concurrent donor rebuild overlaps deterministically.
    #[cfg(test)]
    adoption_gate: Option<Arc<AdoptionGate>>,
    /// Test hook: override the copy-on-write probe (issue #108) so adoption
    /// tests do not depend on the filesystem the suite runs on. `None` uses
    /// the real probe.
    #[cfg(test)]
    cow_copy_capability: Option<crate::workspace::seed::CowCapability>,
}

/// What a test hook does to the selected donor after selection (issue #105).
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum DonorMutationAfterSelection {
    /// Rebuild the donor's index, moving it to a new generation.
    Rebuild,
    /// Incrementally update the donor's index in place, keeping its
    /// generation (an in-place update must still be re-measured).
    Update,
    /// Disable indexing on the donor, invalidating the selection invariants.
    Disable,
}

/// Which gate declined a donor during adoption, kept with the donor so the
/// reported refusal follows rank order across gates (issue #108 review).
#[derive(Clone, Copy)]
enum DeclinedReason {
    /// The re-measured divergence exceeded the guard.
    OverThreshold,
    /// A static-lookup model's generation could not be confirmed clonable.
    CopyOnWrite(crate::workspace::seed::CowCapability),
}

/// Test-only gate that parks adoption between selection and the copy-time
/// re-check, so a concurrent donor rebuild overlaps that window
/// deterministically. It is async (a `Notify`), so both futures in a
/// `tokio::join!` keep interleaving at the await point instead of blocking a
/// runtime worker.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct AdoptionGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(test)]
impl AdoptionGate {
    /// Resolves once adoption reaches the gate.
    pub(crate) async fn wait_until_entered(&self) {
        self.entered.notified().await;
    }

    /// Parks the adopting future until `release` is called.
    pub(crate) async fn wait_for_release(&self) {
        self.release.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }

    fn signal_entered(&self) {
        self.entered.notify_one();
    }
}

impl WorkspaceIndexService {
    pub(crate) fn new() -> Self {
        Self {
            writers: crate::pipelines::indexed_search::writer::WriterContexts::default(),
            scanner: NativeScanner::default(),
            registry: None,
            #[cfg(test)]
            _registry_directory: None,
            #[cfg(test)]
            fail_index_completion: false,
            #[cfg(test)]
            fail_seed_copy: false,
            #[cfg(test)]
            donor_mutation_after_selection: None,
            #[cfg(test)]
            adoption_gate: None,
            #[cfg(test)]
            cow_copy_capability: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_registry() -> Self {
        let directory = Arc::new(tempfile::tempdir().expect("test workspace registry"));
        Self {
            writers: crate::pipelines::indexed_search::writer::WriterContexts::default(),
            scanner: NativeScanner::default(),
            registry: Some(
                WorkspaceRegistry::at(directory.path().join("workspaces.json"))
                    .expect("registry path"),
            ),
            _registry_directory: Some(directory),
            fail_index_completion: false,
            fail_seed_copy: false,
            donor_mutation_after_selection: None,
            adoption_gate: None,
            // Seed-flow tests exercise the adoption protocol, not the host
            // filesystem: force a supported probe so an ext4 CI run does not
            // turn every model2vec adoption into a copy-on-write refusal. The
            // real probe is covered in `workspace::seed` and by the
            // end-to-end test that clears this override.
            cow_copy_capability: Some(crate::workspace::seed::CowCapability::Supported),
        }
    }

    /// A service sharing an explicit registry path. The caller owns the
    /// registry directory; the concurrency test runs two independent services
    /// against one registry this way.
    #[cfg(test)]
    pub(crate) fn with_registry_at(path: PathBuf) -> Self {
        let mut service = Self::new();
        service.registry = Some(WorkspaceRegistry::at(path).expect("registry path"));
        service.cow_copy_capability = Some(crate::workspace::seed::CowCapability::Supported);
        service
    }

    fn registry(&self) -> Result<WorkspaceRegistry, EngineError> {
        self.registry
            .clone()
            .map_or_else(WorkspaceRegistry::global, Ok)
    }

    /// A registry rename is authoritative; replay it into metadata after a crash.
    pub(in crate::pipelines) fn reconcile_name(
        &self,
        manifest: &mut WorkspaceManifest,
    ) -> Result<(), EngineError> {
        let registry = self.registry()?;
        if let Some(name) = registry.name_for_root(&manifest.workspace.root)? {
            manifest.workspace.name = name;
        } else if let Some((name, _)) = moved_registration(&registry, manifest)? {
            manifest.workspace.name = name;
        } else if let Some(previous) = registry.root_for_name(&manifest.workspace.name)? {
            return Err(EngineError::invalid_argument(format!(
                "workspace name '{}' is already registered at {}; use zg --index --name to choose another name",
                manifest.workspace.name,
                previous.display()
            )));
        }
        Ok(())
    }

    /// Resolves the scan rules, the workspace glob filter and, for a new
    /// workspace, the model its dominant source language prefers — or, when
    /// seed selection found a guard-passing donor, the closest donor's model
    /// (issue #105: a release-train worktree inherits its donor's model
    /// instead of paying a full build under the language default).
    async fn index_profile(
        &self,
        existing: Option<&WorkspaceManifest>,
        options: &IndexOptions,
        root: &Path,
        donor_model: Option<String>,
    ) -> Result<Option<ModelSignal>, EngineError> {
        let scan = resolve_scan(existing, options);
        let selection = crate::file_selection::GlobMatcher::new(root, &scan.globs)?;
        let config = crate::config::read()?;
        dominant_language_model(
            &self.scanner,
            &config,
            existing,
            options,
            root,
            &scan,
            &selection,
            donor_model,
        )
        .await
    }

    fn register_name(
        &self,
        root: &Path,
        existing: Option<&WorkspaceManifest>,
        abandoned: Option<&(String, PathBuf)>,
        requested: Option<&str>,
    ) -> Result<String, EngineError> {
        let registry = self.registry()?;
        let requested = requested.map(str::to_owned);
        if let Some(current) = registry.name_for_root(root)? {
            let name = requested.unwrap_or_else(|| current.clone());
            registry.rename(&current, &name, root)?;
            return Ok(name);
        }
        let registration = existing
            .map(|manifest| (&manifest.workspace.name, &manifest.recorded_root))
            .or_else(|| abandoned.map(|(name, root)| (name, root)));
        if let Some((name, previous_root)) = registration
            && let Some((previous_name, previous_root)) =
                moved_registration_for(&registry, name, previous_root, root)?
        {
            registry.relocate(&previous_name, &previous_root, root)?;
            let name = requested.unwrap_or_else(|| previous_name.clone());
            registry.rename(&previous_name, &name, root)?;
            return Ok(name);
        }
        let name = requested
            .or_else(|| existing.map(|manifest| manifest.workspace.name.clone()))
            .or_else(|| abandoned.map(|(name, _)| name.clone()))
            .unwrap_or_else(|| workspace_name(root));
        registry.register(&name, root)?;
        Ok(name)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the admission sequence (lock, recovery, naming, seed selection, staging) reads as one linear protocol"
    )]
    pub(crate) async fn index(
        &self,
        models: &ModelRuntimeManager,
        mut options: IndexOptions,
    ) -> Result<IndexResult, EngineError> {
        if let Some(name) = options.name.as_deref() {
            Workspace::validate_name(name)?;
        }
        normalize_model_paths(&mut options)?;
        let requested_root = resolve_root(options.root.as_deref())?;
        validate_workspace_root(&requested_root)?;
        let location = workspace_index_location(&requested_root)?;
        options.root = Some(location.root.clone());
        let home_lock = Arc::new(
            LockWait::new(options.signal.as_ref(), options.lock_timeout_ms)?
                .acquire(
                    &location.home,
                    LockMode::Write,
                    if options.rebuild {
                        "index.rebuild"
                    } else {
                        "index"
                    },
                )
                .await?,
        );
        // Check the on-disk version before any registry, recovery or storage mutation.
        let mut existing =
            inspect_workspace_manifest(&location.home)?.into_manifest(options.rebuild)?;
        let abandoned = match read_build_registration(&location.home) {
            Ok(registration) => registration,
            Err(_) if options.rebuild => None,
            Err(error) => return Err(error),
        };
        // Retain only workspace naming/relocation information from a crashed
        // first build. Its model settings and computed data are never reused.
        let name = self.register_name(
            &location.root,
            existing.as_ref(),
            abandoned.as_ref(),
            options.name.as_deref(),
        )?;
        if options.rebuild {
            recover_build_for_rebuild(&location.home)?;
        } else {
            recover_build(&location.home)?;
        }
        options.name = Some(name.clone());
        if let Some(active) = &mut existing {
            active.workspace.name = name;
        }
        let rebuilding = options.rebuild
            || existing
                .as_ref()
                .is_none_or(|manifest| !is_indexed(manifest));
        if options.reset_paths
            || options.scan != crate::api::index::options::ScanRulesUpdate::default()
        {
            // A changed selection can admit files outside a watcher's narrow change scope.
            options.changes.clear();
        }
        // Seed selection precedes model acquisition (issue #105): the closest
        // donor's model may become this workspace's model, and the ranking is
        // measured against the target's current tree. Only a brand-new
        // workspace — not an explicit `--rebuild` — considers donors.
        let (
            seed_selection,
            IndexModels {
                runtimes: acquired,
                descriptor,
            },
        ) = Box::pin(self.resolve_fresh_models(
            models,
            existing.as_ref(),
            &options,
            &location.root,
            rebuilding && !options.rebuild,
        ))
        .await?;
        // Test hook (issue #105 failure matrix): mutate the selected donor
        // after selection but before adoption, exercising the copy-time
        // freshness check. Production builds never take this path.
        #[cfg(test)]
        if let Some(mutation) = self.donor_mutation_after_selection
            && let Some(donor) = seed_selection
                .as_ref()
                .and_then(|selection| selection.donors.first())
        {
            let donor_root = donor.manifest.workspace.root.clone();
            match mutation {
                DonorMutationAfterSelection::Rebuild => {
                    let mut donor_options = IndexOptions {
                        root: Some(donor_root),
                        rebuild: true,
                        ..IndexOptions::default()
                    };
                    donor_options.embedding = Some(EmbeddingModelSpec {
                        reference: "local/potion-code-16m-v2".into(),
                        revision: None,
                        cache_dir: None,
                        endpoint: None,
                        device: crate::domain::model::Device::Cpu,
                    });
                    Box::pin(self.index(models, donor_options))
                        .await
                        .expect("test hook rebuilds the donor");
                }
                DonorMutationAfterSelection::Update => {
                    // An incremental update keeps the donor's generation: the
                    // adoption path must still re-measure it.
                    let mut donor_options = IndexOptions {
                        root: Some(donor_root),
                        ..IndexOptions::default()
                    };
                    donor_options.embedding = Some(EmbeddingModelSpec {
                        reference: "local/potion-code-16m-v2".into(),
                        revision: None,
                        cache_dir: None,
                        endpoint: None,
                        device: crate::domain::model::Device::Cpu,
                    });
                    Box::pin(self.index(models, donor_options))
                        .await
                        .expect("test hook updates the donor");
                }
                DonorMutationAfterSelection::Disable => {
                    let home = donor_root.join(".zvec-grep");
                    let mut donor_manifest = read_workspace_manifest(&home)
                        .expect("donor manifest read")
                        .expect("donor manifest");
                    let _writer = crate::workspace::lock::acquire_home_lock(
                        &home,
                        LockMode::Write,
                        "test.disable_donor",
                    )
                    .expect("donor writer");
                    donor_manifest.workspace.index = IndexState::Disabled;
                    donor_manifest.index_version = None;
                    donor_manifest.storage_generation = None;
                    write_workspace_manifest(&home, &donor_manifest).expect("disable donor");
                }
            }
        }
        // Acquisition precedes the identity refusal below: construction is
        // lazy and runtime-manager-cached, while the true backend identity is
        // only known once the backend exists. Globs validate before it.
        let mut descriptor = descriptor;
        check_incremental_identity(
            existing.as_ref(),
            rebuilding,
            &mut descriptor,
            &acquired,
            options.signal.clone(),
            options.on_progress.clone(),
        )
        .await?;
        let mut manifest = index_manifest(
            &location,
            existing.as_ref(),
            &options,
            &acquired,
            descriptor,
        )?;
        // An in-place update starts from the active generation's provenance:
        // a no-op or partially failed refresh must not wipe the recorded
        // label (the publication gate only overwrites it on a fully
        // successful change). Fresh builds establish their own at publication.
        if !rebuilding && let Some(active) = existing.as_ref() {
            manifest.provenance = active.provenance.clone();
        }
        let (manifest, build, seed_report) = if rebuilding {
            self.stage_fresh_build(manifest, &mut options, &acquired, seed_selection)
                .await?
        } else {
            (manifest, None, None)
        };
        let pending = build.clone();
        // Boxed: run_index's future (pipeline, publication) keeps this
        // function's state machine under the large-future budget.
        let result = Box::pin(self.run_index(
            manifest,
            build,
            acquired,
            options,
            Arc::clone(&home_lock),
            seed_report,
        ))
        .await;
        if result.is_err()
            && let Some(build) = pending
        {
            // Storage handles have been released. Preserve the original error if
            // cleanup also fails; its build record lets the next writer retry.
            let _ = discard_build(&build);
        }
        result
    }

    /// Stage a fresh build. An explicit `--rebuild` replaces on purpose;
    /// otherwise a brand-new workspace first tries to adopt a seed — the
    /// closest index of the same repository by measured divergence, built by
    /// a compatible model and backend identity, copied copy-on-write so the
    /// indexing pass only re-embeds the delta (issues #72 and #105). Without
    /// a seed it starts empty.
    async fn stage_fresh_build(
        &self,
        manifest: WorkspaceManifest,
        options: &mut IndexOptions,
        acquired: &[ModelRuntimeLease],
        seed_selection: Option<crate::workspace::seed::SeedSelection>,
    ) -> Result<
        (
            WorkspaceManifest,
            Option<WorkspaceBuild>,
            Option<SeedReport>,
        ),
        EngineError,
    > {
        // Fresh builds always cover the full configured workspace.
        options.changes.clear();
        let mut seed_report = None;
        let adopted = if options.rebuild {
            None
        } else {
            Box::pin(self.adopt_seed(
                &manifest,
                acquired,
                options,
                seed_selection,
                &mut seed_report,
            ))
            .await?
        };
        let build = match adopted {
            Some(build) => build,
            None => prepare_build(manifest)?,
        };
        Ok((build.target.clone(), Some(build), seed_report))
    }

    /// Rank seed donors for a brand-new workspace (issue #105). Delegates to
    /// [`crate::workspace::seed::select_seed`]; split so the scan rules and
    /// glob matcher resolve exactly as the indexing pass will resolve them.
    async fn select_seed(
        &self,
        root: &Path,
        existing: Option<&WorkspaceManifest>,
        options: &IndexOptions,
    ) -> Result<Option<crate::workspace::seed::SeedSelection>, EngineError> {
        let registry = self.registry()?;
        let scan = resolve_scan(existing, options);
        let selection = crate::file_selection::GlobMatcher::new(root, &scan.globs)?;
        crate::workspace::seed::select_seed(
            &registry,
            root,
            &self.scanner,
            &scan,
            &selection,
            options.signal.as_ref(),
        )
        .await
    }

    /// Seed selection plus model acquisition (issue #105). When `selecting`,
    /// donors are ranked by measured divergence first, and a workspace with no
    /// model signal of its own may adopt the closest donor's model. A donor
    /// model that cannot be acquired (missing key, unauthorized remote,
    /// unavailable provider) degrades to the language profile instead of
    /// failing the request; adoption then re-filters the donors by the capsule
    /// actually acquired.
    async fn resolve_fresh_models(
        &self,
        models: &ModelRuntimeManager,
        existing: Option<&WorkspaceManifest>,
        options: &IndexOptions,
        root: &Path,
        selecting: bool,
    ) -> Result<(Option<crate::workspace::seed::SeedSelection>, IndexModels), EngineError> {
        let seed_selection = if selecting {
            // Boxed: the selection future (scan, per-dor measurement, git
            // queries) would otherwise inflate every caller's state machine
            // past the large-future budget.
            Box::pin(self.select_seed(root, existing, options)).await?
        } else {
            None
        };
        let donor_model = seed_selection
            .as_ref()
            .and_then(crate::workspace::seed::SeedSelection::donor_model);
        // Validate before model acquisition; invalid globs must not trigger
        // downloads or inference.
        let language_default = self
            .index_profile(existing, options, root, donor_model.clone())
            .await?;
        let acquired = match acquire_index_models(
            models,
            existing,
            options,
            language_default.as_ref(),
        ) {
            Ok(acquired) => acquired,
            Err(error)
                if donor_model.is_some()
                    && language_default.as_ref().map(ModelSignal::reference)
                        == donor_model.as_deref() =>
            {
                tracing::warn!(
                    code = error.code(),
                    "acquiring the seed donor's model failed, falling back to the language default: {}",
                    error.message()
                );
                // Re-resolve the profile the workspace would use without the
                // donor, so the retry keeps the language profile instead of
                // dropping to the generalist default (CodeRabbit review).
                let profile = self
                    .index_profile(existing, options, root, None)
                    .await?
                    .filter(|profile| donor_model.as_deref() != Some(profile.reference()));
                acquire_index_models(models, existing, options, profile.as_ref())?
            }
            Err(error) => return Err(error),
        };
        Ok((seed_selection, acquired))
    }

    /// Try to seed this brand-new workspace from a registered sibling index
    /// of the same repository. Returns the staged adopted build, or `None`
    /// when no seed matches (different repo, model, or backend identity) —
    /// the caller then pays an ordinary full build. The runtime is prepared
    /// first so its live backend identity is known before a seed is adopted;
    /// a mismatched identity refuses adoption rather than silently
    /// re-embedding with another runtime, mirroring the incremental refusal.
    /// Preparation here precedes the first embedding batch (unlike the
    /// pipeline's lazy prepare) because the identity must be verified before
    /// the copy; a workspace whose delta embeds nothing still prepares once,
    /// and the runtime manager caches the result for the run.
    #[expect(
        clippy::too_many_lines,
        reason = "donor adoption is one protocol: capsule filter, identity prepare, refresh, copy, report"
    )]
    async fn adopt_seed(
        &self,
        target: &WorkspaceManifest,
        models: &[ModelRuntimeLease],
        options: &IndexOptions,
        seed_selection: Option<crate::workspace::seed::SeedSelection>,
        seed_report: &mut Option<SeedReport>,
    ) -> Result<Option<WorkspaceBuild>, EngineError> {
        let Some(mut selection) = seed_selection else {
            return Ok(None);
        };
        let Some(model) = models.first() else {
            return Ok(None);
        };
        // The capsule the run actually resolved (possibly the donor's own
        // model, possibly the caller's explicit choice): a donor on another
        // model is never silently re-embedded. Filtering by capsule before
        // preparing the runtime also keeps a run whose model has no matching
        // donor from loading that model merely to learn its identity — its
        // preparation stays lazy in the pipeline (issue #105).
        let capsule = target
            .embedding()
            .expect("indexing resolves exactly one embedding model");
        // Whether any donor passed the guard, and the closest one, captured
        // before the donors are consumed: they distinguish a guard refusal
        // from a capsule mismatch and name the closest donor either way.
        let donors_passed_guard = !selection.donors.is_empty();
        let closest_donor = selection.donors.first().cloned();
        let compatible: Vec<crate::workspace::seed::RankedSeed> = selection
            .donors
            .into_iter()
            .filter(|donor| {
                donor
                    .manifest
                    .embedding()
                    .expect("donors record an embedding")
                    .ensure_model_compatible(capsule)
                    .is_ok()
            })
            .collect();
        if compatible.is_empty() {
            // Attribute the refusal to its actual cause (review finding): the
            // guard refusal only applies when no donor passed it at all; a
            // donor set emptied by the capsule filter is a model mismatch.
            if donors_passed_guard {
                if let Some(donor) = closest_donor.as_ref().or(selection.refused.as_ref()) {
                    let mut report = SeedReport::from_donor(donor, None);
                    report.refusal = Some(format!(
                        "no seed donor matches the resolved model capsule; the closest donor {} was estimated at {:.0}% divergence",
                        donor.manifest.workspace.root.display(),
                        donor.divergence.ratio * 100.0,
                    ));
                    *seed_report = Some(report);
                }
            } else if let Some(donor) = selection.refused {
                *seed_report = Some(SeedReport::refused(&donor));
            }
            return Ok(None);
        }
        // Prepare to learn the runtime's live identity before adopting: a lazy
        // runtime's construction-time info may not report it, and a mismatched
        // identity refuses adoption rather than silently re-embedding with
        // another runtime, mirroring the incremental refusal. A preparation
        // failure declines adoption instead of aborting the build (CodeRabbit
        // review): adoption is an optimization, and the ordinary build fails
        // at embedding time exactly like an explicit-model request whose
        // model cannot load.
        if let Err(error) = model
            .prepare(
                crate::models::EmbeddingPrepareOptions {
                    signal: options.signal.clone(),
                    ..Default::default()
                },
                options
                    .on_progress
                    .clone()
                    .map(super::model_progress::for_index),
            )
            .await
        {
            let error = ModelError::into_engine_error(error);
            tracing::warn!(
                code = error.code(),
                "preparing the runtime for seed adoption failed, declining adoption: {}",
                error.message()
            );
            return Ok(None);
        }
        let live = model
            .backend_identity()
            .or_else(|| model.info().backend_identity());
        // A runtime that records no identity cannot vouch for a seed's
        // vectors; never adopt across unknown provenance.
        let Some(live) = live else {
            if let Some(donor) = selection.refused {
                *seed_report = Some(SeedReport::refused(&donor));
            }
            return Ok(None);
        };
        // The first declined donor in rank order, whichever gate declined it
        // (CodeRabbit review): `IndexResult.seed` documents the *closest*
        // declined donor, so a lower-ranked donor's refusal must never
        // displace a higher-ranked one's, regardless of which gate fired.
        let mut first_declined: Option<(crate::workspace::seed::RankedSeed, DeclinedReason)> = None;
        // Test hook: park adoption here so a concurrent donor rebuild lands
        // between selection and the copy-time re-check deterministically.
        #[cfg(test)]
        if let Some(gate) = self.adoption_gate.clone() {
            gate.signal_entered();
            gate.wait_for_release().await;
        }
        // Issue #108: a static-lookup model re-embeds the corpus faster than a
        // plain full copy, so its donor is only adoptable when the generation
        // can actually be cloned into this workspace's filesystem.
        // The best-ranked copy-on-write refusal, kept for reporting when no
        // donor is adopted (donors arrive best-first).
        let mut cow_probe = crate::workspace::seed::CowProbe::new(&target.path);
        for donor in compatible {
            // The donor may have been rebuilt since selection: re-inspect its
            // manifest and re-measure when the generation moved. A donor that
            // no longer matches is skipped, never fatal; an over-threshold
            // re-measurement is kept as a reported refusal.
            let donor = match self
                .refreshed_donor(donor, &mut selection.snapshot, target, options)
                .await
            {
                crate::workspace::seed::Remeasured::Usable(donor) => donor,
                crate::workspace::seed::Remeasured::OverThreshold(donor) => {
                    first_declined.get_or_insert((donor, DeclinedReason::OverThreshold));
                    continue;
                }
                crate::workspace::seed::Remeasured::Unavailable => continue,
            };
            // A refreshed donor may have been disabled or reconfigured since
            // selection: re-validate the selection-time invariants instead of
            // trusting them (review finding: a disabled donor must be
            // skipped, never panic).
            let Some(donor_embedding) = donor.manifest.embedding() else {
                continue;
            };
            // A rebuilt donor may have changed model or moved past the guard.
            if donor_embedding.ensure_model_compatible(capsule).is_err()
                || donor.divergence.ratio > crate::workspace::seed::SEED_MAX_DIVERGENCE_RATIO
            {
                continue;
            }
            let Some(seed) = crate::workspace::seed::open_seed(vec![donor.manifest.clone()], &live)
            else {
                continue;
            };
            // Issue #108: static-lookup models pay a full-tree write on a
            // filesystem without copy-on-write, which costs more than their
            // near-free re-embedding. Probe the actual donor/target filesystem
            // pair before paying that copy; transformer and unknown models are
            // unaffected. The seed's read lock is held for the probe too, so a
            // concurrent drop or rebuild cannot move the bytes being probed.
            // Cancellation exits here just like selection does.
            if crate::workspace::seed::is_static_lookup(&capsule.model.reference()) {
                let capability = self.cow_capability(
                    &mut cow_probe,
                    &seed.storage_home(),
                    options.signal.as_ref(),
                );
                match capability {
                    crate::workspace::seed::CowCapability::Supported
                    | crate::workspace::seed::CowCapability::NothingToCopy => {}
                    crate::workspace::seed::CowCapability::Cancelled => {
                        if let Err(error) = seed.close() {
                            tracing::warn!(
                                code = error.code(),
                                "closing the cancelled seed: {}",
                                error.message()
                            );
                        }
                        return Ok(None);
                    }
                    crate::workspace::seed::CowCapability::Unsupported
                    | crate::workspace::seed::CowCapability::Unknown => {
                        if let Err(error) = seed.close() {
                            tracing::warn!(
                                code = error.code(),
                                "closing the declined seed: {}",
                                error.message()
                            );
                        }
                        first_declined.get_or_insert((
                            donor.clone(),
                            DeclinedReason::CopyOnWrite(capability),
                        ));
                        continue;
                    }
                }
            }
            // The adopted manifest keeps the seed's index descriptor (identical
            // capsule and identity) while this workspace owns the root, name and
            // scan rules the caller resolved. Adoption is an optimization: a
            // failed copy falls back to an ordinary full build, never a failed
            // index request.
            let mut adopted = target.clone();
            adopted.workspace.index = seed.manifest.workspace.index.clone();
            // Capture the copy outcome for the report. The cell is created
            // after the last await and read only on a successful build: a
            // copy followed by a failed sync must not attach a seed report.
            let copied = std::cell::Cell::new(None::<crate::workspace::seed::CowCopy>);
            #[cfg(test)]
            let copy: &dyn Fn(&Path, &Path) -> Result<(), EngineError> = if self.fail_seed_copy {
                &|_source, _destination| {
                    Err(EngineError::storage_failure("injected seed copy failure"))
                }
            } else {
                &|source, destination| {
                    let outcome = crate::workspace::seed::copy_tree_cow(source, destination)?;
                    copied.set(Some(outcome));
                    Ok(())
                }
            };
            #[cfg(not(test))]
            let copy: &dyn Fn(&Path, &Path) -> Result<(), EngineError> = &|source, destination| {
                let outcome = crate::workspace::seed::copy_tree_cow(source, destination)?;
                copied.set(Some(outcome));
                Ok(())
            };
            let build = crate::workspace::build::prepare_adopted_build(
                adopted,
                live,
                &seed.storage_home(),
                copy,
            );
            // Release the seed's shared storage lock before the run starts; the
            // handle also drops, so a close failure never discards a staged build.
            if let Err(error) = seed.close() {
                tracing::warn!(
                    code = error.code(),
                    "closing the adopted seed: {}",
                    error.message()
                );
            }
            match build {
                Ok(build) => {
                    let outcome = copied.get().unwrap_or_default();
                    *seed_report = Some(SeedReport::adopted(&donor, outcome));
                    return Ok(Some(build));
                }
                Err(error) => {
                    tracing::warn!(
                        code = error.code(),
                        "seed adoption failed, falling back to a full build: {}",
                        error.message()
                    );
                    // Exit the loop rather than returning directly (CodeRabbit
                    // review): an earlier donor's refusal still deserves its
                    // report on the fresh build that follows.
                    break;
                }
            }
        }
        // No donor matched: report why. The first declined donor in rank
        // order wins across both gates (issue #108, CodeRabbit review); the
        // selection-time guard refusal (issue #105) is the fallback.
        if seed_report.is_none() {
            if let Some((donor, reason)) = first_declined {
                *seed_report = Some(match reason {
                    DeclinedReason::OverThreshold => SeedReport::refused(&donor),
                    DeclinedReason::CopyOnWrite(capability) => {
                        let reason = crate::workspace::seed::static_lookup_refusal_reason(
                            &donor,
                            &capsule.model.reference(),
                            capability,
                        );
                        SeedReport::from_donor(&donor, Some(reason))
                    }
                });
            } else if let Some(donor) = selection.refused {
                *seed_report = Some(SeedReport::refused(&donor));
            }
        }
        Ok(None)
    }

    /// The copy-on-write capability for a donor's storage (issue #108). Test
    /// builds may override the probe; production always probes the real
    /// donor/target filesystem pair.
    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_self,
            reason = "production reads no fields; the test hook reads self"
        )
    )]
    fn cow_capability(
        &self,
        probe: &mut crate::workspace::seed::CowProbe,
        donor_storage: &Path,
        signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> crate::workspace::seed::CowCapability {
        #[cfg(test)]
        if let Some(capability) = self.cow_copy_capability {
            return capability;
        }
        probe.capability(donor_storage, signal)
    }

    /// Re-inspect and re-measure a donor that may have changed since
    /// selection. The donor's `storage_generation` does **not** change on an
    /// incremental update, so generation equality cannot establish that the
    /// measured content is unchanged — the donor is always re-measured from
    /// its current records (found in code review). `Unavailable` when the donor
    /// is gone or busy: skip it, never fatal; `OverThreshold` carries the
    /// fresh measurement for a reported divergence refusal.
    async fn refreshed_donor(
        &self,
        donor: crate::workspace::seed::RankedSeed,
        snapshot: &mut crate::workspace::seed::TargetSnapshot,
        target: &WorkspaceManifest,
        options: &IndexOptions,
    ) -> crate::workspace::seed::Remeasured {
        let Some(current) = crate::workspace::seed::reinspect_donor(&donor.manifest) else {
            return crate::workspace::seed::Remeasured::Unavailable;
        };
        let scan = resolve_scan(None, options);
        let Ok(selection) =
            crate::file_selection::GlobMatcher::new(&target.workspace.root, &scan.globs)
        else {
            return crate::workspace::seed::Remeasured::Unavailable;
        };
        crate::workspace::seed::remeasure_donor(
            &current,
            snapshot,
            &target.workspace.root,
            &selection,
            &scan,
        )
        .await
    }

    async fn run_index(
        &self,
        manifest: WorkspaceManifest,
        build: Option<WorkspaceBuild>,
        models: Vec<ModelRuntimeLease>,
        options: IndexOptions,
        home_lock: Arc<FileLock>,
        mut seed_report: Option<SeedReport>,
    ) -> Result<IndexResult, EngineError> {
        // Whether this run adopted a seed's generation (issue #72): reported
        // on the result so callers can observe that only the delta paid.
        let seeded = build
            .as_ref()
            .is_some_and(|build| build.expected_identity.is_some());
        // The storage schema records the same identity the manifest target
        // carries, so a generation published after a provider fallback keeps
        // one consistent identity across both records.
        let opened_embeddings: Vec<_> = manifest.embeddings().to_vec();
        let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            storage_path: manifest.storage_home(),
            embeddings: opened_embeddings.clone(),
        })?;
        let writer = self.writers.register(
            crate::pipelines::indexed_search::writer::WriterSession::new(
                storage,
                models,
                manifest.clone(),
                home_lock,
            ),
            build.is_none(),
        );
        let embedding_models = writer
            .session
            .models
            .iter()
            .map(|model| model as &dyn IndexEmbeddingRuntime)
            .collect::<Vec<_>>();
        let mut run_observation = RunIdentityObservation::default();
        let result = index_workspace_observing(
            &IndexingContext {
                workspace_index: &manifest.workspace,
                storage: &writer.session.storage,
                scanner: &self.scanner,
                embedding_models: &embedding_models,
                embedding_concurrency: options.embedding_concurrency,
                on_progress: options.on_progress,
                signal: options.signal.clone(),
                changes: &options.changes,
                // An incremental update appends to a live generation and must not
                // mix runtimes, so the pipeline enforces the recorded identity
                // per batch before committing. A fresh build accepts its starting
                // identity and relabels its staging generation at publication.
                // The run mode is explicit on the context, never inferred from
                // the expected identity's absence. An adopted seed is a build
                // that must keep the seed's recorded identity: no provider
                // fallback, per-batch enforcement.
                is_build: build.is_some(),
                expected_backend_identity: match &build {
                    Some(build) => build.expected_identity.clone(),
                    None => opened_embeddings
                        .first()
                        .and_then(crate::domain::model::EmbeddingModelInfo::backend_identity),
                },
            },
            &mut run_observation,
        )
        .await;
        #[cfg(test)]
        let result = result.and_then(|indexed| {
            // Exercise service cleanup when the indexing pipeline reports a failed checkpoint.
            if self.fail_index_completion {
                Err(EngineError::storage_failure("injected checkpoint failure"))
            } else {
                Ok(indexed)
            }
        });
        // Closing precedes publication: all checkpoints and native handles belong
        // to the completed generation before the active manifest can select it.
        // Capture the runtime's live identity first: the models that produced
        // this generation's vectors are owned by the writer session.
        let runtime_identity = writer.session.models.first().and_then(|model| {
            model
                .backend_identity()
                .or_else(|| model.info().backend_identity())
        });
        writer.retire().await;
        let close_result = writer.session.storage.close();
        let indexed = result?;
        close_result?;
        if options
            .signal
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Err(EngineError::cancelled(
                "indexing was cancelled before publication",
            ));
        }
        let now = epoch_millis();
        let opened_identity = opened_embeddings
            .first()
            .and_then(crate::domain::model::EmbeddingModelInfo::backend_identity);
        publish_completed_run(
            manifest,
            build,
            CompletedRun {
                opened_identity,
                runtime_identity,
                run_observation: &run_observation,
                indexed: &indexed,
                now,
                signal: options.signal.as_ref(),
            },
        )
        .await?;
        let mut indexed = indexed;
        indexed.seeded = seeded;
        if let Some(report) = seed_report.as_mut()
            && seeded
        {
            // The adoption's actual re-embed count replaces the estimate.
            report.files_re_embedded = indexed.files_added + indexed.files_modified;
        }
        indexed.seed = seed_report;
        Ok(indexed)
    }

    pub(in crate::pipelines) async fn workspace_needs_refresh(
        &self,
        location: &WorkspaceIndexLocation,
        wait: &LockWait<'_>,
    ) -> Result<bool, EngineError> {
        let _lock = wait
            .acquire(&location.home, LockMode::Read, "context.refresh")
            .await?;
        let Some(manifest) = read_workspace_manifest(&location.home)? else {
            return Ok(false);
        };
        if !is_indexed(&manifest) || manifest.workspace.index == IndexState::Disabled {
            return Ok(false);
        }
        let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
            storage_path: manifest.storage_home(),
        })?;
        let status =
            get_workspace_index_status(&manifest.workspace, &storage, &self.scanner, None).await;
        let close = storage.close();
        let status = status?;
        close?;
        Ok(status.files_added > 0
            || status.files_modified > 0
            || status.files_deleted > 0
            || status.files_pending > 0
            || status.files_failed > 0)
    }

    pub(crate) async fn info(&self, options: InfoOptions) -> Result<InfoResult, EngineError> {
        let requested_root = resolve_root(options.root.as_deref())?;
        let requested_location = workspace_index_location(&requested_root)?;
        let Some(location) = find_nearest_workspace(&requested_root)? else {
            return Ok(unindexed_info(
                requested_location,
                WorkspaceIndexPolicy::Uninitialized,
            ));
        };
        let _lock = LockWait::new(None, None)?
            .acquire(&location.home, LockMode::Read, "info")
            .await?;
        let mut manifest = match inspect_workspace_manifest(&location.home)? {
            ManifestState::Current(manifest) => manifest,
            ManifestState::Missing => {
                return Ok(unindexed_info(
                    location,
                    WorkspaceIndexPolicy::Uninitialized,
                ));
            }
            ManifestState::RebuildRequired {
                actual_version,
                reason,
            } => {
                let mut info = unindexed_info(location, WorkspaceIndexPolicy::Enabled);
                info.compatibility = IndexCompatibility::RebuildRequired {
                    actual_version,
                    expected_version: CURRENT_INDEX_VERSION,
                    reason,
                };
                info.suggestion = Some("rebuild the index with `zg --index --rebuild`".to_owned());
                return Ok(info);
            }
        };
        self.reconcile_name(&mut manifest)?;
        let metadata_indexed = is_indexed(&manifest);
        let storage_exists = IndexStore::exists(&manifest.storage_home())?;
        let indexed = metadata_indexed && storage_exists;
        let status = if options.include_status && indexed {
            let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
                storage_path: manifest.storage_home(),
            })?;
            let status =
                get_workspace_index_status(&manifest.workspace, &storage, &self.scanner, None)
                    .await;
            let close = storage.close();
            let status = status?;
            close?;
            Some(status)
        } else {
            None
        };

        Ok(InfoResult {
            compatibility: if metadata_indexed {
                IndexCompatibility::Compatible {
                    version: CURRENT_INDEX_VERSION,
                }
            } else {
                IndexCompatibility::Unbuilt
            },
            root: location.root,
            indexed,
            index_policy: (&manifest.workspace.index).into(),
            home: location.home,
            index_path: manifest.storage_home().join("storage"),
            source: if indexed {
                InfoSource::Index
            } else {
                InfoSource::Unindexed
            },
            workspace_index: Some(workspace_info(&manifest)),
            status,
            suggestion: workspace_suggestion(&manifest, indexed),
        })
    }

    pub(crate) async fn drop_index(&self, options: &InfoOptions) -> Result<bool, EngineError> {
        let location = workspace_index_location_from_option(options.root.as_deref())?;
        let registry = self.registry()?;
        let name = registry.name_for_root(&location.root)?;
        if name.is_none() && !workspace_has_index_data(&location)? {
            return Ok(false);
        }
        if !location.root.try_exists().map_err(|error| {
            EngineError::from_io(
                format!("inspect workspace root {}", location.root.display()),
                &error,
            )
        })? {
            return registry.unregister_missing(&location.root);
        }
        let _lock = LockWait::new(None, None)?
            .acquire(&location.home, LockMode::Write, "index.drop")
            .await?;
        let registration = if let Some(name) = registry.name_for_root(&location.root)? {
            Some((name, location.root.clone()))
        } else {
            // Corrupt metadata must not prevent explicit cleanup. Valid metadata
            // also lets a moved workspace release its previous registry location.
            if let Some(manifest) = read_workspace_manifest(&location.home).ok().flatten() {
                moved_registration(&registry, &manifest)?
            } else if let Some((name, root)) =
                read_build_registration(&location.home).ok().flatten()
            {
                moved_registration_for(&registry, &name, &root, &location.root)?
            } else {
                None
            }
        };
        let has_data = workspace_has_index_data(&location)?;
        if has_data {
            reset_workspace_index(&location)?;
        }
        if let Some((name, registered_root)) = &registration {
            registry.unregister(name, registered_root)?;
        }
        Ok(has_data || registration.is_some())
    }
}

fn workspace_has_index_data(location: &WorkspaceIndexLocation) -> Result<bool, EngineError> {
    Ok(location.manifest_path.exists()
        || has_build(&location.home)
        || location.home.join("files.zvec").exists()
        || location.home.join("index.zvec").exists()
        || has_generation_storage(&location.home)?)
}

/// Check an incremental update against the previous generation. The
/// descriptor's identity is construction-time; when it disagrees with the
/// previous generation, retry against the loaded runtime's live identity
/// before refusing, so a machine whose accelerated provider persistently
/// falls back to CPU can still refresh the generation it published under
/// that live identity.
async fn check_incremental_identity(
    existing: Option<&WorkspaceManifest>,
    rebuilding: bool,
    descriptor: &mut crate::domain::IndexDescriptor,
    acquired: &[ModelRuntimeLease],
    signal: Option<tokio_util::sync::CancellationToken>,
    on_progress: Option<crate::api::index::progress::IndexProgressReporter>,
) -> Result<(), EngineError> {
    if rebuilding {
        return Ok(());
    }
    let Some(previous) = existing.and_then(|manifest| manifest.workspace.index.descriptor()) else {
        return Ok(());
    };
    let model = acquired
        .first()
        .expect("indexing acquires exactly one model");
    if let Err(error) = previous.ensure_index_compatible(descriptor)
        && error.code() == EngineError::INDEX_BACKEND_MISMATCH
    {
        model
            .prepare(
                crate::models::EmbeddingPrepareOptions {
                    signal,
                    on_progress: None,
                    ..Default::default()
                },
                on_progress.map(super::model_progress::for_index),
            )
            .await
            .map_err(ModelError::into_engine_error)?;
        if let Some(identity) = model
            .backend_identity()
            .or_else(|| model.info().backend_identity())
            && let Some(info) = descriptor.embeddings.first_mut()
        {
            info.record_backend_identity(identity);
        }
        return previous.ensure_index_compatible(descriptor);
    }
    Ok(())
}

/// Refusal for an incremental update whose runtime changed identity after
/// the storage opened. The live generation already holds vectors from both
/// runtimes; it keeps its recorded identity, and the structured error names
/// both so the caller can rebuild.
/// Record the identity of the runtime that actually produced this build's
/// vectors before the generation is published. A session that fell back to
/// CPU after the manifest target was created must not publish its
/// accelerated-provider label.
fn record_runtime_backend_identity(
    manifest: &mut WorkspaceManifest,
    identity: Option<crate::domain::model::BackendIdentity>,
) {
    let Some(identity) = identity else {
        return;
    };
    let Some(info) = manifest
        .workspace
        .index
        .descriptor()
        .and_then(|descriptor| descriptor.embeddings.first())
    else {
        return;
    };
    if info.backend.as_deref() == Some(identity.backend.as_str())
        && info.dtype.as_deref() == Some(identity.dtype.as_str())
    {
        return;
    }
    let mut updated = info.clone();
    updated.record_backend_identity(identity);
    manifest.workspace.index = IndexState::Enabled(IndexDescriptor::single(updated));
}

/// Whether an incremental run's changes advance the recorded provenance
/// (issue #105): content must have moved and every file must have succeeded —
/// a partial failure keeps the previous provenance, so status never claims a
/// commit the stored content does not reflect.
fn provenance_advances(
    files_added: usize,
    files_modified: usize,
    files_deleted: usize,
    files_failed: usize,
) -> bool {
    files_added + files_modified + files_deleted > 0 && files_failed == 0
}

/// Record the working tree's git provenance on a manifest at publication
/// (issue #105). Advisory metadata only — it never touches the embedding
/// descriptor, backend identity or model capsule. Unknown git state leaves
/// any previously recorded provenance untouched.
async fn record_provenance(manifest: &mut WorkspaceManifest, root: &Path) {
    let provenance = crate::workspace::git::read_provenance(root).await;
    if provenance.is_known() {
        manifest.provenance = Some(provenance);
    }
}

/// The completed-run state publication needs, grouped to keep the
/// publication helper's argument list small.
struct CompletedRun<'a> {
    opened_identity: Option<crate::domain::model::BackendIdentity>,
    runtime_identity: Option<crate::domain::model::BackendIdentity>,
    run_observation: &'a RunIdentityObservation,
    indexed: &'a IndexResult,
    now: u64,
    signal: Option<&'a tokio_util::sync::CancellationToken>,
}

/// Publish a completed indexing run: fresh and adopted builds publish a new
/// generation (recording the target's git provenance, issue #105); an
/// incremental update appends in place and advances the recorded provenance
/// only when the content fully changed.
async fn publish_completed_run(
    mut manifest: WorkspaceManifest,
    build: Option<WorkspaceBuild>,
    run: CompletedRun<'_>,
) -> Result<(), EngineError> {
    let CompletedRun {
        opened_identity,
        runtime_identity,
        run_observation,
        indexed,
        now,
        signal,
    } = run;
    if let Some(mut build) = build {
        if build.expected_identity.is_none() {
            // A fresh build may relabel itself: the storage schema was
            // written before the models loaded, so an accelerated provider
            // that fell back to CPU while embedding is corrected here, before
            // the generation is published. Storage handles are closed and
            // the home write lock is still held.
            record_runtime_backend_identity(&mut manifest, runtime_identity.clone());
            if opened_identity != runtime_identity {
                IndexStore::rewrite_schema(&manifest.storage_home(), manifest.embeddings())?;
            }
        }
        // An adopted seed keeps the identity it was copied with: the
        // runtime was verified against it before the copy, fallback was
        // disabled, and each batch enforced it. Relabeling here would
        // launder the seed's vectors under a different runtime.
        // Provenance (issue #105): a fresh or adopted generation records the
        // target's commit, branch and dirty flag at publication — the seed's
        // own provenance is superseded by the delta pass that just ran. A
        // build is a new generation born from the target's tree, so a
        // zero-delta adoption still records it; only failed files withhold
        // the label, because successful files remain published and the stored
        // content would not fully reflect the recorded commit.
        if indexed.files_failed == 0 {
            let provenance_root = manifest.workspace.root.clone();
            record_provenance(&mut manifest, &provenance_root).await;
        }
        // The git query above can wait on a subprocess: re-check
        // cancellation before the active generation is replaced, so a cancel
        // during that window still unwinds through the staged-build cleanup
        // (CodeRabbit review).
        if signal.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(EngineError::cancelled(
                "indexing was cancelled before publication",
            ));
        }
        build.target = manifest.clone();
        publish_build(build, now)?;
        return Ok(());
    }
    // An incremental update appends to the live generation in place.
    // The pipeline already refused any batch whose runtime identity
    // deviated before committing it; this end-of-run check is a
    // backstop for drift that bypassed the batches (for example a
    // sticky fallen-back snapshot appearing after the last batch).
    // It applies only to runs that completed at least one batch —
    // `saw_batch` is set by the first batch's identity check even
    // if that batch's files all failed — so a no-op run on an
    // up-to-date generation never refuses.
    if run_observation.saw_batch() && opened_identity != runtime_identity {
        return Err(crate::domain::model::mid_run_backend_mismatch(
            opened_identity.as_ref(),
            runtime_identity.as_ref(),
        ));
    }
    // Provenance (issue #105): an incremental run advances the recorded
    // commit only when the content actually moved and every file succeeded —
    // a partial failure keeps the previous provenance so status never claims
    // a commit the stored content does not reflect.
    if provenance_advances(
        indexed.files_added,
        indexed.files_modified,
        indexed.files_deleted,
        indexed.files_failed,
    ) {
        let provenance_root = manifest.workspace.root.clone();
        record_provenance(&mut manifest, &provenance_root).await;
    }
    manifest.record_update(now);
    write_workspace_manifest(&manifest.path, &manifest)?;
    Ok(())
}

fn index_manifest(
    location: &WorkspaceIndexLocation,
    active: Option<&WorkspaceManifest>,
    options: &IndexOptions,
    models: &[ModelRuntimeLease],
    descriptor: IndexDescriptor,
) -> Result<WorkspaceManifest, EngineError> {
    let now = epoch_millis();
    let workspace = Workspace {
        name: options
            .name
            .clone()
            .or_else(|| active.map(|value| value.workspace.name.clone()))
            .unwrap_or_else(|| workspace_name(&location.root)),
        root: location.root.clone(),
        scan: resolve_scan(active, options),
        index: IndexState::Enabled(descriptor),
        created_epoch_ms: active.map_or(now, |value| value.workspace.created_epoch_ms),
        updated_epoch_ms: now,
    };
    let runtime = models
        .iter()
        .map(|model| {
            Ok((
                model.info().model.reference(),
                embedding_runtime(active, options, model)?,
            ))
        })
        .collect::<Result<BTreeMap<_, _>, EngineError>>()?;
    let mut manifest = WorkspaceManifest::new(
        workspace,
        location.home.clone(),
        Some(CURRENT_INDEX_VERSION),
        runtime,
    )?;
    manifest.storage_generation = active.and_then(|value| value.storage_generation.clone());
    Ok(manifest)
}

impl SeedReport {
    fn from_donor(donor: &crate::workspace::seed::RankedSeed, refusal: Option<String>) -> Self {
        let provenance = donor.manifest.provenance.as_ref();
        Self {
            donor_root: donor.manifest.workspace.root.clone(),
            donor_commit: provenance.and_then(|p| p.commit.clone()),
            donor_branch: provenance.and_then(|p| p.branch.clone()),
            relation: match donor.relation {
                crate::workspace::git::CommitRelation::Same => SeedRelation::SameCommit,
                crate::workspace::git::CommitRelation::Ancestor => SeedRelation::Ancestor,
                crate::workspace::git::CommitRelation::Unrelated => SeedRelation::Unrelated,
            },
            commits_behind: match donor.relation {
                crate::workspace::git::CommitRelation::Same => Some(0),
                _ => donor.commits_behind,
            },
            files_matched: donor.divergence.matched,
            files_re_embedded: donor.divergence.added_or_modified,
            files_deleted: donor.divergence.deleted,
            divergence_permille: donor.divergence.permille(),
            copy_on_write: None,
            refusal,
        }
    }

    fn adopted(
        donor: &crate::workspace::seed::RankedSeed,
        copy: crate::workspace::seed::CowCopy,
    ) -> Self {
        let mut report = Self::from_donor(donor, None);
        report.copy_on_write = Some(copy.is_copy_on_write());
        report
    }

    fn refused(donor: &crate::workspace::seed::RankedSeed) -> Self {
        Self::from_donor(donor, Some(crate::workspace::seed::refusal_reason(donor)))
    }
}

impl Default for WorkspaceIndexService {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for WorkspaceIndexService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkspaceIndexService")
            .field("scanner", &self.scanner)
            .finish_non_exhaustive()
    }
}

/// Where a language-profile model came from: a per-language route the user
/// configured (`defaults.embeddingsByLanguage`), the closest seed donor
/// (issue #105), or the compiled measured table. The distinction matters for
/// precedence: a configured route is a user setting and outranks the global
/// default, while a donor and the compiled table stay fallbacks below it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelSignal {
    Configured(String),
    Donor(String),
    Measured(&'static str),
}

impl ModelSignal {
    fn reference(&self) -> &str {
        match self {
            Self::Configured(reference) | Self::Donor(reference) => reference,
            Self::Measured(reference) => reference,
        }
    }
}

/// Chooses the model for a workspace that has no model of its own yet.
///
/// A workspace embeds text with one model, so a polyglot repository has to be
/// served by a single choice. A configured per-language route wins, then the
/// dominant source language picks its measured best model, and the other
/// languages stay indexed under it. Explicit requests, a stored model, and a
/// configured global default all win over the compiled inference; only a fresh
/// workspace with no other signal is profiled. A configured route is itself a
/// user signal, so the profile runs even when a global default exists, and it
/// also outranks seed-donor inheritance. A donor is itself adopted only when no
/// configured global default wins, so `defaults.embedding` keeps its base
/// precedence over donor adoption.
#[allow(clippy::too_many_arguments)]
async fn dominant_language_model(
    scanner: &dyn WorkspaceScannerPort,
    config: &serde_json::Value,
    existing: Option<&WorkspaceManifest>,
    options: &IndexOptions,
    root: &Path,
    scan: &crate::domain::ScanRules,
    selection: &crate::file_selection::GlobMatcher,
    donor_model: Option<String>,
) -> Result<Option<ModelSignal>, EngineError> {
    if options.embedding.is_some() || existing.and_then(|manifest| manifest.embedding()).is_some() {
        return Ok(None);
    }
    let configured = crate::config::string(config, &["defaults", "embedding"]);
    let configured_default = configured_default_wins(configured.as_deref(), options.implicit);
    let has_routes = crate::config::has_language_routes(config);
    // A configured route can only be evaluated after profiling, so it keeps the
    // profile pass alive even when a global default would otherwise decide.
    if configured_default && !has_routes {
        return Ok(None);
    }
    // Donor-model adoption (issue #105): a workspace with no model signal of
    // its own inherits the closest donor's model, so the seed's vectors stay
    // reusable. A local donor always qualifies; a remote donor model only on
    // an explicit build that already carries remote authorization — implicit
    // builds never select remote models, and an unauthorized remote donor
    // falls back to the language profile rather than failing the request.
    // Adoption also requires that no configured global default wins
    // (docs/07-embedding.md: donors apply to a workspace with no configured
    // default), so `defaults.embedding` keeps outranking a donor. A configured
    // per-language route is a user setting and outranks the donor too, so with
    // routes configured the profile runs first and the donor is reconsidered
    // after it; without routes the donor short-circuits the profile pass.
    let donor = donor_model.filter(|donor| {
        donor.starts_with("local/")
            || (!options.implicit
                && (options.allow_remote || !options.authorized_remote.is_empty()))
    });
    if !has_routes && let Some(donor) = donor.clone().filter(|_| !configured_default) {
        return Ok(Some(ModelSignal::Donor(donor)));
    }

    let language = language_from_scan(scanner, options, root, scan, selection).await?;
    if let Some(route) = language
        .as_ref()
        .and_then(|language| crate::config::language_route(config, language.config_key()))
    {
        return Ok(Some(ModelSignal::Configured(route)));
    }
    if let Some(donor) = donor.filter(|_| !configured_default) {
        return Ok(Some(ModelSignal::Donor(donor)));
    }
    if configured_default {
        return Ok(None);
    }
    Ok(language.map(|language| ModelSignal::Measured(language.preferred_model())))
}

/// Scans the workspace and maps its file profile to a model. Split from the
/// configuration gate so the scanner-to-profile path is testable.
async fn language_from_scan(
    scanner: &dyn WorkspaceScannerPort,
    options: &IndexOptions,
    root: &Path,
    scan: &crate::domain::ScanRules,
    selection: &crate::file_selection::GlobMatcher,
) -> Result<Option<super::language_profile::CodeLanguage>, EngineError> {
    let root_spec = crate::file_selection::ScanPolicy::root_spec(root, scan)?;
    let snapshot = scanner
        .discover(
            &ScanRequest {
                roots: vec![root_spec],
                scope_paths: Vec::new(),
            },
            &TaskControl::new(options.signal.clone().unwrap_or_default()),
        )
        .await
        .map_err(super::pipeline::map_host_error)?;

    Ok(profile_language(
        snapshot
            .files
            .into_iter()
            .map(|file| (file.relative_path, file.size_bytes)),
        selection,
    ))
}

/// Reports whether a configured default will decide this build, making the
/// language profile irrelevant. An implicit build ignores a remote default
/// (implicit builds never select remote models), so profiling still applies.
fn configured_default_wins(configured: Option<&str>, implicit: bool) -> bool {
    configured.is_some_and(|reference| !implicit || reference.starts_with("local/"))
}

/// Selects a model from a file listing. Split out from the scanner call so the
/// weighting and glob filtering are testable without a workspace.
#[cfg(test)]
fn profile_model(
    files: impl IntoIterator<Item = (PathBuf, u64)>,
    selection: &crate::file_selection::GlobMatcher,
) -> Option<&'static str> {
    profile_language(files, selection).map(super::language_profile::CodeLanguage::preferred_model)
}

/// Selects the dominant mapped language from a file listing, so the caller can
/// apply a configured per-language route before falling back to the measured
/// table.
fn profile_language(
    files: impl IntoIterator<Item = (PathBuf, u64)>,
    selection: &crate::file_selection::GlobMatcher,
) -> Option<super::language_profile::CodeLanguage> {
    let mut weights = HashMap::new();
    let mut unmapped_bytes = 0_u64;
    for (path, size) in files {
        if !selection.matches_path(&path) {
            continue;
        }
        match super::language_profile::language_for_path(&path) {
            Some(language) => *weights.entry(language).or_default() += size,
            // A language with no measured preference still competes for
            // dominance: if it outweighs every mapped language, no mapping may
            // speak for the repository and the generalist applies.
            None if super::language_profile::is_source_like(&path) => unmapped_bytes += size,
            None => {}
        }
    }
    let dominant =
        super::language_profile::dominant_language(weights.iter().map(|(k, v)| (*k, *v)));
    match dominant {
        Some(language) if weights.get(&language).copied().unwrap_or_default() > unmapped_bytes => {
            Some(language)
        }
        _ => None,
    }
}

fn normalize_model_paths(options: &mut IndexOptions) -> Result<(), EngineError> {
    if let Some(cache_dir) = options
        .embedding
        .as_mut()
        .and_then(|spec| spec.cache_dir.as_mut())
    {
        *cache_dir = std::path::absolute(&*cache_dir).map_err(|error| {
            EngineError::from_io("failed to resolve model cache directory", &error)
        })?;
    }
    Ok(())
}

struct IndexModels {
    runtimes: Vec<ModelRuntimeLease>,
    descriptor: IndexDescriptor,
}

fn acquire_index_models(
    models: &ModelRuntimeManager,
    existing: Option<&WorkspaceManifest>,
    options: &IndexOptions,
    language_default: Option<&ModelSignal>,
) -> Result<IndexModels, EngineError> {
    let model = acquire_model(models, existing, options, language_default)?;
    let descriptor = IndexDescriptor::single(model.info().clone());
    descriptor.validate()?;
    Ok(IndexModels {
        runtimes: vec![model],
        descriptor,
    })
}

/// Rejects a pinned model revision: the catalog-backed runtime only supports
/// the revision it ships.
fn reject_revision_override(options: &IndexOptions) -> Result<(), EngineError> {
    if options
        .embedding
        .as_ref()
        .and_then(|embedding| embedding.revision.as_ref())
        .is_some()
    {
        return Err(EngineError::unsupported(
            "embedding revision overrides are not supported by the catalog-backed runtime",
        ));
    }
    Ok(())
}

fn acquire_model(
    models: &ModelRuntimeManager,
    existing: Option<&WorkspaceManifest>,
    options: &IndexOptions,
    language_default: Option<&ModelSignal>,
) -> Result<ModelRuntimeLease, EngineError> {
    reject_revision_override(options)?;
    let reference = embedding_reference(
        existing,
        options.embedding.as_ref(),
        language_default,
        options.implicit,
        options.suppress_environment,
    )?;
    let config = crate::config::read()?;
    let local = reference.starts_with("local/");
    if (!local && options.device.is_some()) || (local && options.endpoint.is_some()) {
        return Err(EngineError::invalid_argument(
            "device requires a local model; endpoint requires a remote model",
        ));
    }
    let existing_runtime =
        existing.and_then(|manifest| manifest.embedding_runtimes.get(&reference));
    let api_key = if local {
        None
    } else {
        options
            .api_key
            .clone()
            .or_else(|| existing_runtime.and_then(|runtime| runtime.api_key.clone()))
            .or_else(|| {
                crate::config::string(
                    &config,
                    &[
                        "providers",
                        reference.split('/').next().unwrap_or_default(),
                        "apiKey",
                    ],
                )
            })
            .or_else(environment_api_key)
    };
    let endpoint = options.endpoint.clone().or_else(|| {
        options
            .embedding
            .as_ref()
            .and_then(|embedding| embedding.endpoint.clone())
            .or_else(|| existing_runtime.and_then(|runtime| runtime.endpoint.clone()))
    });
    let endpoint = if local {
        endpoint
    } else {
        let endpoint = crate::authorization::remote_endpoint(&reference, endpoint.as_deref())?;
        let root = resolve_root(options.root.as_deref())?;
        crate::authorization::require_with_targets(
            &root,
            &reference,
            &endpoint,
            options.allow_remote,
            &options.authorized_remote,
        )?;
        Some(endpoint)
    };
    let device = if local {
        crate::config::runtime_device(
            &config,
            &reference,
            options.runtime_device.or(options.device).or_else(|| {
                options
                    .embedding
                    .as_ref()
                    .map(|e| e.device)
                    .filter(|device| *device != Device::Auto)
            }),
            existing_runtime.and_then(|runtime| runtime.device),
        )?
    } else {
        None
    };
    models
        .acquire(ModelRuntimeRequest::new(
            reference.clone(),
            ModelConfig {
                api_key,
                endpoint,
                cache_dir: crate::config::model_cache(
                    &config,
                    options
                        .model_cache
                        .clone()
                        .or_else(|| options.embedding.as_ref().and_then(|e| e.cache_dir.clone())),
                    existing_runtime.and_then(|runtime| runtime.cache_dir.clone()),
                ),
                device,
            },
            options.embedding_concurrency,
        ))
        .map_err(ModelError::into_engine_error)
}

/// Reports whether the configured local model can decide this build's model,
/// i.e. the build is implicit and nothing explicit or stored already wins.
fn needs_implicit_fallback(implicit: bool, has_requested: bool, has_stored: bool) -> bool {
    implicit && !has_requested && !has_stored
}

pub(crate) fn embedding_reference(
    existing: Option<&WorkspaceManifest>,
    requested: Option<&EmbeddingModelSpec>,
    language_default: Option<&ModelSignal>,
    implicit: bool,
    suppress_environment: bool,
) -> Result<String, EngineError> {
    let config = crate::config::read()?;
    // An implicit build may use a configured local model, but never a remote
    // one, and a stored model still outranks both. Resolving it as a fallback
    // rather than as an explicit request keeps a refresh of an existing index
    // on its stored model. Only resolve it when it can decide the outcome, so
    // an unusable configured value cannot fail a request that names its model.
    let has_stored = existing.and_then(|manifest| manifest.embedding()).is_some();
    let implicit_local = if needs_implicit_fallback(implicit, requested.is_some(), has_stored) {
        if suppress_environment {
            crate::config::implicit_local_default()?
        } else {
            crate::config::implicit_embedding_override()?
        }
    } else {
        None
    };
    // A configured per-language route is a user setting, like the global
    // default, so it outranks that default; a donor and the measured table are
    // inference and stay fallbacks below both. Implicit builds take the route
    // through `fallback` — ahead of the local global default (`implicit_local`)
    // but never as a remote-capable `global_default` — because a remote global
    // default must never decide an implicit build.
    let (global_default, language_fallback) = language_precedence(
        language_default,
        crate::config::string(&config, &["defaults", "embedding"]).as_deref(),
        implicit_local.as_deref(),
        implicit,
    );
    resolve_embedding_reference(ResolveEmbeddingReferenceOptions {
        explicit: requested.map(|embedding| embedding.reference.clone()),
        existing: existing
            .and_then(|manifest| manifest.embedding())
            .map(|embedding| embedding.model.reference()),
        global_default,
        // An empty map suppresses ZVEC_GREP_EMBEDDING for implicit builds,
        // which must never select a remote model on their own.
        environment: implicit.then(std::collections::HashMap::new),
        fallback: Some(language_fallback.unwrap_or_else(|| DEFAULT_LOCAL_EMBEDDING.to_owned())),
    })
    .map_err(ModelError::into_engine_error)?
    .ok_or_else(|| EngineError::internal("default embedding model is not configured"))
}

/// Splits a language signal into the two resolver slots it can occupy.
///
/// Returns `(global_default, fallback)`. An explicit build gets the configured
/// route in the `global_default` slot so it outranks `defaults.embedding`; a
/// donor or a measured table model never takes that slot, so they stay below
/// the configured default and above the compiled default. An implicit build
/// never accepts a configured `global_default` (it may be remote), so its
/// route goes to the fallback slot instead — first in that slot, ahead of the
/// configured local default (`implicit_local`), the donor, and the measured
/// table, in that order: a route is the user's most specific choice and must
/// win the docs' own example (a go route plus a local `defaults.embedding`
/// resolves the route, not the global default).
fn language_precedence(
    signal: Option<&ModelSignal>,
    configured_default: Option<&str>,
    implicit_local: Option<&str>,
    implicit: bool,
) -> (Option<String>, Option<String>) {
    let route = signal.and_then(|signal| match signal {
        ModelSignal::Configured(reference) => Some(reference.clone()),
        _ => None,
    });
    let donor = signal.and_then(|signal| match signal {
        ModelSignal::Donor(reference) => Some(reference.clone()),
        _ => None,
    });
    let measured = signal.and_then(|signal| match signal {
        ModelSignal::Measured(reference) => Some((*reference).to_owned()),
        _ => None,
    });
    let global_default = (!implicit)
        .then(|| {
            route
                .clone()
                .or_else(|| configured_default.map(str::to_owned))
        })
        .flatten();
    let fallback = if implicit {
        route
            .or_else(|| implicit_local.map(str::to_owned))
            .or(donor)
            .or(measured)
    } else {
        donor.or(measured)
    };
    (global_default, fallback)
}

pub(in crate::pipelines) fn environment_api_key() -> Option<String> {
    ["ZVEC_GREP_API_KEY", "DASHSCOPE_API_KEY", "QWEN_API_KEY"]
        .into_iter()
        .find_map(|name| {
            env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

pub(in crate::pipelines) fn assert_embedding_compatible(
    existing: Option<&WorkspaceManifest>,
    model: &ModelRuntimeLease,
) -> Result<(), EngineError> {
    let Some(existing) = existing.filter(|manifest| is_indexed(manifest)) else {
        return Ok(());
    };
    let schema = existing
        .embeddings()
        .iter()
        .find(|schema| schema.model.reference() == model.info().model.reference())
        .ok_or_else(|| {
            EngineError::invalid_argument(
                "model is not part of the workspace index; rebuild the index",
            )
        })?;
    // The capsule comes from the construction-time info; the identity is
    // checked against the runtime's live execution path, because a loaded
    // session that fell back to another provider must be compared by what it
    // now uses, not by what its device requested.
    schema.ensure_model_compatible(model.info())?;
    let current = model
        .backend_identity()
        .or_else(|| model.info().backend_identity());
    schema.ensure_backend_compatible(current.as_ref())
}

fn resolve_scan(
    existing: Option<&WorkspaceManifest>,
    options: &IndexOptions,
) -> crate::domain::ScanRules {
    let mut scan = if options.reset_paths {
        crate::domain::ScanRules::default()
    } else {
        existing.map_or_else(crate::domain::ScanRules::default, |manifest| {
            manifest.workspace.scan.clone()
        })
    };
    options.scan.apply(&mut scan);
    scan
}

fn embedding_runtime(
    existing: Option<&WorkspaceManifest>,
    options: &IndexOptions,
    model: &ModelRuntimeLease,
) -> Result<ModelConfig, EngineError> {
    let current = existing
        .and_then(|manifest| {
            manifest
                .embedding_runtimes
                .get(&model.info().model.reference())
                .cloned()
        })
        .unwrap_or_default();
    let config = crate::config::read()?;
    if model.info().model.provider == "local" {
        let reference = format!(
            "{}/{}",
            model.info().model.provider,
            model.info().model.name
        );
        Ok(ModelConfig {
            cache_dir: crate::config::model_cache(
                &config,
                options
                    .model_cache
                    .clone()
                    .or_else(|| options.embedding.as_ref().and_then(|e| e.cache_dir.clone())),
                current.cache_dir,
            ),
            device: crate::config::runtime_device(
                &config,
                &reference,
                options.device.or_else(|| {
                    options
                        .embedding
                        .as_ref()
                        .map(|e| e.device)
                        .filter(|device| *device != Device::Auto)
                }),
                current.device,
            )?,
            ..ModelConfig::default()
        })
    } else {
        Ok(ModelConfig {
            api_key: current.api_key,
            endpoint: model.info().model.endpoint.clone().or(current.endpoint),
            device: None,
            cache_dir: None,
        })
    }
}

pub(in crate::pipelines) fn is_indexed(manifest: &WorkspaceManifest) -> bool {
    manifest.workspace.index_enabled() && manifest.index_version.is_some()
}

fn validate_workspace_root(root: &Path) -> Result<(), EngineError> {
    if !root.is_dir() {
        return Err(EngineError::invalid_argument(format!(
            "workspace root must be an existing directory: {}",
            root.display()
        )));
    }
    Ok(())
}

fn workspace_index_location_from_option(
    root: Option<&Path>,
) -> Result<WorkspaceIndexLocation, EngineError> {
    workspace_index_location(&resolve_root(root)?)
}

fn resolve_root(root: Option<&Path>) -> Result<PathBuf, EngineError> {
    let root = root
        .map_or_else(env::current_dir, |root| Ok(root.to_path_buf()))
        .map_err(|error| EngineError::from_io("failed to resolve current directory", &error))?;
    if root.is_absolute() {
        Ok(root)
    } else {
        env::current_dir()
            .map(|current| current.join(root))
            .map_err(|error| EngineError::from_io("failed to resolve workspace root", &error))
    }
}

fn workspace_name(root: &Path) -> String {
    root.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("workspace")
        .to_owned()
}

fn unindexed_info(location: WorkspaceIndexLocation, policy: WorkspaceIndexPolicy) -> InfoResult {
    InfoResult {
        compatibility: IndexCompatibility::Unbuilt,
        root: location.root,
        indexed: false,
        index_policy: policy,
        home: location.home,
        index_path: location.index_path,
        source: InfoSource::Unindexed,
        workspace_index: None,
        status: None,
        suggestion: Some("run zg --index to create a workspace index".to_owned()),
    }
}

fn workspace_suggestion(manifest: &WorkspaceManifest, indexed: bool) -> Option<String> {
    if manifest.workspace.index == IndexState::Disabled {
        Some("indexing is disabled for this workspace".to_owned())
    } else if !indexed {
        Some("workspace manifest exists but index storage is missing".to_owned())
    } else {
        None
    }
}

fn epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().try_into().unwrap_or(u64::MAX)
        })
}

fn workspace_info(manifest: &WorkspaceManifest) -> WorkspaceIndexInfo {
    WorkspaceIndexInfo::from_manifest(manifest)
}

/// Find the old registration of a physically moved workspace. The recorded root
/// also recovers a registry rename committed before the local manifest update.
fn moved_registration(
    registry: &WorkspaceRegistry,
    manifest: &WorkspaceManifest,
) -> Result<Option<(String, PathBuf)>, EngineError> {
    moved_registration_for(
        registry,
        &manifest.workspace.name,
        &manifest.recorded_root,
        &manifest.workspace.root,
    )
}

fn moved_registration_for(
    registry: &WorkspaceRegistry,
    name: &str,
    recorded_root: &Path,
    current_root: &Path,
) -> Result<Option<(String, PathBuf)>, EngineError> {
    let absent = |root: &Path| {
        root.try_exists().map(|exists| !exists).map_err(|error| {
            EngineError::from_io(
                format!("inspect original workspace {}", root.display()),
                &error,
            )
        })
    };
    if recorded_root != current_root
        && absent(recorded_root)?
        && let Some(name) = registry.name_for_root(recorded_root)?
    {
        return Ok(Some((name, recorded_root.to_path_buf())));
    }
    if let Some(root) = registry.root_for_name(name)?
        && absent(&root)?
    {
        return Ok(Some((name.to_owned(), root)));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use tempfile::tempdir;
    use zg_host_native::{ScanRequest, TaskControl, WorkspaceScannerPort};

    use super::AdoptionGate;
    use super::provenance_advances;
    use crate::api::index::result::{SeedRelation, SeedReport};
    use crate::pipelines::indexing::service::DonorMutationAfterSelection;
    use crate::workspace::lock::LockMode;
    use crate::workspace::manifest::WorkspaceManifest;

    use crate::{
        api::{
            index::{
                IndexOptions,
                options::{EmbeddingModelSpec, ScanRulesUpdate},
            },
            info::InfoOptions,
        },
        domain::{IndexState, Workspace, model::Device},
    };

    use super::{ModelRuntimeManager, WorkspaceIndexService};

    fn write_previous_index_version(
        home: &std::path::Path,
        manifest: &crate::workspace::manifest::WorkspaceManifest,
    ) {
        let mut previous = manifest.clone();
        previous.index_version = Some(super::CURRENT_INDEX_VERSION - 1);
        std::fs::write(
            home.join("manifest.json"),
            serde_json::to_vec(&previous).expect("previous manifest JSON"),
        )
        .expect("previous index metadata");
    }

    #[test]
    fn rejects_incompatible_index_versions() {
        crate::workspace::manifest::require_current_index_version(Some(
            super::CURRENT_INDEX_VERSION,
        ))
        .expect("current index");
        for version in [
            None,
            Some(0),
            Some(1),
            Some(super::CURRENT_INDEX_VERSION - 1),
            Some(super::CURRENT_INDEX_VERSION + 1),
            Some(u32::MAX),
        ] {
            let error = crate::workspace::manifest::require_current_index_version(version)
                .expect_err("incompatible index format");
            assert!(error.message().contains("rebuild the index"));
        }
    }

    #[test]
    fn selection_updates_preserve_omitted_settings_and_clear_explicit_values() {
        let directory = tempdir().expect("workspace");
        let mut manifest = crate::workspace::manifest::WorkspaceManifest::new(
            Workspace {
                name: "workspace".into(),
                root: directory.path().to_path_buf(),
                scan: crate::domain::ScanRules {
                    globs: vec!["*.rs".into()],
                    ..crate::domain::ScanRules::default()
                },
                index: IndexState::Uninitialized,
                created_epoch_ms: 0,
                updated_epoch_ms: 0,
            },
            directory.path().join(".zvec-grep"),
            None,
            std::collections::BTreeMap::new(),
        )
        .expect("manifest");
        manifest.workspace.scan.hidden = true;
        manifest.workspace.scan.max_depth = Some(3);
        let mut options = IndexOptions::default();
        assert_eq!(
            super::resolve_scan(Some(&manifest), &options),
            manifest.workspace.scan
        );
        options.scan.globs = Some(Vec::new());
        options.scan.hidden = Some(false);
        options.scan.max_depth = Some(None);
        let scan = super::resolve_scan(Some(&manifest), &options);
        assert!(scan.globs.is_empty());
        assert!(!scan.hidden);
        assert_eq!(scan.max_depth, None);
        options = IndexOptions {
            reset_paths: true,
            ..IndexOptions::default()
        };
        assert_eq!(
            super::resolve_scan(Some(&manifest), &options),
            crate::domain::ScanRules::default()
        );
    }

    #[tokio::test]
    async fn a_file_cannot_be_a_workspace_root() {
        let directory = tempdir().expect("workspace");
        let file = directory.path().join("file.txt");
        std::fs::write(&file, "text").expect("source file");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let error = service
            .index(
                &models,
                IndexOptions {
                    root: Some(file),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect_err("workspace requires a directory");
        assert!(error.message().contains("existing directory"));
        assert_eq!(models.snapshot().cached_runtimes, 0);
    }

    #[tokio::test]
    async fn reopening_a_moved_workspace_uses_its_current_root() {
        let directory = tempdir().expect("temporary directory");
        let original = directory.path().join("original");
        let moved = directory.path().join("moved");
        std::fs::create_dir(&original).expect("workspace root");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(
                &models,
                IndexOptions {
                    root: Some(original.clone()),
                    scan: ScanRulesUpdate {
                        globs: Some(vec!["*.rs".into()]),
                        ..ScanRulesUpdate::default()
                    },
                    embedding: Some(EmbeddingModelSpec {
                        reference: "local/potion-code-16m-v2".into(),
                        revision: None,
                        cache_dir: None,
                        endpoint: None,
                        device: Device::Cpu,
                    }),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect("empty workspace index");
        let before = super::read_workspace_manifest(&original.join(".zvec-grep"))
            .expect("manifest read")
            .expect("manifest");
        std::fs::rename(&original, &moved).expect("move workspace");
        let info = service
            .info(InfoOptions {
                root: Some(moved.clone()),
                include_status: true,
            })
            .await
            .expect("moved workspace info");
        let workspace = info.workspace_index.expect("workspace index");
        assert_eq!(workspace.name, before.workspace.name.as_str());
        assert_eq!(
            workspace.root,
            std::fs::canonicalize(&moved).expect("moved root")
        );
        assert_eq!(workspace.path, workspace.root.join(".zvec-grep"));
        assert_eq!(
            workspace.scan.globs,
            vec![crate::domain::GlobRule::from("*.rs")]
        );
        assert_eq!(info.status.expect("status").files_scanned, 0);
        service
            .index(
                &models,
                IndexOptions {
                    root: Some(moved.clone()),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect("update moved workspace");
        let after = super::read_workspace_manifest(&moved.join(".zvec-grep"))
            .expect("manifest read")
            .expect("manifest");
        assert_eq!(after.workspace.name, before.workspace.name);
        assert_eq!(after.workspace.scan, before.workspace.scan);
        assert_eq!(after.workspace.root, moved);
        assert_eq!(
            service
                .registry()
                .expect("registry")
                .root_for_name(&before.workspace.name)
                .expect("registered move"),
            Some(std::fs::canonicalize(&moved).expect("moved root"))
        );
        models.close();
    }

    #[tokio::test]
    async fn dropping_a_missing_index_is_an_idempotent_no_op() {
        let directory = tempdir().expect("temporary directory");

        assert!(
            !WorkspaceIndexService::with_test_registry()
                .drop_index(&InfoOptions {
                    root: Some(directory.path().to_path_buf()),
                    include_status: false,
                })
                .await
                .expect("missing index should be an idempotent no-op")
        );
    }

    #[tokio::test]
    async fn dropping_orphaned_generation_storage_does_not_require_a_manifest() {
        let directory = tempdir().expect("workspace");
        let home = directory.path().join(".zvec-grep");
        let storage = home
            .join("generations")
            .join(uuid::Uuid::new_v4().to_string())
            .join("storage");
        std::fs::create_dir_all(&storage).expect("orphaned generation");
        let service = WorkspaceIndexService::with_test_registry();
        let options = InfoOptions {
            root: Some(directory.path().to_path_buf()),
            include_status: false,
        };
        assert!(!home.join("manifest.json").exists());
        assert!(!home.join("build.json").exists());
        assert!(
            service
                .drop_index(&options)
                .await
                .expect("drop orphaned storage")
        );
        assert!(!storage.exists());
        assert!(home.join("generations").is_dir());
        assert!(
            !service
                .drop_index(&options)
                .await
                .expect("empty container is not an index")
        );
    }

    #[tokio::test]
    async fn cancellation_discards_stage_and_normal_index_keeps_active_storage() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let options = empty_index_options(directory.path());
        service
            .index(&models, options.clone())
            .await
            .expect("initial index");
        let home = directory.path().join(".zvec-grep");
        let active = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        let signal = tokio_util::sync::CancellationToken::new();
        signal.cancel();
        service
            .index(
                &models,
                IndexOptions {
                    rebuild: true,
                    signal: Some(signal),
                    ..options.clone()
                },
            )
            .await
            .expect_err("cancelled rebuild");
        assert_eq!(
            super::read_workspace_manifest(&home).expect("manifest"),
            Some(active.clone())
        );
        assert!(active.storage_home().join("storage").exists());
        assert!(!super::has_build(&home));
        let refresh = crate::pipelines::indexed_search::service::refresh_options(
            &crate::api::context::ContextOptions::default(),
            directory.path().to_path_buf(),
        );
        service
            .index(&models, refresh)
            .await
            .expect("ordinary refresh updates active index");
        let updated = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        assert_eq!(updated.storage_generation, active.storage_generation);
        assert_eq!(updated.workspace.name, active.workspace.name);
        assert!(active.storage_home().exists());
        service
            .index(
                &models,
                IndexOptions {
                    rebuild: true,
                    ..options
                },
            )
            .await
            .expect("fresh rebuild");
        let rebuilt = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        assert_ne!(rebuilt.storage_generation, active.storage_generation);
        assert!(!active.storage_home().exists());
        models.close();
    }

    #[tokio::test]
    async fn search_device_override_does_not_persist_in_manifest() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("initial index");
        let home = directory.path().join(".zvec-grep");
        let mut manifest = super::read_workspace_manifest(&home)
            .expect("read")
            .expect("manifest");
        for runtime in manifest.embedding_runtimes.values_mut() {
            runtime.device = Some(Device::Auto);
        }
        super::write_workspace_manifest(&home, &manifest).expect("save automatic device");
        let request = crate::api::context::ContextOptions {
            device: Some(Device::Cpu),
            ..Default::default()
        };
        let options = crate::pipelines::indexed_search::service::refresh_options(
            &request,
            directory.path().to_path_buf(),
        );
        service.index(&models, options).await.expect("refresh");
        let refreshed = super::read_workspace_manifest(&home)
            .expect("read")
            .expect("manifest");
        assert_eq!(refreshed.embedding_runtimes, manifest.embedding_runtimes);
        service
            .index(
                &models,
                IndexOptions {
                    root: Some(directory.path().to_path_buf()),
                    device: Some(Device::Cpu),
                    ..Default::default()
                },
            )
            .await
            .expect("explicit configuration update");
        let configured = super::read_workspace_manifest(&home)
            .expect("read")
            .expect("manifest");
        assert!(
            configured
                .embedding_runtimes
                .values()
                .all(|runtime| runtime.device == Some(Device::Cpu))
        );
        models.close();
    }

    #[tokio::test]
    async fn abandoned_rebuild_does_not_change_normal_index_settings_or_storage() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let options = empty_index_options(directory.path());
        service
            .index(&models, options.clone())
            .await
            .expect("initial index");
        let home = directory.path().join(".zvec-grep");
        let active = super::read_workspace_manifest(&home)
            .expect("read")
            .expect("active");
        let mut target = active.clone();
        target.workspace.scan.globs.push("*.rs".into());
        target
            .embedding_runtimes
            .values_mut()
            .next()
            .expect("runtime")
            .endpoint = Some("https://abandoned.test/embeddings".into());
        let abandoned = super::prepare_build(target).expect("crashed build");
        std::fs::write(
            abandoned.target.storage_home().join("checkpoint"),
            "discard me",
        )
        .expect("checkpoint");
        service
            .index(&models, options.clone())
            .await
            .expect("ordinary index uses active settings");
        let updated = super::read_workspace_manifest(&home)
            .expect("read")
            .expect("active");
        assert_eq!(updated.storage_generation, active.storage_generation);
        assert_eq!(updated.workspace.scan, active.workspace.scan);
        assert_eq!(updated.embedding_runtimes, active.embedding_runtimes);
        assert!(!abandoned.target.storage_home().exists());
        assert!(!super::has_build(&home));
        models.close();
    }

    #[tokio::test]
    async fn explicit_rebuild_starts_over_even_after_recovering_a_publication() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let options = empty_index_options(directory.path());
        service
            .index(&models, options.clone())
            .await
            .expect("initial index");
        let home = directory.path().join(".zvec-grep");
        let active = super::read_workspace_manifest(&home)
            .expect("read")
            .expect("active");
        let published = super::prepare_build(active.clone()).expect("build");
        std::fs::create_dir(published.target.storage_home().join("storage"))
            .expect("completed storage");
        super::write_workspace_manifest(&home, &published.target)
            .expect("commit before simulated crash");
        service
            .index(
                &models,
                IndexOptions {
                    rebuild: true,
                    ..options
                },
            )
            .await
            .expect("fresh explicit rebuild");
        let rebuilt = super::read_workspace_manifest(&home)
            .expect("read")
            .expect("active");
        assert_ne!(
            rebuilt.storage_generation,
            published.target.storage_generation
        );
        assert!(!active.storage_home().exists());
        assert!(!published.target.storage_home().exists());
        assert!(rebuilt.storage_home().join("storage").exists());
        assert!(!super::has_build(&home));
        models.close();
    }

    #[tokio::test]
    async fn failed_checkpoint_does_not_publish_an_incomplete_rebuild() {
        let directory = tempdir().expect("workspace");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let options = empty_index_options(directory.path());
        service
            .index(&models, options.clone())
            .await
            .expect("initial index");
        let home = directory.path().join(".zvec-grep");
        let active = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        service.fail_index_completion = true;
        let error = service
            .index(
                &models,
                IndexOptions {
                    rebuild: true,
                    ..options
                },
            )
            .await
            .expect_err("checkpoint fails");
        assert!(error.message().contains("checkpoint"));
        assert_eq!(
            super::read_workspace_manifest(&home).expect("manifest"),
            Some(active.clone())
        );
        assert!(active.storage_home().join("storage").exists());
        assert!(!super::has_build(&home));
        // The unchanged active index does not need a query-driven refresh.
        let location = super::workspace_index_location(directory.path()).expect("location");
        assert!(
            !service
                .workspace_needs_refresh(
                    &location,
                    &super::LockWait::new(None, None).expect("wait")
                )
                .await
                .expect("refresh decision")
        );
        assert!(
            service
                .drop_index(&InfoOptions {
                    root: Some(directory.path().to_path_buf()),
                    include_status: false
                })
                .await
                .expect("drop incomplete build")
        );
        assert!(!super::has_build(&home));
        assert!(!active.storage_home().exists());
        models.close();
    }

    #[test]
    fn implicit_fallback_only_decides_when_nothing_else_does() {
        // The configured local model may decide an implicit build only when no
        // explicit model was requested and no index model is stored. This is
        // the arm that keeps a daemon refresh on its existing model.
        assert!(super::needs_implicit_fallback(true, false, false));
        assert!(!super::needs_implicit_fallback(false, false, false));
        assert!(
            !super::needs_implicit_fallback(true, true, false),
            "an explicit request wins"
        );
        assert!(
            !super::needs_implicit_fallback(true, false, true),
            "a stored index model wins"
        );
    }

    #[test]
    fn a_configured_default_only_suppresses_profiling_when_it_will_be_used() {
        assert!(!super::configured_default_wins(None, true));
        assert!(super::configured_default_wins(
            Some("local/all-minilm-l6-v2"),
            true
        ));
        assert!(super::configured_default_wins(
            Some("local/all-minilm-l6-v2"),
            false
        ));
        assert!(
            !super::configured_default_wins(Some("qwen/text-embedding-v4"), true),
            "an implicit build ignores a remote default and still profiles"
        );
        assert!(super::configured_default_wins(
            Some("qwen/text-embedding-v4"),
            false
        ));
    }

    struct PythonWorkspace;

    #[async_trait::async_trait]
    impl WorkspaceScannerPort for PythonWorkspace {
        async fn discover(
            &self,
            _request: &ScanRequest,
            _control: &TaskControl,
        ) -> Result<zg_host_native::ScanSnapshot, zg_host_native::HostError> {
            Ok(zg_host_native::ScanSnapshot {
                files: vec![zg_host_native::DiscoveredFile {
                    root: PathBuf::from("/repo"),
                    relative_path: PathBuf::from("src/task.py"),
                    size_bytes: 900,
                    modified_epoch_ms: None,
                    source_fingerprint: String::new(),
                }],
                ..zg_host_native::ScanSnapshot::default()
            })
        }

        async fn read_batch(
            &self,
            _request: &zg_host_native::ReadBatchRequest,
            _control: &TaskControl,
        ) -> Result<Vec<zg_host_native::SourceFile>, zg_host_native::HostError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_python_dominant_workspace_selects_e5_small() {
        // End-to-end scan -> profile -> model for a workspace whose only source
        // file is Python, without acquiring or downloading a model.
        let directory = tempdir().expect("profile root");
        let selection =
            crate::file_selection::GlobMatcher::new(directory.path(), &[]).expect("matcher");
        let options = IndexOptions {
            implicit: true,
            ..IndexOptions::default()
        };
        let scan = crate::domain::ScanRules::default();
        assert_eq!(
            super::language_from_scan(
                &PythonWorkspace,
                &options,
                directory.path(),
                &scan,
                &selection,
            )
            .await
            .expect("language model")
            .map(super::super::language_profile::CodeLanguage::preferred_model),
            Some("local/multilingual-e5-small")
        );
    }

    struct GoWorkspace;

    #[async_trait::async_trait]
    impl WorkspaceScannerPort for GoWorkspace {
        async fn discover(
            &self,
            _request: &ScanRequest,
            _control: &TaskControl,
        ) -> Result<zg_host_native::ScanSnapshot, zg_host_native::HostError> {
            Ok(zg_host_native::ScanSnapshot {
                files: vec![zg_host_native::DiscoveredFile {
                    root: PathBuf::from("/repo"),
                    relative_path: PathBuf::from("cmd/server.go"),
                    size_bytes: 900,
                    modified_epoch_ms: None,
                    source_fingerprint: String::new(),
                }],
                ..zg_host_native::ScanSnapshot::default()
            })
        }

        async fn read_batch(
            &self,
            _request: &zg_host_native::ReadBatchRequest,
            _control: &TaskControl,
        ) -> Result<Vec<zg_host_native::SourceFile>, zg_host_native::HostError> {
            Ok(Vec::new())
        }
    }

    /// End-to-end scan -> dominant language -> configured route: a go-dominant
    /// workspace with a `defaults.embeddingsByLanguage.go` route resolves the
    /// route even when a local `defaults.embedding` global default exists, on
    /// an implicit build. This exercises the feature no CI lane configures.
    #[tokio::test]
    async fn a_route_resolves_end_to_end_for_a_go_workspace() {
        let directory = tempdir().expect("profile root");
        let selection =
            crate::file_selection::GlobMatcher::new(directory.path(), &[]).expect("matcher");
        let options = IndexOptions {
            implicit: true,
            ..IndexOptions::default()
        };
        let scan = crate::domain::ScanRules::default();
        let config = serde_json::json!({
            "version": 1,
            "defaults": {
                "embedding": "local/gte-modernbert-base",
                "embeddingsByLanguage": {"go": "local/all-minilm-l6-v2-mlx"}
            }
        });
        assert_eq!(
            super::dominant_language_model(
                &GoWorkspace,
                &config,
                None,
                &options,
                directory.path(),
                &scan,
                &selection,
                None,
            )
            .await
            .expect("language model"),
            Some(super::ModelSignal::Configured(
                "local/all-minilm-l6-v2-mlx".to_owned()
            ))
        );
    }

    /// A go-dominant workspace without a route keeps the measured table, and a
    /// seed donor without a configured default is adopted; with a configured
    /// default the donor yields to it (base precedence, docs/07-embedding.md).
    #[tokio::test]
    async fn donor_adoption_yields_to_a_configured_default_but_wins_without_one() {
        let directory = tempdir().expect("profile root");
        let selection =
            crate::file_selection::GlobMatcher::new(directory.path(), &[]).expect("matcher");
        let scan = crate::domain::ScanRules::default();
        let options = IndexOptions::default();
        let with_default = serde_json::json!({
            "version": 1,
            "defaults": {"embedding": "local/gte-modernbert-base"}
        });
        assert_eq!(
            super::dominant_language_model(
                &GoWorkspace,
                &with_default,
                None,
                &options,
                directory.path(),
                &scan,
                &selection,
                Some("local/all-minilm-l6-v2".to_owned()),
            )
            .await
            .expect("language model"),
            None,
            "a configured global default suppresses donor adoption (base precedence)"
        );
        let without_default = serde_json::json!({"version": 1});
        assert_eq!(
            super::dominant_language_model(
                &GoWorkspace,
                &without_default,
                None,
                &options,
                directory.path(),
                &scan,
                &selection,
                Some("local/all-minilm-l6-v2".to_owned()),
            )
            .await
            .expect("language model"),
            Some(super::ModelSignal::Donor(
                "local/all-minilm-l6-v2".to_owned()
            ))
        );
    }

    #[test]
    fn profile_model_picks_the_dominant_language() {
        let directory = tempdir().expect("profile root");
        let selection =
            crate::file_selection::GlobMatcher::new(directory.path(), &[]).expect("matcher");
        let files = [
            (PathBuf::from("pkg/validate.py"), 900),
            (PathBuf::from("cmd/main.rs"), 100),
            (PathBuf::from("README.md"), 5_000),
        ];
        assert_eq!(
            super::profile_model(files, &selection),
            Some("local/multilingual-e5-small")
        );
    }

    #[test]
    fn an_unmapped_majority_language_falls_back_to_the_generalist() {
        let directory = tempdir().expect("profile root");
        let selection =
            crate::file_selection::GlobMatcher::new(directory.path(), &[]).expect("matcher");
        // C++ outweighs Python, and no mapping exists for C++: no language may
        // speak for the repository.
        let cpp_majority = [
            (PathBuf::from("src/engine.cpp"), 100_000),
            (PathBuf::from("tools/task.py"), 1_000),
        ];
        assert_eq!(super::profile_model(cpp_majority, &selection), None);
        // The same listing with the majority mapped still selects.
        let python_majority = [
            (PathBuf::from("src/engine.cpp"), 1_000),
            (PathBuf::from("tools/task.py"), 100_000),
        ];
        assert_eq!(
            super::profile_model(python_majority, &selection),
            Some("local/multilingual-e5-small")
        );
    }

    #[test]
    fn a_configured_route_outranks_the_global_default() {
        let route = super::ModelSignal::Configured("local/all-minilm-l6-v2-mlx".to_owned());
        let (global_default, fallback) = super::language_precedence(
            Some(&route),
            Some("local/gte-modernbert-base"),
            None,
            false,
        );
        assert_eq!(
            global_default.as_deref(),
            Some("local/all-minilm-l6-v2-mlx"),
            "a user route is more specific than the user default"
        );
        assert_eq!(fallback, None);
    }

    #[test]
    fn the_measured_table_stays_below_the_global_default() {
        let measured = super::ModelSignal::Measured("local/gte-modernbert-base");
        let (global_default, fallback) = super::language_precedence(
            Some(&measured),
            Some("local/multilingual-e5-small"),
            None,
            false,
        );
        assert_eq!(
            global_default.as_deref(),
            Some("local/multilingual-e5-small"),
            "compiled inference must not outrank a configured default"
        );
        assert_eq!(
            fallback.as_deref(),
            Some("local/gte-modernbert-base"),
            "the table remains the last resort"
        );
    }

    #[test]
    fn a_donor_never_takes_the_global_default_slot() {
        let donor = super::ModelSignal::Donor("local/all-minilm-l6-v2".to_owned());
        let (global_default, fallback) = super::language_precedence(
            Some(&donor),
            Some("local/gte-modernbert-base"),
            None,
            false,
        );
        assert_eq!(
            global_default.as_deref(),
            Some("local/gte-modernbert-base"),
            "donor inheritance must not outrank the configured default (base precedence)"
        );
        assert_eq!(
            fallback.as_deref(),
            Some("local/all-minilm-l6-v2"),
            "the donor stays a fallback below the configured default"
        );
    }

    #[test]
    fn an_implicit_build_takes_the_route_without_a_global_default() {
        let route = super::ModelSignal::Configured("local/all-minilm-l6-v2-mlx".to_owned());
        let (global_default, fallback) =
            super::language_precedence(Some(&route), Some("remote/some-model"), None, true);
        assert_eq!(
            global_default, None,
            "an implicit build must not accept a configured default"
        );
        assert_eq!(
            fallback.as_deref(),
            Some("local/all-minilm-l6-v2-mlx"),
            "the local route still applies through the fallback slot"
        );
    }

    /// The docs' own example: a go route plus a *local* `defaults.embedding`
    /// must resolve the route on an implicit build. This is the regression the
    /// original ordering (`implicit_local.or(route)`) shipped: the local global
    /// default silently won over the configured route.
    #[test]
    fn an_implicit_build_takes_the_route_over_a_local_global_default() {
        let route = super::ModelSignal::Configured("local/all-minilm-l6-v2-mlx".to_owned());
        let (global_default, fallback) = super::language_precedence(
            Some(&route),
            Some("local/gte-modernbert-base"),
            Some("local/gte-modernbert-base"),
            true,
        );
        assert_eq!(
            global_default, None,
            "an implicit build must not accept a configured default"
        );
        assert_eq!(
            fallback.as_deref(),
            Some("local/all-minilm-l6-v2-mlx"),
            "the route outranks the local global default on an implicit build"
        );
    }

    #[test]
    fn an_implicit_build_without_a_route_keeps_the_local_global_default() {
        let measured = super::ModelSignal::Measured("local/gte-modernbert-base");
        let (global_default, fallback) = super::language_precedence(
            Some(&measured),
            Some("local/gte-modernbert-base"),
            Some("local/gte-modernbert-base"),
            true,
        );
        assert_eq!(global_default, None);
        assert_eq!(
            fallback.as_deref(),
            Some("local/gte-modernbert-base"),
            "without a route the implicit local default decides before the table"
        );
    }

    #[test]
    fn no_signal_and_no_default_resolves_nothing() {
        assert_eq!(
            super::language_precedence(None, None, None, false),
            (None, None)
        );
        assert_eq!(
            super::language_precedence(None, None, None, true),
            (None, None)
        );
    }

    #[test]
    fn profile_model_ties_and_unmapped_files_fall_back() {
        let directory = tempdir().expect("profile root");
        let selection =
            crate::file_selection::GlobMatcher::new(directory.path(), &[]).expect("matcher");
        let tied = [(PathBuf::from("a.rs"), 500), (PathBuf::from("b.java"), 500)];
        assert_eq!(super::profile_model(tied, &selection), None);
        let unmapped = [(PathBuf::from("notes.txt"), 10_000)];
        assert_eq!(super::profile_model(unmapped, &selection), None);
        // None falls back to the generalist default.
        assert_eq!(super::DEFAULT_LOCAL_EMBEDDING, "local/gte-modernbert-base");
    }

    #[test]
    fn profile_model_respects_the_workspace_globs() {
        let directory = tempdir().expect("profile root");
        let selection = crate::file_selection::GlobMatcher::new(
            directory.path(),
            &[crate::domain::GlobRule {
                pattern: "!vendor/**".to_owned(),
                case_insensitive: false,
            }],
        )
        .expect("matcher");
        let files = [
            (PathBuf::from("vendor/generated.py"), 10_000),
            (PathBuf::from("cmd/main.rs"), 100),
        ];
        assert_eq!(
            super::profile_model(files, &selection),
            Some("local/jina-embeddings-v2-base-code")
        );
    }

    fn empty_index_options(root: &Path) -> IndexOptions {
        IndexOptions {
            root: Some(root.to_path_buf()),
            embedding: Some(EmbeddingModelSpec {
                reference: "local/potion-code-16m-v2".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Cpu,
            }),
            ..IndexOptions::default()
        }
    }

    async fn assert_nested_index_keeps_parent(model: &str, rebuild: bool) {
        let directory = tempdir().expect("nested workspaces");
        let root = std::fs::canonicalize(directory.path()).expect("parent root");
        let child = root.join("sub");
        std::fs::create_dir(root.join("docs")).expect("parent sources");
        std::fs::create_dir_all(child.join("src")).expect("child sources");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let mut parent_options = empty_index_options(&root);
        parent_options.embedding.as_mut().expect("model").reference =
            "local/potion-retrieval-32m".into();
        parent_options.scan.globs = Some(vec!["docs/**".into()]);
        service
            .index(&models, parent_options)
            .await
            .expect("parent index");
        let parent_home = root.join(".zvec-grep");
        let parent_bytes =
            std::fs::read(parent_home.join("manifest.json")).expect("parent manifest");
        let parent = super::read_workspace_manifest(&parent_home)
            .expect("manifest read")
            .expect("parent manifest");
        assert_eq!(
            service
                .info(InfoOptions {
                    root: Some(child.clone()),
                    include_status: false
                })
                .await
                .expect("ancestor info")
                .root,
            root
        );

        let mut options = empty_index_options(&child);
        options.embedding.as_mut().expect("model").reference = model.into();
        options.scan.globs = Some(vec!["src/**".into()]);
        options.rebuild = rebuild;
        service
            .index(&models, options)
            .await
            .expect("independent child index");
        let child_home = child.join(".zvec-grep");
        let indexed = super::read_workspace_manifest(&child_home)
            .expect("child manifest read")
            .expect("child owns its manifest");
        assert_eq!(indexed.workspace.root, child);
        assert_eq!(
            indexed.embedding().expect("child model").model.reference(),
            model
        );
        assert_eq!(
            indexed.workspace.scan.globs,
            vec![crate::domain::GlobRule::from("src/**")]
        );
        assert_eq!(
            std::fs::read(parent_home.join("manifest.json")).expect("parent manifest"),
            parent_bytes
        );
        assert!(super::IndexStore::exists(&parent.storage_home()).expect("parent storage remains"));
        assert_eq!(
            service
                .info(InfoOptions {
                    root: Some(child.clone()),
                    include_status: true
                })
                .await
                .expect("child info")
                .root,
            child
        );

        let mut incompatible = empty_index_options(&child);
        incompatible.embedding.as_mut().expect("model").reference =
            if model == "local/potion-retrieval-32m" {
                "local/potion-code-16m-v2".into()
            } else {
                "local/potion-retrieval-32m".into()
            };
        service
            .index(&models, incompatible)
            .await
            .expect_err("existing child model still requires rebuild");
        models.close();
    }

    #[tokio::test]
    async fn nested_index_with_same_model_keeps_parent() {
        assert_nested_index_keeps_parent("local/potion-retrieval-32m", false).await;
    }

    #[tokio::test]
    async fn nested_index_with_different_model_does_not_require_rebuild() {
        assert_nested_index_keeps_parent("local/potion-code-16m-v2", false).await;
    }

    #[tokio::test]
    async fn nested_index_rebuild_keeps_parent() {
        assert_nested_index_keeps_parent("local/potion-code-16m-v2", true).await;
    }

    #[tokio::test]
    async fn explicit_drop_releases_a_deleted_source_directory_without_recreating_it() {
        let directory = tempdir().expect("workspace roots");
        let deleted = directory.path().join("deleted");
        let replacement = directory.path().join("replacement");
        std::fs::create_dir(&deleted).expect("original root");
        std::fs::create_dir(&replacement).expect("replacement root");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(
                &models,
                IndexOptions {
                    name: Some("shared".into()),
                    ..empty_index_options(&deleted)
                },
            )
            .await
            .expect("original workspace owns name");
        std::fs::remove_dir_all(&deleted).expect("source directory deleted externally");
        let options = InfoOptions {
            root: Some(deleted.clone()),
            include_status: false,
        };
        assert!(
            service
                .drop_index(&options)
                .await
                .expect("drop deleted workspace")
        );
        assert!(!deleted.exists());
        assert!(
            !service
                .drop_index(&options)
                .await
                .expect("idempotent cleanup")
        );
        let name = "shared".to_owned();
        let registry = service.registry().expect("registry");
        assert_eq!(registry.root_for_name(&name).expect("released name"), None);
        service
            .index(
                &models,
                IndexOptions {
                    name: Some(name.clone()),
                    ..empty_index_options(&replacement)
                },
            )
            .await
            .expect("replacement workspace can reuse name");
        assert_eq!(
            registry.root_for_name(&name).expect("replacement owner"),
            Some(std::fs::canonicalize(&replacement).expect("replacement root"))
        );
        models.close();
    }

    #[tokio::test]
    async fn dropping_a_moved_workspace_releases_its_old_registration_before_reindexing() {
        let directory = tempdir().expect("workspace roots");
        let original = directory.path().join("original");
        let moved = directory.path().join("moved");
        let replacement = directory.path().join("replacement");
        std::fs::create_dir(&original).expect("original root");
        std::fs::create_dir(&replacement).expect("replacement root");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(
                &models,
                IndexOptions {
                    name: Some("shared".into()),
                    ..empty_index_options(&original)
                },
            )
            .await
            .expect("original workspace owns name");
        std::fs::rename(&original, &moved).expect("move without reopening index");
        assert!(
            service
                .drop_index(&InfoOptions {
                    root: Some(moved.clone()),
                    include_status: false,
                })
                .await
                .expect("drop moved workspace")
        );
        let name = "shared".to_owned();
        let registry = service.registry().expect("registry");
        assert_eq!(registry.root_for_name(&name).expect("released name"), None);
        assert!(!moved.join(".zvec-grep/manifest.json").exists());

        service
            .index(
                &models,
                IndexOptions {
                    name: Some("shared".into()),
                    ..empty_index_options(&replacement)
                },
            )
            .await
            .expect("another root can reuse the dropped name");
        assert_eq!(
            registry.root_for_name(&name).expect("new owner"),
            Some(std::fs::canonicalize(&replacement).expect("replacement root"))
        );
        models.close();
    }

    #[tokio::test]
    async fn copied_pending_first_build_cannot_steal_the_original_name() {
        let directory = tempdir().expect("workspace roots");
        let original = directory.path().join("original");
        let copy = directory.path().join("copy");
        std::fs::create_dir(&original).expect("original root");
        std::fs::create_dir_all(copy.join(".zvec-grep")).expect("copy home");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(
                &models,
                IndexOptions {
                    name: Some("shared".into()),
                    ..empty_index_options(&original)
                },
            )
            .await
            .expect("create workspace fixture");
        let home = original.join(".zvec-grep");
        let manifest = super::read_workspace_manifest(&home)
            .expect("read")
            .expect("manifest");
        super::prepare_build(manifest).expect("simulate crashed first build");
        std::fs::remove_file(home.join("manifest.json")).expect("unpublished fixture");
        let original_build = original.join(".zvec-grep/build.json");
        let original_bytes = std::fs::read(&original_build).expect("original pending build");
        assert!(!original.join(".zvec-grep/manifest.json").exists());
        std::fs::copy(&original_build, copy.join(".zvec-grep/build.json"))
            .expect("copy pending metadata");
        let error = service
            .index(
                &models,
                IndexOptions {
                    root: Some(copy.clone()),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect_err("copy cannot claim the original reservation");
        assert!(error.message().contains("already registered"));
        let registry = service.registry().expect("registry");
        assert_eq!(
            registry.root_for_name("shared").expect("original owner"),
            Some(std::fs::canonicalize(&original).expect("original root"))
        );
        assert_eq!(
            std::fs::read(original_build).expect("original build unchanged"),
            original_bytes
        );
        assert_eq!(
            registry.name_for_root(&copy).expect("copy registration"),
            None
        );
        assert!(!copy.join(".zvec-grep/manifest.json").exists());
        models.close();
    }

    #[tokio::test]
    async fn invalid_names_are_rejected_before_workspace_mutation() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let registry = service.registry().expect("registry");
        for name in ["", " project", "project/child", "project\nchild"] {
            let error = service
                .index(
                    &models,
                    IndexOptions {
                        name: Some(name.to_owned()),
                        ..empty_index_options(directory.path())
                    },
                )
                .await
                .expect_err("invalid workspace name");
            assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
            assert!(error.message().contains("workspace name"));
            assert!(!directory.path().join(".zvec-grep").exists());
            assert_eq!(
                registry.name_for_root(directory.path()).expect("registry"),
                None
            );
        }
        assert_eq!(models.snapshot().cached_runtimes, 0);
    }

    #[tokio::test]
    async fn duplicate_names_are_rejected_before_model_acquisition() {
        let directory = tempdir().expect("workspace roots");
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        std::fs::create_dir(&first).expect("first workspace");
        std::fs::create_dir(&second).expect("second workspace");
        let service = WorkspaceIndexService::with_test_registry();
        let first_models = ModelRuntimeManager::new();
        service
            .index(
                &first_models,
                IndexOptions {
                    name: Some("shared".into()),
                    ..empty_index_options(&first)
                },
            )
            .await
            .expect("first workspace owns name");

        let second_models = ModelRuntimeManager::new();
        let error = service
            .clone()
            .index(
                &second_models,
                IndexOptions {
                    name: Some("shared".into()),
                    ..empty_index_options(&second)
                },
            )
            .await
            .expect_err("second workspace cannot claim name");
        assert!(error.message().contains("shared"));
        assert!(error.message().contains("already registered"));
        assert_eq!(second_models.snapshot().cached_runtimes, 0);
        assert!(!second.join(".zvec-grep/manifest.json").exists());
        assert!(!second.join(".zvec-grep/build.json").exists());
        assert_eq!(
            service
                .registry()
                .expect("registry")
                .root_for_name("shared")
                .expect("owner"),
            Some(std::fs::canonicalize(&first).expect("first root"))
        );
        first_models.close();
        second_models.close();
    }

    #[tokio::test]
    async fn explicit_rename_preserves_generation_storage() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(
                &models,
                IndexOptions {
                    name: Some("before".into()),
                    ..empty_index_options(directory.path())
                },
            )
            .await
            .expect("initial index");
        let home = directory.path().join(".zvec-grep");
        let before = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active workspace");
        let marker = before.storage_home().join("storage/checkpoint-marker");
        std::fs::write(&marker, b"existing generation").expect("generation storage marker");
        service
            .index(
                &models,
                IndexOptions {
                    name: Some("after".into()),
                    root: Some(directory.path().to_path_buf()),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect("rename workspace");
        let after = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("renamed workspace");
        assert_eq!(after.workspace.name.as_str(), "after");
        assert_eq!(after.storage_generation, before.storage_generation);
        assert_eq!(
            after.workspace.created_epoch_ms,
            before.workspace.created_epoch_ms
        );
        assert_eq!(
            std::fs::read(&marker).expect("retained generation storage"),
            b"existing generation"
        );
        let info = service
            .info(InfoOptions {
                root: Some(directory.path().to_path_buf()),
                include_status: false,
            })
            .await
            .expect("renamed info");
        assert_eq!(info.workspace_index.expect("workspace").name, "after");
        service
            .index(
                &models,
                IndexOptions {
                    root: Some(directory.path().to_path_buf()),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect("update keeps new name");
        let updated = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("updated workspace");
        assert_eq!(updated.workspace.name, after.workspace.name);
        assert_eq!(updated.storage_generation, before.storage_generation);
        assert_eq!(
            std::fs::read(&marker).expect("retained generation storage"),
            b"existing generation"
        );
        assert_eq!(
            service
                .registry()
                .expect("registry")
                .root_for_name("before")
                .expect("released name"),
            None
        );
        models.close();
    }

    #[tokio::test]
    async fn registry_rename_is_replayed_after_manifest_update_is_interrupted() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(
                &models,
                IndexOptions {
                    name: Some("before".into()),
                    ..empty_index_options(directory.path())
                },
            )
            .await
            .expect("initial index");
        let home = directory.path().join(".zvec-grep");
        let before = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active workspace");
        service
            .registry()
            .expect("registry")
            .rename(&before.workspace.name, "replayed", directory.path())
            .expect("commit registry rename before crash");
        let info = service
            .info(InfoOptions {
                root: Some(directory.path().to_path_buf()),
                include_status: false,
            })
            .await
            .expect("info reconciles name");
        assert_eq!(info.workspace_index.expect("workspace").name, "replayed");
        assert_eq!(
            super::read_workspace_manifest(&home).expect("read-only info retained manifest"),
            Some(before.clone())
        );
        service
            .index(
                &models,
                IndexOptions {
                    root: Some(directory.path().to_path_buf()),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect("index replays rename");
        let after = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("reconciled workspace");
        assert_eq!(after.workspace.name.as_str(), "replayed");
        assert_eq!(after.storage_generation, before.storage_generation);
        models.close();
    }

    #[tokio::test]
    async fn moved_workspace_recovers_a_rename_committed_only_to_the_registry() {
        let directory = tempdir().expect("workspace roots");
        let original = directory.path().join("original");
        let moved = directory.path().join("moved");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let before = move_after_interrupted_rename(&service, &models, &original, &moved).await;
        let info = service
            .info(InfoOptions {
                root: Some(moved.clone()),
                include_status: false,
            })
            .await
            .expect("info resolves the authoritative name through the recorded old root");
        assert_eq!(info.workspace_index.expect("workspace").name, "after");
        let registry = service.registry().expect("registry");
        let new_name = "after".to_owned();
        assert_eq!(
            registry.root_for_name(&new_name).expect("read-only info"),
            Some(before.workspace.root.clone())
        );
        let home = moved.join(".zvec-grep");
        assert_eq!(
            super::read_workspace_manifest(&home)
                .expect("manifest")
                .expect("unchanged persisted name")
                .workspace
                .name,
            before.workspace.name
        );
        service
            .index(
                &models,
                IndexOptions {
                    root: Some(moved.clone()),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect("index rebinds the renamed workspace after the move");
        let after = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("reconciled workspace");
        assert_eq!(after.workspace.name, new_name);
        assert_eq!(after.storage_generation, before.storage_generation);
        assert_eq!(
            registry
                .root_for_name(&new_name)
                .expect("moved registration"),
            Some(std::fs::canonicalize(&moved).expect("moved root"))
        );
        assert_eq!(
            registry
                .root_for_name(&before.workspace.name)
                .expect("old name remains released"),
            None
        );
        models.close();
    }

    #[tokio::test]
    async fn drop_after_interrupted_rename_and_move_releases_the_authoritative_name() {
        let directory = tempdir().expect("workspace roots");
        let original = directory.path().join("original");
        let moved = directory.path().join("moved");
        let replacement = directory.path().join("replacement");
        std::fs::create_dir(&replacement).expect("replacement root");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        move_after_interrupted_rename(&service, &models, &original, &moved).await;
        assert!(
            service
                .drop_index(&InfoOptions {
                    root: Some(moved),
                    include_status: false,
                })
                .await
                .expect("drop the moved workspace before rename replay")
        );
        let registry = service.registry().expect("registry");
        let new_name = "after".to_owned();
        assert_eq!(
            registry.root_for_name(&new_name).expect("released name"),
            None
        );
        assert_eq!(
            registry
                .name_for_root(&original)
                .expect("released old root"),
            None
        );
        service
            .index(
                &models,
                IndexOptions {
                    name: Some(new_name.clone()),
                    ..empty_index_options(&replacement)
                },
            )
            .await
            .expect("another workspace can reuse the authoritative name");
        assert_eq!(
            registry.root_for_name(&new_name).expect("new owner"),
            Some(std::fs::canonicalize(&replacement).expect("replacement root"))
        );
        models.close();
    }

    async fn move_after_interrupted_rename(
        service: &WorkspaceIndexService,
        models: &ModelRuntimeManager,
        original: &Path,
        moved: &Path,
    ) -> crate::workspace::manifest::WorkspaceManifest {
        std::fs::create_dir(original).expect("original root");
        let original = std::fs::canonicalize(original).expect("canonical original root");
        service
            .index(
                models,
                IndexOptions {
                    name: Some("before".into()),
                    ..empty_index_options(&original)
                },
            )
            .await
            .expect("initial index");
        let before = super::read_workspace_manifest(&original.join(".zvec-grep"))
            .expect("manifest")
            .expect("active workspace");
        service
            .registry()
            .expect("registry")
            .rename(&before.workspace.name, "after", &original)
            .expect("commit rename before manifest update is interrupted");
        std::fs::rename(original, moved).expect("move without replaying the rename");
        before
    }

    #[tokio::test]
    async fn drop_releases_name_reserved_before_initial_model_failure() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let mut options = empty_index_options(directory.path());
        options.name = Some("reserved".into());
        options.embedding.as_mut().expect("model spec").revision = Some("unsupported".into());
        let error = service
            .index(&models, options)
            .await
            .expect_err("model acquisition fails");
        assert_eq!(error.code(), crate::EngineError::UNSUPPORTED);
        assert_eq!(models.snapshot().cached_runtimes, 0);
        let home = directory.path().join(".zvec-grep");
        assert!(!home.join("manifest.json").exists());
        assert!(!home.join("build.json").exists());
        let registry = service.registry().expect("registry");
        let name = "reserved".to_owned();
        assert_eq!(
            registry
                .name_for_root(directory.path())
                .expect("reservation"),
            Some(name.clone())
        );
        let info = InfoOptions {
            root: Some(directory.path().to_path_buf()),
            include_status: false,
        };
        assert!(
            service
                .drop_index(&info)
                .await
                .expect("drop reservation without manifest")
        );
        assert_eq!(registry.root_for_name(&name).expect("released name"), None);
        assert!(!service.drop_index(&info).await.expect("idempotent drop"));
        models.close();
    }

    #[tokio::test]
    async fn initial_build_cancellation_leaves_no_published_or_pending_index() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let signal = tokio_util::sync::CancellationToken::new();
        signal.cancel();
        service
            .index(
                &models,
                IndexOptions {
                    signal: Some(signal),
                    ..empty_index_options(directory.path())
                },
            )
            .await
            .expect_err("initial build cancelled");
        let home = directory.path().join(".zvec-grep");
        assert!(!home.join("manifest.json").exists());
        assert!(!super::has_build(&home));
        assert!(!super::has_generation_storage(&home).expect("no abandoned storage"));
        service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("fresh initial build");
        assert!(
            super::read_workspace_manifest(&home)
                .expect("manifest")
                .is_some()
        );
        models.close();
    }

    #[tokio::test]
    async fn composes_workspace_lifecycle_around_the_indexing_pipeline() {
        let directory = tempdir().expect("temporary directory");
        let sources = directory.path().join("sources");
        std::fs::create_dir(&sources).expect("source directory");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let mut options = empty_index_options(directory.path());
        options.scan.globs = Some(vec!["sources/**".into()]);
        options.embedding.as_mut().expect("local model").cache_dir =
            Some(directory.path().join("model-cache"));
        let result = service
            .index(&models, options.clone())
            .await
            .expect("empty workspace should index");
        assert_eq!(result.files_scanned, 0);

        let info_options = InfoOptions {
            root: Some(directory.path().to_path_buf()),
            include_status: true,
        };
        let info = service
            .info(info_options.clone())
            .await
            .expect("workspace info");
        assert!(info.indexed);
        assert_eq!(info.status.expect("index status").files_stored, 0);
        assert!(info.workspace_index.is_some());
        let manifest = super::read_workspace_manifest(&info.home)
            .expect("manifest read")
            .expect("manifest");
        assert_eq!(
            manifest
                .embedding_runtimes
                .values()
                .next()
                .expect("runtime")
                .cache_dir,
            Some(directory.path().join("model-cache"))
        );
        let lease = crate::pipelines::indexed_search::service::acquire_search_model(
            &models,
            &manifest,
            None,
            &crate::api::context::ContextOptions::default(),
            directory.path(),
        )
        .expect("search model");
        assert_eq!(
            models.snapshot().cached_runtimes,
            1,
            "search reuses the configured model cache"
        );
        drop(lease);

        // An incompatible physical index requires an explicit rebuild.
        write_previous_index_version(&info.home, &manifest);
        let error = service
            .index(
                &models,
                IndexOptions {
                    root: Some(directory.path().to_path_buf()),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect_err("previous index needs rebuild");
        assert!(error.message().contains("rebuild the index"));

        service
            .index(
                &models,
                IndexOptions {
                    rebuild: true,
                    ..options
                },
            )
            .await
            .expect("rebuild uses explicitly supplied configuration");
        let rebuilt = super::read_workspace_manifest(&info.home)
            .expect("manifest read")
            .expect("manifest");
        assert_eq!(rebuilt.index_version, Some(super::CURRENT_INDEX_VERSION));
        assert_eq!(rebuilt.workspace.root, manifest.workspace.root);
        assert_eq!(rebuilt.workspace.scan, manifest.workspace.scan);
        assert_eq!(rebuilt.embedding_runtimes, manifest.embedding_runtimes);
        assert_eq!(rebuilt.workspace.name, manifest.workspace.name);
        assert!(rebuilt.workspace.created_epoch_ms >= manifest.workspace.created_epoch_ms);
        assert_ne!(rebuilt.storage_generation, manifest.storage_generation);

        assert!(service.drop_index(&info_options).await.expect("drop index"));
        assert!(!super::IndexStore::exists(&rebuilt.storage_home()).expect("storage was deleted"));
        models.close();
    }

    async fn run_context_query(
        service: &WorkspaceIndexService,
        models: &ModelRuntimeManager,
        options: &crate::api::context::ContextOptions,
    ) -> Result<(), crate::EngineError> {
        crate::pipelines::indexed_search::service::context(service, models, options, None, false)
            .await
            .map(|_| ())
    }

    fn route_options(
        root: &Path,
        mode: crate::api::context::options::ContextRouteMode,
        auto_update: bool,
    ) -> crate::api::context::ContextOptions {
        crate::api::context::ContextOptions {
            root: Some(root.to_path_buf()),
            auto_update,
            routes: vec![crate::api::context::options::ContextRoute {
                mode,
                query: "orchard".into(),
            }],
            ..crate::api::context::ContextOptions::default()
        }
    }

    /// Simulate a generation recorded by a different (or older) embedding
    /// runtime by rewriting the manifest's backend identity on disk.
    fn rewrite_manifest_identity(
        manifest: &super::WorkspaceManifest,
        backend: Option<&str>,
        dtype: Option<&str>,
    ) {
        let embedding = crate::domain::model::EmbeddingModelInfo {
            backend: backend.map(str::to_owned),
            dtype: dtype.map(str::to_owned),
            ..manifest.embedding().expect("embedding").clone()
        };
        let mut rewritten = manifest.clone();
        rewritten.workspace.index =
            IndexState::Enabled(crate::domain::IndexDescriptor::single(embedding));
        let home = &manifest.path;
        let _writer = crate::workspace::lock::acquire_home_lock_eventually(
            home,
            crate::workspace::lock::LockMode::Write,
            "test.rewrite",
        );
        super::write_workspace_manifest(home, &rewritten).expect("rewrite manifest");
    }

    #[tokio::test]
    async fn backend_identity_refuses_cross_backend_queries_until_rebuild() {
        let directory = tempdir().expect("workspace");
        let root = std::fs::canonicalize(directory.path()).expect("root");
        std::fs::write(root.join("notes.txt"), "orchard vines and orchard rows").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&root))
            .await
            .expect("index");
        let home = root.join(".zvec-grep");
        let manifest = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        // The generation records the identity of the runtime that built it.
        let embedding = manifest.embedding().expect("embedding");
        assert_eq!(embedding.backend.as_deref(), Some("model2vec"));
        assert_eq!(embedding.dtype.as_deref(), Some("f16"));

        let vector = || {
            route_options(
                &root,
                crate::api::context::options::ContextRouteMode::Vector,
                false,
            )
        };
        let fts = || {
            route_options(
                &root,
                crate::api::context::options::ContextRouteMode::Fts,
                false,
            )
        };
        // Index-then-query on the same backend succeeds.
        run_context_query(&service, &models, &vector())
            .await
            .expect("same backend serves the index");

        // A generation recorded by a foreign runtime refuses vector queries.
        rewrite_manifest_identity(&manifest, Some("onnx-cpu"), Some("q8"));
        let error = run_context_query(&service, &models, &vector())
            .await
            .expect_err("cross-backend query must refuse");
        assert_eq!(error.code(), crate::EngineError::INDEX_BACKEND_MISMATCH);
        assert!(error.message().contains("onnx-cpu"), "{}", error.message());
        assert!(error.message().contains("model2vec"), "{}", error.message());
        assert!(error.message().contains("rebuild"), "{}", error.message());
        // FTS-only queries never acquire an embedding model, so a mismatched
        // generation keeps serving them instead of failing closed.
        run_context_query(&service, &models, &fts())
            .await
            .expect("fts stays usable on a foreign generation");
        // Incremental indexing also refuses; only an explicit rebuild recovers.
        service
            .index(&models, empty_index_options(&root))
            .await
            .expect_err("incremental index must refuse a foreign generation");

        // A legacy generation without a recorded identity fails closed.
        rewrite_manifest_identity(&manifest, None, None);
        let error = run_context_query(&service, &models, &vector())
            .await
            .expect_err("legacy identity must refuse");
        assert_eq!(error.code(), crate::EngineError::INDEX_BACKEND_MISMATCH);
        assert!(
            error.message().contains("built before backend recording"),
            "{}",
            error.message()
        );

        // Rebuilding on this runtime records its identity and serves queries.
        let mut rebuild = empty_index_options(&root);
        rebuild.rebuild = true;
        service
            .index(&models, rebuild)
            .await
            .expect("rebuild on this runtime");
        let reindexed = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("rebuilt index");
        assert_eq!(
            reindexed.embedding().expect("embedding").backend.as_deref(),
            Some("model2vec")
        );
        run_context_query(&service, &models, &vector())
            .await
            .expect("query after rebuild recovers");
        models.close();
    }

    #[tokio::test]
    async fn fts_only_auto_update_survives_an_incompatible_refresh() {
        let directory = tempdir().expect("workspace");
        let root = std::fs::canonicalize(directory.path()).expect("root");
        std::fs::write(root.join("notes.txt"), "orchard vines and orchard rows").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&root))
            .await
            .expect("index");
        let manifest = super::read_workspace_manifest(&root.join(".zvec-grep"))
            .expect("manifest")
            .expect("active");
        rewrite_manifest_identity(&manifest, Some("onnx-cpu"), Some("q8"));
        // A changed workspace makes an auto-update request attempt an
        // incremental refresh of the incompatible generation.
        std::fs::write(root.join("extra.txt"), "orchard rows extended").expect("changed source");
        // FTS-only retrieval survives the failed refresh and serves the stored
        // full-text results instead of failing the query.
        run_context_query(
            &service,
            &models,
            &route_options(
                &root,
                crate::api::context::options::ContextRouteMode::Fts,
                true,
            ),
        )
        .await
        .expect("auto-update fts serves results despite the incompatible generation");
        // Vector requests keep the hard refusal: they cannot mix embeddings
        // across runtimes, even when an automatic refresh is requested.
        let error = run_context_query(
            &service,
            &models,
            &route_options(
                &root,
                crate::api::context::options::ContextRouteMode::Vector,
                true,
            ),
        )
        .await
        .expect_err("auto-update vector query must still refuse");
        assert_eq!(error.code(), crate::EngineError::INDEX_BACKEND_MISMATCH);
        models.close();
    }

    #[tokio::test]
    async fn fts_only_auto_update_still_fails_on_other_refresh_errors() {
        let directory = tempdir().expect("workspace");
        let root = std::fs::canonicalize(directory.path()).expect("root");
        std::fs::write(root.join("notes.txt"), "orchard vines and orchard rows").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&root))
            .await
            .expect("index");
        let home = root.join(".zvec-grep");
        let manifest = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        // A changed workspace makes an auto-update request attempt an
        // incremental refresh. Rewriting the stored model to a reference the
        // catalog cannot resolve makes that refresh fail with an error that is
        // not the terminal backend mismatch, so it must propagate even for an
        // FTS-only request: only the identity mismatch is swallowable.
        std::fs::write(root.join("extra.txt"), "orchard rows extended").expect("changed source");
        let mut unknown_model = manifest.embedding().expect("embedding").clone();
        unknown_model.model.name = "does-not-exist".into();
        let mut rewritten = manifest.clone();
        rewritten.workspace.index =
            IndexState::Enabled(crate::domain::IndexDescriptor::single(unknown_model));
        {
            let _writer = crate::workspace::lock::acquire_home_lock_eventually(
                &home,
                crate::workspace::lock::LockMode::Write,
                "test.rewrite",
            );
            super::write_workspace_manifest(&home, &rewritten).expect("rewrite manifest");
        }
        let error = run_context_query(
            &service,
            &models,
            &route_options(
                &root,
                crate::api::context::options::ContextRouteMode::Fts,
                true,
            ),
        )
        .await
        .expect_err("other refresh errors must fail the query");
        assert_ne!(error.code(), crate::EngineError::INDEX_BACKEND_MISMATCH);
        assert!(
            error.message().contains("does-not-exist"),
            "{}",
            error.message()
        );
        models.close();
    }

    /// A runtime whose construction-time identity names an accelerated
    /// provider but persistently executes on CPU: every generation it
    /// publishes records the live CPU identity.
    struct PersistentCpuFallbackStub {
        info: crate::domain::model::EmbeddingModelInfo,
    }

    #[async_trait::async_trait]
    impl crate::models::EmbeddingModel for PersistentCpuFallbackStub {
        fn info(&self) -> &crate::domain::model::EmbeddingModelInfo {
            &self.info
        }

        fn backend_identity(&self) -> Option<crate::domain::model::BackendIdentity> {
            Some(crate::domain::model::BackendIdentity {
                backend: "stub-cpu".to_owned(),
                dtype: "q8".to_owned(),
            })
        }

        async fn prepare(
            &self,
            _options: crate::models::EmbeddingPrepareOptions,
        ) -> Result<(), crate::models::ModelError> {
            Ok(())
        }

        async fn embed(
            &self,
            inputs: &[Vec<crate::domain::Content>],
            _options: crate::models::EmbeddingOptions,
        ) -> Result<crate::domain::model::EmbeddingResult, crate::models::ModelError> {
            Ok(crate::domain::model::EmbeddingResult {
                vectors: inputs
                    .iter()
                    .map(|_| vec![0.25; self.info.dimension])
                    .collect(),
                truncated: Vec::new(),
            })
        }
    }

    fn persistent_fallback_manager() -> ModelRuntimeManager {
        ModelRuntimeManager::with_factory(|_reference, _options, _compute| {
            Ok(std::sync::Arc::new(PersistentCpuFallbackStub {
                info: crate::domain::model::EmbeddingModelInfo {
                    model: crate::domain::model::ModelInfo {
                        provider: "local".into(),
                        name: "potion-code-16m-v2".into(),
                        endpoint: None,
                    },
                    dimension: 8,
                    metric: crate::domain::model::Metric::Cosine,
                    max_batch_size: 32,
                    max_input_tokens: Some(64),
                    max_image_bytes: None,
                    // The construction-time label names the accelerated
                    // provider the runtime never manages to use.
                    backend: Some("stub-accelerated".into()),
                    dtype: Some("q8".into()),
                },
            }))
        })
    }

    #[tokio::test]
    async fn a_persistently_falling_back_runtime_refreshes_incrementally() {
        let directory = tempdir().expect("workspace");
        let root = std::fs::canonicalize(directory.path()).expect("root");
        std::fs::write(root.join("notes.txt"), "orchard vines and orchard rows").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = persistent_fallback_manager();
        service
            .index(&models, empty_index_options(&root))
            .await
            .expect("initial index");
        let home = root.join(".zvec-grep");
        let manifest = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        // The published generation and its storage schema both record the
        // live CPU identity, not the construction-time accelerated label.
        assert_eq!(
            manifest.embedding().expect("embedding").backend.as_deref(),
            Some("stub-cpu")
        );
        let schema = std::fs::read_to_string(manifest.storage_home().join("storage/schema.json"))
            .expect("schema");
        assert!(schema.contains("stub-cpu"), "{schema}");
        assert!(!schema.contains("stub-accelerated"), "{schema}");

        // A changed workspace refreshes the same generation incrementally:
        // the refresh retries the identity check against the loaded runtime
        // instead of refusing the constructor-vs-live mismatch forever.
        std::fs::write(root.join("extra.txt"), "orchard rows extended").expect("changed source");
        service
            .index(&models, empty_index_options(&root))
            .await
            .expect("incremental refresh survives the persistent fallback");
        let refreshed = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("refreshed");
        assert_eq!(
            refreshed.storage_generation, manifest.storage_generation,
            "incremental refresh keeps the active generation"
        );

        // Vector queries are served by the same live identity.
        run_context_query(
            &service,
            &models,
            &route_options(
                &root,
                crate::api::context::options::ContextRouteMode::Vector,
                false,
            ),
        )
        .await
        .expect("query served by the fallback runtime");
        models.close();
    }

    /// A runtime that starts on its accelerated provider and falls back part
    /// way through a build, controlled by the test.
    struct MidRunFallbackStub {
        info: crate::domain::model::EmbeddingModelInfo,
        embeds: std::sync::Arc<std::sync::atomic::AtomicU32>,
        fallback_after: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait::async_trait]
    impl crate::models::EmbeddingModel for MidRunFallbackStub {
        fn info(&self) -> &crate::domain::model::EmbeddingModelInfo {
            &self.info
        }

        fn backend_identity(&self) -> Option<crate::domain::model::BackendIdentity> {
            let fallen_back = self.embeds.load(std::sync::atomic::Ordering::Acquire)
                > self
                    .fallback_after
                    .load(std::sync::atomic::Ordering::Acquire);
            Some(crate::domain::model::BackendIdentity {
                backend: if fallen_back { "stub-cpu" } else { "stub-gpu" }.to_owned(),
                dtype: "q8".to_owned(),
            })
        }

        async fn prepare(
            &self,
            _options: crate::models::EmbeddingPrepareOptions,
        ) -> Result<(), crate::models::ModelError> {
            Ok(())
        }

        async fn embed(
            &self,
            inputs: &[Vec<crate::domain::Content>],
            _options: crate::models::EmbeddingOptions,
        ) -> Result<crate::domain::model::EmbeddingResult, crate::models::ModelError> {
            self.embeds
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            Ok(crate::domain::model::EmbeddingResult {
                vectors: inputs
                    .iter()
                    .map(|_| vec![0.25; self.info.dimension])
                    .collect(),
                truncated: Vec::new(),
            })
        }
    }

    /// Whether the named file exists in the generation and is recorded as
    /// fully indexed. `None` means the file has no record at all.
    fn indexed_file_state(storage_home: &Path, suffix: &str) -> Option<bool> {
        let storage = super::IndexStore::open(super::WorkspaceIndexStorageOptions::ReadOnly {
            storage_path: storage_home.to_path_buf(),
        })
        .expect("read storage");
        let files = storage.list_files().expect("file records");
        let state = files
            .iter()
            .find(|file| file.relative_path.to_path_buf().ends_with(suffix))
            .map(|file| {
                matches!(
                    file.index_status,
                    crate::domain::FileIndexStatus::Indexed { .. }
                )
            });
        storage.close().expect("close storage");
        state
    }

    /// A no-op incremental run on a runtime that already fell back must not
    /// refuse: the end-of-run backstop only applies to runs that completed
    /// at least one batch. The generation keeps its recorded identity, and
    /// a later run with real changes still refuses at its first batch, as
    /// does serving, so nothing is laundered.
    #[tokio::test]
    async fn a_noop_incremental_on_a_fallen_back_runtime_succeeds_without_vectors() {
        let directory = tempdir().expect("workspace");
        let root = std::fs::canonicalize(directory.path()).expect("root");
        std::fs::write(root.join("notes.txt"), "orchard vines and orchard rows").expect("source");
        let embeds = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let fallback_after = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX));
        let manager = {
            let embeds = std::sync::Arc::clone(&embeds);
            let fallback_after = std::sync::Arc::clone(&fallback_after);
            ModelRuntimeManager::with_factory(move |_reference, _options, _compute| {
                Ok(std::sync::Arc::new(MidRunFallbackStub {
                    info: crate::domain::model::EmbeddingModelInfo {
                        model: crate::domain::model::ModelInfo {
                            provider: "local".into(),
                            name: "potion-code-16m-v2".into(),
                            endpoint: None,
                        },
                        dimension: 8,
                        metric: crate::domain::model::Metric::Cosine,
                        max_batch_size: 32,
                        max_input_tokens: Some(64),
                        max_image_bytes: None,
                        backend: Some("stub-gpu".into()),
                        dtype: Some("q8".into()),
                    },
                    embeds: std::sync::Arc::clone(&embeds),
                    fallback_after: std::sync::Arc::clone(&fallback_after),
                }))
            })
        };
        let service = WorkspaceIndexService::with_test_registry();
        service
            .index(&manager, empty_index_options(&root))
            .await
            .expect("initial gpu index");
        let home = root.join(".zvec-grep");
        let manifest = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");

        // The cached runtime has already fallen back: its live snapshot
        // reports the cpu identity, but with no workspace changes the
        // incremental run embeds nothing and must not refuse on it.
        fallback_after.store(0, std::sync::atomic::Ordering::Release);
        let embeds_before = embeds.load(std::sync::atomic::Ordering::Acquire);
        service
            .index(&manager, empty_index_options(&root))
            .await
            .expect("no-op incremental update succeeds without embedding");
        assert_eq!(
            embeds.load(std::sync::atomic::Ordering::Acquire),
            embeds_before,
            "the no-op run embeds nothing"
        );
        let unchanged = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        assert_eq!(
            unchanged.storage_generation, manifest.storage_generation,
            "the no-op run keeps the active generation"
        );
        assert_eq!(
            unchanged.embedding().expect("embedding").backend.as_deref(),
            Some("stub-gpu"),
            "the no-op run does not relabel the generation"
        );
        let schema = std::fs::read_to_string(unchanged.storage_home().join("storage/schema.json"))
            .expect("schema");
        assert!(schema.contains("stub-gpu"), "{schema}");
        assert!(!schema.contains("stub-cpu"), "{schema}");

        // Nothing was laundered: once real changes arrive, the fallen-back
        // runtime still refuses at its first batch instead of appending
        // cpu-identity vectors to the gpu-identity generation.
        std::fs::write(root.join("late.txt"), "orchard rows extended again").expect("late source");
        let error = service
            .index(&manager, empty_index_options(&root))
            .await
            .expect_err("a changed incremental run on the fallen-back runtime must refuse");
        assert_eq!(
            error.code(),
            crate::EngineError::INDEX_BACKEND_MISMATCH,
            "{}",
            error.message()
        );
        let refused = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        assert_eq!(
            refused.embedding().expect("embedding").backend.as_deref(),
            Some("stub-gpu"),
            "the refused run does not relabel the generation"
        );
        assert_ne!(
            indexed_file_state(&refused.storage_home(), "late.txt"),
            Some(true),
            "the refused run commits no fallback vectors"
        );
        manager.close();
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one scenario spans build, refused incremental, and recovery"
    )]
    async fn an_incremental_mid_run_fallback_refuses_instead_of_relabeling() {
        let directory = tempdir().expect("workspace");
        let root = std::fs::canonicalize(directory.path()).expect("root");
        std::fs::write(root.join("notes.txt"), "orchard vines and orchard rows").expect("source");
        let embeds = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let fallback_after = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX));
        let manager = {
            let embeds = std::sync::Arc::clone(&embeds);
            let fallback_after = std::sync::Arc::clone(&fallback_after);
            ModelRuntimeManager::with_factory(move |_reference, _options, _compute| {
                Ok(std::sync::Arc::new(MidRunFallbackStub {
                    info: crate::domain::model::EmbeddingModelInfo {
                        model: crate::domain::model::ModelInfo {
                            provider: "local".into(),
                            name: "potion-code-16m-v2".into(),
                            endpoint: None,
                        },
                        dimension: 8,
                        metric: crate::domain::model::Metric::Cosine,
                        max_batch_size: 32,
                        max_input_tokens: Some(64),
                        max_image_bytes: None,
                        backend: Some("stub-gpu".into()),
                        dtype: Some("q8".into()),
                    },
                    embeds: std::sync::Arc::clone(&embeds),
                    fallback_after: std::sync::Arc::clone(&fallback_after),
                }))
            })
        };
        let service = WorkspaceIndexService::with_test_registry();
        service
            .index(&manager, empty_index_options(&root))
            .await
            .expect("initial gpu index");
        let home = root.join(".zvec-grep");
        let manifest = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        assert_eq!(
            manifest.embedding().expect("embedding").backend.as_deref(),
            Some("stub-gpu")
        );

        // The provider falls back from the next embedded batch onward.
        fallback_after.store(
            embeds.load(std::sync::atomic::Ordering::Acquire),
            std::sync::atomic::Ordering::Release,
        );
        std::fs::write(root.join("extra.txt"), "orchard rows extended").expect("changed source");
        let error = service
            .index(&manager, empty_index_options(&root))
            .await
            .expect_err("incremental mid-run fallback must refuse");
        assert_eq!(error.code(), crate::EngineError::INDEX_BACKEND_MISMATCH);
        assert!(
            error.message().contains("the storage opened with")
                && error.message().contains("this runtime reports"),
            "{}",
            error.message()
        );
        assert!(
            error.message().contains("stub-gpu") && error.message().contains("stub-cpu"),
            "{}",
            error.message()
        );
        // The live generation keeps its recorded identity instead of being
        // relabeled over vectors from both runtimes.
        let unchanged = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        assert_eq!(
            unchanged.embedding().expect("embedding").backend.as_deref(),
            Some("stub-gpu")
        );
        let schema = std::fs::read_to_string(unchanged.storage_home().join("storage/schema.json"))
            .expect("schema");
        assert!(schema.contains("stub-gpu"), "{schema}");
        assert!(!schema.contains("stub-cpu"), "{schema}");
        // The refusal fired before the flipped batch was committed: the
        // changed file is absent or unfinished, so no fallback-runtime
        // vectors entered the generation.
        assert_ne!(
            indexed_file_state(&unchanged.storage_home(), "extra.txt"),
            Some(true),
            "the refused batch must not leave indexed fallback vectors"
        );
        // Once the provider recovers, the same file is re-embedded and
        // published on the recorded identity - there is nothing to launder,
        // because no fallback vectors were committed.
        let embeds_before_recovery = embeds.load(std::sync::atomic::Ordering::Acquire);
        fallback_after.store(u32::MAX, std::sync::atomic::Ordering::Release);
        service
            .index(&manager, empty_index_options(&root))
            .await
            .expect("recovered runtime completes the incremental update");
        assert!(
            embeds.load(std::sync::atomic::Ordering::Acquire) > embeds_before_recovery,
            "the changed file is re-embedded by the recovered runtime"
        );
        let recovered = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("recovered");
        assert_eq!(
            recovered.embedding().expect("embedding").backend.as_deref(),
            Some("stub-gpu")
        );
        assert_eq!(
            indexed_file_state(&recovered.storage_home(), "extra.txt"),
            Some(true),
            "the recovered run commits the changed file on the gpu identity"
        );
        manager.close();
    }

    /// A mid-run identity flip during a build refuses with a retry hint, not
    /// the `--rebuild` hint that targets a live generation: the staged build
    /// is discarded, nothing is published, and a plain retry recovers once
    /// the provider is stable again.
    #[tokio::test]
    async fn a_build_mid_run_identity_flip_discards_the_staging_and_suggests_retry() {
        let directory = tempdir().expect("workspace");
        let root = std::fs::canonicalize(directory.path()).expect("root");
        std::fs::write(root.join("one.txt"), "orchard vines and orchard rows").expect("source");
        std::fs::write(root.join("two.txt"), "orchard rows extended again").expect("source");
        let embeds = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        // The provider falls back after the first embed, so the first batch's
        // identity check accepts the gpu start and the second batch flips.
        let fallback_after = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(1));
        let manager = {
            let embeds = std::sync::Arc::clone(&embeds);
            let fallback_after = std::sync::Arc::clone(&fallback_after);
            ModelRuntimeManager::with_factory(move |_reference, _options, _compute| {
                Ok(std::sync::Arc::new(MidRunFallbackStub {
                    // One input per embed call, so each single-file batch is
                    // its own embed and the flip lands between identity checks.
                    info: crate::domain::model::EmbeddingModelInfo {
                        model: crate::domain::model::ModelInfo {
                            provider: "local".into(),
                            name: "potion-code-16m-v2".into(),
                            endpoint: None,
                        },
                        dimension: 8,
                        metric: crate::domain::model::Metric::Cosine,
                        max_batch_size: 1,
                        max_input_tokens: Some(64),
                        max_image_bytes: None,
                        backend: Some("stub-gpu".into()),
                        dtype: Some("q8".into()),
                    },
                    embeds: std::sync::Arc::clone(&embeds),
                    fallback_after: std::sync::Arc::clone(&fallback_after),
                }))
            })
        };
        let service = WorkspaceIndexService::with_test_registry();
        let mut options = empty_index_options(&root);
        // Serialize the batches so the second batch's identity check observes
        // the flip instead of both batches embedding concurrently.
        options.embedding_concurrency = Some(1);
        let error = service
            .index(&manager, options)
            .await
            .expect_err("a build mid-run flip must refuse");
        assert_eq!(error.code(), crate::EngineError::INDEX_BACKEND_MISMATCH);
        for part in [
            "changed during the build",
            "retry the index build",
            "stub-gpu",
            "stub-cpu",
        ] {
            assert!(error.message().contains(part), "{}", error.message());
        }
        assert!(
            !error.message().contains("rebuild the index with"),
            "a discarded build has no live generation to rebuild unconditionally: {}",
            error.message()
        );
        // The staged build was discarded: nothing was published.
        let home = root.join(".zvec-grep");
        assert!(
            super::read_workspace_manifest(&home)
                .expect("manifest read")
                .is_none(),
            "no manifest may be published for a refused build"
        );
        // Once the provider is stable again, a plain retry — no `--rebuild` —
        // builds and publishes the index.
        fallback_after.store(u32::MAX, std::sync::atomic::Ordering::Release);
        let mut retry = empty_index_options(&root);
        retry.embedding_concurrency = Some(1);
        service
            .index(&manager, retry)
            .await
            .expect("a stable runtime retries the build successfully");
        let recovered = super::read_workspace_manifest(&home)
            .expect("manifest")
            .expect("active");
        assert_eq!(
            recovered.embedding().expect("embedding").backend.as_deref(),
            Some("stub-gpu")
        );
        assert_eq!(
            indexed_file_state(&recovered.storage_home(), "one.txt"),
            Some(true)
        );
        assert_eq!(
            indexed_file_state(&recovered.storage_home(), "two.txt"),
            Some(true)
        );
        manager.close();
    }

    /// A main checkout (`.git` directory) plus a linked worktree (`.git` file
    /// pointing into the main repository's worktrees area).
    fn git_repo_fixture(parent: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let main = parent.join("main");
        let worktree = parent.join("worktree");
        std::fs::create_dir(&main).expect("main checkout root");
        std::fs::create_dir(&worktree).expect("worktree root");
        let gitdir = main.join(".git/worktrees/wt");
        std::fs::create_dir_all(&gitdir).expect("worktree gitdir");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .expect("worktree git file");
        (main, worktree)
    }

    #[tokio::test]
    async fn a_new_worktree_seeds_from_the_same_repo_and_pays_only_the_delta() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        std::fs::write(main.join("two.txt"), "irrigation notes for the orchard").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        let first = service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        assert!(!first.seeded, "the first index of a repo pays full cost");
        let main_manifest = super::read_workspace_manifest(&main.join(".zvec-grep"))
            .expect("main manifest read")
            .expect("main manifest");
        let main_bytes =
            std::fs::read(main.join(".zvec-grep/manifest.json")).expect("main manifest bytes");

        // The worktree shares the unchanged files and diverges on two.
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        std::fs::write(worktree.join("two.txt"), "rewritten irrigation notes").expect("changed");
        std::fs::write(worktree.join("three.txt"), "a brand new orchard file").expect("added");
        let seeded = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("seeded worktree index");
        assert!(
            seeded.seeded,
            "the worktree adopts the main checkout's index"
        );
        // Only the divergence paid: one modified file and one added file.
        assert_eq!(seeded.files_added + seeded.files_modified, 2);
        assert_eq!(seeded.files_unchanged, 1);
        assert_eq!(seeded.files_failed, 0);

        let adopted = super::read_workspace_manifest(&worktree.join(".zvec-grep"))
            .expect("worktree manifest read")
            .expect("worktree manifest");
        assert_ne!(
            adopted.storage_generation, main_manifest.storage_generation,
            "adoption copies into a fresh generation, never aliasing the seed"
        );
        assert_eq!(adopted.workspace.root, worktree);
        assert_eq!(
            adopted.embedding().expect("embedding").backend_identity(),
            main_manifest
                .embedding()
                .expect("embedding")
                .backend_identity(),
            "the adopted generation keeps the seed's backend identity"
        );
        // The seed is untouched.
        assert_eq!(
            std::fs::read(main.join(".zvec-grep/manifest.json")).expect("reread"),
            main_bytes
        );
        assert!(super::IndexStore::exists(&main_manifest.storage_home()).expect("seed storage"));
        // The seeded index serves queries immediately.
        run_context_query(
            &service,
            &models,
            &route_options(
                &worktree,
                crate::api::context::options::ContextRouteMode::Fts,
                false,
            ),
        )
        .await
        .expect("seeded index serves full-text search");
        run_context_query(
            &service,
            &models,
            &route_options(
                &worktree,
                crate::api::context::options::ContextRouteMode::Vector,
                false,
            ),
        )
        .await
        .expect("seeded index serves vector search");
        models.close();
    }

    #[tokio::test]
    async fn seed_adoption_refuses_a_foreign_backend_identity() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        let main_manifest = super::read_workspace_manifest(&main.join(".zvec-grep"))
            .expect("main manifest read")
            .expect("main manifest");
        // Simulate a seed recorded by a different embedding runtime.
        rewrite_manifest_identity(&main_manifest, Some("onnx-cpu"), Some("q8"));
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index");
        assert!(
            !result.seeded,
            "an identity mismatch refuses adoption and falls back to a full build"
        );
        assert_eq!(result.files_added, 1);
        models.close();
    }

    #[tokio::test]
    async fn seed_adoption_refuses_a_different_model() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        let mut options = empty_index_options(&worktree);
        options.embedding.as_mut().expect("model").reference =
            "local/jina-embeddings-v2-base-code".into();
        let result = service
            .index(&models, options)
            .await
            .expect("worktree index with another model");
        assert!(
            !result.seeded,
            "a model mismatch never silently re-embeds with another model"
        );
        let refusal = result
            .seed
            .as_ref()
            .and_then(|report| report.refusal.as_deref())
            .expect("a capsule mismatch reports its reason");
        assert!(
            refusal.contains("model capsule"),
            "the refusal names the capsule mismatch: {refusal}"
        );
        let manifest = super::read_workspace_manifest(&worktree.join(".zvec-grep"))
            .expect("manifest read")
            .expect("manifest");
        assert_eq!(
            manifest.embedding().expect("embedding").model.reference(),
            "local/jina-embeddings-v2-base-code",
            "the requested model was honored, not the seed's"
        );
        models.close();
    }

    #[tokio::test]
    async fn a_workspace_without_a_repo_identity_never_seeds() {
        let directory = tempdir().expect("repository parent");
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        std::fs::create_dir(&first).expect("first root");
        std::fs::create_dir(&second).expect("second root");
        std::fs::write(first.join("one.txt"), "orchard rows").expect("source");
        std::fs::write(second.join("one.txt"), "orchard rows").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&first))
            .await
            .expect("first index");
        let result = service
            .index(&models, empty_index_options(&second))
            .await
            .expect("second index");
        assert!(!result.seeded, "plain directories share no repo identity");
        models.close();
    }

    #[tokio::test]
    async fn a_locked_seed_is_skipped_and_the_worktree_pays_a_full_build() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        let main_manifest = super::read_workspace_manifest(&main.join(".zvec-grep"))
            .expect("main manifest read")
            .expect("main manifest");
        // A writer holds the seed's generation exclusively (a concurrent
        // incremental update); adoption must skip it, not fail or block.
        let held = super::IndexStore::open(super::WorkspaceIndexStorageOptions::ReadWrite {
            storage_path: main_manifest.storage_home(),
            embeddings: main_manifest.embeddings().to_vec(),
        })
        .expect("hold the seed's generation");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index while the seed is busy");
        assert!(
            !result.seeded,
            "a busy seed is skipped and the worktree builds from scratch"
        );
        assert_eq!(result.files_added, 1);
        held.close().expect("release the seed's generation");
        models.close();
    }

    /// Pin a workspace manifest's `updated_epoch_ms` under its home lock, so
    /// seed-ordering tests do not depend on wall-clock millisecond spacing.
    fn set_updated_epoch(root: &Path, epoch_ms: u64) {
        let home = root.join(".zvec-grep");
        let mut manifest = super::read_workspace_manifest(&home)
            .expect("manifest read")
            .expect("manifest");
        let _writer = crate::workspace::lock::acquire_home_lock_eventually(
            &home,
            crate::workspace::lock::LockMode::Write,
            "test.set_epoch",
        );
        manifest.workspace.updated_epoch_ms = epoch_ms;
        super::write_workspace_manifest(&home, &manifest).expect("set epoch");
    }

    #[tokio::test]
    async fn seed_selection_takes_the_closest_content_regardless_of_freshness() {
        let directory = tempdir().expect("repository parent");
        let main = directory.path().join("main");
        let fresh = directory.path().join("fresh");
        let adopter = directory.path().join("adopter");
        for root in [&main, &fresh, &adopter] {
            std::fs::create_dir(root).expect("worktree root");
        }
        std::fs::create_dir_all(main.join(".git/worktrees/fresh")).expect("gitdir");
        std::fs::create_dir_all(main.join(".git/worktrees/adopter")).expect("gitdir");
        for (root, name) in [(&fresh, "fresh"), (&adopter, "adopter")] {
            std::fs::write(
                root.join(".git"),
                format!(
                    "gitdir: {}\n",
                    main.join(".git/worktrees").join(name).display()
                ),
            )
            .expect("git file");
        }
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        std::fs::write(main.join("two.txt"), "irrigation notes for the orchard").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("repo-root index");
        // A fresher sibling with a narrower scan: adopting it would cost one
        // added file, which distinguishes it from the repo-root seed. Issue
        // #105 replaces freshness-first ranking: the donor with the least
        // measured divergence wins even when a fresher one exists.
        let mut narrow = empty_index_options(&fresh);
        narrow.scan.globs = Some(vec!["one.txt".into()]);
        for root in [&fresh, &adopter] {
            std::fs::write(root.join("one.txt"), "orchard rows and orchard vines").expect("same");
            std::fs::write(root.join("two.txt"), "irrigation notes for the orchard").expect("same");
        }
        service
            .index(&models, narrow)
            .await
            .expect("fresher sibling index");
        set_updated_epoch(&main, 1_000);
        set_updated_epoch(&fresh, 2_000);
        let result = service
            .index(&models, empty_index_options(&adopter))
            .await
            .expect("adopting worktree index");
        assert!(result.seeded);
        let report = result.seed.as_ref().expect("seed report");
        assert_eq!(
            report
                .donor_root
                .canonicalize()
                .expect("reported donor root"),
            main.canonicalize().expect("donor root"),
            "the closest content wins even when a fresher donor exists"
        );
        assert_eq!(
            result.files_added, 0,
            "the full-coverage seed pays no delta at all"
        );
        assert_eq!(result.files_unchanged, 2);
        assert_eq!(report.files_matched, 2);
        assert_eq!(report.files_re_embedded, 0);
        models.close();
    }

    #[tokio::test]
    async fn seed_selection_breaks_timestamp_ties_with_the_repository_root() {
        let directory = tempdir().expect("repository parent");
        let main = directory.path().join("main");
        let sibling = directory.path().join("sibling");
        let adopter = directory.path().join("adopter");
        for root in [&main, &sibling, &adopter] {
            std::fs::create_dir(root).expect("worktree root");
        }
        std::fs::create_dir_all(main.join(".git/worktrees/sibling")).expect("gitdir");
        std::fs::create_dir_all(main.join(".git/worktrees/adopter")).expect("gitdir");
        for (root, name) in [(&sibling, "sibling"), (&adopter, "adopter")] {
            std::fs::write(
                root.join(".git"),
                format!(
                    "gitdir: {}\n",
                    main.join(".git/worktrees").join(name).display()
                ),
            )
            .expect("git file");
        }
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        std::fs::write(main.join("two.txt"), "irrigation notes for the orchard").expect("source");
        for root in [&sibling, &adopter] {
            std::fs::write(root.join("one.txt"), "orchard rows and orchard vines").expect("same");
            std::fs::write(root.join("two.txt"), "irrigation notes for the orchard").expect("same");
        }
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("repo-root index");
        let mut narrow = empty_index_options(&sibling);
        narrow.scan.globs = Some(vec!["one.txt".into()]);
        service.index(&models, narrow).await.expect("sibling index");
        // Equal timestamps: the repository root wins the tie.
        set_updated_epoch(&main, 1_000);
        set_updated_epoch(&sibling, 1_000);
        let result = service
            .index(&models, empty_index_options(&adopter))
            .await
            .expect("adopting worktree index");
        assert!(result.seeded);
        assert_eq!(
            result.files_added, 0,
            "an equal-timestamp tie prefers the repository root's full coverage"
        );
        assert_eq!(result.files_unchanged, 2);
        models.close();
    }

    #[tokio::test]
    async fn a_failed_seed_copy_falls_back_to_a_full_build() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        service.fail_seed_copy = true;
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("a failed seed copy is not a failed index");
        assert!(
            !result.seeded,
            "the copy failure falls back to a full build"
        );
        assert!(
            result.seed.is_none(),
            "a failed copy publishes no seed report: the outcome is unknown"
        );
        assert_eq!(result.files_added, 1);
        let home = worktree.join(".zvec-grep");
        // The discarded adoption left no build state behind.
        assert!(!super::has_build(&home));
        assert!(
            super::read_workspace_manifest(&home)
                .expect("manifest read")
                .expect("published full build")
                .storage_generation
                .is_some()
        );
        models.close();
    }

    /// Normalized unit ranking: ordered (rank, path, score bits, match route)
    /// per item — the same contract the quality lanes apply to repeats.
    fn normalized_rankings(result: &crate::api::context::result::ContextResult) -> String {
        result
            .items
            .iter()
            .map(|item| {
                format!(
                    "{}|{}|{:?}|{:?}",
                    item.rank,
                    item.relative_path.display(),
                    item.score.map(f64::to_bits),
                    item.matched_by
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn context_result(
        service: &WorkspaceIndexService,
        models: &ModelRuntimeManager,
        root: &Path,
        mode: crate::api::context::options::ContextRouteMode,
    ) -> crate::api::context::result::ContextResult {
        crate::pipelines::indexed_search::service::context(
            service,
            models,
            &route_options(root, mode, false),
            None,
            false,
        )
        .await
        .expect("context query")
    }

    #[tokio::test]
    async fn an_adopted_index_matches_a_full_rebuild_in_normalized_rankings() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        // A third, unrelated directory holds the worktree's exact content and
        // pays a full build: the guardrail compares adoption against it.
        let rebuilt = directory.path().join("rebuilt");
        std::fs::create_dir(&rebuilt).expect("rebuilt root");
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        std::fs::write(main.join("two.txt"), "irrigation notes for the orchard").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");

        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        std::fs::write(worktree.join("two.txt"), "rewritten irrigation notes").expect("changed");
        std::fs::write(worktree.join("three.txt"), "a brand new orchard file").expect("added");
        for name in ["one.txt", "two.txt", "three.txt"] {
            std::fs::write(
                rebuilt.join(name),
                std::fs::read(worktree.join(name)).expect("worktree content"),
            )
            .expect("rebuilt content");
        }
        let seeded = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("seeded worktree index");
        assert!(seeded.seeded);
        let full = service
            .index(&models, empty_index_options(&rebuilt))
            .await
            .expect("full rebuild");
        assert!(!full.seeded);

        // The comparison never spans backends: both record the same identity.
        let adopted_manifest = super::read_workspace_manifest(&worktree.join(".zvec-grep"))
            .expect("adopted manifest")
            .expect("manifest");
        let rebuilt_manifest = super::read_workspace_manifest(&rebuilt.join(".zvec-grep"))
            .expect("rebuilt manifest")
            .expect("manifest");
        assert_eq!(
            adopted_manifest
                .embedding()
                .expect("embedding")
                .backend_identity(),
            rebuilt_manifest
                .embedding()
                .expect("embedding")
                .backend_identity(),
            "the rankings comparison must not span backend identities"
        );

        for mode in [
            crate::api::context::options::ContextRouteMode::Fts,
            crate::api::context::options::ContextRouteMode::Vector,
        ] {
            let adopted = context_result(&service, &models, &worktree, mode).await;
            let rebuilt_result = context_result(&service, &models, &rebuilt, mode).await;
            assert_eq!(
                normalized_rankings(&adopted),
                normalized_rankings(&rebuilt_result),
                "adoption must never trade correctness for speed ({mode:?})"
            );
        }
        models.close();
    }

    #[tokio::test]
    async fn a_failed_seed_adoption_discards_its_staging_and_retries_cleanly() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        let home = worktree.join(".zvec-grep");
        service.fail_index_completion = true;
        let error = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect_err("seeded run fails its checkpoint");
        assert!(error.message().contains("checkpoint"));
        // Nothing was published and the staging was discarded.
        assert!(
            super::read_workspace_manifest(&home)
                .expect("manifest read")
                .is_none()
        );
        assert!(!super::has_build(&home));
        service.fail_index_completion = false;
        let retried = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("clean retry");
        assert!(retried.seeded, "the retry adopts the seed again");
        models.close();
    }

    // ---- Issue #105: provenance, divergence-aware selection, guard, model adoption ----

    fn run_git(root: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("git binary on the test host");
        assert!(
            status.success(),
            "git {args:?} failed in {}",
            root.display()
        );
    }

    fn commit_all(root: &Path, message: &str) {
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "--quiet", "-m", message]);
    }

    /// A real git repository with one commit, on branch `main`.
    fn real_git_repo(parent: &Path) -> std::path::PathBuf {
        let root = parent.join("repo");
        std::fs::create_dir(&root).expect("repo root");
        run_git(&root, &["init", "--quiet", "-b", "main"]);
        run_git(&root, &["config", "user.email", "test@example.test"]);
        run_git(&root, &["config", "user.name", "Test"]);
        root
    }

    fn manifest_at(root: &Path) -> WorkspaceManifest {
        super::read_workspace_manifest(&root.join(".zvec-grep"))
            .expect("manifest read")
            .expect("manifest")
    }

    #[tokio::test]
    async fn a_same_commit_seed_reports_matching_provenance_and_zero_drift() {
        let directory = tempdir().expect("repository parent");
        let main = real_git_repo(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        std::fs::write(main.join("two.txt"), "irrigation notes for the orchard").expect("source");
        commit_all(&main, "initial");
        let worktree = directory.path().join("wt");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &worktree.to_string_lossy(),
            ],
        );

        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        let seeded = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("seeded worktree index");
        assert!(seeded.seeded);
        let report = seeded.seed.as_ref().expect("seed report");
        assert_eq!(report.relation, SeedRelation::SameCommit);
        assert_eq!(
            report.files_re_embedded, 0,
            "same-commit seed pays no delta"
        );
        assert_eq!(report.files_matched, 2);
        assert_eq!(report.commits_behind, Some(0));
        assert!(report.refusal.is_none());

        // The adopted generation records the target's own provenance.
        let manifest = manifest_at(&worktree);
        let provenance = manifest.provenance.as_ref().expect("recorded provenance");
        assert!(provenance.commit.is_some());
        assert_eq!(provenance.commit, report.donor_commit);
        // The tree is clean: the workspace's own `.zvec-grep` directory is
        // excluded from the dirty check.
        assert_eq!(provenance.dirty, Some(false));
        assert!(
            provenance.branch.is_none(),
            "a detached worktree HEAD records no branch label"
        );
        models.close();
    }

    #[tokio::test]
    async fn a_release_worktree_prefers_its_release_donor_over_a_fresher_main_checkout() {
        let directory = tempdir().expect("repository parent");
        let main = real_git_repo(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        std::fs::write(main.join("two.txt"), "irrigation notes for the orchard").expect("source");
        commit_all(&main, "initial");
        // A release branch that diverges from main by one commit.
        let release = directory.path().join("release");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "release/v1.6",
                &release.to_string_lossy(),
            ],
        );
        std::fs::write(release.join("one.txt"), "release rows for the orchard").expect("changed");
        commit_all(&release, "release change");
        // The target: a second checkout of the release branch's commit.
        let target = directory.path().join("target");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &target.to_string_lossy(),
                "release/v1.6",
            ],
        );

        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        service
            .index(&models, empty_index_options(&release))
            .await
            .expect("release donor index");
        // Main is the *freshest* registration but shares less content.
        set_updated_epoch(&main, 5_000);
        set_updated_epoch(&release, 1_000);
        let seeded = service
            .index(&models, empty_index_options(&target))
            .await
            .expect("target worktree index");
        assert!(seeded.seeded);
        let report = seeded.seed.as_ref().expect("seed report");
        assert_eq!(
            report
                .donor_root
                .canonicalize()
                .expect("reported donor root"),
            release.canonicalize().expect("donor root"),
            "the release donor wins over a fresher, more divergent main checkout"
        );
        assert_eq!(report.relation, SeedRelation::SameCommit);
        assert_eq!(report.files_re_embedded, 0);
        // The donor's branch label is reported (issue #105).
        assert_eq!(report.donor_branch.as_deref(), Some("release/v1.6"));
        models.close();
    }

    #[tokio::test]
    async fn a_donor_above_the_divergence_threshold_is_refused_with_a_reason() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        for index in 0..10 {
            std::fs::write(
                main.join(format!("file{index}.txt")),
                format!("contents {index}"),
            )
            .expect("source");
        }
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        // Rewrite nine of ten files: ~90% estimated re-embed, above the guard.
        for index in 0..9 {
            std::fs::write(
                worktree.join(format!("file{index}.txt")),
                format!("rewritten {index}"),
            )
            .expect("divergence");
        }
        std::fs::write(worktree.join("file9.txt"), "contents 9").expect("same");
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index");
        assert!(!result.seeded, "an over-divergent donor is refused");
        let report = result.seed.as_ref().expect("refusal report");
        let refusal = report.refusal.as_deref().expect("refusal reason");
        assert!(
            refusal.contains("threshold"),
            "reason names the guard: {refusal}"
        );
        assert!(report.divergence_permille >= 850);
        assert_eq!(result.files_added, 10, "the worktree builds fresh instead");
        models.close();
    }

    #[tokio::test]
    async fn provenance_survives_adoption_and_incremental_refresh() {
        let directory = tempdir().expect("repository parent");
        let main = real_git_repo(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        commit_all(&main, "initial");
        let worktree = directory.path().join("wt");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "topic",
                &worktree.to_string_lossy(),
            ],
        );
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        let first = manifest_at(&main);
        let first_commit = first
            .provenance
            .as_ref()
            .expect("provenance")
            .commit
            .clone()
            .expect("commit");
        let seeded = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("seeded worktree index");
        assert!(seeded.seeded);
        let adopted = manifest_at(&worktree);
        assert_eq!(
            adopted
                .provenance
                .as_ref()
                .and_then(|p| p.commit.as_deref()),
            Some(first_commit.as_str()),
            "adoption records the target tree's commit"
        );
        assert_eq!(
            adopted
                .provenance
                .as_ref()
                .and_then(|p| p.branch.as_deref()),
            Some("topic")
        );
        // An incremental update that fully succeeds advances the provenance.
        std::fs::write(worktree.join("one.txt"), "changed on the topic branch").expect("change");
        commit_all(&worktree, "topic change");
        service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("incremental update");
        let incremented = manifest_at(&worktree);
        let commit = incremented
            .provenance
            .as_ref()
            .and_then(|p| p.commit.clone())
            .expect("provenance kept");
        assert_ne!(
            commit, first_commit,
            "a fully successful update advances the commit"
        );
        assert_eq!(
            incremented
                .provenance
                .as_ref()
                .and_then(|p| p.branch.as_deref()),
            Some("topic"),
            "the branch label survives the incremental update"
        );
        // A no-op refresh must not wipe the recorded provenance (CodeRabbit
        // review: the in-place manifest starts from the active generation's
        // label, and only a fully successful change overwrites it).
        service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("no-op refresh");
        let no_op = manifest_at(&worktree);
        assert_eq!(
            no_op.provenance.as_ref().and_then(|p| p.commit.as_deref()),
            Some(commit.as_str()),
            "a no-op refresh keeps the recorded commit"
        );
        models.close();
    }

    #[test]
    fn provenance_advances_only_on_fully_successful_content_changes() {
        // Content moved, nothing failed: advance.
        assert!(provenance_advances(1, 0, 0, 0));
        assert!(provenance_advances(0, 2, 0, 0));
        assert!(provenance_advances(0, 0, 3, 0));
        // A no-op run keeps the previous provenance.
        assert!(!provenance_advances(0, 0, 0, 0));
        // A partial failure keeps the previous provenance: the stored content
        // does not reflect the new commit (issue #105 review).
        assert!(!provenance_advances(1, 0, 0, 1));
        assert!(!provenance_advances(0, 5, 0, 2));
    }

    #[tokio::test]
    async fn branch_labels_never_enter_the_backend_identity() {
        let directory = tempdir().expect("repository parent");
        let main = real_git_repo(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        commit_all(&main, "initial");
        let worktree = directory.path().join("wt");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "release/v1.7",
                &worktree.to_string_lossy(),
            ],
        );
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        let donor = manifest_at(&main);
        let seeded = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("seeded worktree index");
        assert!(
            seeded.seeded,
            "identical content across branches stays shareable"
        );
        let adopted = manifest_at(&worktree);
        // The identity is exactly the donor's — the branch label never leaks in.
        assert_eq!(
            adopted.embedding().expect("embedding").backend_identity(),
            donor.embedding().expect("embedding").backend_identity(),
            "the adopted generation keeps the seed's backend identity"
        );
        let json = serde_json::to_value(&adopted).expect("manifest JSON");
        let embeddings = json["embeddings"].to_string();
        assert!(
            !embeddings.contains("release/v1.7"),
            "the branch label never enters the embedding descriptor: {embeddings}"
        );
        assert!(
            adopted
                .embedding()
                .expect("embedding")
                .ensure_model_compatible(donor.embedding().expect("embedding"))
                .is_ok(),
            "the capsule is unaffected by the branch label"
        );
        // While the provenance does carry the branch, as advisory metadata.
        assert_eq!(
            adopted
                .provenance
                .as_ref()
                .and_then(|p| p.branch.as_deref()),
            Some("release/v1.7")
        );
        models.close();
    }

    #[tokio::test]
    async fn a_no_signal_worktree_adopts_the_donor_model() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("main checkout index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        // No explicit model, no stored model, no configured default: the
        // worktree inherits the donor's model instead of the language profile
        // (issue #105 model resolution).
        let mut options = IndexOptions {
            root: Some(worktree.clone()),
            ..IndexOptions::default()
        };
        options.embedding = None;
        let result = service
            .index(&models, options)
            .await
            .expect("worktree index");
        assert!(
            result.seeded,
            "the donor's model keeps the seed reusable: {:?}",
            result.seed
        );
        let manifest = manifest_at(&worktree);
        assert_eq!(
            manifest.embedding().expect("embedding").model.reference(),
            "local/potion-code-16m-v2",
            "the donor's model is adopted and recorded, not the language default"
        );
        let report = result.seed.as_ref().expect("seed report");
        assert_eq!(
            report
                .donor_root
                .canonicalize()
                .expect("reported donor root"),
            main.canonicalize().expect("donor root")
        );
        models.close();
    }

    /// First regular file under a directory, for the test-side clone oracle.
    fn first_regular_file_in(root: &Path) -> Option<std::path::PathBuf> {
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
                    continue;
                };
                if metadata.is_file() {
                    return Some(entry.path());
                }
                if metadata.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        None
    }

    /// Issue #108: with a static-lookup model (the default fixture is
    /// model2vec) a non-copy-on-write filesystem must refuse the seed before
    /// paying the full-tree copy, and report it like the divergence guard.
    #[tokio::test]
    async fn a_static_lookup_seed_is_refused_without_copy_on_write() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        service.cow_copy_capability = Some(crate::workspace::seed::CowCapability::Unsupported);
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index");
        assert!(!result.seeded, "a non-CoW static-lookup seed is declined");
        assert_eq!(result.files_added, 1, "the fresh build indexes the file");
        let report = result.seed.as_ref().expect("refusal report");
        assert_eq!(
            report.copy_on_write, None,
            "a refusal never reports a copy mode"
        );
        let refusal = report.refusal.as_deref().expect("refusal reason");
        assert!(refusal.contains("copy-on-write"), "{refusal}");
        assert!(refusal.contains("static-lookup"), "{refusal}");
        assert!(refusal.contains("potion"), "{refusal}");
        models.close();
    }

    /// An undecidable probe is not evidence of copy-on-write: a static-lookup
    /// seed is declined with its own reason.
    #[tokio::test]
    async fn an_unknown_copy_on_write_probe_refuses_a_static_lookup_seed() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        service.cow_copy_capability = Some(crate::workspace::seed::CowCapability::Unknown);
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index");
        assert!(!result.seeded);
        let refusal = result
            .seed
            .as_ref()
            .and_then(|report| report.refusal.as_deref())
            .expect("refusal reason");
        assert!(refusal.contains("could not be confirmed"), "{refusal}");
        models.close();
    }

    /// A static-lookup seed on a copy-on-write filesystem is adopted as before
    /// and reports the achieved copy mode (the assertion is only that it is
    /// present: the suite may itself run on ext4).
    #[tokio::test]
    async fn a_static_lookup_seed_is_adopted_on_copy_on_write() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        service.cow_copy_capability = Some(crate::workspace::seed::CowCapability::Supported);
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index");
        assert!(result.seeded);
        let report = result.seed.as_ref().expect("seed report");
        assert!(
            report.copy_on_write.is_some(),
            "an adopted seed reports whether the copy was copy-on-write"
        );
        models.close();
    }

    /// An empty donor has nothing to copy, so the probe's `NothingToCopy`
    /// outcome keeps the seed adoptable for a static-lookup model.
    #[tokio::test]
    async fn a_static_lookup_seed_with_nothing_to_copy_is_adopted() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        service.cow_copy_capability = Some(crate::workspace::seed::CowCapability::NothingToCopy);
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index");
        assert!(result.seeded);
        models.close();
    }

    /// A cancellation observed by the probe exits adoption without a copy and
    /// without inventing a refusal report, matching selection cancellation.
    #[tokio::test]
    async fn a_cancelled_copy_on_write_probe_exits_adoption_cleanly() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        service.cow_copy_capability = Some(crate::workspace::seed::CowCapability::Cancelled);
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index");
        assert!(!result.seeded);
        assert!(result.seed.is_none(), "cancellation is not a refusal");
        models.close();
    }

    /// A transformer model embeds slowly enough that a full copy still wins:
    /// the static-lookup gate must not touch it.
    #[tokio::test]
    async fn a_transformer_seed_is_adopted_without_copy_on_write() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let models = ModelRuntimeManager::with_factory(|_reference, _options, _compute| {
            Ok(std::sync::Arc::new(PersistentCpuFallbackStub {
                info: crate::domain::model::EmbeddingModelInfo {
                    model: crate::domain::model::ModelInfo {
                        provider: "local".into(),
                        name: "multilingual-e5-small".into(),
                        endpoint: None,
                    },
                    dimension: 8,
                    metric: crate::domain::model::Metric::Cosine,
                    max_batch_size: 32,
                    max_input_tokens: Some(64),
                    max_image_bytes: None,
                    backend: Some("stub-transformer".into()),
                    dtype: Some("q8".into()),
                },
            }))
        });
        let options = || {
            let mut options = empty_index_options(&main);
            options.embedding.as_mut().expect("model").reference =
                "local/multilingual-e5-small".into();
            options
        };
        let mut service = WorkspaceIndexService::with_test_registry();
        service
            .index(&models, options())
            .await
            .expect("donor index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        service.cow_copy_capability = Some(crate::workspace::seed::CowCapability::Unsupported);
        let mut worktree_options = options();
        worktree_options.root = Some(worktree.clone());
        let result = service
            .index(&models, worktree_options)
            .await
            .expect("worktree index");
        assert!(
            result.seeded,
            "a transformer seed adopts even without copy-on-write: {:?}",
            result.seed
        );
        models.close();
    }

    /// When a `CoW` refusal falls back to a fresh build, the workspace keeps
    /// the donor-derived model it already resolved; moving model resolution is
    /// out of scope, and the recorded capsule stays deterministic.
    #[tokio::test]
    async fn a_refused_static_lookup_seed_keeps_the_donor_model() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        service.cow_copy_capability = Some(crate::workspace::seed::CowCapability::Unsupported);
        let options = IndexOptions {
            root: Some(worktree.clone()),
            embedding: None,
            ..IndexOptions::default()
        };
        let result = service
            .index(&models, options)
            .await
            .expect("worktree index");
        assert!(!result.seeded);
        assert_eq!(
            manifest_at(&worktree)
                .embedding()
                .expect("embedding")
                .model
                .reference(),
            "local/potion-code-16m-v2",
            "the donor model resolved before the gate is still recorded"
        );
        models.close();
    }

    /// The real probe (no test override) decides admission on the current
    /// filesystem. The expectation comes from a direct clone call that bypasses
    /// `CowProbe`'s walk, cache and state machine; a clone *error* is the
    /// probe's `Unknown` (found in code review): some hosts allow ordinary
    /// file operations but refuse the clone syscall, and the worktree must
    /// then build fresh with an inconclusive refusal, not panic. The achieved copy
    /// mode is checked only for presence: admission follows the one-file
    /// probe, while the report reflects the whole tree, which can fall back
    /// for individual files (controlled per-file outcomes are pinned by the
    /// `CowCopy` unit tests in `workspace::seed`).
    #[tokio::test]
    async fn seed_adoption_follows_the_real_copy_on_write_probe() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        service.cow_copy_capability = None;
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        let generations = worktree.join(".zvec-grep/generations");
        std::fs::create_dir_all(&generations).expect("staging parent");
        let donor_file = first_regular_file_in(&manifest_at(&main).storage_home())
            .expect("the donor generation has a file");
        let oracle_path = generations.join("oracle-clone");
        let oracle = match crate::workspace::seed::try_clone_file(&donor_file, &oracle_path) {
            Ok(cloned) => {
                if cloned {
                    crate::workspace::seed::CowCapability::Supported
                } else {
                    crate::workspace::seed::CowCapability::Unsupported
                }
            }
            // A refused clone syscall is the probe's inconclusive outcome.
            Err(_) => crate::workspace::seed::CowCapability::Unknown,
        };
        let _ = std::fs::remove_file(&oracle_path);
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index");
        let admits = matches!(
            oracle,
            crate::workspace::seed::CowCapability::Supported
                | crate::workspace::seed::CowCapability::NothingToCopy
        );
        assert_eq!(
            result.seeded, admits,
            "the static-lookup gate follows the real donor/target clone capability"
        );
        if result.seeded {
            assert!(
                result
                    .seed
                    .as_ref()
                    .expect("seed report")
                    .copy_on_write
                    .is_some(),
                "an adopted seed reports the achieved copy mode"
            );
        } else {
            let refusal = result
                .seed
                .as_ref()
                .and_then(|report| report.refusal.as_deref())
                .expect("a declined seed reports its refusal");
            // Assert the refusal wording for the oracle's own class
            // (CodeRabbit follow-up): a clone error must be reported as
            // inconclusive, not as an unsupported filesystem, so a probe that
            // misclassified the error fails here.
            match oracle {
                crate::workspace::seed::CowCapability::Unknown => {
                    assert!(
                        refusal.contains("could not be confirmed"),
                        "the inconclusive refusal names the undecidable probe: {refusal}"
                    );
                }
                crate::workspace::seed::CowCapability::Unsupported => {
                    assert!(
                        refusal.contains("does not support copy-on-write"),
                        "the refusal names the unsupported filesystem: {refusal}"
                    );
                }
                other => panic!("an admitting oracle declined the seed: {other:?}"),
            }
        }
        models.close();
    }

    #[test]
    fn seed_report_copy_on_write_is_backward_compatible() {
        let report = SeedReport {
            donor_root: std::path::PathBuf::from("/repo/main"),
            donor_commit: None,
            donor_branch: None,
            relation: crate::api::index::result::SeedRelation::SameCommit,
            commits_behind: Some(0),
            files_matched: 1,
            files_re_embedded: 0,
            files_deleted: 0,
            divergence_permille: 0,
            copy_on_write: None,
            refusal: None,
        };
        let encoded = serde_json::to_value(&report).expect("encode");
        let mut without = encoded.clone();
        without
            .as_object_mut()
            .expect("object")
            .remove("copy_on_write");
        let old: SeedReport = serde_json::from_value(without).expect("old report decodes");
        assert_eq!(
            old.copy_on_write, None,
            "a pre-#108 report has no copy mode"
        );
        let with = SeedReport {
            copy_on_write: Some(true),
            ..report
        };
        let round_tripped: SeedReport =
            serde_json::from_value(serde_json::to_value(&with).expect("encode"))
                .expect("new report decodes");
        assert_eq!(round_tripped.copy_on_write, Some(true));
    }

    /// A `Cell` used to capture the copy outcome must not make the index
    /// future non-`Send`: a regression to holding it across an await fails
    /// this compile-time assertion.
    #[test]
    fn the_index_future_is_send() {
        fn assert_send<T: Send>(_: T) {}
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        assert_send(service.index(
            &models,
            empty_index_options(Path::new("/nonexistent-test-root")),
        ));
    }

    /// A follow-up run has nothing to do and the rewritten content is actually
    /// searchable from the seeded index (not merely counted).
    async fn assert_target_current_and_searchable(
        service: &WorkspaceIndexService,
        models: &ModelRuntimeManager,
        worktree: &Path,
    ) {
        let follow_up = service
            .index(models, empty_index_options(worktree))
            .await
            .expect("follow-up target index");
        assert_eq!(follow_up.files_added, 0);
        assert_eq!(follow_up.files_modified, 0);
        assert_eq!(follow_up.files_deleted, 0);
        assert_eq!(follow_up.files_failed, 0);
        let context = crate::pipelines::indexed_search::service::context(
            service,
            models,
            &crate::api::context::ContextOptions {
                root: Some(worktree.to_path_buf()),
                routes: vec![crate::api::context::options::ContextRoute {
                    mode: crate::api::context::options::ContextRouteMode::Fts,
                    query: "irrigation".into(),
                }],
                ..crate::api::context::ContextOptions::default()
            },
            None,
            false,
        )
        .await
        .expect("the seeded index serves the rewritten content");
        assert!(
            context
                .items
                .iter()
                .any(|item| item.content.contains("rewritten irrigation note")),
            "the rewritten file is in the seeded index"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_adoption_and_donor_rebuild_overlap_deterministically() {
        let directory = tempdir().expect("repository parent");
        let registry = tempdir().expect("registry parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        for index in 0..20 {
            std::fs::write(
                main.join(format!("file{index}.txt")),
                format!("orchard source {index}"),
            )
            .expect("donor source");
        }
        let registry_path = registry.path().join("workspaces.json");
        let mut target_service = WorkspaceIndexService::with_registry_at(registry_path.clone());
        let donor_service = WorkspaceIndexService::with_registry_at(registry_path);
        let models = ModelRuntimeManager::new();
        target_service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        let donor_generation = manifest_at(&main).storage_generation;
        // The target shares 19 files and rewrites one, so adoption is real
        // work and the re-embedded count proves the delta.
        for index in 0..20 {
            let contents = if index == 0 {
                "rewritten irrigation note".to_owned()
            } else {
                format!("orchard source {index}")
            };
            std::fs::write(worktree.join(format!("file{index}.txt")), contents).expect("target");
        }
        // Deterministic overlap: adoption parks between selection and the
        // copy-time re-check, and the rebuild completes inside that window, so
        // adoption must re-inspect the donor (the published generation differs
        // from the one selection saw).
        let gate = Arc::new(AdoptionGate::default());
        target_service.adoption_gate = Some(Arc::clone(&gate));
        let target = Box::pin(target_service.index(&models, empty_index_options(&worktree)));
        let rebuild = Box::pin(async {
            gate.wait_until_entered().await;
            // Change donor content only now: selection measured the donor
            // before this point, so a stale measurement and the fresh one
            // differ, and the report proves which one adoption used.
            std::fs::write(main.join("file1.txt"), "donor changed one")
                .expect("donor change during the rebuild");
            let result = donor_service
                .index(&models, {
                    let mut options = empty_index_options(&main);
                    options.rebuild = true;
                    options
                })
                .await;
            gate.release();
            result
        });
        let (target_result, donor_result) =
            tokio::time::timeout(std::time::Duration::from_secs(120), async {
                tokio::join!(target, rebuild)
            })
            .await
            .expect("adoption and the donor rebuild must not deadlock");
        // Disarm the gate: it is a one-shot barrier and a later adoption on
        // this service must not park forever.
        target_service.adoption_gate = None;
        let target = target_result.expect("the target is never blocked by the donor");
        let donor = donor_result.expect("the donor rebuild completes while adoption is parked");
        assert_eq!(donor.files_failed, 0, "the donor rebuild is consistent");
        assert!(
            target.seeded,
            "the target adopts across the rebuild instead of falling back"
        );
        // The target rewrote file0 and the donor changed file1 mid-rebuild, so
        // a fresh measurement matches 18 files; the pre-rebuild selection
        // measured 19. The report proves the re-measurement actually happened.
        assert_eq!(
            target.files_added + target.files_modified,
            2,
            "the rewritten target file and the donor-changed file are re-embedded"
        );
        assert_eq!(
            target.files_unchanged, 18,
            "the other 18 files come from the donor generation"
        );
        let report = target.seed.as_ref().expect("seed report");
        assert_eq!(
            report.files_matched, 18,
            "the report carries the post-rebuild measurement, not the selection-time one"
        );
        assert_eq!(
            report.divergence_permille, 100,
            "2 of 20 files re-embed after the donor change"
        );
        assert_eq!(
            report
                .donor_root
                .canonicalize()
                .expect("reported donor root"),
            main.canonicalize().expect("donor root"),
            "the report names the rebuilt donor"
        );
        // The rebuild published a new generation. The re-inspect is not gated
        // on the generation (it always re-measures), but this pins that the
        // rebuild really landed before adoption resumed.
        assert_ne!(
            manifest_at(&main).storage_generation,
            donor_generation,
            "the rebuild replaced the donor generation"
        );
        // The target ends current and serves the rewritten content.
        assert_target_current_and_searchable(&target_service, &models, &worktree).await;
        models.close();
    }

    #[tokio::test]
    async fn a_donor_rebuilt_between_selection_and_adoption_is_remeasured() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        // The worktree shares one.txt and adds two.txt. Selection measures the
        // donor before it knows two.txt; the test hook then rebuilds the donor
        // WITH two.txt, so adoption must re-measure against the new
        // generation instead of trusting the stale measurement.
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        std::fs::write(worktree.join("two.txt"), "irrigation notes for the orchard")
            .expect("added");
        std::fs::write(main.join("two.txt"), "irrigation notes for the orchard")
            .expect("donor adds");
        service.donor_mutation_after_selection = Some(DonorMutationAfterSelection::Rebuild);
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index");
        assert!(
            result.seeded,
            "the rebuilt donor is adopted after re-measurement"
        );
        let report = result.seed.as_ref().expect("seed report");
        assert_eq!(
            report
                .donor_root
                .canonicalize()
                .expect("reported donor root"),
            main.canonicalize().expect("donor root")
        );
        assert_eq!(
            result.files_added + result.files_modified,
            0,
            "the re-measured donor covers the whole target"
        );
        assert_eq!(result.files_unchanged, 2);
        models.close();
    }

    #[tokio::test]
    async fn a_donor_updated_in_place_past_the_guard_is_refused_at_adoption() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        // Nine extra files land in the donor's tree; an incremental update
        // indexes them in place, keeping the storage generation. Selection
        // measured only one.txt, so adoption must re-measure and refuse
        // (CodeRabbit review: generation equality cannot vouch for content).
        for index in 0..9 {
            std::fs::write(
                main.join(format!("extra{index}.txt")),
                format!("extra orchard file {index}"),
            )
            .expect("donor growth");
        }
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        service.donor_mutation_after_selection = Some(DonorMutationAfterSelection::Update);
        // Force the probe to refuse: the re-measured over-threshold refusal
        // must still win because it runs before the copy-on-write gate.
        service.cow_copy_capability = Some(crate::workspace::seed::CowCapability::Unsupported);
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index");
        assert!(
            !result.seeded,
            "an in-place donor update past the guard is refused at adoption"
        );
        let refusal = result
            .seed
            .as_ref()
            .and_then(|report| report.refusal.as_deref())
            .expect("the re-measured refusal is reported");
        assert!(
            refusal.contains("threshold"),
            "reason names the guard: {refusal}"
        );
        assert_eq!(result.files_added, 1, "the worktree builds fresh instead");
        models.close();
    }

    #[tokio::test]
    async fn a_donor_disabled_between_selection_and_adoption_is_skipped_without_panicking() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let mut service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        // The donor is disabled after selection: its manifest no longer
        // carries an embedding, so the adoption must skip it — never panic on
        // the invalidated selection invariant.
        service.donor_mutation_after_selection = Some(DonorMutationAfterSelection::Disable);
        let result = service
            .index(&models, empty_index_options(&worktree))
            .await
            .expect("worktree index without a panic");
        assert!(!result.seeded, "a disabled donor is skipped");
        assert_eq!(result.files_added, 1, "the worktree pays a full build");
        models.close();
    }

    #[tokio::test]
    async fn an_implicit_build_never_adopts_a_remote_donor_model() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        std::fs::write(main.join("one.txt"), "orchard rows and orchard vines").expect("source");
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        // Rewrite the donor's recorded model to a remote reference: a
        // no-signal implicit build must not adopt it.
        let donor = manifest_at(&main);
        let mut embedding = donor.embedding().expect("embedding").clone();
        embedding.model.provider = "dashscope".into();
        embedding.model.name = "text-embedding-v4".into();
        let mut rewritten = donor.clone();
        rewritten.workspace.index =
            IndexState::Enabled(crate::domain::IndexDescriptor::single(embedding));
        let _writer = crate::workspace::lock::acquire_home_lock_eventually(
            &donor.path,
            LockMode::Write,
            "test.rewrite_model",
        );
        super::write_workspace_manifest(&donor.path, &rewritten).expect("rewrite donor model");
        // The worktree shares the donor's file, so selection offers the
        // donor's (remote) model — which an implicit build must refuse.
        std::fs::write(worktree.join("one.txt"), "orchard rows and orchard vines").expect("same");
        let options = IndexOptions {
            root: Some(worktree.clone()),
            implicit: true,
            ..IndexOptions::default()
        };
        let result = service
            .index(&models, options)
            .await
            .expect("implicit worktree index");
        assert!(!result.seeded, "a remote donor model is never adopted");
        let reference = manifest_at(&worktree)
            .embedding()
            .expect("embedding")
            .model
            .reference();
        assert!(
            reference.starts_with("local/"),
            "an implicit build falls back to a local model, not the donor's remote model: {reference}"
        );
        models.close();
    }

    /// The measured break-even behind `SEED_MAX_DIVERGENCE_RATIO` (issue #105):
    /// compares an adopted build's wall time against a fresh build at
    /// increasing divergence. Run explicitly with
    /// `cargo test -p zg-engine --lib --ignored seed_guard_break_even_measurement -- --nocapture`.
    #[tokio::test]
    #[ignore = "timing measurement, not a correctness test"]
    async fn seed_guard_break_even_measurement() {
        let directory = tempdir().expect("repository parent");
        let (main, worktree) = git_repo_fixture(directory.path());
        let files = 120;
        for index in 0..files {
            std::fs::write(
                main.join(format!("file{index}.txt")),
                format!("measurement corpus contents {index}"),
            )
            .expect("source");
        }
        let service = WorkspaceIndexService::with_test_registry();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&main))
            .await
            .expect("donor index");
        for diverged in [0, 60, 102, 114, 120] {
            for index in 0..files {
                let contents = if index < diverged {
                    format!("diverged corpus contents {index}")
                } else {
                    format!("measurement corpus contents {index}")
                };
                std::fs::write(worktree.join(format!("file{index}.txt")), contents)
                    .expect("target file");
            }
            // Each measurement starts from a brand-new workspace: seeding is
            // only attempted for a workspace without an existing index.
            let _ = std::fs::remove_dir_all(worktree.join(".zvec-grep"));
            let started = std::time::Instant::now();
            let seeded = service
                .index(&models, empty_index_options(&worktree))
                .await
                .expect("seeded run");
            let seed_ms = started.elapsed().as_millis();
            if diverged * 100 <= 102 * 100 {
                // Rows at or below the guard (102/120 = 85%) measure adoption;
                // rows above it measure a refusal plus a fresh build, which
                // the printed label must not present as an adopted build.
                assert!(
                    seeded.seeded,
                    "in-guard rows must adopt for the timing to measure adoption"
                );
            }
            std::fs::remove_dir_all(worktree.join(".zvec-grep")).expect("reset target");
            let started = std::time::Instant::now();
            let fresh = service
                .index(&models, {
                    let mut options = empty_index_options(&worktree);
                    options.rebuild = true;
                    options
                })
                .await
                .expect("fresh run");
            let fresh_ms = started.elapsed().as_millis();
            println!(
                "divergence {}/{} ({:.0}%): seeded={} seed={}ms fresh={}ms re-embed={}",
                diverged,
                files,
                f64::from(diverged) / f64::from(files) * 100.0,
                seeded.seeded,
                seed_ms,
                fresh_ms,
                seeded.files_added + seeded.files_modified,
            );
            let _ = fresh;
        }
        models.close();
    }
}
