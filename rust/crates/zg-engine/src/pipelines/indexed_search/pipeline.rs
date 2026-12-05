use super::storage::SearchStorage;

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Instant,
};

use async_trait::async_trait;

use crate::{
    EngineError,
    api::context::{
        options::{ContextRoute as SearchRoute, ContextRouteMode as SearchRouteMode, QueryFilter},
        result::{
            MatchedBy, SearchFinalTrace, SearchFusionTrace, SearchHitTrace, SearchRecallTrace,
            TimingEntry,
        },
    },
    domain::{
        CodeMetadata, Content, Entity, EntityFragment, EntityId, EntityMetadata, FileId,
        FileRecord, Range, SymbolType,
        model::{EmbeddingModelInfo, EmbeddingPurpose},
    },
    file_selection::GlobMatcher,
    models::{EmbeddingOptions, ModelError, ModelRuntimeLease},
    storage::types::{StoragePathFilter, StorageSearchFilter, StorageSearchHit, StoredSearchData},
};

use super::{
    format_filter::{compile_format_filter, matches_file_name},
    path_filter::{all, compile_path_filter},
    shape::QueryShape,
    sibling,
};

const DEFAULT_LIMIT: usize = 7;
/// Suffix of the synthesized symbol-preference recall route, derived from a
/// plan route and therefore sharing its fusion weights.
pub(super) const PREFER_SYMBOL_SUFFIX: &str = ".prefer-symbol";
const RRF_K: f64 = 60.0;
// Discordant routes and candidates straddling the result budget use a dominant route.
const DISCORDANT_ROUTE_RRF_WEIGHT: f64 = 0.07;
const ROUTE_RANK_AGREEMENT_FACTOR: f64 = 2.5;
const MAX_CORROBORATION_RATIO: f64 = 0.25;
const FULL_FUSION_TAIL_MULTIPLIER: usize = 2;
const RECALL_INITIAL_DEPTH: usize = 200;
const RECALL_MAX_DEPTH: usize = 2_000;
const RECALL_GROWTH_FACTOR: usize = 2;
const RECALL_TARGET_FACTOR: usize = 5;
const RECALL_MIN_TARGET_CANDIDATES: usize = 50;
/// Upper bound on the candidate count the member/container merge will process.
/// The adaptive-recall loop exits once its target is reached, so realistic
/// candidate sets stay in the hundreds; above this cap the merge is skipped and
/// results keep today's entity-granular shape.
const MEMBER_MERGE_MAX_CANDIDATES: usize = 2_048;

#[derive(Clone, Debug)]
pub(crate) struct SearchPlan {
    pub routes: Vec<SearchRoute>,
    pub limit: Option<usize>,
    pub trace: bool,
    pub prefer_symbol: bool,
    pub filter: QueryFilter,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedSearchRoute {
    pub id: String,
    pub mode: SearchRouteMode,
    pub query: String,
}

#[derive(Clone, Debug)]
pub(crate) struct SearchEvidence {
    pub fragment: EntityFragment,
}

#[derive(Clone, Debug)]
pub(crate) struct SearchHit {
    pub entity: Entity,
    pub file: FileRecord,
    pub evidence: Vec<SearchEvidence>,
    pub rank: usize,
    pub score: f64,
    pub matched_by: MatchedBy,
    /// Value members merged into this hit's declaration. The hit's
    /// `matched_by` describes the merged group — the union of the routes any
    /// constituent matched — while `evidence` keeps only the declaration's
    /// own fragments.
    pub merged_symbols: Vec<MergedMember>,
    pub trace: Option<SearchHitTrace>,
}

#[derive(Clone, Debug)]
pub(crate) struct SearchPlanResult {
    pub routes: Vec<ResolvedSearchRoute>,
    pub hits: Vec<SearchHit>,
    pub timings: Vec<TimingEntry>,
}

#[async_trait]
pub(crate) trait SearchEmbeddingRuntime: Send + Sync {
    fn info(&self) -> &EmbeddingModelInfo;

    async fn embed_queries(&self, queries: &[String]) -> Result<Vec<Vec<f32>>, ModelError>;
}

#[async_trait]
impl SearchEmbeddingRuntime for ModelRuntimeLease {
    fn info(&self) -> &EmbeddingModelInfo {
        self.info()
    }

    async fn embed_queries(&self, queries: &[String]) -> Result<Vec<Vec<f32>>, ModelError> {
        self.embed(
            &queries
                .iter()
                .cloned()
                .map(|text| vec![Content::Text(text)])
                .collect::<Vec<_>>(),
            EmbeddingOptions {
                purpose: EmbeddingPurpose::Query,
                // Query vectors must come from the provider the index was
                // built with; a mid-embed CPU fallback would silently mix
                // runtimes, so it is refused here.
                allow_provider_fallback: false,
                ..EmbeddingOptions::default()
            },
            None,
        )
        .await
        .map(|result| result.vectors)
    }
}

pub(crate) struct RequestEmbeddingRuntime<'a> {
    pub model: &'a ModelRuntimeLease,
    pub signal: Option<tokio_util::sync::CancellationToken>,
}

#[async_trait]
impl SearchEmbeddingRuntime for RequestEmbeddingRuntime<'_> {
    fn info(&self) -> &EmbeddingModelInfo {
        self.model.info()
    }

    async fn embed_queries(&self, queries: &[String]) -> Result<Vec<Vec<f32>>, ModelError> {
        self.model
            .embed(
                &queries
                    .iter()
                    .cloned()
                    .map(|text| vec![Content::Text(text)])
                    .collect::<Vec<_>>(),
                EmbeddingOptions {
                    purpose: EmbeddingPurpose::Query,
                    allow_provider_fallback: false,
                    signal: self.signal.clone(),
                    ..EmbeddingOptions::default()
                },
                None,
            )
            .await
            .map(|result| result.vectors)
    }
}

#[derive(Clone)]
struct RecallRoute {
    route: ResolvedSearchRoute,
    filter: Option<StorageSearchFilter>,
    vector_route_id: Option<String>,
}

#[derive(Clone)]
pub(super) struct Candidate {
    pub(super) id: EntityId,
    pub(super) file_id: FileId,
    pub(super) sources: HashSet<SearchRouteMode>,
    pub(super) recall: Vec<SearchRecallTrace>,
    pub(super) evidence: Vec<InternalEvidence>,
    pub(super) score: f64,
    pub(super) rank: usize,
    pub(super) merged_members: Vec<MergedMember>,
}

/// A value member folded into its declaration's candidate: the member's
/// symbol metadata and source span, kept so structured consumers can still
/// resolve the merged member to its own unit.
#[derive(Clone, Debug)]
pub(crate) struct MergedMember {
    pub metadata: CodeMetadata,
    pub range: Range,
}

#[derive(Clone)]
pub(super) struct InternalEvidence {
    pub(super) hit: StorageSearchHit,
    pub(super) path: SearchRouteMode,
    pub(super) route_id: String,
    pub(super) rank: usize,
}

pub(crate) async fn search_workspace_index(
    workspace_root: &Path,
    plan: SearchPlan,
    storage: &dyn SearchStorage,
    embedding_models: &[&dyn SearchEmbeddingRuntime],
) -> Result<SearchPlanResult, EngineError> {
    if embedding_models.len() > 1 {
        return Err(EngineError::unsupported(
            "this version supports only one embedding model per workspace",
        ));
    }
    let total_started = Instant::now();
    let plan_started = Instant::now();
    let routes = resolve_routes(&plan.routes)?;
    validate_modified_range(&plan)?;
    let limit = plan.limit.unwrap_or(DEFAULT_LIMIT);
    let plan_duration = plan_started.elapsed();

    let filter_started = Instant::now();
    let filter = search_plan_to_storage_filter(workspace_root, &plan, storage)?;
    let filter_duration = filter_started.elapsed();
    let has_searchable_files = !filter_matches_no_files(filter.as_ref());

    let embedding_started = Instant::now();
    let vectors = if has_searchable_files
        && routes
            .iter()
            .any(|route| route.mode == SearchRouteMode::Vector)
    {
        let model = embedding_models.first().ok_or_else(|| {
            EngineError::unsupported("vector search requires a configured embedding model")
        })?;
        embed_vector_routes(&routes, *model).await?
    } else {
        HashMap::new()
    };
    let embedding_duration = embedding_started.elapsed();

    let recall_started = Instant::now();
    let mut candidates = HashMap::new();
    let mut outcome = RecallOutcome::default();
    let mut recall = AdaptiveRecall::new(&routes, filter.as_ref(), plan.prefer_symbol);
    if has_searchable_files && limit > 0 {
        outcome = collect_adaptive_recall(&mut recall, &vectors, limit, storage, &mut candidates)?;
    }
    let mut recall_duration = recall_started.elapsed();

    let fusion_started = Instant::now();
    let weights = FusionWeights::for_routes(&routes);
    let mut merged = fuse_and_merge(&candidates, limit, &weights, storage)?;
    // Merging can collapse a saturated candidate set below the result budget
    // — one declaration plus a page of its value members. While deeper
    // matches may exist, resume the recall pagination so the freed budget
    // fills with declarations instead of staying empty.
    if has_searchable_files && limit > 0 && merged.len() < limit {
        while merged.len() < limit && outcome.saturated && !outcome.at_max_depth {
            let page_started = Instant::now();
            recall.advance();
            outcome.saturated = recall.collect_page(&vectors, storage, &mut candidates)?;
            recall_duration += page_started.elapsed();
            outcome.at_max_depth = recall.at_max_depth();
            merged = fuse_and_merge(&candidates, limit, &weights, storage)?;
        }
    }
    let fusion_duration = fusion_started.elapsed();

    let load_started = Instant::now();
    // Multi-answer expansion reorders the fused cut for structural queries; a
    // plain plan keeps the rank-like cut unchanged. The anchor-confidence
    // check runs on recall traces alone, so queries that never expand pay no
    // window-load cost. Expansion sees the member-merged groups: value
    // members folded into their declarations no longer occupy cut slots.
    let hits = if sibling::applicable(limit, &routes, merged.len())
        && sibling::anchor_confident(&merged)
    {
        let selection = sibling::expand(merged, limit, storage)?;
        let mut data = selection.data;
        build_hits(
            selection.candidates,
            limit,
            plan.trace,
            &mut data,
            &selection.promoted,
        )?
    } else {
        let selected = merged.into_iter().take(limit).collect::<Vec<_>>();
        load_candidates(selected, limit, plan.trace, storage)?
    };
    let load_duration = load_started.elapsed();

    Ok(SearchPlanResult {
        routes,
        hits,
        timings: vec![
            timing("search_plan", plan_duration),
            timing("search_filter", filter_duration),
            timing("query_embedding", embedding_duration),
            timing("recall", recall_duration),
            timing("fusion", fusion_duration),
            timing("load_results", load_duration),
            timing("search_total", total_started.elapsed()),
        ],
    })
}

fn resolve_routes(routes: &[SearchRoute]) -> Result<Vec<ResolvedSearchRoute>, EngineError> {
    if routes.is_empty() {
        return Err(EngineError::invalid_argument(
            "search plan requires at least one route",
        ));
    }
    let mut counts = HashMap::<SearchRouteMode, usize>::new();
    routes
        .iter()
        .enumerate()
        .map(|(index, route)| {
            let query = route.query.trim();
            if query.is_empty() {
                return Err(EngineError::invalid_argument(format!(
                    "search route {index} requires a non-empty query"
                )));
            }
            let count = counts.entry(route.mode).or_default();
            *count += 1;
            let base = match route.mode {
                SearchRouteMode::Fts => "fts",
                SearchRouteMode::Vector => "vector",
            };
            Ok(ResolvedSearchRoute {
                id: if *count == 1 {
                    base.to_owned()
                } else {
                    format!("{base}-{count}")
                },
                mode: route.mode,
                query: query.to_owned(),
            })
        })
        .collect()
}

fn validate_modified_range(plan: &SearchPlan) -> Result<(), EngineError> {
    if plan.filter.modified_after_epoch_ms.is_some_and(|after| {
        plan.filter
            .modified_before_epoch_ms
            .is_some_and(|before| after > before)
    }) {
        Err(EngineError::invalid_argument(
            "modified-after must not be later than modified-before",
        ))
    } else {
        Ok(())
    }
}

struct ModelQueryVector {
    model: String,
    values: Vec<f32>,
}

async fn embed_vector_routes(
    routes: &[ResolvedSearchRoute],
    model: &dyn SearchEmbeddingRuntime,
) -> Result<HashMap<String, ModelQueryVector>, EngineError> {
    model.info().validate()?;
    let vector_routes = routes
        .iter()
        .filter(|route| route.mode == SearchRouteMode::Vector)
        .collect::<Vec<_>>();
    let maximum = model.info().max_batch_size;
    let mut vectors = HashMap::new();
    for batch in vector_routes.chunks(maximum) {
        let queries = batch
            .iter()
            .map(|route| route.query.clone())
            .collect::<Vec<_>>();
        let embedded = model
            .embed_queries(&queries)
            .await
            .map_err(ModelError::into_engine_error)?;
        if embedded.len() != batch.len() {
            return Err(EngineError::internal(
                "embedding model returned the wrong number of query vectors",
            ));
        }
        for (route, vector) in batch.iter().zip(embedded) {
            vectors.insert(
                route.id.clone(),
                ModelQueryVector {
                    model: model.info().model.reference(),
                    values: vector,
                },
            );
        }
    }
    Ok(vectors)
}

/// The adaptive-recall pagination state, resumable across fuse/merge rounds.
struct AdaptiveRecall {
    recall_routes: Vec<RecallRoute>,
    previous_depth: usize,
    depth: usize,
}

/// How the last recall page ended.
#[derive(Default)]
struct RecallOutcome {
    /// At least one route returned a full depth page, so deeper matches may
    /// exist beyond the current depth.
    saturated: bool,
    /// The pagination reached its maximum depth.
    at_max_depth: bool,
}

impl AdaptiveRecall {
    fn new(
        routes: &[ResolvedSearchRoute],
        filter: Option<&StorageSearchFilter>,
        prefer_symbol: bool,
    ) -> Self {
        Self {
            recall_routes: build_recall_routes(routes, filter, prefer_symbol),
            previous_depth: 0,
            depth: RECALL_INITIAL_DEPTH,
        }
    }

    /// Fetches one page at the current depth, adding new candidates.
    ///
    /// Returns whether any route saturated its page — deeper matches may
    /// exist beyond the current depth.
    fn collect_page(
        &self,
        vectors: &HashMap<String, ModelQueryVector>,
        storage: &dyn SearchStorage,
        candidates: &mut HashMap<EntityId, Candidate>,
    ) -> Result<bool, EngineError> {
        let mut saturated = false;
        for route in &self.recall_routes {
            let hits = match route.route.mode {
                SearchRouteMode::Fts => {
                    storage.search_fts(&route.route.query, self.depth, route.filter.as_ref())?
                }
                SearchRouteMode::Vector => vectors
                    .get(route.vector_route_id.as_deref().unwrap_or(&route.route.id))
                    .map_or_else(
                        || Ok(Vec::new()),
                        |vector| {
                            storage.search_vector(
                                &vector.model,
                                &vector.values,
                                self.depth,
                                route.filter.as_ref(),
                            )
                        },
                    )?,
            };
            saturated |= hits.len() >= self.depth;
            add_recall_hits(candidates, &hits, &route.route, self.previous_depth)?;
        }
        Ok(saturated)
    }

    fn at_max_depth(&self) -> bool {
        self.depth >= RECALL_MAX_DEPTH
    }

    /// Doubles the page depth for the next page.
    fn advance(&mut self) {
        self.previous_depth = self.depth;
        self.depth = (self.depth * RECALL_GROWTH_FACTOR).min(RECALL_MAX_DEPTH);
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_adaptive_recall(
    recall: &mut AdaptiveRecall,
    vectors: &HashMap<String, ModelQueryVector>,
    limit: usize,
    storage: &dyn SearchStorage,
    candidates: &mut HashMap<EntityId, Candidate>,
) -> Result<RecallOutcome, EngineError> {
    let target = (limit * RECALL_TARGET_FACTOR).max(RECALL_MIN_TARGET_CANDIDATES);
    loop {
        let more_may_exist = recall.collect_page(vectors, storage, candidates)?;
        if candidates.len() >= target || !more_may_exist || recall.at_max_depth() {
            return Ok(RecallOutcome {
                saturated: more_may_exist,
                at_max_depth: recall.at_max_depth(),
            });
        }
        recall.advance();
    }
}

fn build_recall_routes(
    routes: &[ResolvedSearchRoute],
    filter: Option<&StorageSearchFilter>,
    prefer_symbol: bool,
) -> Vec<RecallRoute> {
    let mut output = routes
        .iter()
        .cloned()
        .map(|route| RecallRoute {
            vector_route_id: (route.mode == SearchRouteMode::Vector).then(|| route.id.clone()),
            route,
            filter: filter.cloned(),
        })
        .collect::<Vec<_>>();
    if prefer_symbol {
        let mut symbol_routes = HashSet::new();
        for route in routes {
            // Model expansion creates independent vector searches, while symbol
            // recall still searches all FTS partitions for the original route.
            let logical_id = route
                .id
                .split_once('@')
                .map_or(route.id.as_str(), |(id, _)| id);
            if !symbol_routes.insert(logical_id) {
                continue;
            }
            let symbol_names = extract_symbol_names(&route.query);
            if symbol_names.is_empty() {
                continue;
            }
            let mut symbol_filter = filter.cloned().unwrap_or_default();
            symbol_filter.symbol_names = Some(symbol_names);
            output.push(RecallRoute {
                route: ResolvedSearchRoute {
                    id: format!("{logical_id}{PREFER_SYMBOL_SUFFIX}"),
                    mode: SearchRouteMode::Fts,
                    query: route.query.clone(),
                },
                filter: Some(symbol_filter),
                vector_route_id: None,
            });
        }
    }
    output
}

fn add_recall_hits(
    candidates: &mut HashMap<EntityId, Candidate>,
    hits: &[StorageSearchHit],
    route: &ResolvedSearchRoute,
    start_index: usize,
) -> Result<(), EngineError> {
    for (index, hit) in hits.iter().enumerate().skip(start_index) {
        let rank = index + 1;
        let candidate = candidates
            .entry(hit.entity_id.clone())
            .or_insert_with(|| Candidate {
                id: hit.entity_id.clone(),
                file_id: hit.file_id,
                sources: HashSet::new(),
                recall: Vec::new(),
                evidence: Vec::new(),
                score: 0.0,
                rank: usize::MAX,
                merged_members: Vec::new(),
            });
        if candidate.file_id != hit.file_id {
            return Err(EngineError::storage_failure(
                "search hits disagree on entity file ownership",
            ));
        }
        candidate.sources.insert(route.mode);
        candidate.evidence.push(InternalEvidence {
            hit: hit.clone(),
            path: route.mode,
            route_id: route.id.clone(),
            rank,
        });
        add_or_update_recall(
            &mut candidate.recall,
            SearchRecallTrace {
                path: route.mode,
                route_id: route.id.clone(),
                query: route.query.clone(),
                found: true,
                rank: Some(rank),
                score: Some(hit.score),
                forced: false,
                reason: None,
            },
        );
    }
    Ok(())
}

fn add_or_update_recall(recall: &mut Vec<SearchRecallTrace>, next: SearchRecallTrace) {
    if let Some(existing) = recall
        .iter_mut()
        .find(|item| item.path == next.path && item.route_id == next.route_id)
    {
        if existing
            .rank
            .is_none_or(|rank| next.rank.is_some_and(|next_rank| next_rank < rank))
        {
            *existing = next;
        }
    } else {
        recall.push(next);
    }
}

/// Per-route fusion weights.
///
/// Each route is weighted by the shape of its own query. A primary group shares
/// one query across its routes, but `--fuse` combines groups whose queries
/// differ, and a single identifier query must not set the balance for a
/// natural-language sibling.
#[derive(Debug)]
struct FusionWeights {
    by_route: HashMap<String, (f64, f64)>,
    fallback: (f64, f64),
}

impl FusionWeights {
    fn for_routes(routes: &[ResolvedSearchRoute]) -> Self {
        Self {
            by_route: routes
                .iter()
                .map(|route| {
                    (
                        route.id.clone(),
                        QueryShape::classify(&route.query).fusion_weights(),
                    )
                })
                .collect(),
            fallback: QueryShape::Identifier.fusion_weights(),
        }
    }

    fn for_route(&self, route_id: &str) -> (f64, f64) {
        self.by_route
            .get(route_id)
            .or_else(|| {
                // The recall stage adds a synthesized symbol route derived from
                // a plan route; it must keep that route's query shape.
                route_id
                    .strip_suffix(PREFER_SYMBOL_SUFFIX)
                    .and_then(|base| self.by_route.get(base))
            })
            .copied()
            .unwrap_or(self.fallback)
    }
}

/// Scores and ranks the recalled candidates, then merges value members into
/// their declarations. Re-runnable on a growing candidate map: the map is
/// only read, so a recall round can add candidates and re-run this.
fn fuse_and_merge(
    candidates: &HashMap<EntityId, Candidate>,
    limit: usize,
    weights: &FusionWeights,
    storage: &dyn SearchStorage,
) -> Result<Vec<Candidate>, EngineError> {
    let fused = fuse_candidates(candidates, limit, weights);
    merge_member_candidates(fused, storage)
}

fn fuse_candidates(
    candidates: &HashMap<EntityId, Candidate>,
    limit: usize,
    weights: &FusionWeights,
) -> Vec<Candidate> {
    let mut fused = candidates
        .values()
        .cloned()
        .map(|mut candidate| {
            candidate.score = candidate_fusion_score(&candidate.recall, limit, weights);
            candidate
        })
        .collect::<Vec<_>>();
    fused.sort_by(compare_candidates);
    for (index, candidate) in fused.iter_mut().enumerate() {
        candidate.rank = index + 1;
    }
    fused
}

/// Merges value-member candidates into their declaring declaration's candidate.
///
/// Structural parsers emit one entity per declaration and one `Value` entity per
/// field or property member. Without this step both consume result slots, so a
/// bounded result list can cut declaration entities the engine resolved — the
/// issue #123 set-recall loss. A member merges into the container candidate
/// (same file, breadcrumb path equal to the member's scope, source range
/// containing the member's) by taking the group's best score and the union of
/// routes, freeing the member's slot for the next declaration.
///
/// The group score is the maximum of the constituents' scores, never a
/// recomputation over the unioned recall. Survivors are re-sorted by score and
/// then by the group's best pre-merge rank, so the survivor sequence is a
/// subsequence of the pre-merge order: every remaining candidate's rank is
/// equal or better than before the merge, including exact-score ties.
///
/// Above [`MEMBER_MERGE_MAX_CANDIDATES`] candidates the merge is skipped and
/// results keep today's entity-granular shape. The adaptive-recall target
/// (`limit * 5`, minimum 50) keeps default candidate sets far below the cap,
/// but a user-requested limit of roughly 420 or more can exceed it — a safe
/// cliff, not a correctness risk.
fn merge_member_candidates(
    mut fused: Vec<Candidate>,
    storage: &dyn SearchStorage,
) -> Result<Vec<Candidate>, EngineError> {
    if fused.len() > MEMBER_MERGE_MAX_CANDIDATES {
        return Ok(fused);
    }
    let ids = fused
        .iter()
        .map(|candidate| candidate.id.clone())
        .collect::<Vec<_>>();
    let entities: HashMap<EntityId, Entity> = storage.load_entities(&ids)?;

    // Containers are indexable by (file, breadcrumb path); the member's scope
    // is exactly that path.
    let mut containers = HashMap::<(FileId, String), Vec<usize>>::new();
    for (index, candidate) in fused.iter().enumerate() {
        let Some(code) = entities.get(&candidate.id).and_then(container_metadata) else {
            continue;
        };
        containers
            .entry((candidate.file_id, container_path(code)))
            .or_default()
            .push(index);
    }

    let mut merges = Vec::<(usize, usize)>::new();
    for (index, candidate) in fused.iter().enumerate() {
        let Some(entity) = entities.get(&candidate.id) else {
            continue;
        };
        let Some(member_range) = member_source_range(entity) else {
            continue;
        };
        let Some(scope) = member_scope(entity) else {
            continue;
        };
        if let Some(container_index) = find_container_index(
            &fused,
            &entities,
            containers
                .get(&(candidate.file_id, scope))
                .map(Vec::as_slice)
                .unwrap_or_default(),
            index,
            member_range,
        ) {
            merges.push((index, container_index));
        }
    }

    let mut merged_away = vec![false; fused.len()];
    for (member_index, container_index) in merges {
        let member_score = fused[member_index].score;
        let member_rank = fused[member_index].rank;
        let member_sources = fused[member_index].sources.clone();
        let member_recall = fused[member_index].recall.clone();
        let member_entity = entities.get(&fused[member_index].id);
        let merged_member = member_entity
            .and_then(member_metadata)
            .zip(member_entity.and_then(member_source_range))
            .map(|(metadata, range)| MergedMember {
                metadata: metadata.clone(),
                range: *range,
            });
        let container = &mut fused[container_index];
        if container.score < member_score {
            container.score = member_score;
        }
        // The group keeps its best constituent's pre-merge rank so the
        // survivor order stays a subsequence of the fused order, including
        // exact-score ties.
        if container.rank > member_rank {
            container.rank = member_rank;
        }
        container.sources.extend(member_sources);
        for trace in member_recall {
            add_or_update_recall(&mut container.recall, trace);
        }
        container.merged_members.extend(merged_member);
        merged_away[member_index] = true;
    }

    let mut survivors = fused
        .into_iter()
        .zip(merged_away)
        .filter_map(|(candidate, away)| (!away).then_some(candidate))
        .collect::<Vec<_>>();
    // Score first, then the group's best pre-merge rank: equal scores keep
    // the fused order exactly, so no survivor can be demoted by a merge.
    survivors.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.rank.cmp(&right.rank))
            .then_with(|| left.id.as_str().cmp(right.id.as_str()))
    });
    for (index, candidate) in survivors.iter_mut().enumerate() {
        candidate.rank = index + 1;
    }
    Ok(survivors)
}

/// Finds the container candidate for a member: the smallest containing span
/// among the same-file candidates whose breadcrumb path equals the member's
/// scope. Container indices arrive in rank order, so equal spans keep the
/// better rank; `None` leaves the member standalone.
fn find_container_index(
    fused: &[Candidate],
    entities: &HashMap<EntityId, Entity>,
    candidates: &[usize],
    member_index: usize,
    member_range: &Range,
) -> Option<usize> {
    let mut best_container: Option<(usize, u64)> = None;
    for &candidate_index in candidates {
        if candidate_index == member_index {
            continue;
        }
        let Some(candidate_range) = entities
            .get(&fused[candidate_index].id)
            .and_then(container_source_range)
        else {
            continue;
        };
        // `contains` errors on mixed range kinds; a member without a
        // containing container stays standalone.
        if !candidate_range.contains(member_range).unwrap_or(false) {
            continue;
        }
        let candidate_span = span_size(candidate_range);
        if best_container.is_none_or(|(_, current_span)| candidate_span < current_span) {
            best_container = Some((candidate_index, candidate_span));
        }
    }
    best_container.map(|(index, _)| index)
}

fn compare_candidates(left: &Candidate, right: &Candidate) -> std::cmp::Ordering {
    right
        .score
        .total_cmp(&left.score)
        .then_with(|| left.id.as_str().cmp(right.id.as_str()))
}

/// A container candidate's metadata: code metadata naming a declaration.
fn container_metadata(entity: &Entity) -> Option<&CodeMetadata> {
    let code = code_metadata(entity)?;
    match code.symbol_type {
        Some(SymbolType::Value) | None => None,
        Some(_) => code.symbol_name.as_ref().map(|_| code),
    }
}

/// A member candidate's metadata: a scoped value with a text source range.
fn member_metadata(entity: &Entity) -> Option<&CodeMetadata> {
    let code = code_metadata(entity)?;
    match code.symbol_type {
        Some(SymbolType::Value) if code.scope.is_some() => Some(code),
        _ => None,
    }
}

fn member_source_range(entity: &Entity) -> Option<&Range> {
    match entity.source_range {
        Range::Text(_) => member_metadata(entity).map(|_| &entity.source_range),
        // Full and byte-locused members have no comparable span; they stay
        // standalone.
        Range::Full | Range::Byte(_) => None,
    }
}

fn member_scope(entity: &Entity) -> Option<String> {
    member_metadata(entity)?.scope.clone()
}

fn container_source_range(entity: &Entity) -> Option<&Range> {
    match entity.source_range {
        Range::Text(_) => container_metadata(entity).map(|_| &entity.source_range),
        Range::Full | Range::Byte(_) => None,
    }
}

fn span_size(range: &Range) -> u64 {
    match range {
        Range::Text(range) => (range.end_byte_offset() - range.start_byte_offset()) as u64,
        Range::Byte(range) => range.end_offset() - range.start_offset(),
        Range::Full => u64::MAX,
    }
}

fn code_metadata(entity: &Entity) -> Option<&CodeMetadata> {
    match entity.metadata.as_ref()? {
        EntityMetadata::Code(code) => Some(code),
        EntityMetadata::Markdown(_) => None,
    }
}

/// The full breadcrumb path of a container: its own scope chain plus its name.
fn container_path(code: &CodeMetadata) -> String {
    match (&code.scope, &code.symbol_name) {
        (Some(scope), Some(name)) => format!("{scope}::{name}"),
        (None, Some(name)) => name.clone(),
        _ => String::new(),
    }
}

fn candidate_fusion_score(
    recall: &[SearchRecallTrace],
    limit: usize,
    weights: &FusionWeights,
) -> f64 {
    // Best weighted contribution per mode, not merely the best rank: routes
    // carry different weights, so a rank-2 hit on a natural-language vector
    // route outscores a rank-1 hit on an identifier route of the same mode.
    let mut best_by_mode = HashMap::<SearchRouteMode, (f64, usize, &str)>::new();
    for trace in recall {
        let Some(rank) = trace.rank else {
            continue;
        };
        let (lexical, vector) = weights.for_route(&trace.route_id);
        let weight = match trace.path {
            SearchRouteMode::Fts => lexical,
            SearchRouteMode::Vector => vector,
        };
        let score = weight / (RRF_K + rank_as_f64(rank));
        best_by_mode
            .entry(trace.path)
            .and_modify(|best| {
                // Equal weighted contributions are broken by rank: the
                // retained rank drives corroboration, and rank 1 is the more
                // informative evidence even when the weights make the scores
                // coincide (1/61 for identifier rank 1 and 2/122 for
                // natural-language rank 62).
                let better = match score.total_cmp(&best.0) {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Equal => rank < best.1,
                    std::cmp::Ordering::Less => false,
                };
                if better {
                    *best = (score, rank, trace.route_id.as_str());
                }
            })
            .or_insert((score, rank, trace.route_id.as_str()));
    }

    let route_scores = best_by_mode
        .iter()
        .map(|(mode, (score, rank, _))| (*mode, *rank, *score))
        .collect::<Vec<_>>();
    let Some((primary_mode, _, primary_score)) = route_scores
        .iter()
        .max_by(|left, right| left.2.total_cmp(&right.2))
    else {
        return 0.0;
    };

    // FTS and vector ranks are not calibrated to each other. Corroborate close
    // routes in the same rank band, but cap that bonus so deep-tail agreement
    // cannot outvote a strong hit from one route. If routes disagree or straddle
    // a band boundary, let the strongest route lead and discount the weaker rank.
    let min_rank = route_scores.iter().map(|(_, rank, _)| *rank).min();
    let max_rank = route_scores.iter().map(|(_, rank, _)| *rank).max();
    let routes_agree = route_scores.len() > 1
        && min_rank.zip(max_rank).is_some_and(|(min, max)| {
            let deep_cutoff = limit.saturating_mul(FULL_FUSION_TAIL_MULTIPLIER);
            let same_fusion_band = max <= limit || min > deep_cutoff;
            let close_ranks = rank_as_f64(max) <= rank_as_f64(min) * ROUTE_RANK_AGREEMENT_FACTOR;
            same_fusion_band && close_ranks
        });
    let route_corroboration = route_scores
        .iter()
        .filter(|(mode, _, _)| mode != primary_mode)
        .map(|(_, _, score)| score)
        .sum::<f64>();
    let corroboration = if routes_agree {
        route_corroboration.min(*primary_score * MAX_CORROBORATION_RATIO)
    } else {
        DISCORDANT_ROUTE_RRF_WEIGHT * route_corroboration
    };
    *primary_score + corroboration
}

fn load_candidates(
    candidates: Vec<Candidate>,
    limit: usize,
    trace: bool,
    storage: &dyn SearchStorage,
) -> Result<Vec<SearchHit>, EngineError> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let hits = sibling::distinct_evidence_hits(&candidates);
    let mut data = storage.load_search_hits(&hits)?;
    build_hits(candidates, limit, trace, &mut data, &HashSet::new())
}

/// Builds the final hits from candidates, optionally reusing storage data the
/// sibling-expansion path already loaded for its scan window. `promoted` marks
/// candidates that expansion moved into the result cut; their fusion trace
/// records the promotion.
fn build_hits(
    candidates: Vec<Candidate>,
    limit: usize,
    trace: bool,
    data: &mut StoredSearchData,
    promoted: &HashSet<EntityId>,
) -> Result<Vec<SearchHit>, EngineError> {
    let mut loaded = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if let Some(hit) = candidate_to_hit(candidate, limit, trace, data, promoted)? {
            loaded.push(hit);
        }
    }
    Ok(loaded)
}

fn candidate_to_hit(
    candidate: Candidate,
    limit: usize,
    trace: bool,
    data: &mut StoredSearchData,
    promoted: &HashSet<EntityId>,
) -> Result<Option<SearchHit>, EngineError> {
    let promoted_hit = promoted.contains(&candidate.id);
    let Some(stored) = data.entities.remove(&candidate.id) else {
        // A file replacement may remove owners after recall has completed.
        return Ok(None);
    };
    if stored.entity.id != candidate.id
        || stored.entity.file_id != candidate.file_id
        || stored.file.id != candidate.file_id
    {
        return Err(EngineError::storage_failure(
            "loaded search entity has inconsistent ownership",
        ));
    }
    let matched_by = derive_matched_by(&candidate.sources);
    let mut evidence = candidate.evidence;
    evidence.sort_by(|left, right| {
        left.rank
            .cmp(&right.rank)
            .then_with(|| route_mode_order(left.path).cmp(&route_mode_order(right.path)))
            .then_with(|| left.route_id.cmp(&right.route_id))
            .then_with(|| left.hit.document_id.cmp(&right.hit.document_id))
    });
    let mut loaded_evidence = Vec::with_capacity(evidence.len());
    for evidence in evidence {
        let Some(fragment) = data.fragments.get(&evidence.hit.document_id) else {
            continue;
        };
        if fragment.id.as_str() != evidence.hit.document_id
            || !stored
                .entity
                .fragments
                .iter()
                .any(|owned| owned == fragment)
        {
            return Err(EngineError::storage_failure(
                "loaded search fragment has inconsistent ownership",
            ));
        }
        loaded_evidence.push(SearchEvidence {
            fragment: fragment.clone(),
        });
    }
    if loaded_evidence.is_empty() {
        return Ok(None);
    }
    Ok(Some(SearchHit {
        entity: stored.entity,
        file: stored.file,
        evidence: loaded_evidence,
        rank: candidate.rank,
        score: candidate.score,
        matched_by,
        merged_symbols: candidate.merged_members,
        trace: trace.then_some(SearchHitTrace {
            recall: candidate.recall,
            fusion: SearchFusionTrace {
                rank: candidate.rank,
                score: candidate.score,
                // Marks hits sibling expansion promoted into the cut; every
                // other hit keeps the plain fused ordering.
                forced: promoted_hit,
            },
            final_selection: SearchFinalTrace {
                returned_by_limit: candidate.rank <= limit,
                cutoff_rank: limit,
            },
        }),
    }))
}

fn derive_matched_by(sources: &HashSet<SearchRouteMode>) -> MatchedBy {
    match (
        sources.contains(&SearchRouteMode::Fts),
        sources.contains(&SearchRouteMode::Vector),
    ) {
        (true, true) => MatchedBy::FtsAndVector,
        (false, true) => MatchedBy::Vector,
        (true | false, false) => MatchedBy::Fts,
    }
}

fn route_mode_order(mode: SearchRouteMode) -> u8 {
    match mode {
        SearchRouteMode::Fts => 0,
        SearchRouteMode::Vector => 1,
    }
}

fn extract_symbol_names(query: &str) -> Vec<String> {
    const KEYWORDS: &[&str] = &[
        "class",
        "struct",
        "enum",
        "interface",
        "function",
        "method",
        "type",
        "const",
        "let",
        "var",
        "namespace",
        "where",
        "find",
        "explain",
    ];
    let mut names = HashSet::new();
    for token in query.split(|character: char| {
        !(character.is_ascii_alphanumeric() || matches!(character, '_' | ':' | '~'))
    }) {
        let token = token.trim_matches(':');
        if token.is_empty()
            || KEYWORDS.contains(&token.to_ascii_lowercase().as_str())
            || !token.chars().next().is_some_and(|character| {
                character.is_ascii_alphabetic() || matches!(character, '_' | '~')
            })
        {
            continue;
        }
        let parts = token
            .split("::")
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let Some(name) = parts.last() else {
            continue;
        };
        let resolved = if parts.len() >= 2
            && parts[parts.len() - 2]
                .chars()
                .next()
                .is_some_and(|character| {
                    character.is_ascii_uppercase() || matches!(character, '_' | '~')
                }) {
            format!("{}::{name}", parts[parts.len() - 2])
        } else {
            (*name).to_owned()
        };
        names.insert(resolved);
    }
    let mut names = names.into_iter().collect::<Vec<_>>();
    names.sort();
    names
}

fn search_plan_to_storage_filter(
    workspace_root: &Path,
    plan: &SearchPlan,
    storage: &dyn SearchStorage,
) -> Result<Option<StorageSearchFilter>, EngineError> {
    // Compile even when pushdown is available so invalid rules have one error path.
    let matcher = GlobMatcher::new(workspace_root, &plan.filter.globs)?;
    let types = crate::file_selection::file_types(
        &plan.filter.file_types,
        &plan.filter.excluded_file_types,
    )?;
    let has_types =
        !plan.filter.file_types.is_empty() || !plan.filter.excluded_file_types.is_empty();
    let has_globs = !plan.filter.globs.is_empty();
    let glob_path = if has_globs {
        compile_path_filter(&plan.filter.globs, storage)?
    } else {
        None
    };
    let format_path = compile_format_filter(&plan.filter);
    let push_formats = format_path.is_some() && !storage.has_non_unicode_file_names()?;
    let residual_format = (!push_formats).then_some(format_path.as_ref()).flatten();
    let needs_attributes = plan.filter.modified_after_epoch_ms.is_some()
        || plan.filter.modified_before_epoch_ms.is_some();
    let file_ids = if needs_attributes {
        let attributes = storage.list_file_attributes()?;
        Some(resolve_filtered_paths(
            plan,
            &matcher,
            &types,
            residual_format,
            attributes.iter().map(|file| {
                (
                    file.id,
                    file.relative_path.as_path(),
                    file.modified_epoch_ms,
                )
            }),
        ))
    } else if has_types || residual_format.is_some() || (has_globs && glob_path.is_none()) {
        let paths = storage.list_file_paths()?;
        Some(resolve_filtered_paths(
            plan,
            &matcher,
            &types,
            residual_format,
            paths.iter().map(|(id, path)| (*id, path.as_path(), None)),
        ))
    } else {
        None
    };
    let path = match (glob_path, format_path.filter(|_| push_formats)) {
        (Some(glob), Some(formats)) => Some(all(vec![glob, formats])),
        (glob, formats) => glob.or(formats),
    };
    let symbol_types =
        (!plan.filter.symbol_types.is_empty()).then(|| plan.filter.symbol_types.clone());
    if file_ids.is_none() && symbol_types.is_none() && path.is_none() {
        Ok(None)
    } else {
        Ok(Some(StorageSearchFilter {
            path,
            file_ids,
            symbol_types,
            ..StorageSearchFilter::default()
        }))
    }
}

fn resolve_filtered_paths<'a>(
    plan: &SearchPlan,
    matcher: &GlobMatcher,
    types: &ignore::types::Types,
    format: Option<&StoragePathFilter>,
    files: impl IntoIterator<Item = (FileId, &'a Path, Option<u64>)>,
) -> Vec<FileId> {
    files
        .into_iter()
        .filter(|(_, relative, modified)| {
            matcher.matches_path(relative)
                && !types.matched(relative, false).is_ignore()
                && plan
                    .filter
                    .modified_after_epoch_ms
                    .is_none_or(|after| modified.is_some_and(|modified| modified >= after))
                && plan
                    .filter
                    .modified_before_epoch_ms
                    .is_none_or(|before| modified.is_some_and(|modified| modified <= before))
                && format.is_none_or(|predicate| {
                    relative
                        .file_name()
                        .is_some_and(|name| matches_file_name(predicate, name))
                })
        })
        .map(|(id, _, _)| id)
        .collect()
}

#[cfg(test)]
fn resolve_filtered_file_ids(
    workspace_root: &Path,
    plan: &SearchPlan,
    files: &[FileRecord],
) -> Result<Vec<FileId>, EngineError> {
    let matcher = GlobMatcher::new(workspace_root, &plan.filter.globs)?;
    let format = compile_format_filter(&plan.filter);
    Ok(resolve_filtered_paths(
        plan,
        &matcher,
        &crate::file_selection::file_types(
            &plan.filter.file_types,
            &plan.filter.excluded_file_types,
        )?,
        format.as_ref(),
        files.iter().map(|file| {
            (
                file.id,
                file.relative_path.as_path(),
                file.snapshot.modified_epoch_ms,
            )
        }),
    ))
}

fn filter_matches_no_files(filter: Option<&StorageSearchFilter>) -> bool {
    filter.is_some_and(|filter| {
        filter.file_ids.as_ref().is_some_and(Vec::is_empty)
            || filter.path == Some(StoragePathFilter::None)
    })
}

fn rank_as_f64(rank: usize) -> f64 {
    f64::from(u32::try_from(rank).unwrap_or(u32::MAX))
}

fn timing(name: &str, duration: std::time::Duration) -> TimingEntry {
    TimingEntry {
        name: name.to_owned(),
        duration_micros: duration.as_micros().try_into().unwrap_or(u64::MAX),
        count: None,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };

    /// Weights these fusion tests were written against: the identifier-query
    /// balance, where lexical keeps its historical tie preference. The recall
    /// fixtures use the route ids `fts` and `vector` and rely on the fallback.
    fn code_weights() -> super::FusionWeights {
        super::FusionWeights {
            by_route: HashMap::new(),
            fallback: super::QueryShape::Identifier.fusion_weights(),
        }
    }

    use async_trait::async_trait;

    use crate::{
        EngineResult,
        domain::{
            ByteRange, CodeMetadata, Content, Entity, EntityFragment, EntityId, EntityMetadata,
            FileCategory, FileFormat, FileId, FileIndexStatus, FileRecord, FileSnapshot,
            FragmentId, GlobRule, Range, SymbolType, TextRange,
            model::{EmbeddingModelInfo, Metric},
        },
        models::ModelError,
        storage::types::{
            StoragePathFilter, StorageSearchFilter, StorageSearchHit, StorageSearchPath,
            StoredEntity, StoredFileAttributes, StoredSearchData,
        },
    };

    use super::{
        FusionWeights, GlobMatcher, MatchedBy, QueryFilter, QueryShape, RequestEmbeddingRuntime,
        ResolvedSearchRoute, SearchEmbeddingRuntime, SearchPlan, SearchRecallTrace, SearchRoute,
        SearchRouteMode, SearchStorage, candidate_fusion_score, compile_path_filter,
        search_workspace_index,
    };

    fn recall_with_route(path: SearchRouteMode, rank: usize, route_id: &str) -> SearchRecallTrace {
        let mut trace = recall(path, rank);
        trace.route_id = route_id.to_owned();
        trace
    }

    #[tokio::test]
    async fn query_embeds_refuse_provider_fallback_while_documents_allow_it() {
        // Records the fallback allowance of every embedding request it serves.
        struct RecordingModel {
            info: EmbeddingModelInfo,
            fallback_flags: Arc<Mutex<Vec<bool>>>,
        }

        #[async_trait]
        impl crate::models::EmbeddingModel for RecordingModel {
            fn info(&self) -> &EmbeddingModelInfo {
                &self.info
            }

            async fn embed(
                &self,
                inputs: &[Vec<Content>],
                options: crate::models::EmbeddingOptions,
            ) -> Result<crate::domain::model::EmbeddingResult, ModelError> {
                self.fallback_flags
                    .lock()
                    .expect("flags")
                    .push(options.allow_provider_fallback);
                Ok(crate::domain::model::EmbeddingResult {
                    vectors: inputs.iter().map(|_| vec![0.25; 2]).collect(),
                    truncated: Vec::new(),
                })
            }
        }

        let flags = Arc::new(Mutex::new(Vec::new()));
        let flags_for_factory = Arc::clone(&flags);
        let manager = crate::models::ModelRuntimeManager::with_factory(
            move |_reference, _options, _compute| {
                let flags = Arc::clone(&flags_for_factory);
                Ok(Arc::new(RecordingModel {
                    info: EmbeddingModelInfo {
                        model: crate::domain::model::ModelInfo {
                            provider: "local".to_owned(),
                            name: "fixture".to_owned(),
                            endpoint: None,
                        },
                        dimension: 2,
                        metric: Metric::Cosine,
                        max_batch_size: 8,
                        max_input_tokens: None,
                        max_image_bytes: None,
                        backend: None,
                        dtype: None,
                    },
                    fallback_flags: flags,
                }))
            },
        );
        let lease = manager
            .acquire(crate::models::ModelRuntimeRequest::new(
                "local/fixture",
                crate::domain::model::ModelConfig::default(),
                None,
            ))
            .expect("lease");
        // Query embedding must not silently degrade to CPU: the fallback
        // would mix runtimes against the generation's recorded provider.
        let runtime = RequestEmbeddingRuntime {
            model: &lease,
            signal: None,
        };
        runtime
            .embed_queries(&["orchard".to_owned()])
            .await
            .expect("query embed");
        // Document embedding keeps the fallback for availability.
        lease
            .embed(
                &[vec![Content::Text("orchard".to_owned())]],
                crate::models::EmbeddingOptions::default(),
                None,
            )
            .await
            .expect("document embed");
        assert_eq!(
            *flags.lock().expect("flags"),
            vec![false, true],
            "query embeds refuse the provider fallback; documents keep it"
        );
    }

    fn recall(path: SearchRouteMode, rank: usize) -> SearchRecallTrace {
        SearchRecallTrace {
            path,
            route_id: match path {
                SearchRouteMode::Fts => "fts",
                SearchRouteMode::Vector => "vector",
            }
            .to_owned(),
            query: "query".to_owned(),
            found: true,
            rank: Some(rank),
            score: None,
            forced: false,
            reason: None,
        }
    }

    struct FixtureModel {
        info: EmbeddingModelInfo,
        calls: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl FixtureModel {
        fn new() -> Self {
            Self {
                info: EmbeddingModelInfo {
                    model: crate::domain::model::ModelInfo {
                        provider: "local".to_owned(),
                        name: "fixture".to_owned(),
                        endpoint: None,
                    },
                    dimension: 2,
                    metric: Metric::Cosine,
                    max_batch_size: 8,
                    max_input_tokens: None,
                    max_image_bytes: None,
                    backend: None,
                    dtype: None,
                },
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl SearchEmbeddingRuntime for FixtureModel {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        async fn embed_queries(&self, queries: &[String]) -> Result<Vec<Vec<f32>>, ModelError> {
            self.calls
                .lock()
                .expect("query call mutex")
                .push(queries.to_vec());
            Ok(queries.iter().map(|_| vec![0.25, 0.75]).collect())
        }
    }

    struct FixtureStorage {
        paths_only: bool,
        forbid_enumeration: bool,
        files: Vec<FileRecord>,
        entities: HashMap<String, StoredEntity>,
        fts: HashMap<String, Vec<FixtureHit>>,
        vector: Vec<FixtureHit>,
        filters: Arc<Mutex<Vec<Option<StorageSearchFilter>>>>,
        load_batches: Mutex<Vec<Vec<StorageSearchHit>>>,
    }

    struct FixtureHit {
        hit: StorageSearchHit,
        fragment: EntityFragment,
    }

    impl FixtureStorage {
        fn hits_with_filter(
            &self,
            hits: &[FixtureHit],
            limit: usize,
            filter: Option<&StorageSearchFilter>,
        ) -> Vec<StorageSearchHit> {
            self.filters
                .lock()
                .expect("filter mutex")
                .push(filter.cloned());
            hits.iter()
                .filter(|hit| {
                    filter
                        .and_then(|filter| filter.file_ids.as_ref())
                        .is_none_or(|ids| ids.contains(&hit.hit.file_id))
                })
                .filter(|hit| {
                    filter
                        .and_then(|filter| filter.entity_ids.as_ref())
                        .is_none_or(|ids| ids.contains(&hit.hit.entity_id))
                })
                .filter(|hit| {
                    filter
                        .and_then(|filter| filter.path.as_ref())
                        .is_none_or(|predicate| {
                            self.files
                                .iter()
                                .find(|file| file.id == hit.hit.file_id)
                                .is_some_and(|file| {
                                    predicate_matches(predicate, file.relative_path.as_path())
                                })
                        })
                })
                .take(limit)
                .map(|hit| hit.hit.clone())
                .collect()
        }
    }

    impl SearchStorage for FixtureStorage {
        fn list_file_attributes(&self) -> EngineResult<Vec<StoredFileAttributes>> {
            assert!(!self.paths_only, "name filters must only read paths");
            assert!(
                !self.forbid_enumeration,
                "pushdown must not enumerate attributes"
            );
            Ok(self.files.iter().map(StoredFileAttributes::from).collect())
        }

        fn list_file_paths(&self) -> EngineResult<Vec<(FileId, PathBuf)>> {
            assert!(!self.forbid_enumeration, "pushdown must not scan paths");
            Ok(self
                .files
                .iter()
                .map(|file| (file.id, file.relative_path.to_path_buf()))
                .collect())
        }

        fn has_non_unicode_file_names(&self) -> EngineResult<bool> {
            Ok(self.files.iter().any(|file| {
                file.relative_path
                    .file_name()
                    .is_some_and(|name| name.to_str().is_none())
            }))
        }

        fn load_search_hits(&self, hits: &[StorageSearchHit]) -> EngineResult<StoredSearchData> {
            self.load_batches
                .lock()
                .expect("load batches")
                .push(hits.to_vec());
            let mut data = StoredSearchData::default();
            for hit in hits {
                if let Some(entity) = self.entities.get(hit.entity_id.as_str()) {
                    let mut stored = entity.clone();
                    let mut seen = std::collections::HashSet::new();
                    stored.entity.fragments = self
                        .fts
                        .values()
                        .flatten()
                        .chain(&self.vector)
                        .filter(|found| found.hit.entity_id == hit.entity_id)
                        .filter(|found| seen.insert(found.hit.document_id.clone()))
                        .map(|found| EntityFragment {
                            id: FragmentId::from_string(found.hit.document_id.clone()),
                            range: Range::Full,
                        })
                        .collect();
                    data.entities.insert(hit.entity_id.clone(), stored);
                }
                if let Some(found) = self
                    .fts
                    .values()
                    .flatten()
                    .chain(&self.vector)
                    .find(|found| found.hit.document_id == hit.document_id)
                {
                    data.fragments
                        .insert(hit.document_id.clone(), found.fragment.clone());
                }
            }
            Ok(data)
        }

        fn load_entities(&self, ids: &[EntityId]) -> EngineResult<HashMap<EntityId, Entity>> {
            Ok(ids
                .iter()
                .filter_map(|id| {
                    self.entities
                        .get(id.as_str())
                        .map(|stored| (id.clone(), stored.entity.clone()))
                })
                .collect())
        }

        fn search_fts(
            &self,
            query: &str,
            limit: usize,
            filter: Option<&StorageSearchFilter>,
        ) -> EngineResult<Vec<StorageSearchHit>> {
            Ok(self.hits_with_filter(
                self.fts.get(query).map_or(&[], Vec::as_slice),
                limit,
                filter,
            ))
        }

        fn search_vector(
            &self,
            _model: &str,
            _vector: &[f32],
            limit: usize,
            filter: Option<&StorageSearchFilter>,
        ) -> EngineResult<Vec<StorageSearchHit>> {
            Ok(self.hits_with_filter(&self.vector, limit, filter))
        }
    }

    #[tokio::test]
    async fn weighted_fusion_prefers_the_slightly_better_fts_rank() {
        let file = file(1, "src/lib.rs", 100);
        let entity_a = entity(&file, "alpha entity");
        let entity_b = entity(&file, "beta entity");
        let a_fts = hit(&entity_a, 0, StorageSearchPath::Fts, 9.0);
        let b_fts = hit(&entity_b, 0, StorageSearchPath::Fts, 8.0);
        let b_vector = hit(&entity_b, 1, StorageSearchPath::Vector, 0.9);
        let a_vector = hit(&entity_a, 1, StorageSearchPath::Vector, 0.8);
        let storage = FixtureStorage {
            paths_only: false,
            forbid_enumeration: false,
            files: vec![file],
            entities: HashMap::from([
                (entity_a.entity.id.as_str().to_owned(), entity_a.clone()),
                (entity_b.entity.id.as_str().to_owned(), entity_b.clone()),
            ]),
            fts: HashMap::from([("alpha".to_owned(), vec![a_fts, b_fts])]),
            vector: vec![b_vector, a_vector],
            filters: Arc::new(Mutex::new(Vec::new())),
            load_batches: Mutex::default(),
        };
        let model = FixtureModel::new();

        let result = search_workspace_index(
            Path::new("/workspace"),
            plan(vec![
                SearchRoute {
                    mode: SearchRouteMode::Fts,
                    query: "alpha".to_owned(),
                },
                SearchRoute {
                    mode: SearchRouteMode::Vector,
                    query: "alpha".to_owned(),
                },
            ]),
            &storage,
            &[&model],
        )
        .await
        .expect("hybrid search");

        assert_eq!(result.hits.len(), 2);
        assert_eq!(result.hits[0].entity.id, entity_a.entity.id);
        assert_eq!(result.hits[1].entity.id, entity_b.entity.id);
        assert!(
            result
                .hits
                .iter()
                .all(|hit| hit.matched_by == MatchedBy::FtsAndVector)
        );
        assert_eq!(result.hits[0].evidence.len(), 2);
        assert_eq!(
            result.hits[0]
                .trace
                .as_ref()
                .map(|trace| trace.recall.len()),
            Some(2)
        );
        assert_eq!(
            model.calls.lock().expect("query calls").as_slice(),
            &[vec!["alpha".to_owned()]]
        );
    }

    #[tokio::test]
    async fn value_members_merge_into_their_declaration_and_free_result_slots() {
        // The issue #123 shape: value members crowd the result budget, cutting
        // a declaration the engine resolved. After the merge the declaration
        // group absorbs the member's score and the cut declaration returns.
        let source = file(1, "src/ledger.ts", 100);
        let container = spanned_code_entity(
            &source,
            "class Ledger { records; record() {} }",
            (0, 100),
            SymbolType::Class,
            "Ledger",
            None,
        );
        let member_one = spanned_code_entity(
            &source,
            "records",
            (10, 20),
            SymbolType::Value,
            "records",
            Some("Ledger"),
        );
        let member_two = spanned_code_entity(
            &source,
            "entries",
            (21, 30),
            SymbolType::Value,
            "entries",
            Some("Ledger"),
        );
        let declaration = spanned_code_entity(
            &source,
            "record() {}",
            (40, 50),
            SymbolType::Function,
            "record",
            Some("Ledger"),
        );
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        for stored in [&container, &member_one, &member_two, &declaration] {
            storage
                .entities
                .insert(stored.entity.id.as_str().to_owned(), stored.clone());
        }
        storage.fts.insert(
            "query".to_owned(),
            vec![
                hit(&member_one, 0, StorageSearchPath::Fts, 9.0),
                hit(&member_two, 0, StorageSearchPath::Fts, 8.0),
                hit(&declaration, 0, StorageSearchPath::Fts, 7.0),
                hit(&container, 0, StorageSearchPath::Fts, 6.0),
            ],
        );
        let mut plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "query".to_owned(),
        }]);
        plan.limit = Some(2);

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[])
            .await
            .expect("hybrid search");

        // Two groups fit the budget: the container (at its best member's
        // score) and the previously cut declaration.
        assert_eq!(result.hits.len(), 2);
        assert_eq!(result.hits[0].entity.id, container.entity.id);
        assert_eq!(result.hits[0].rank, 1);
        assert_eq!(result.hits[1].entity.id, declaration.entity.id);
        assert_eq!(result.hits[1].rank, 2);
        // The members are merged away, not returned alongside their container.
        assert!(
            result
                .hits
                .iter()
                .all(|hit| hit.entity.id != member_one.entity.id
                    && hit.entity.id != member_two.entity.id)
        );
        // The merged group carries its best constituent's fusion score: the
        // member's rank-1 evidence, not the container's rank-4 evidence.
        let member_score =
            candidate_fusion_score(&[recall(SearchRouteMode::Fts, 1)], 2, &code_weights());
        assert!((result.hits[0].score - member_score).abs() < 1e-12);
        // The container keeps its own evidence and reports the member's route.
        assert_eq!(result.hits[0].matched_by, MatchedBy::Fts);
        assert_eq!(result.hits[0].evidence.len(), 1);
        // The merged members stay resolvable through the structured symbol
        // metadata on the hit.
        let merged = &result.hits[0];
        let merged_names = merged
            .merged_symbols
            .iter()
            .map(|member| member.metadata.symbol_name.as_deref().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(merged_names, ["records", "entries"]);
    }

    #[tokio::test]
    async fn merged_groups_report_the_union_of_routes_and_the_best_score() {
        // A container that matched only FTS absorbs a vector-only member: the
        // group reports fts+vector and the member's better score (F3/F7 pins).
        let source = file(1, "src/state.ts", 100);
        let container = spanned_code_entity(
            &source,
            "class AssetState {}",
            (0, 100),
            SymbolType::Class,
            "AssetState",
            None,
        );
        let member = spanned_code_entity(
            &source,
            "ids",
            (10, 20),
            SymbolType::Value,
            "ids",
            Some("AssetState"),
        );
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        for stored in [&container, &member] {
            storage
                .entities
                .insert(stored.entity.id.as_str().to_owned(), stored.clone());
        }
        storage.vector = vec![
            hit(&member, 0, StorageSearchPath::Vector, 0.95),
            hit(&container, 0, StorageSearchPath::Vector, 0.5),
        ];
        storage.fts.insert(
            "query".to_owned(),
            vec![hit(&container, 1, StorageSearchPath::Fts, 0.4)],
        );
        let mut plan = plan(vec![
            SearchRoute {
                mode: SearchRouteMode::Fts,
                query: "query".to_owned(),
            },
            SearchRoute {
                mode: SearchRouteMode::Vector,
                query: "query".to_owned(),
            },
        ]);
        plan.limit = Some(1);
        let model = FixtureModel::new();

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[&model])
            .await
            .expect("hybrid search");

        assert_eq!(result.hits.len(), 1);
        let merged = &result.hits[0];
        assert_eq!(merged.entity.id, container.entity.id);
        assert_eq!(merged.matched_by, MatchedBy::FtsAndVector);
        // The group score is the best constituent score, never a
        // recomputation over the unioned recall.
        let member_score =
            candidate_fusion_score(&[recall(SearchRouteMode::Vector, 1)], 1, &code_weights());
        let container_score = candidate_fusion_score(
            &[
                recall(SearchRouteMode::Fts, 1),
                recall(SearchRouteMode::Vector, 2),
            ],
            1,
            &code_weights(),
        );
        assert!((merged.score - member_score.max(container_score)).abs() < 1e-12);
        let trace = merged.trace.as_ref().expect("trace");
        assert!(
            trace
                .recall
                .iter()
                .any(|recall| recall.path == SearchRouteMode::Fts && recall.rank == Some(1))
        );
        assert!(
            trace
                .recall
                .iter()
                .any(|recall| recall.path == SearchRouteMode::Vector && recall.rank == Some(1))
        );
    }

    #[tokio::test]
    async fn members_without_a_resolvable_container_stay_standalone() {
        let source = file(1, "src/state.ts", 100);
        // A container with the member's scope name whose span does not
        // contain the member, plus a same-named container in another file.
        let other = file(2, "src/other.ts", 100);
        let non_containing = spanned_code_entity(
            &source,
            "class Ghost {}",
            (0, 10),
            SymbolType::Class,
            "Ghost",
            None,
        );
        let cross_file = spanned_code_entity(
            &other,
            "class Ghost {}",
            (0, 100),
            SymbolType::Class,
            "Ghost",
            None,
        );
        let orphan = spanned_code_entity(
            &source,
            "missing",
            (50, 60),
            SymbolType::Value,
            "missing",
            Some("Ghost"),
        );
        let scopeless = spanned_code_entity(
            &source,
            "topLevelConst",
            (61, 70),
            SymbolType::Value,
            "topLevelConst",
            None,
        );
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        storage.files.push(other.clone());
        for stored in [&non_containing, &cross_file, &orphan, &scopeless] {
            storage
                .entities
                .insert(stored.entity.id.as_str().to_owned(), stored.clone());
        }
        storage.fts.insert(
            "query".to_owned(),
            vec![
                hit(&orphan, 0, StorageSearchPath::Fts, 9.0),
                hit(&scopeless, 0, StorageSearchPath::Fts, 8.0),
                hit(&non_containing, 0, StorageSearchPath::Fts, 7.0),
            ],
        );
        let mut plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "query".to_owned(),
        }]);
        plan.limit = Some(3);

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[])
            .await
            .expect("hybrid search");

        // Neither a non-containing span nor a cross-file name may capture the
        // member, and a scopeless member has no container by definition.
        assert_eq!(result.hits.len(), 3);
        assert!(
            result
                .hits
                .iter()
                .any(|hit| hit.entity.id == orphan.entity.id)
        );
        assert!(
            result
                .hits
                .iter()
                .any(|hit| hit.entity.id == scopeless.entity.id)
        );
    }

    #[tokio::test]
    async fn nested_scope_members_merge_into_the_innermost_container() {
        let source = file(1, "src/ns.ts", 200);
        let outer =
            spanned_code_entity(&source, "mod ns", (0, 200), SymbolType::Module, "ns", None);
        let inner = spanned_code_entity(
            &source,
            "class Ledger {}",
            (20, 120),
            SymbolType::Class,
            "Ledger",
            Some("ns"),
        );
        let member = spanned_code_entity(
            &source,
            "records",
            (30, 40),
            SymbolType::Value,
            "records",
            Some("ns::Ledger"),
        );
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        for stored in [&outer, &inner, &member] {
            storage
                .entities
                .insert(stored.entity.id.as_str().to_owned(), stored.clone());
        }
        storage.fts.insert(
            "query".to_owned(),
            vec![
                hit(&member, 0, StorageSearchPath::Fts, 9.0),
                hit(&outer, 0, StorageSearchPath::Fts, 8.0),
                hit(&inner, 0, StorageSearchPath::Fts, 7.0),
            ],
        );
        let mut plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "query".to_owned(),
        }]);
        plan.limit = Some(3);

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[])
            .await
            .expect("hybrid search");

        // The member's scope is the full breadcrumb "ns::Ledger"; the
        // innermost containing declaration absorbs it.
        let inner_hit = result
            .hits
            .iter()
            .find(|hit| hit.entity.id == inner.entity.id)
            .expect("inner container returned");
        let outer_hit = result
            .hits
            .iter()
            .find(|hit| hit.entity.id == outer.entity.id)
            .expect("outer container returned");
        // The inner container inherits the member's rank-1 fusion score and
        // outranks the outer container's own rank-2 evidence.
        let member_score =
            candidate_fusion_score(&[recall(SearchRouteMode::Fts, 1)], 3, &code_weights());
        assert!((inner_hit.score - member_score).abs() < 1e-12);
        assert!(inner_hit.score > outer_hit.score);
        assert!(
            result
                .hits
                .iter()
                .all(|hit| hit.entity.id != member.entity.id)
        );
    }

    #[tokio::test]
    async fn full_range_members_and_markdown_entities_never_merge() {
        let source = file(1, "src/state.ts", 100);
        let container = spanned_code_entity(
            &source,
            "class Ledger {}",
            (0, 100),
            SymbolType::Class,
            "Ledger",
            None,
        );
        let mut full_range = spanned_code_entity(
            &source,
            "records",
            (0, 100),
            SymbolType::Value,
            "records",
            Some("Ledger"),
        );
        full_range.entity.source_range = Range::Full;
        let mut markdown = entity(&source, "# Heading\nrecords");
        markdown.entity.metadata =
            Some(EntityMetadata::Markdown(crate::domain::MarkdownMetadata {
                heading: None,
                level: None,
                scope: None,
            }));
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        for stored in [&container, &full_range, &markdown] {
            storage
                .entities
                .insert(stored.entity.id.as_str().to_owned(), stored.clone());
        }
        storage.fts.insert(
            "query".to_owned(),
            vec![
                hit(&full_range, 0, StorageSearchPath::Fts, 9.0),
                hit(&markdown, 0, StorageSearchPath::Fts, 8.0),
                hit(&container, 0, StorageSearchPath::Fts, 7.0),
            ],
        );
        let mut plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "query".to_owned(),
        }]);
        plan.limit = Some(3);

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[])
            .await
            .expect("hybrid search");

        // A Full-locused member has no comparable span and markdown entities
        // are never group members; both keep their own slots.
        assert_eq!(result.hits.len(), 3);
        assert!(
            result
                .hits
                .iter()
                .any(|hit| hit.entity.id == full_range.entity.id)
        );
        assert!(
            result
                .hits
                .iter()
                .any(|hit| hit.entity.id == markdown.entity.id)
        );
    }

    #[tokio::test]
    async fn a_member_missing_at_merge_time_stays_standalone_without_error() {
        let source = file(1, "src/state.ts", 100);
        let container = spanned_code_entity(
            &source,
            "class Ledger {}",
            (0, 100),
            SymbolType::Class,
            "Ledger",
            None,
        );
        let vanished = spanned_code_entity(
            &source,
            "records",
            (10, 20),
            SymbolType::Value,
            "records",
            Some("Ledger"),
        );
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        storage
            .entities
            .insert(container.entity.id.as_str().to_owned(), container.clone());
        // The member is recalled but its entity vanished before the merge.
        storage.fts.insert(
            "query".to_owned(),
            vec![
                hit(&vanished, 0, StorageSearchPath::Fts, 9.0),
                hit(&container, 0, StorageSearchPath::Fts, 7.0),
            ],
        );
        let mut plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "query".to_owned(),
        }]);
        plan.limit = Some(2);

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[])
            .await
            .expect("interrupted replacement tolerated");
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].entity.id, container.entity.id);
        let container_score =
            candidate_fusion_score(&[recall(SearchRouteMode::Fts, 2)], 2, &code_weights());
        assert!((result.hits[0].score - container_score).abs() < 1e-12);
    }

    #[tokio::test]
    async fn exact_score_ties_keep_the_pre_merge_order_so_no_unit_is_dropped() {
        // The #123 shape at its narrowest: a declaration X and a value member
        // M produce exactly equal fusion scores, and the member's container
        // sorts before X by entity id. Sorting survivors by score alone
        // (id tie-break) would let the merged group overtake X at the limit
        // and drop a resolved declaration; the pre-merge rank tie-break
        // keeps X's slot.
        let source = file(1, "src/ledger.ts", 200);
        // Pick contents so the container's entity id sorts before X's, which
        // sorts before the member's — the ordering that exposed the tie bug.
        // Entity ids start with the owning file id, so all three entities
        // share one file and the hash suffix decides the order.
        let (container, member, declaration) = {
            let span = |content: &str| {
                Range::Text(
                    TextRange::from_coordinates(0, content.len(), 1, 1, 0, content.len())
                        .expect("source range"),
                )
            };
            let id_for = |content: &str| {
                EntityId::new(source.id, &Content::Text(content.to_owned()), span(content))
                    .expect("entity id")
            };
            let mut suffix = 0;
            loop {
                suffix += 1;
                assert!(
                    suffix <= 10_000,
                    "no content ordering produced the required entity id order"
                );
                let container_text = format!("class Ledger {{}} {suffix}");
                let member_text = format!("records {suffix}");
                let declaration_text = format!("process {suffix}");
                let container_id = id_for(&container_text);
                let member_id = id_for(&member_text);
                let declaration_id = id_for(&declaration_text);
                if container_id.as_str() < declaration_id.as_str()
                    && declaration_id.as_str() < member_id.as_str()
                {
                    break (
                        spanned_code_entity(
                            &source,
                            &container_text,
                            (0, container_text.len()),
                            SymbolType::Class,
                            "Ledger",
                            None,
                        ),
                        spanned_code_entity(
                            &source,
                            &member_text,
                            (0, member_text.len()),
                            SymbolType::Value,
                            "records",
                            Some("Ledger"),
                        ),
                        spanned_code_entity(
                            &source,
                            &declaration_text,
                            (0, declaration_text.len()),
                            SymbolType::Function,
                            "process",
                            None,
                        ),
                    );
                }
            }
        };
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        for stored in [&container, &member, &declaration] {
            storage
                .entities
                .insert(stored.entity.id.as_str().to_owned(), stored.clone());
        }
        // Two lexical routes with mirrored ranks: the declaration and the
        // member produce exactly equal fusion scores (best rank per mode).
        storage.fts.insert(
            "alpha".to_owned(),
            vec![
                hit(&member, 0, StorageSearchPath::Fts, 9.0),
                hit(&declaration, 0, StorageSearchPath::Fts, 8.0),
                hit(&container, 0, StorageSearchPath::Fts, 7.0),
            ],
        );
        storage.fts.insert(
            "beta".to_owned(),
            vec![
                hit(&declaration, 1, StorageSearchPath::Fts, 9.0),
                hit(&member, 1, StorageSearchPath::Fts, 8.0),
                hit(&container, 1, StorageSearchPath::Fts, 7.0),
            ],
        );
        let mut plan = plan(vec![
            SearchRoute {
                mode: SearchRouteMode::Fts,
                query: "alpha".to_owned(),
            },
            SearchRoute {
                mode: SearchRouteMode::Fts,
                query: "beta".to_owned(),
            },
        ]);
        plan.limit = Some(1);

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[])
            .await
            .expect("hybrid search");

        // The resolved declaration keeps the top slot; the merged group
        // follows it, never ahead of it.
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].entity.id, declaration.entity.id);
    }

    #[tokio::test]
    async fn a_worse_scoring_member_still_merges_and_never_lowers_the_group() {
        let source = file(1, "src/state.ts", 100);
        let container = spanned_code_entity(
            &source,
            "class AssetState {}",
            (0, 100),
            SymbolType::Class,
            "AssetState",
            None,
        );
        let member = spanned_code_entity(
            &source,
            "ids",
            (10, 20),
            SymbolType::Value,
            "ids",
            Some("AssetState"),
        );
        let declaration = spanned_code_entity(
            &source,
            "add()",
            (30, 40),
            SymbolType::Function,
            "add",
            Some("AssetState"),
        );
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        for stored in [&container, &member, &declaration] {
            storage
                .entities
                .insert(stored.entity.id.as_str().to_owned(), stored.clone());
        }
        storage.fts.insert(
            "query".to_owned(),
            vec![
                hit(&container, 0, StorageSearchPath::Fts, 9.0),
                hit(&declaration, 0, StorageSearchPath::Fts, 8.0),
                hit(&member, 0, StorageSearchPath::Fts, 7.0),
            ],
        );
        let mut plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "query".to_owned(),
        }]);
        plan.limit = Some(2);

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[])
            .await
            .expect("hybrid search");

        // The member merges away even though it scores worse: the group keeps
        // the container's score and the freed slot returns the declaration.
        assert_eq!(result.hits.len(), 2);
        assert_eq!(result.hits[0].entity.id, container.entity.id);
        let container_score =
            candidate_fusion_score(&[recall(SearchRouteMode::Fts, 1)], 2, &code_weights());
        assert!((result.hits[0].score - container_score).abs() < 1e-12);
        assert_eq!(result.hits[1].entity.id, declaration.entity.id);
        assert_eq!(
            result.hits[0]
                .merged_symbols
                .iter()
                .filter_map(|member| member.metadata.symbol_name.as_deref())
                .collect::<Vec<_>>(),
            ["ids"]
        );
    }

    #[tokio::test]
    async fn recall_resumes_when_merging_collapses_a_saturated_page() {
        // The CodeRabbit scenario: the first recall page holds one
        // declaration plus its 199 value members — enough candidates to stop
        // the recall — and an independent declaration sits just beyond the
        // page. Without resuming the pagination, the merge collapses the
        // page to one group and the result budget stays empty.
        let source = file(1, "src/ledger.ts", 4_000);
        let container = spanned_code_entity(
            &source,
            "class Ledger { /* many members */ }",
            (0, 2_000),
            SymbolType::Class,
            "Ledger",
            None,
        );
        let members = (0..199)
            .map(|index| {
                spanned_code_entity(
                    &source,
                    &format!("records field {index}"),
                    (10 + index, 11 + index),
                    SymbolType::Value,
                    &format!("records_{index}"),
                    Some("Ledger"),
                )
            })
            .collect::<Vec<_>>();
        let declaration = spanned_code_entity(
            &source,
            "function process()",
            (3_000, 3_100),
            SymbolType::Function,
            "process",
            None,
        );
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        storage
            .entities
            .insert(container.entity.id.as_str().to_owned(), container.clone());
        for member in &members {
            storage
                .entities
                .insert(member.entity.id.as_str().to_owned(), member.clone());
        }
        storage.entities.insert(
            declaration.entity.id.as_str().to_owned(),
            declaration.clone(),
        );
        // Page one (depth 200): the members and the container fill the page;
        // the independent declaration sits at rank 201, beyond it.
        let mut fts = members
            .iter()
            .map(|member| hit(member, 0, StorageSearchPath::Fts, 9.0))
            .collect::<Vec<_>>();
        fts.push(hit(&container, 0, StorageSearchPath::Fts, 8.0));
        fts.push(hit(&declaration, 0, StorageSearchPath::Fts, 7.0));
        storage.fts.insert("query".to_owned(), fts);
        let mut plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "query".to_owned(),
        }]);
        plan.limit = Some(2);

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[])
            .await
            .expect("hybrid search");

        // The merged group and the beyond-page declaration fill the budget.
        assert_eq!(result.hits.len(), 2);
        assert_eq!(result.hits[0].entity.id, container.entity.id);
        assert_eq!(
            result.hits[0]
                .merged_symbols
                .iter()
                .filter_map(|member| member.metadata.symbol_name.as_deref())
                .count(),
            199
        );
        assert_eq!(result.hits[1].entity.id, declaration.entity.id);
    }

    #[test]
    fn natural_language_weights_let_a_deep_vector_hit_outrank_a_lexical_only_hit() {
        // The same evidence pair, scored under the two shapes. Lexical rank 1
        // versus a vector hit the lexical leg never saw.
        let lexical_only = [recall(SearchRouteMode::Fts, 1)];
        let vector_only = [recall(SearchRouteMode::Vector, 40)];

        let identifier = FusionWeights {
            by_route: HashMap::new(),
            fallback: QueryShape::Identifier.fusion_weights(),
        };
        assert!(
            candidate_fusion_score(&lexical_only, 10, &identifier)
                > candidate_fusion_score(&vector_only, 10, &identifier),
            "identifier queries keep the lexical tie preference"
        );

        let natural_language = FusionWeights {
            by_route: HashMap::new(),
            fallback: QueryShape::NaturalLanguage.fusion_weights(),
        };
        assert!(
            candidate_fusion_score(&vector_only, 10, &natural_language)
                > candidate_fusion_score(&lexical_only, 10, &natural_language),
            "natural-language queries let the vector leg lead"
        );
    }

    #[test]
    fn each_route_uses_its_own_query_shape() {
        // `--fuse` can mix an identifier route and a natural-language route in
        // one plan; the natural-language vector route must still be trusted
        // even though the identifier route is listed first.
        let routes = [
            ResolvedSearchRoute {
                id: "identifier".to_owned(),
                mode: SearchRouteMode::Fts,
                query: "validateParameters".to_owned(),
            },
            ResolvedSearchRoute {
                id: "natural".to_owned(),
                mode: SearchRouteMode::Vector,
                query: "where does validation happen before execution".to_owned(),
            },
        ];
        let weights = FusionWeights::for_routes(&routes);
        let lexical_only = [recall_with_route(SearchRouteMode::Fts, 1, "identifier")];
        let deep_vector = [recall_with_route(SearchRouteMode::Vector, 40, "natural")];
        assert!(
            candidate_fusion_score(&deep_vector, 10, &weights)
                > candidate_fusion_score(&lexical_only, 10, &weights),
            "the natural-language route keeps its vector preference"
        );

        // The synthesized symbol route inherits its logical route's shape.
        let (natural_lexical, natural_vector) = weights.for_route("natural.prefer-symbol");
        assert!(natural_vector > natural_lexical);

        let identifier_vector = [recall_with_route(SearchRouteMode::Vector, 40, "identifier")];
        assert!(
            candidate_fusion_score(&lexical_only, 10, &weights)
                > candidate_fusion_score(&identifier_vector, 10, &weights),
            "the identifier route keeps its lexical preference"
        );
    }

    #[test]
    fn equal_weighted_contributions_keep_the_better_rank() {
        // Identifier vector rank 1 (1/61) and natural-language vector rank 62
        // (2/122) contribute the same score. The retained rank decides whether
        // the routes count as agreeing, so the better rank must win.
        let routes = [
            ResolvedSearchRoute {
                id: "identifier".to_owned(),
                mode: SearchRouteMode::Fts,
                query: "validateParameters".to_owned(),
            },
            ResolvedSearchRoute {
                id: "natural".to_owned(),
                mode: SearchRouteMode::Vector,
                query: "where does validation happen before execution".to_owned(),
            },
        ];
        let weights = FusionWeights::for_routes(&routes);
        let lexical = recall_with_route(SearchRouteMode::Fts, 1, "identifier");
        let rank_one = recall_with_route(SearchRouteMode::Vector, 1, "identifier");
        let rank_62 = recall_with_route(SearchRouteMode::Vector, 62, "natural");
        let only_deep = candidate_fusion_score(&[lexical.clone(), rank_62.clone()], 10, &weights);
        // Trace order must not matter: the rank-1 trace wins whichever side of
        // the tie it is visited from.
        for (label, traces) in [
            (
                "rank-one first",
                [lexical.clone(), rank_one.clone(), rank_62.clone()],
            ),
            ("deep first", [lexical, rank_62, rank_one]),
        ] {
            assert!(
                candidate_fusion_score(&traces, 10, &weights) > only_deep,
                "the tied rank-1 vector trace must be retained ({label})"
            );
        }
    }

    #[test]
    fn strong_route_rank_survives_conflicting_weak_route_evidence() {
        let retry_membership = [
            recall(SearchRouteMode::Fts, 1),
            recall(SearchRouteMode::Vector, 84),
        ];
        let unrelated_crd_retry = [
            recall(SearchRouteMode::Fts, 10),
            recall(SearchRouteMode::Vector, 2),
        ];
        assert!(
            candidate_fusion_score(&retry_membership, 10, &code_weights())
                > candidate_fusion_score(&unrelated_crd_retry, 10, &code_weights())
        );

        let lexical_query_winner = [
            recall(SearchRouteMode::Fts, 1),
            recall(SearchRouteMode::Vector, 84),
        ];
        let semantic_retry_winner = [
            recall(SearchRouteMode::Fts, 14),
            recall(SearchRouteMode::Vector, 10),
        ];
        assert!(
            candidate_fusion_score(&lexical_query_winner, 10, &code_weights())
                > candidate_fusion_score(&semantic_retry_winner, 10, &code_weights())
        );
        let same_kind_retry = [
            recall(SearchRouteMode::Fts, 26),
            recall(SearchRouteMode::Vector, 12),
        ];
        assert!(
            candidate_fusion_score(&lexical_query_winner, 10, &code_weights())
                > candidate_fusion_score(&same_kind_retry, 10, &code_weights())
        );

        let strong_lexical_result = [
            recall(SearchRouteMode::Fts, 2),
            recall(SearchRouteMode::Vector, 47),
        ];
        let deep_rank_agreement = [
            recall(SearchRouteMode::Fts, 30),
            recall(SearchRouteMode::Vector, 25),
        ];
        assert!(
            candidate_fusion_score(&strong_lexical_result, 10, &code_weights())
                > candidate_fusion_score(&deep_rank_agreement, 10, &code_weights())
        );

        let validator_guard = [
            recall(SearchRouteMode::Fts, 2),
            recall(SearchRouteMode::Vector, 36),
        ];
        let unrelated_selection_result = [
            recall(SearchRouteMode::Fts, 3),
            recall(SearchRouteMode::Vector, 11),
        ];
        assert!(
            candidate_fusion_score(&validator_guard, 10, &code_weights())
                > candidate_fusion_score(&unrelated_selection_result, 10, &code_weights())
        );

        let validator_explanation = [
            recall(SearchRouteMode::Fts, 4),
            recall(SearchRouteMode::Vector, 6),
        ];
        let validator_fetch = [
            recall(SearchRouteMode::Fts, 5),
            recall(SearchRouteMode::Vector, 1),
        ];
        assert!(
            candidate_fusion_score(&validator_explanation, 10, &code_weights())
                > candidate_fusion_score(&validator_fetch, 10, &code_weights())
        );
    }

    #[test]
    fn a_second_route_is_corroborating_but_does_not_dominate_the_best_route() {
        let fts_only = [recall(SearchRouteMode::Fts, 1)];
        let both_routes = [
            recall(SearchRouteMode::Fts, 1),
            recall(SearchRouteMode::Vector, 1),
        ];
        let fts_conflicts_with_lower_vector = [
            recall(SearchRouteMode::Fts, 2),
            recall(SearchRouteMode::Vector, 36),
        ];
        let unrelated_selection_result = [
            recall(SearchRouteMode::Fts, 3),
            recall(SearchRouteMode::Vector, 11),
        ];

        assert!(
            candidate_fusion_score(&both_routes, 10, &code_weights())
                > candidate_fusion_score(&fts_only, 10, &code_weights())
        );
        assert!(
            candidate_fusion_score(&fts_conflicts_with_lower_vector, 10, &code_weights())
                > candidate_fusion_score(&unrelated_selection_result, 10, &code_weights())
        );

        let moderately_ranked_agreement = [
            recall(SearchRouteMode::Fts, 76),
            recall(SearchRouteMode::Vector, 39),
        ];
        let vector_rank = 1.0 / (60.0 + 39.0);
        assert!(
            (candidate_fusion_score(&moderately_ranked_agreement, 10, &code_weights())
                - (vector_rank + vector_rank * super::MAX_CORROBORATION_RATIO))
                .abs()
                < 1e-12
        );

        let transition_band_agreement = [
            recall(SearchRouteMode::Fts, 26),
            recall(SearchRouteMode::Vector, 12),
        ];
        let fts_transition_rank = 1.1 / (60.0 + 26.0);
        let vector_transition_rank = 1.0 / (60.0 + 12.0);
        assert!(
            (candidate_fusion_score(&transition_band_agreement, 10, &code_weights())
                - (vector_transition_rank
                    + super::DISCORDANT_ROUTE_RRF_WEIGHT * fts_transition_rank))
                .abs()
                < 1e-12
        );
    }

    #[tokio::test]
    async fn loads_only_selected_entities_once_after_adaptive_recall() {
        let source = file(1, "src/lib.rs", 100);
        let selected = entity(&source, "selected source");
        let discarded = entity(&source, "discarded source");
        let mut fts = (0..205)
            .map(|index| hit(&selected, index, StorageSearchPath::Fts, 1.0))
            .collect::<Vec<_>>();
        fts.push(hit(&discarded, 0, StorageSearchPath::Fts, 0.5));
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        storage
            .entities
            .insert(selected.entity.id.as_str().to_owned(), selected.clone());
        storage
            .entities
            .insert(discarded.entity.id.as_str().to_owned(), discarded);
        storage.fts.insert("query".to_owned(), fts);
        storage.vector = vec![hit(&selected, 0, StorageSearchPath::Vector, 0.9)];
        let mut plan = plan(vec![
            SearchRoute {
                mode: SearchRouteMode::Fts,
                query: "query".to_owned(),
            },
            SearchRoute {
                mode: SearchRouteMode::Vector,
                query: "query".to_owned(),
            },
        ]);
        plan.limit = Some(1);
        plan.filter.excluded_formats = vec![FileFormat::Jpeg];

        let result = search_workspace_index(
            Path::new("/workspace"),
            plan,
            &storage,
            &[&FixtureModel::new()],
        )
        .await
        .expect("search");

        assert_eq!(result.hits.len(), 1);
        let selected_hit = &result.hits[0];
        assert_eq!(selected_hit.entity.id, selected.entity.id);
        assert_eq!(selected_hit.evidence.len(), 206);
        assert_eq!(
            selected_hit.evidence[0].fragment.id,
            FragmentId::new(&selected.entity.id, 0)
        );
        assert_eq!(
            selected_hit.evidence[1].fragment.id,
            FragmentId::new(&selected.entity.id, 0)
        );
        let trace = selected_hit.trace.as_ref().expect("trace");
        assert_eq!(trace.recall.len(), 2);
        assert!(trace.recall.iter().all(|recall| recall.rank == Some(1)));
        let batches = storage.load_batches.lock().expect("load batches");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 205);
        assert!(
            batches[0]
                .iter()
                .all(|hit| hit.entity_id == selected.entity.id)
        );
        assert_eq!(storage.filters.lock().expect("filters").len(), 4);
    }

    #[tokio::test]
    async fn skips_missing_entities_but_rejects_mismatched_fragment_ownership() {
        let source = file(1, "src/lib.rs", 100);
        let stored = entity(&source, "source");
        for missing in [true, false] {
            let mut storage = pushdown_storage();
            let mut recalled = hit(&stored, 0, StorageSearchPath::Fts, 1.0);
            if !missing {
                storage
                    .entities
                    .insert(stored.entity.id.as_str().to_owned(), stored.clone());
                recalled.fragment.range =
                    Range::Byte(ByteRange::new(1, 3).expect("ordered byte offsets"));
            }
            storage.fts.insert("query".to_owned(), vec![recalled]);
            let plan = plan(vec![SearchRoute {
                mode: SearchRouteMode::Fts,
                query: "query".to_owned(),
            }]);
            let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[]).await;
            if missing {
                assert!(result.expect("interrupted replacement").hits.is_empty());
            } else {
                assert!(
                    result
                        .expect_err("invalid ownership")
                        .to_string()
                        .contains("inconsistent ownership")
                );
            }
        }
    }

    #[test]
    fn skips_missing_fragments_without_discarding_other_evidence() {
        let source = file(1, "src/lib.rs", 100);
        let mut stored = entity(&source, "source");
        let retained = hit(&stored, 0, StorageSearchPath::Fts, 2.0);
        let removed = hit(&stored, 1, StorageSearchPath::Fts, 1.0);
        stored.entity.fragments = vec![retained.fragment.clone()];
        for keep_fragment in [false, true] {
            let mut data = StoredSearchData::default();
            data.entities
                .insert(stored.entity.id.clone(), stored.clone());
            if keep_fragment {
                data.fragments
                    .insert(retained.hit.document_id.clone(), retained.fragment.clone());
            }
            let candidate = super::Candidate {
                id: stored.entity.id.clone(),
                file_id: source.id,
                sources: std::collections::HashSet::from([SearchRouteMode::Fts]),
                recall: Vec::new(),
                evidence: [&retained, &removed]
                    .into_iter()
                    .enumerate()
                    .map(|(rank, hit)| super::InternalEvidence {
                        hit: hit.hit.clone(),
                        path: SearchRouteMode::Fts,
                        route_id: "fts".to_owned(),
                        rank: rank + 1,
                    })
                    .collect(),
                score: 1.0,
                rank: 1,
                merged_members: Vec::new(),
            };
            let result = super::candidate_to_hit(candidate, 1, false, &mut data, &HashSet::new())
                .expect("partial load");
            if keep_fragment {
                let result = result.expect("surviving evidence");
                assert_eq!(result.evidence.len(), 1);
                assert_eq!(result.evidence[0].fragment.id, retained.fragment.id);
            } else {
                assert!(result.is_none());
            }
        }
    }

    #[tokio::test]
    async fn multiple_models_are_rejected_before_query_embedding() {
        let source = file(1, "src/service.rs", 200);
        let owner = entity(&source, "Service implementation");
        let storage = FixtureStorage {
            paths_only: false,
            forbid_enumeration: false,
            files: vec![source],
            entities: HashMap::from([(owner.entity.id.as_str().to_owned(), owner.clone())]),
            fts: HashMap::from([(
                "Service".to_owned(),
                vec![hit(&owner, 0, StorageSearchPath::Fts, 2.0)],
            )]),
            vector: Vec::new(),
            filters: Arc::new(Mutex::new(Vec::new())),
            load_batches: Mutex::default(),
        };
        let first = FixtureModel::new();
        let mut second = FixtureModel::new();
        second.info.model.name = "second".into();
        let mut query = plan(vec![SearchRoute {
            mode: SearchRouteMode::Vector,
            query: "Service".to_owned(),
        }]);
        query.prefer_symbol = true;
        let error =
            search_workspace_index(Path::new("/workspace"), query, &storage, &[&first, &second])
                .await
                .expect_err("multiple models are unsupported");
        assert!(error.message().contains("only one embedding model"));
        assert!(first.calls.lock().expect("first model calls").is_empty());
        assert!(second.calls.lock().expect("second model calls").is_empty());
    }

    #[tokio::test]
    async fn pushes_file_and_symbol_filters_into_storage() {
        let source = file(1, "src/service.rs", 200);
        let docs = file(2, "docs/service.md", 200);
        let source_entity = entity(&source, "Service implementation");
        let docs_entity = entity(&docs, "Service documentation");
        let filters = Arc::new(Mutex::new(Vec::new()));
        let storage = FixtureStorage {
            paths_only: false,
            forbid_enumeration: false,
            files: vec![source.clone(), docs.clone()],
            entities: HashMap::from([
                (
                    source_entity.entity.id.as_str().to_owned(),
                    source_entity.clone(),
                ),
                (
                    docs_entity.entity.id.as_str().to_owned(),
                    docs_entity.clone(),
                ),
            ]),
            fts: HashMap::from([(
                "Service".to_owned(),
                vec![
                    hit(&source_entity, 0, StorageSearchPath::Fts, 2.0),
                    hit(&docs_entity, 0, StorageSearchPath::Fts, 1.0),
                ],
            )]),
            vector: Vec::new(),
            filters: Arc::clone(&filters),
            load_batches: Mutex::default(),
        };
        let mut plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "Service".to_owned(),
        }]);
        plan.filter.globs = glob_rules(&["src/**"]);
        plan.filter.formats = vec![FileFormat::Rust];
        plan.prefer_symbol = true;

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, &[])
            .await
            .expect("filtered search");

        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].file.id, source.id);
        let filters = filters.lock().expect("captured filters");
        assert!(
            filters
                .iter()
                .flatten()
                .all(|filter| selected_file_ids(&storage, filter) == [source.id])
        );
        assert!(filters.iter().flatten().any(|filter| {
            filter
                .symbol_names
                .as_ref()
                .is_some_and(|names| names.contains(&"Service".to_owned()))
        }));
    }

    #[test]
    fn resolves_globs_relative_to_the_current_workspace_root() {
        let source = file(1, "src/service.rs", 200);
        let files = [source.clone()];
        let mut plan = plan(Vec::new());
        plan.filter.globs = glob_rules(&["/src/**/*.rs"]);
        for root in ["/original/workspace", "/moved/workspace"] {
            assert_eq!(
                super::resolve_filtered_file_ids(Path::new(root), &plan, &files)
                    .expect("relative glob"),
                [source.id]
            );
        }
        plan.filter.globs.push(GlobRule {
            pattern: "!src/**".into(),
            case_insensitive: false,
        });
        assert!(
            super::resolve_filtered_file_ids(Path::new("/moved/workspace"), &plan, &files)
                .expect("excluded directory")
                .is_empty()
        );
    }

    fn selected_file_ids(storage: &FixtureStorage, filter: &StorageSearchFilter) -> Vec<FileId> {
        storage
            .files
            .iter()
            .filter(|file| {
                filter
                    .file_ids
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&file.id))
                    && filter.path.as_ref().is_none_or(|predicate| {
                        predicate_matches(predicate, file.relative_path.as_path())
                    })
            })
            .map(|file| file.id)
            .collect()
    }

    fn pushdown_storage() -> FixtureStorage {
        FixtureStorage {
            paths_only: false,
            forbid_enumeration: true,
            files: Vec::new(),
            entities: HashMap::new(),
            fts: HashMap::new(),
            vector: Vec::new(),
            filters: Arc::default(),
            load_batches: Mutex::default(),
        }
    }

    #[test]
    fn ripgrep_types_intersect_globs_and_use_the_path_projection() {
        let mut storage = pushdown_storage();
        storage.forbid_enumeration = false;
        storage.paths_only = true;
        storage.files = vec![
            file(1, "src/a.h", 1),
            file(2, "src/b.hpp", 1),
            file(3, "src/c.cpp", 1),
            file(4, "other.h", 1),
        ];
        let mut plan = plan(Vec::new());
        plan.filter.file_types = vec!["h".into()];
        plan.filter.globs = glob_rules(&["src/**"]);
        let filter = super::search_plan_to_storage_filter(Path::new("/workspace"), &plan, &storage)
            .expect("types")
            .expect("filter");
        assert_eq!(
            selected_file_ids(&storage, &filter),
            vec![storage.files[0].id, storage.files[1].id]
        );
        plan.filter.excluded_file_types = vec!["h".into()];
        let filter = super::search_plan_to_storage_filter(Path::new("/workspace"), &plan, &storage)
            .expect("types")
            .expect("filter");
        assert!(selected_file_ids(&storage, &filter).is_empty());
        plan.filter.file_types = vec!["nonexistent-type".into()];
        assert!(
            super::search_plan_to_storage_filter(Path::new("/workspace"), &plan, &storage).is_err()
        );
    }

    #[test]
    fn complex_globs_only_read_the_path_projection() {
        let mut storage = pushdown_storage();
        storage.forbid_enumeration = false;
        storage.paths_only = true;
        storage.files = vec![
            file(1, "src/engine/tests/a.rs", 10),
            file(2, "src/engine/internal/tests/b.rs", 10),
            file(3, "src/other/tests/a.md", 10),
        ];
        let mut plan = plan(Vec::new());
        plan.filter.globs = glob_rules(&["src/*/tests/*.rs"]);
        let filter = super::search_plan_to_storage_filter(Path::new("/workspace"), &plan, &storage)
            .expect("path filter")
            .expect("filter present");
        assert_eq!(filter.file_ids, Some(vec![storage.files[0].id]));
    }

    #[test]
    fn format_filters_push_down_without_enumerating_files() {
        let storage = pushdown_storage();
        for query in [
            QueryFilter {
                formats: vec![FileFormat::Rust],
                ..Default::default()
            },
            QueryFilter {
                formats: vec![FileFormat::Jpeg],
                ..Default::default()
            },
            QueryFilter {
                excluded_formats: vec![FileFormat::Rust],
                ..Default::default()
            },
            QueryFilter {
                categories: vec![FileCategory::Code],
                excluded_categories: vec![FileCategory::Document],
                ..Default::default()
            },
            QueryFilter {
                formats: vec![FileFormat::Unknown],
                ..Default::default()
            },
        ] {
            let mut plan = plan(Vec::new());
            plan.filter = query;
            let filter =
                super::search_plan_to_storage_filter(Path::new("/missing"), &plan, &storage)
                    .expect("pushdown")
                    .expect("filter");
            assert!(filter.path.is_some());
            assert!(filter.file_ids.is_none());
        }
    }

    #[test]
    fn excluded_formats_are_pushed_with_directory_globs() {
        let storage = pushdown_storage();
        let mut plan = plan(Vec::new());
        plan.filter.globs = glob_rules(&["src/**"]);
        plan.filter.excluded_formats = vec![FileFormat::Rust];
        let filter = super::search_plan_to_storage_filter(Path::new("/missing"), &plan, &storage)
            .expect("format exclusion is passed to storage")
            .expect("filter");
        assert!(filter.file_ids.is_none());
        let predicate = filter.path.expect("combined path predicate");
        for (path, expected) in [
            ("src/main.rs", false),
            ("src/main.ts", true),
            ("docs/readme.md", false),
            ("src/.rs", true),
        ] {
            assert_eq!(
                predicate_matches(&predicate, Path::new(path)),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn format_pushdown_composes_with_glob_and_time_fallbacks() {
        let mut storage = pushdown_storage();
        let mut plan = plan(Vec::new());
        plan.filter.formats = vec![FileFormat::Rust];
        plan.filter.globs = glob_rules(&["src/**"]);
        let filter = super::search_plan_to_storage_filter(Path::new("/missing"), &plan, &storage)
            .expect("pushdown")
            .expect("filter");
        assert!(filter.file_ids.is_none());
        let predicate = filter.path.expect("combined path predicate");
        assert!(predicate_matches(&predicate, Path::new("src/main.rs")));
        assert!(!predicate_matches(&predicate, Path::new("src/main.RS")));
        assert!(!predicate_matches(&predicate, Path::new("tests/main.rs")));

        // Time filtering enumerates attributes while format filtering remains pushed down.
        storage.forbid_enumeration = false;
        storage.files = vec![
            file(1, "src/main.rs", 10),
            file(2, "src/other.rs", 20),
            file(3, "src/main.RS", 20),
        ];
        plan.filter.modified_after_epoch_ms = Some(20);
        let filter = super::search_plan_to_storage_filter(Path::new("/missing"), &plan, &storage)
            .expect("fallback")
            .expect("filter");
        assert_eq!(filter.file_ids, Some(vec![FileId::new(2), FileId::new(3)]));
        assert_eq!(selected_file_ids(&storage, &filter), vec![FileId::new(2)]);
    }

    #[test]
    fn formats_and_categories_use_stored_names_with_any_exclusion_taking_precedence() {
        let mut storage = pushdown_storage();
        storage.forbid_enumeration = false;
        storage.paths_only = true;
        storage.files = vec![
            file(1, "src/header.h", 10),
            file(2, "src/page.html", 20),
            file(3, "src/data.json", 30),
            file(4, "src/readme.md", 40),
            file(5, "src/source.RS", 50),
        ];
        let mut plan = plan(Vec::new());
        plan.filter.formats = vec![
            FileFormat::Cpp,
            FileFormat::Html,
            FileFormat::Json,
            FileFormat::Rust,
        ];
        plan.filter.categories = vec![FileCategory::Code, FileCategory::Data];
        plan.filter.excluded_categories = vec![FileCategory::Document];
        plan.filter.excluded_formats = vec![FileFormat::C];
        // Only catalog-registered spellings match, without source I/O.
        let filter = super::search_plan_to_storage_filter(
            Path::new("/nonexistent/workspace"),
            &plan,
            &storage,
        )
        .expect("stored names")
        .expect("filter");
        assert_eq!(selected_file_ids(&storage, &filter), vec![FileId::new(3)]);

        let categories = QueryFilter {
            categories: vec![FileCategory::Code],
            excluded_categories: vec![FileCategory::Document],
            ..Default::default()
        };
        let predicate = super::compile_format_filter(&categories).expect("category filter");
        assert!(predicate_matches(&predicate, Path::new("main.rs")));
        assert!(!predicate_matches(&predicate, Path::new("page.html")));
        assert!(!predicate_matches(&predicate, Path::new("readme.md")));
    }

    #[test]
    fn name_filters_preserve_special_names_and_multiple_formats_without_content_detection() {
        let root = tempfile::tempdir().expect("source root");
        std::fs::write(
            root.path().join("script"),
            "#!/usr/bin/env python3\nprint(1)\n",
        )
        .expect("extensionless Python source");
        let mut storage = pushdown_storage();
        storage.forbid_enumeration = false;
        storage.paths_only = true;
        storage.files = vec![
            file(1, "CMakeLists.txt", 0),
            file(2, "tsconfig.json", 0),
            file(3, "header.h", 0),
            file(4, "plain.txt", 0),
            file(5, "script", 0),
            file(6, "module.d.ts", 0),
        ];
        // Apart from script, these files need not exist. Format aliases, exact names,
        // longest extensions and exclusions are all evaluated against the stored name.
        for (format, expected) in [
            (FileFormat::Cmake, vec![1]),
            (FileFormat::Json, vec![2]),
            (FileFormat::TypeScript, vec![2, 6]),
            (FileFormat::C, vec![3]),
            (FileFormat::Cpp, vec![3]),
            (FileFormat::Text, vec![4]),
            (FileFormat::Unknown, vec![5]),
            (FileFormat::Python, vec![]),
        ] {
            let mut plan = plan(Vec::new());
            plan.filter.formats = vec![format];
            let selected = super::search_plan_to_storage_filter(root.path(), &plan, &storage)
                .expect("name filter")
                .expect("filter");
            assert_eq!(
                selected_file_ids(&storage, &selected),
                expected.into_iter().map(FileId::new).collect::<Vec<_>>(),
                "{format:?}"
            );
        }
        let mut plan = plan(Vec::new());
        plan.filter.formats = vec![FileFormat::Json];
        plan.filter.categories = vec![FileCategory::Code];
        let selected = super::search_plan_to_storage_filter(root.path(), &plan, &storage)
            .expect("overlapping formats")
            .expect("filter");
        assert_eq!(selected_file_ids(&storage, &selected), vec![FileId::new(2)]);
        plan.filter.excluded_formats = vec![FileFormat::TypeScript];
        let excluded = super::search_plan_to_storage_filter(root.path(), &plan, &storage)
            .expect("format exclusion")
            .expect("filter");
        assert!(selected_file_ids(&storage, &excluded).is_empty());
    }

    #[test]
    fn modification_time_filters_use_light_attributes_and_exclude_unknown_times() {
        let mut storage = pushdown_storage();
        storage.forbid_enumeration = false;
        storage.files = vec![
            file(1, "old.rs", 0),
            file(2, "new.rs", 20),
            file(3, "unknown.rs", 30),
        ];
        storage.files[2].snapshot.modified_epoch_ms = None;
        let mut plan = plan(Vec::new());
        plan.filter.modified_after_epoch_ms = Some(0);
        plan.filter.modified_before_epoch_ms = Some(20);
        let filter = super::search_plan_to_storage_filter(
            Path::new("/nonexistent/workspace"),
            &plan,
            &storage,
        )
        .expect("light time projection")
        .expect("filter");
        assert_eq!(filter.file_ids, Some(vec![FileId::new(1), FileId::new(2)]));
        plan.filter.modified_after_epoch_ms = Some(20);
        let filter = super::search_plan_to_storage_filter(
            Path::new("/nonexistent/workspace"),
            &plan,
            &storage,
        )
        .expect("inclusive time range")
        .expect("filter");
        assert_eq!(filter.file_ids, Some(vec![FileId::new(2)]));
        plan.filter.modified_after_epoch_ms = None;
        plan.filter.modified_before_epoch_ms = None;
        plan.filter.categories = vec![FileCategory::Code];
        let filter = super::search_plan_to_storage_filter(
            Path::new("/nonexistent/workspace"),
            &plan,
            &storage,
        )
        .expect("unknown times need no exclusion without a time filter")
        .expect("filter");
        assert_eq!(
            selected_file_ids(&storage, &filter),
            vec![FileId::new(1), FileId::new(2), FileId::new(3)]
        );
    }

    #[test]
    fn common_globs_do_not_enumerate_file_ids() {
        let storage = pushdown_storage();
        let directory =
            StoragePathFilter::Directory(crate::domain::SourcePath::new("src").expect("directory"));
        let cases = [
            (vec!["src/**"], directory.clone()),
            (
                vec!["*.rs"],
                StoragePathFilter::FileNameSuffix(".rs".into()),
            ),
            (
                vec!["Cargo.toml"],
                StoragePathFilter::FileNameExact("Cargo.toml".into()),
            ),
            (
                vec!["test*"],
                StoragePathFilter::FileNamePrefix("test".into()),
            ),
            (
                vec!["under_score*"],
                StoragePathFilter::FileNamePrefix("under_score".into()),
            ),
            (
                vec!["*_name.rs"],
                StoragePathFilter::FileNameSuffix("_name.rs".into()),
            ),
            (
                vec!["src/**/*.rs"],
                StoragePathFilter::And(vec![
                    directory.clone(),
                    StoragePathFilter::FileNameSuffix(".rs".into()),
                ]),
            ),
            (
                vec!["src/**", "docs/**"],
                StoragePathFilter::Or(vec![
                    directory.clone(),
                    StoragePathFilter::Directory(
                        crate::domain::SourcePath::new("docs").expect("directory"),
                    ),
                ]),
            ),
            (
                vec!["src/**", "!src/generated/**"],
                StoragePathFilter::And(vec![
                    directory,
                    StoragePathFilter::Not(Box::new(StoragePathFilter::Directory(
                        crate::domain::SourcePath::new("src/generated").expect("directory"),
                    ))),
                ]),
            ),
            (
                vec!["missing/**"],
                StoragePathFilter::Directory(
                    crate::domain::SourcePath::new("missing").expect("directory"),
                ),
            ),
        ];
        for (patterns, expected) in cases {
            let mut plan = plan(Vec::new());
            plan.filter.globs = glob_rules(&patterns);
            let result =
                super::search_plan_to_storage_filter(Path::new("/workspace"), &plan, &storage)
                    .expect("planned filter")
                    .expect("filter");
            assert_eq!(result.path, Some(expected), "{patterns:?}");
            assert!(result.file_ids.is_none(), "{patterns:?}");
        }
    }

    #[test]
    fn pushed_globs_match_ripgrep_overrides_for_files_and_parent_directories() {
        let storage = pushdown_storage();
        let paths = [
            "lib.rs",
            "Cargo.toml",
            "test.txt",
            "src/main.rs",
            "src/main.ts",
            "src/deep/test.rs",
            "src/generated/a.rs",
            "src/generated/deep/a.rs",
            "docs/a.rs",
            "docs/readme.md",
            "nested/src/main.rs",
            "folder.rs/readme.md",
            "under_score.rs",
            "underXscore.rs",
            "src/under_score_test.rs",
            "src/underXscore_test.rs",
            "src/display_name.rs",
            "src/displayXname.rs",
            "src/folder_name.rs/README",
            "under_score_dir/README",
        ];
        let cases = [
            vec!["*"],
            vec!["**"],
            vec!["**/*"],
            vec!["*.rs"],
            vec!["**/*.rs"],
            vec!["Cargo.toml"],
            vec!["test*"],
            vec!["under_score*"],
            vec!["*_name.rs"],
            vec!["src/**"],
            vec!["/src/**"],
            vec!["src/**/*.rs"],
            vec!["*.rs", "*.ts"],
            vec!["src/**", "docs/**"],
            vec!["!src/generated/**"],
            vec!["*.rs", "!src/generated/**"],
            vec!["src/**", "!src/generated/**", "!docs/**"],
        ];
        for patterns in cases {
            let filter = QueryFilter {
                globs: glob_rules(&patterns),
                ..QueryFilter::default()
            };
            let matcher =
                GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("valid fixture");
            let predicate = compile_path_filter(&filter.globs, &storage)
                .expect("valid fixture")
                .expect("pushdown");
            for path in paths {
                assert_eq!(
                    predicate_matches(&predicate, Path::new(path)),
                    matcher.matches_path(Path::new(path)),
                    "patterns={patterns:?}, path={path}",
                );
            }
        }
    }

    #[test]
    fn optimized_globs_match_ripgrep_walk_across_rule_combinations() {
        use std::collections::BTreeSet;

        let root = tempfile::tempdir().expect("workspace fixture");
        let storage = pushdown_storage();
        let paths = [
            "lib.rs",
            "Cargo.toml",
            ".hidden.rs",
            "test.txt",
            "src/main.rs",
            "src/main.ts",
            "src/deep/test.rs",
            "src/generated/a.rs",
            "src/generated/deep/a.rs",
            "docs/a.rs",
            "docs/readme.md",
            "nested/src/main.rs",
            "folder.rs/readme.md",
            "docs/Cargo.toml",
            "src/folder.rs/README",
            "src/中文.rs",
        ];
        for path in paths {
            let absolute = root.path().join(path);
            std::fs::create_dir_all(absolute.parent().expect("parent")).expect("directory");
            std::fs::write(absolute, "fixture").expect("file");
        }
        let positives = [
            "*.rs",
            "*.ts",
            "Cargo.toml",
            "test*",
            "src/**",
            "docs/**",
            "src/**/*.rs",
        ];
        for first in positives {
            for second in positives {
                for exclusion in [None, Some("!src/generated/**"), Some("!docs/**")] {
                    let mut patterns = vec![first, second];
                    patterns.extend(exclusion);
                    let filter = QueryFilter {
                        globs: glob_rules(&patterns),
                        ..QueryFilter::default()
                    };
                    let matcher = GlobMatcher::new(root.path(), &filter.globs).expect("globs");
                    let predicate = compile_path_filter(&filter.globs, &storage)
                        .expect("planner")
                        .expect("pushdown");
                    let mut overrides = ignore::overrides::OverrideBuilder::new(root.path());
                    for pattern in &patterns {
                        overrides.add(pattern).expect("override");
                    }
                    let mut walker = ignore::WalkBuilder::new(root.path());
                    walker
                        .standard_filters(false)
                        .overrides(overrides.build().expect("overrides"));
                    let expected = walker
                        .build()
                        .map(|entry| entry.expect("walk entry"))
                        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
                        .map(|entry| {
                            entry
                                .path()
                                .strip_prefix(root.path())
                                .expect("relative path")
                                .to_path_buf()
                        })
                        .collect::<BTreeSet<_>>();
                    let selected = paths
                        .iter()
                        .filter(|path| predicate_matches(&predicate, Path::new(path)))
                        .map(PathBuf::from)
                        .collect::<BTreeSet<_>>();
                    assert_eq!(selected, expected, "{patterns:?}");
                    for path in paths {
                        assert_eq!(
                            matcher.matches_path(Path::new(path)),
                            expected.contains(Path::new(path)),
                            "{patterns:?}, {path}"
                        );
                    }
                }
            }
        }
    }

    fn predicate_matches(predicate: &StoragePathFilter, path: &Path) -> bool {
        let name = path
            .file_name()
            .expect("valid fixture")
            .to_str()
            .expect("valid fixture");
        match predicate {
            StoragePathFilter::All => true,
            StoragePathFilter::None => false,
            StoragePathFilter::Directory(directory) => path
                .parent()
                .is_some_and(|parent| parent.starts_with(directory.as_path())),
            StoragePathFilter::FileNameExact(value) => name == value,
            StoragePathFilter::FileNamePrefix(value) => name.starts_with(value),
            StoragePathFilter::FileNameSuffix(value) => name.ends_with(value),
            StoragePathFilter::And(predicates) => predicates
                .iter()
                .all(|predicate| predicate_matches(predicate, path)),
            StoragePathFilter::Or(predicates) => predicates
                .iter()
                .any(|predicate| predicate_matches(predicate, path)),
            StoragePathFilter::Not(predicate) => !predicate_matches(predicate, path),
        }
    }

    #[test]
    fn complex_globs_fall_back_with_ordered_reinclusion_and_directory_pruning() {
        let files = [
            file(1, "src/main.rs", 1),
            file(2, "src/generated/keep.rs", 1),
            file(3, "src/generated/nested/keep.rs", 1),
            file(4, "folder.rs/readme.md", 1),
            file(5, "notes/keep.md", 1),
        ];
        let cases = [
            (
                vec!["src/**/*.rs", "!src/generated/**", "src/generated/keep.rs"],
                vec![1, 2],
            ),
            (vec!["!src/generated", "src/generated/keep.rs"], vec![]),
            (
                vec!["!src/generated/**", "src/generated/nested/keep.rs"],
                vec![],
            ),
            (vec!["!*.rs"], vec![5]),
            (vec!["src/**/k?ep.[r]s"], vec![2, 3]),
        ];
        for (patterns, expected) in cases {
            let mut plan = plan(Vec::new());
            plan.filter.globs = glob_rules(&patterns);
            assert!(
                compile_path_filter(&plan.filter.globs, &pushdown_storage())
                    .expect("valid fixture")
                    .is_none(),
                "{patterns:?}"
            );
            let actual = super::resolve_filtered_file_ids(Path::new("/workspace"), &plan, &files)
                .expect("valid fixture");
            assert_eq!(
                actual.iter().map(|id| id.get()).collect::<Vec<_>>(),
                expected,
                "{patterns:?}"
            );
        }
    }

    #[test]
    fn fallback_preserves_glob_escaping_case_order_and_invalid_pattern_errors() {
        let mut filter = QueryFilter {
            globs: glob_rules(&[r"\!literal.rs"]),
            ..QueryFilter::default()
        };
        let matcher =
            GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("valid fixture");
        assert!(matcher.matches_path(Path::new("nested/!literal.rs")));
        assert!(!matcher.matches_path(Path::new("literal.rs")));

        filter.globs = glob_rules(&["*.RS"]);
        let sensitive =
            GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("valid fixture");
        assert!(!sensitive.matches_path(Path::new("src/main.rs")));
        filter.globs[0].case_insensitive = true;
        let insensitive =
            GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("valid fixture");
        assert!(insensitive.matches_path(Path::new("src/main.rs")));
        assert!(
            compile_path_filter(&filter.globs, &pushdown_storage())
                .expect("planner")
                .is_none()
        );

        filter.globs.extend(glob_rules(&["!main.rs"]));
        let excluded =
            GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("mixed rules");
        assert!(!excluded.matches_path(Path::new("src/main.rs")));
        filter.globs.reverse();
        let included =
            GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("reversed rules");
        assert!(included.matches_path(Path::new("src/main.rs")));

        filter.globs = glob_rules(&["["]);
        assert!(GlobMatcher::new(Path::new("/workspace"), &filter.globs).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn fallback_matches_non_unicode_paths_without_lossy_conversion() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let mut source = file(1, "placeholder.rs", 1);
        source.relative_path =
            crate::domain::SourcePath::new(OsString::from_vec(b"src/\xff.rs".to_vec()))
                .expect("source path");
        let mut storage = pushdown_storage();
        storage.files = vec![source.clone()];
        let name_patterns = glob_rules(&["*.rs"]);
        assert!(
            compile_path_filter(&name_patterns, &storage)
                .expect("planner")
                .is_none()
        );
        let directory_patterns = glob_rules(&["src/**"]);
        assert_eq!(
            compile_path_filter(&directory_patterns, &storage).expect("planner"),
            Some(StoragePathFilter::Directory(
                crate::domain::SourcePath::new("src").expect("directory")
            ))
        );
        let mut plan = plan(Vec::new());
        plan.filter.globs = glob_rules(&["*.rs"]);
        assert_eq!(
            super::resolve_filtered_file_ids(Path::new("/workspace"), &plan, &[source.clone()])
                .expect("valid fixture"),
            vec![source.id]
        );
        plan.filter.globs = glob_rules(&["*\u{fffd}.rs"]);
        assert!(
            super::resolve_filtered_file_ids(Path::new("/workspace"), &plan, &[source])
                .expect("valid fixture")
                .is_empty()
        );
    }

    fn glob_rules(patterns: &[&str]) -> Vec<GlobRule> {
        patterns
            .iter()
            .map(|pattern| GlobRule {
                pattern: (*pattern).to_owned(),
                case_insensitive: false,
            })
            .collect()
    }

    #[tokio::test]
    async fn multi_answer_queries_surface_buried_structural_siblings() {
        use crate::domain::SymbolType;
        // The issue #118 shape: one corroborated answer at rank 1, its
        // structural siblings recalled but buried behind a head of
        // differently-shaped hits.
        let query = "methods that guard a nil receiver";
        let source = file(1, "src/guards.rs", 100);
        // (name, symbol type, lexical recall rank, vector recall rank); rank 0
        // means the leg never recalls the entity. Recall ranks come from list
        // position, so both hit lists are assembled in rank order below.
        //
        // Containers carry a deep lexical leg so they fail the promotee
        // evidence bars and stay displaceable; the siblings carry both legs
        // inside the bars but fused below the containers.
        let mut manifest: Vec<(String, SymbolType, u32, u32)> = Vec::new();
        // Lexical-only filler classes hold the early lexical positions.
        for index in 1..=16u32 {
            manifest.push((format!("filler{index}"), SymbolType::Class, index + 1, 0));
        }
        manifest.push(("guard_one".to_owned(), SymbolType::Function, 1, 1));
        for rank in 2u32..=10 {
            manifest.push((
                format!("container{rank}"),
                SymbolType::Class,
                19 + rank,
                rank,
            ));
        }
        manifest.push(("guard_two".to_owned(), SymbolType::Function, 18, 11));
        manifest.push(("guard_three".to_owned(), SymbolType::Function, 19, 12));
        // A fourth sibling beyond the vector bar: recalled, never promoted.
        manifest.push(("guard_four".to_owned(), SymbolType::Function, 20, 13));
        manifest.push(("trailing_a".to_owned(), SymbolType::Class, 30, 14));
        manifest.push(("trailing_b".to_owned(), SymbolType::Class, 31, 15));

        let mut entities = Vec::new();
        for (name, symbol_type, _, _) in &manifest {
            let stored = code_entity(&source, name, *symbol_type);
            entities.push((stored.entity.id.as_str().to_owned(), stored.clone()));
        }
        let mut ordered = manifest.clone();
        let mut fts_hits = Vec::new();
        ordered.sort_by_key(|(name, _, fts_rank, _)| (*fts_rank, name.clone()));
        for (name, symbol_type, fts_rank, _) in &ordered {
            if *fts_rank > 0 {
                let stored = code_entity(&source, name, *symbol_type);
                fts_hits.push(hit(&stored, *fts_rank, StorageSearchPath::Fts, 1.0));
            }
        }
        let mut vector_hits = Vec::new();
        ordered.sort_by_key(|(name, _, _, vector_rank)| (*vector_rank, name.clone()));
        for (name, symbol_type, _, vector_rank) in &ordered {
            if *vector_rank > 0 {
                let stored = code_entity(&source, name, *symbol_type);
                vector_hits.push(hit(&stored, *vector_rank, StorageSearchPath::Vector, 1.0));
            }
        }

        let storage = FixtureStorage {
            paths_only: false,
            forbid_enumeration: false,
            files: vec![source],
            entities: entities.into_iter().collect(),
            fts: HashMap::from([(query.to_owned(), fts_hits)]),
            vector: vector_hits,
            filters: Arc::new(Mutex::new(Vec::new())),
            load_batches: Mutex::default(),
        };
        let model = FixtureModel::new();
        let mut search = plan(vec![
            SearchRoute {
                mode: SearchRouteMode::Fts,
                query: query.to_owned(),
            },
            SearchRoute {
                mode: SearchRouteMode::Vector,
                query: query.to_owned(),
            },
        ]);
        search.limit = Some(15);

        let result = search_workspace_index(Path::new("/workspace"), search, &storage, &[&model])
            .await
            .expect("hybrid search");

        // Exactly one storage load: the expansion's window load is reused for
        // emission instead of a second final load.
        assert_eq!(storage.load_batches.lock().expect("loads").len(), 1);
        let names = result.hits.iter().map(code_symbol_name).collect::<Vec<_>>();
        assert_eq!(
            &names[8..10],
            &["guard_two", "guard_three"],
            "the buried siblings join the head in fused order"
        );
        assert_eq!(names[0], "guard_one", "the anchor keeps rank 1");
        assert_eq!(
            &names[10..12],
            &["container9", "container10"],
            "displaced head hits slide behind the siblings"
        );
        assert_eq!(result.hits.len(), 15);
        for (index, hit) in result.hits.iter().enumerate() {
            assert_eq!(hit.rank, index + 1);
            assert_eq!(hit.matched_by, MatchedBy::FtsAndVector);
            let forced = hit.trace.as_ref().expect("trace enabled").fusion.forced;
            assert_eq!(
                forced,
                hit.rank == 9 || hit.rank == 10,
                "only promoted siblings carry the forced marker"
            );
        }
    }

    #[tokio::test]
    async fn unconfident_anchors_keep_the_plain_fused_order() {
        use crate::domain::SymbolType;
        // Applicable query shape, but the fused rank-1 hit fails the anchor
        // confidence bar on the lexical leg (recall rank 30 > 10). The plain
        // fused cut comes back in order. The below-head sibling qualifies on
        // both legs and shares the anchor's shape, so only the confidence
        // gate — not the promotee checks — can keep the plain order.
        let query = "methods that guard a nil receiver";
        let source = file(1, "src/guards.rs", 100);
        // (name, symbol type, lexical recall rank, vector recall rank); rank 0
        // means the leg never recalls the entity. Recall ranks come from list
        // position, so both hit lists are assembled in rank order below.
        let mut manifest: Vec<(String, SymbolType, u32, u32)> = Vec::new();
        for index in 1..=19u32 {
            manifest.push((format!("filler{index}"), SymbolType::Class, index, 0));
        }
        // The sibling: both legs inside the promotee bars, fused below the
        // containers, same shape as the anchor.
        manifest.push(("buried_sibling".to_owned(), SymbolType::Function, 20, 12));
        for rank in 2u32..=10 {
            manifest.push((
                format!("container{rank}"),
                SymbolType::Class,
                19 + rank,
                rank,
            ));
        }
        // The anchor: vector rank 1 keeps it fused rank 1, lexical rank 30
        // puts it beyond the confidence bar.
        manifest.push(("weak_anchor".to_owned(), SymbolType::Function, 30, 1));
        manifest.push(("trailing_a".to_owned(), SymbolType::Class, 0, 13));
        manifest.push(("trailing_b".to_owned(), SymbolType::Class, 0, 11));

        let mut entities = Vec::new();
        for (name, symbol_type, _, _) in &manifest {
            let stored = code_entity(&source, name, *symbol_type);
            entities.push((stored.entity.id.as_str().to_owned(), stored.clone()));
        }
        let mut ordered = manifest.clone();
        let mut fts_hits = Vec::new();
        ordered.sort_by_key(|(name, _, fts_rank, _)| (*fts_rank, name.clone()));
        for (name, symbol_type, fts_rank, _) in &ordered {
            if *fts_rank > 0 {
                let stored = code_entity(&source, name, *symbol_type);
                fts_hits.push(hit(&stored, *fts_rank, StorageSearchPath::Fts, 1.0));
            }
        }
        let mut vector_hits = Vec::new();
        ordered.sort_by_key(|(name, _, _, vector_rank)| (*vector_rank, name.clone()));
        for (name, symbol_type, _, vector_rank) in &ordered {
            if *vector_rank > 0 {
                let stored = code_entity(&source, name, *symbol_type);
                vector_hits.push(hit(&stored, *vector_rank, StorageSearchPath::Vector, 1.0));
            }
        }

        let storage = FixtureStorage {
            paths_only: false,
            forbid_enumeration: false,
            files: vec![source],
            entities: entities.into_iter().collect(),
            fts: HashMap::from([(query.to_owned(), fts_hits)]),
            vector: vector_hits,
            filters: Arc::new(Mutex::new(Vec::new())),
            load_batches: Mutex::default(),
        };
        let model = FixtureModel::new();
        let mut search = plan(vec![
            SearchRoute {
                mode: SearchRouteMode::Fts,
                query: query.to_owned(),
            },
            SearchRoute {
                mode: SearchRouteMode::Vector,
                query: query.to_owned(),
            },
        ]);
        search.limit = Some(12);

        let result = search_workspace_index(Path::new("/workspace"), search, &storage, &[&model])
            .await
            .expect("hybrid search");

        // The plain path performs exactly its usual single storage load: the
        // confidence gate either skips expansion entirely or the window load
        // is reused for emission — never both.
        assert_eq!(storage.load_batches.lock().expect("loads").len(), 1);

        let names = result.hits.iter().map(code_symbol_name).collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "weak_anchor",
                "container2",
                "container3",
                "container4",
                "container5",
                "container6",
                "container7",
                "container8",
                "container9",
                "container10",
                "buried_sibling",
                "trailing_b",
            ],
            "an unconfident anchor keeps the plain fused order"
        );
        assert!(
            result
                .hits
                .iter()
                .all(|hit| !hit.trace.as_ref().expect("trace").fusion.forced)
        );
    }

    fn code_symbol_name(hit: &super::SearchHit) -> &str {
        match hit.entity.metadata.as_ref().expect("code metadata") {
            crate::domain::EntityMetadata::Code(code) => code.symbol_name.as_deref().expect("name"),
            crate::domain::EntityMetadata::Markdown(_) => panic!("code fixture"),
        }
    }

    #[tokio::test]
    async fn identifier_queries_keep_the_plain_fused_cut() {
        use crate::domain::SymbolType;
        // Single-symbol lookups stay rank-like: no sibling promotion, and the
        // fused order is returned untouched.
        let query = "guard_one";
        let source = file(1, "src/guards.rs", 100);
        let mut entities = Vec::new();
        let mut fts_hits = Vec::new();
        let mut vector_hits = Vec::new();
        let mut add = |name: &str, symbol_type: SymbolType, rank: u32| {
            let stored = code_entity(&source, name, symbol_type);
            entities.push((stored.entity.id.as_str().to_owned(), stored.clone()));
            fts_hits.push(hit(&stored, rank, StorageSearchPath::Fts, 1.0));
            vector_hits.push(hit(&stored, rank, StorageSearchPath::Vector, 1.0));
        };
        add("guard_one", SymbolType::Function, 1);
        for rank in 2u32..=10 {
            add(&format!("container{rank}"), SymbolType::Class, rank);
        }
        add("guard_two", SymbolType::Function, 11);
        add("guard_three", SymbolType::Function, 12);

        let storage = FixtureStorage {
            paths_only: false,
            forbid_enumeration: false,
            files: vec![source],
            entities: entities.into_iter().collect(),
            fts: HashMap::from([(query.to_owned(), fts_hits)]),
            vector: vector_hits,
            filters: Arc::new(Mutex::new(Vec::new())),
            load_batches: Mutex::default(),
        };
        let model = FixtureModel::new();
        let mut search = plan(vec![
            SearchRoute {
                mode: SearchRouteMode::Fts,
                query: query.to_owned(),
            },
            SearchRoute {
                mode: SearchRouteMode::Vector,
                query: query.to_owned(),
            },
        ]);
        search.limit = Some(12);

        let result = search_workspace_index(Path::new("/workspace"), search, &storage, &[&model])
            .await
            .expect("hybrid search");

        let names = result.hits.iter().map(code_symbol_name).collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "guard_one",
                "container2",
                "container3",
                "container4",
                "container5",
                "container6",
                "container7",
                "container8",
                "container9",
                "container10",
                "guard_two",
                "guard_three",
            ],
            "identifier queries keep the plain fused order"
        );
        assert!(
            result
                .hits
                .iter()
                .all(|hit| !hit.trace.as_ref().expect("trace").fusion.forced)
        );
    }

    fn code_entity(
        file: &FileRecord,
        name: &str,
        symbol_type: crate::domain::SymbolType,
    ) -> StoredEntity {
        use crate::domain::{CodeMetadata, EntityMetadata};
        let content = format!("{name} source text");
        let source_range = Range::Text(
            TextRange::from_coordinates(0, content.len(), 1, 1, 0, content.len())
                .expect("source range"),
        );
        let content = Content::Text(content);
        StoredEntity {
            entity: Entity {
                id: EntityId::new(file.id, &content, source_range).expect("entity id"),
                file_id: file.id,
                source_range,
                content,
                metadata: Some(EntityMetadata::Code(CodeMetadata {
                    symbol_type: Some(symbol_type),
                    symbol_name: Some(name.to_owned()),
                    scope: None,
                    signature: None,
                    documentation: None,
                })),
                fragments: Vec::new(),
            },
            file: file.clone(),
        }
    }

    fn plan(routes: Vec<SearchRoute>) -> SearchPlan {
        SearchPlan {
            routes,
            limit: Some(10),
            trace: true,
            prefer_symbol: false,
            filter: QueryFilter::default(),
        }
    }

    fn file(id: u32, relative: &str, modified: u64) -> FileRecord {
        FileRecord {
            id: FileId::new(id),
            relative_path: crate::domain::SourcePath::new(relative).expect("source path"),
            snapshot: FileSnapshot {
                size_bytes: 100,
                modified_epoch_ms: Some(modified),
                content_hash: Some(crate::utils::sha256_hex(&id.to_le_bytes())),
            },
            index_status: FileIndexStatus::Indexed {
                indexed_epoch_ms: modified,
                entity_count: 1,
            },
        }
    }

    fn entity(file: &FileRecord, content: &str) -> StoredEntity {
        let source_range = Range::Text(
            TextRange::from_coordinates(0, content.len(), 1, 1, 0, content.len())
                .expect("source range"),
        );
        let content = Content::Text(content.to_owned());
        StoredEntity {
            entity: Entity {
                id: EntityId::new(file.id, &content, source_range).expect("entity id"),
                file_id: file.id,
                source_range,
                content,
                metadata: None,
                fragments: Vec::new(),
            },
            file: file.clone(),
        }
    }

    /// A code entity with explicit metadata and a byte span within its file.
    fn spanned_code_entity(
        file: &FileRecord,
        content: &str,
        span: (usize, usize),
        symbol_type: SymbolType,
        symbol_name: &str,
        scope: Option<&str>,
    ) -> StoredEntity {
        let source_range = Range::Text(
            TextRange::from_coordinates(span.0, span.1, 1, 1, span.0, span.1)
                .expect("source range"),
        );
        let text = Content::Text(content.to_owned());
        StoredEntity {
            entity: Entity {
                id: EntityId::new(file.id, &text, source_range).expect("entity id"),
                file_id: file.id,
                source_range,
                content: text,
                metadata: Some(EntityMetadata::Code(CodeMetadata {
                    symbol_type: Some(symbol_type),
                    symbol_name: Some(symbol_name.to_owned()),
                    scope: scope.map(str::to_owned),
                    signature: None,
                    documentation: None,
                })),
                fragments: Vec::new(),
            },
            file: file.clone(),
        }
    }

    fn hit(stored: &StoredEntity, ordinal: u32, path: StorageSearchPath, score: f64) -> FixtureHit {
        let fragment_id = FragmentId::new(&stored.entity.id, ordinal);
        FixtureHit {
            hit: StorageSearchHit {
                document_id: fragment_id.as_str().to_owned(),
                entity_id: stored.entity.id.clone(),
                file_id: stored.file.id,
                path,
                score,
            },
            fragment: EntityFragment {
                id: fragment_id,
                range: Range::Full,
            },
        }
    }
}
