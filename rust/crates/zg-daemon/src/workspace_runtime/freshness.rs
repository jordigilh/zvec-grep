//! Reconciliation proofs belong to the revision and recovery epoch a job observed.

use std::{collections::HashMap, sync::atomic::Ordering};

use futures::FutureExt;
use uuid::Uuid;

use super::{IndexChange, IndexOptions, ScanRulesUpdate, WorkspaceRuntime, lock};
use crate::job_scheduler::{
    IndexJobCompletion, IndexJobScheduler, JobReason, JobState, SchedulerError,
    SubmitIndexJobResult,
};

/// Dirty-set cap: beyond this many undrained watcher changes the set can no
/// longer represent the pending delta, and the next submit degrades to a
/// full scan instead of tracking paths (issue #168).
const DIRTY_SET_CAP: usize = 1024;
/// Periodic full-scan bound (issue #168): a full scan is owed after this many
/// successful narrow jobs since the last completed full scan...
const FULL_SCAN_JOB_INTERVAL: u32 = 25;
/// ...or this long since the last completed full scan. The watcher can miss
/// changes (editor save patterns, external tools, moves), so full scans stay
/// owed on a bounded cadence even while narrow jobs succeed. The bound is
/// evaluated when a submit or watch flush drains the set: a quiet watched
/// root pays the owed scan at its next watcher- or client-driven submit,
/// not on a wall-clock timer.
// `Duration::from_minutes` is not const-stable; spelled in seconds like the
// watch loop's far-future deadline.
#[allow(clippy::duration_suboptimal_units)]
const FULL_SCAN_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// The runtime's record of which paths the watcher marked dirty since the
/// last draining job (issue #168). Drained into would-be-full index submits
/// so per-job cost is O(edits), with the periodic full-scan debt tracked here.
pub(super) struct DirtySet {
    entries: Vec<IndexChange>,
    /// Membership index for `entries` (issue #171): O(1) duplicate checks
    /// instead of a linear scan per change. Kept in lockstep with `entries`
    /// by the encapsulated mutation methods below — never mutated directly.
    seen: std::collections::HashSet<IndexChange>,
    /// The set cannot represent the pending delta (cap exceeded or a Rescan
    /// change observed); the next submit is a full scan.
    overflow: bool,
    /// The dirty revision at which `overflow` was raised: a full scan only
    /// clears it when the scan was submitted at or after that revision, so a
    /// Rescan batch racing a running full scan is never silently dropped.
    overflow_revision: u64,
    /// Successful narrow jobs since the last completed full scan.
    narrow_jobs_since_full: u32,
    /// When the last full scan completed. `None` until one has; the watch
    /// path can drain narrow before any tracked full job has run (an
    /// explicit narrow index may start the watcher), so `None` counts as
    /// not owed and the K counter carries the bound instead.
    last_full_scan: Option<std::time::Instant>,
    full_scan_job_interval: u32,
    full_scan_max_age: std::time::Duration,
}

impl Default for DirtySet {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            seen: std::collections::HashSet::new(),
            overflow: false,
            overflow_revision: 0,
            narrow_jobs_since_full: 0,
            last_full_scan: None,
            full_scan_job_interval: FULL_SCAN_JOB_INTERVAL,
            full_scan_max_age: FULL_SCAN_MAX_AGE,
        }
    }
}

impl DirtySet {
    /// Appends one change, skipping duplicates (issue #171). Returns true
    /// when the append overflowed the cap (entries cleared, overflow armed;
    /// the caller owns `overflow_revision`).
    fn append_entry(&mut self, change: &IndexChange) -> bool {
        if self.seen.insert(change.clone()) {
            self.entries.push(change.clone());
        }
        if self.entries.len() > DIRTY_SET_CAP {
            self.overflow = true;
            self.clear_entries();
            return true;
        }
        false
    }

    /// Clears the entries and their membership index together — the ONLY
    /// clear path, so the Vec and the set can never desync (issue #171).
    fn clear_entries(&mut self) {
        self.entries.clear();
        self.seen.clear();
    }

    /// Takes the entries and clears the membership index together — the
    /// ONLY drain path, so a restore racing new receipts dedups correctly
    /// (issue #171).
    fn take_entries(&mut self) -> Vec<IndexChange> {
        self.seen.clear();
        std::mem::take(&mut self.entries)
    }

    /// Restores drained entries, skipping duplicates against current
    /// receipts (issue #171). Returns true when the restore overflowed the
    /// cap.
    fn restore_entries(&mut self, entries: Vec<IndexChange>) -> bool {
        let mut overflowed = false;
        for change in entries {
            if self.append_entry(&change) {
                overflowed = true;
                break;
            }
        }
        overflowed
    }
}

/// One atomic drain of a runtime's dirty set, captured together with the dirty
/// revision so a batch receipt racing the drain can neither be lost from the
/// set nor silently covered by the draining job's revision.
pub(super) struct DirtyDrain {
    /// The dirty revision at drain time; the proof revision for the job that
    /// consumes this drain.
    pub(super) revision: u64,
    pub(super) changes: Vec<IndexChange>,
    pub(super) overflow: bool,
    pub(super) watcher_active: bool,
    /// The freshness epoch at drain time. `probe_clean` means the root carried
    /// no repair debt (`reconciled_epoch == required_epoch && !probe_required`)
    /// — the trust condition for a watcher-covered narrow job: the watcher's
    /// own observations account for the whole delta.
    pub(super) epoch: u64,
    pub(super) probe_clean: bool,
    narrow_jobs_since_full: u32,
    last_full_scan: Option<std::time::Instant>,
    full_scan_job_interval: u32,
    full_scan_max_age: std::time::Duration,
}

impl DirtyDrain {
    /// A full scan is owed when the set overflowed or the bounded periodic
    /// verification is due (issue #168). `last_full_scan: None` counts as
    /// not owed: the watch path may drain narrow before any tracked full
    /// job has run (an explicit narrow index can start the watcher), and
    /// the K counter still bounds that root's narrow-job streak.
    pub(super) fn full_scan_owed(&self) -> bool {
        self.overflow
            || self.narrow_jobs_since_full >= self.full_scan_job_interval
            || self
                .last_full_scan
                .is_some_and(|scan| scan.elapsed() >= self.full_scan_max_age)
    }

    /// Every trust condition for a watcher-covered narrow job holds: an
    /// active watcher, no repair debt, a non-empty set that still represents
    /// the delta, and no periodic full scan owed. This predicate gates the
    /// two would-be-full REPAIR submits (implicit Manual index, strict
    /// refresh); the watch flush intentionally checks only
    /// [`Self::full_scan_owed`]; the watcher is itself the submitter there,
    /// and a debt-carrying root withholds the covered epoch, so a narrow
    /// watch job can never falsely reconcile — repair stays owed to the
    /// strict path (pinned by `a_successful_narrow_job_does_not_cover_an_
    /// earlier_failed_batch`).
    pub(super) fn narrow_eligible(&self) -> bool {
        self.watcher_active
            && self.probe_clean
            && !self.changes.is_empty()
            && !self.full_scan_owed()
    }

    /// The proof a draining submit claims: the captured revision, plus the
    /// covered epoch when the drain saw a debt-free freshness state.
    pub(super) fn captured(&self, covered: bool) -> CapturedDrain {
        CapturedDrain {
            revision: self.revision,
            covered_epoch: (covered && self.probe_clean).then_some(self.epoch),
        }
    }
}

/// A revision captured at drain time, threaded into [`WorkspaceRuntime::submit_tracked`]
/// so the proof never claims a revision the draining job cannot cover.
pub(super) struct CapturedDrain {
    pub(super) revision: u64,
    pub(super) covered_epoch: Option<u64>,
}

pub(super) struct Freshness {
    required_epoch: u64,
    reconciled_epoch: u64,
    probe_required: bool,
    /// The dirty revision of the last recorded seed (issue #171): a Watch
    /// job submitted before this revision cannot cover the seeded delta, so
    /// the strict join must not treat it as a captured generation.
    last_seed_revision: u64,
    jobs: HashMap<Uuid, Proof>,
}

#[derive(Clone, Copy)]
struct Proof {
    revision: u64,
    full_epoch: Option<u64>,
    /// The freshness epoch a watcher-covered narrow job may reconcile at
    /// (issue #168): granted only when the drain saw a debt-free freshness
    /// state, and honored only if no debt arrived while the job ran.
    covered_epoch: Option<u64>,
    /// Whether the job scanned the whole tree (empty changes, an explicit
    /// Rescan, a rebuild, or a selection update): full scans reset the
    /// dirty-set's periodic-verification debt.
    full: bool,
}

impl Default for Freshness {
    fn default() -> Self {
        Self {
            required_epoch: 1,
            reconciled_epoch: 0,
            probe_required: true,
            last_seed_revision: 0,
            jobs: HashMap::new(),
        }
    }
}

impl WorkspaceRuntime {
    pub(super) fn require_reconciliation(&self) {
        let mut state = lock(&self.freshness);
        state.required_epoch += 1;
        state.probe_required = true;
        self.invalidate_status();
    }

    /// Appends one change under a pre-acquired dirty-set lock, skipping
    /// duplicates (issue #171). Returns true when the append overflowed the
    /// cap (entries cleared, overflow armed; the caller owns
    /// `overflow_revision`).
    fn append_entry_locked(set: &mut DirtySet, change: &IndexChange) -> bool {
        set.append_entry(change)
    }

    /// Records a watcher batch's changes at the exact instant the dirty
    /// revision advances, under the dirty-set lock (issue #168): a concurrent
    /// drain sees the revision and the entries together or neither. A Rescan
    /// change (or a set past its cap) marks the set overflowed — the delta is
    /// no longer representable as paths and the next submit is a full scan.
    pub(super) fn record_watcher_batch(&self, changes: &[IndexChange]) -> u64 {
        let mut set = lock(&self.dirty_changes);
        let revision = self.dirty_revision.fetch_add(1, Ordering::AcqRel) + 1;
        for change in changes {
            if matches!(change, IndexChange::Rescan) {
                // Monotonic: a Rescan batch arriving while a full scan runs
                // (or after one was submitted) must keep the next submit a
                // full scan even after that job completes.
                set.overflow = true;
                set.overflow_revision = set.overflow_revision.max(revision);
                set.clear_entries();
                continue;
            }
            if set.overflow {
                // A receipt discarded under overflow still counts against
                // overflow coverage: advancing overflow_revision keeps a
                // running full scan (whose proof cannot cover this
                // revision) from clearing the overflow, so the next submit
                // rescans the whole tree and picks the change up
                // (issue #168, CodeRabbit round 1).
                set.overflow_revision = set.overflow_revision.max(revision);
                continue;
            }
            if Self::append_entry_locked(&mut set, change) {
                set.overflow_revision = revision;
            }
        }
        revision
    }

    /// Drains the dirty set, capturing the dirty revision atomically with the
    /// entry removal and the freshness epoch immediately after. Entries that
    /// arrive later keep a higher revision and stay for the next job.
    pub(super) fn drain_dirty(&self) -> DirtyDrain {
        self.capture_dirty(true)
    }

    /// Peeks the dirty set without consuming it: the same captured state as
    /// [`Self::drain_dirty`] with the entries cloned. Decisions can be made
    /// before anything is removed, so an aborted or cancelled caller cannot
    /// lose entries it never submitted (issue #168, `CodeRabbit` round 1).
    pub(super) fn peek_dirty(&self) -> DirtyDrain {
        self.capture_dirty(false)
    }

    fn capture_dirty(&self, take: bool) -> DirtyDrain {
        let (
            revision,
            changes,
            overflow,
            narrow_jobs_since_full,
            last_full_scan,
            interval,
            max_age,
        ) = {
            let mut set = lock(&self.dirty_changes);
            (
                self.dirty_revision.load(Ordering::Acquire),
                if take {
                    set.take_entries()
                } else {
                    set.entries.clone()
                },
                set.overflow,
                set.narrow_jobs_since_full,
                set.last_full_scan,
                set.full_scan_job_interval,
                set.full_scan_max_age,
            )
        };
        let (epoch, probe_clean) = {
            let state = lock(&self.freshness);
            (
                state.required_epoch,
                state.reconciled_epoch == state.required_epoch && !state.probe_required,
            )
        };
        DirtyDrain {
            revision,
            changes,
            overflow,
            watcher_active: self.watcher_active.load(Ordering::Acquire),
            epoch,
            probe_clean,
            narrow_jobs_since_full,
            last_full_scan,
            full_scan_job_interval: interval,
            full_scan_max_age: max_age,
        }
    }

    /// Plans an implicit index request against the dirty set (issue #168):
    /// when every trust condition holds (active watcher, no repair debt, a
    /// non-empty set that still represents the delta, no periodic full scan
    /// owed) the job drains the set at a captured revision and pays O(edits)
    /// instead of a full-tree scan. Returns the captured proof for the
    /// narrowed job, or `None` to keep today's full-scan semantics.
    pub(super) fn plan_implicit_drain(&self, options: &mut IndexOptions) -> Option<CapturedDrain> {
        let drain = self.drain_dirty();
        if !drain.narrow_eligible() {
            // The set is restored, not consumed: a full submit can itself be
            // dropped by scheduler reuse, and the watch flush must still be
            // able to carry these entries to a followup job.
            self.restore_dirty(drain.changes);
            return None;
        }
        options.changes.clone_from(&drain.changes);
        tracing::debug!(
            root = %self.canonical_root.display(),
            changes = options.changes.len(),
            "implicit index drains the watcher dirty set"
        );
        Some(drain.captured(true))
    }

    #[cfg(test)]
    pub(super) fn set_full_scan_thresholds_for_tests(
        &self,
        jobs: u32,
        max_age: std::time::Duration,
    ) {
        let mut set = lock(&self.dirty_changes);
        set.full_scan_job_interval = jobs;
        set.full_scan_max_age = max_age;
    }

    pub(super) fn needs_reconciliation_probe(&self) -> bool {
        lock(&self.freshness).probe_required
    }

    /// The seed gate and the epoch it covers, read atomically under one
    /// freshness-lock take (issue #171): a debt bump landing between the
    /// gate and the capture must not be absorbed by a seed carrying a
    /// stale epoch.
    pub(super) fn freshness_gate(&self) -> (bool, u64) {
        let state = lock(&self.freshness);
        (state.probe_required, state.required_epoch)
    }

    /// Seeds a cold-start manifest delta into the dirty set (issue #171).
    /// The entries take exactly the path watcher batches do — same lock,
    /// same revision bump, same cap/overflow discipline — and the
    /// whole-tree probe that produced them counts as the last full scan
    /// (`complete_reconciliation_probe`'s precedent), with one difference:
    /// the seeded entries stay pending, because they ARE the debt. The
    /// epoch check, the record, and the marks share one freshness hold
    /// with the dirty lock nested inside (the
    /// `complete_reconciliation_probe` order): a debt bump landing between
    /// the probe and this call rejects the seed — nothing recorded, no
    /// marks — instead of absorbing newer debt. A seed landing in — or
    /// overflowing — the set skips the marks entirely: an overflowed set
    /// owes a full scan and must never read debt-free. The seeding flag
    /// admits one recorder at a time: a concurrent seed of the same cold
    /// root skips instead of double-counting toward the cap.
    pub(super) fn seed_manifest_delta(&self, changes: &[IndexChange], expected_epoch: u64) -> bool {
        if changes.is_empty() {
            return false;
        }
        if self
            .seeding
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // A concurrent seed of the same cold root holds the recorder
            // slot: this caller skips (nothing double-recorded), and the
            // caller's next peek will see the twin's entries once its
            // critical section ends (issue #171).
            return false;
        }
        let recorded;
        {
            let mut state = lock(&self.freshness);
            if state.required_epoch != expected_epoch {
                self.seeding.store(false, Ordering::Release);
                return false;
            }
            // One dirty hold spans the overflow check, the record, and the
            // marks, so no Rescan batch can raise overflow between them
            // (issue #171).
            let mut dirty = lock(&self.dirty_changes);
            if dirty.overflow {
                recorded = false;
            } else {
                let revision = self.dirty_revision.fetch_add(1, Ordering::AcqRel) + 1;
                let mut overflowed = false;
                for change in changes {
                    if Self::append_entry_locked(&mut dirty, change) {
                        dirty.overflow_revision = revision;
                        overflowed = true;
                        break;
                    }
                }
                recorded = !overflowed;
                if recorded {
                    state.probe_required = false;
                    state.reconciled_epoch = state.required_epoch;
                    state.last_seed_revision = revision;
                    dirty.last_full_scan = Some(std::time::Instant::now());
                    dirty.narrow_jobs_since_full = 0;
                }
            }
        }
        self.seeding.store(false, Ordering::Release);
        self.invalidate_status();
        recorded
    }

    /// Whether a watcher session is currently active for this root.
    #[cfg(test)]
    pub(super) fn watcher_active(&self) -> bool {
        self.watcher_active.load(Ordering::Acquire)
    }

    /// Puts drained entries back into the dirty set without advancing the
    /// revision: a submit that errors (queue full, closed) must not lose
    /// the delta it drained (issue #168). Entries already re-recorded by a
    /// racing receipt keep their own, higher revisions; duplicates are
    /// skipped so a restored delta never double-counts toward the cap
    /// (issue #171); the cap is enforced so a restored set still degrades
    /// to a full scan when it can no longer represent the delta.
    pub(super) fn restore_dirty(&self, entries: Vec<IndexChange>) {
        let mut set = lock(&self.dirty_changes);
        if set.overflow {
            return;
        }
        if set.restore_entries(entries) {
            set.overflow = true;
            set.overflow_revision = self.dirty_revision.load(Ordering::Acquire);
        }
    }

    #[cfg(test)]
    pub(super) fn restore_dirty_for_tests(&self, entries: Vec<IndexChange>) {
        self.restore_dirty(entries);
    }

    /// Test hold on the seeding flag (issue #171): pins the contention skip —
    /// a held flag must make the seed degrade to today's full-scan submit.
    #[cfg(test)]
    pub(super) fn hold_seeding_for_tests(&self) -> bool {
        self.seeding.swap(true, Ordering::AcqRel)
    }

    /// Accept a disk freshness probe for the revision observed after the
    /// watcher barrier. A notification racing the probe invalidates it, and
    /// so does repair debt that landed after the probe's scan began: the
    /// expected epoch is verified under the same lock that updates the
    /// reconciliation state, so a concurrent bump can never be cleared by
    /// this completion (issue #171).
    pub(super) fn complete_reconciliation_probe(
        &self,
        observed_revision: u64,
        expected_epoch: u64,
    ) -> bool {
        if self.dirty_revision.load(Ordering::Acquire) != observed_revision {
            return false;
        }
        let mut state = lock(&self.freshness);
        if self.dirty_revision.load(Ordering::Acquire) != observed_revision {
            return false;
        }
        if state.required_epoch != expected_epoch {
            return false;
        }
        state.probe_required = false;
        state.reconciled_epoch = state.required_epoch;
        self.indexed_revision
            .store(observed_revision, Ordering::Release);
        // The probe verified the whole tree against storage (issue #168): it
        // counts as the last full scan for the periodic-verification clock
        // and clears the overflow and entries a whole-tree verification at
        // this revision covers.
        {
            let mut dirty = lock(&self.dirty_changes);
            dirty.last_full_scan = Some(std::time::Instant::now());
            dirty.narrow_jobs_since_full = 0;
            if dirty.overflow_revision <= observed_revision {
                dirty.overflow = false;
            }
            if self.dirty_revision.load(Ordering::Acquire) <= observed_revision {
                dirty.clear_entries();
            }
        }
        self.invalidate_status();
        true
    }

    pub(super) fn is_reconciled(&self) -> bool {
        let state = lock(&self.freshness);
        self.watcher_active.load(Ordering::Acquire)
            && state.jobs.is_empty()
            && !state.probe_required
            && state.reconciled_epoch == state.required_epoch
            && self.indexed_revision.load(Ordering::Acquire)
                == self.dirty_revision.load(Ordering::Acquire)
    }

    pub(super) fn job_has_full_reconciliation_proof(&self, id: Uuid) -> bool {
        lock(&self.freshness)
            .jobs
            .get(&id)
            .is_some_and(|proof| proof.full_epoch.is_some())
    }

    /// Whether the tracked job's proof covers the last recorded seed
    /// (issue #171): a Watch job submitted before the seed's revision
    /// cannot cover the seeded delta, so the strict join must not treat it
    /// as a captured generation. A completed job's proof entry is removed
    /// at completion; its coverage is recognized through
    /// `indexed_revision` instead — if the index reached the seed's
    /// revision (via any job), the seed's delta is in the index.
    pub(super) fn job_covers_last_seed(&self, id: Uuid) -> bool {
        let state = lock(&self.freshness);
        state
            .jobs
            .get(&id)
            .is_some_and(|proof| proof.revision >= state.last_seed_revision)
            || self.indexed_revision.load(Ordering::Acquire) >= state.last_seed_revision
    }

    pub(super) fn submit_tracked(
        &self,
        scheduler: &IndexJobScheduler,
        options: IndexOptions,
        reason: JobReason,
        strict: bool,
        captured: Option<CapturedDrain>,
    ) -> Result<SubmitIndexJobResult, SchedulerError> {
        let mut state = lock(&self.freshness);
        let full = options.changes.is_empty()
            || options.changes.contains(&IndexChange::Rescan)
            || options.rebuild
            || options.reset_paths
            || options.scan != ScanRulesUpdate::default();
        // A captured drain pins the proof's revision to the drain: a batch
        // received after the drain keeps a higher revision and cannot be
        // silently covered by this job (issue #168).
        let revision = captured.as_ref().map_or_else(
            || self.dirty_revision.load(Ordering::Acquire),
            |drain| drain.revision,
        );
        let full_epoch = (reason == JobReason::Watch && full).then_some(state.required_epoch);
        // Covered epochs are granted by every draining submit (watch flush,
        // implicit Manual index, strict refresh) — each computes covered
        // from its own probe_clean drain, and the epoch check at completion
        // disarms mid-run debt. The reason restriction is deliberately
        // absent: the implicit Manual path's reconciliation is carried by
        // this proof, not by the no-bump rule alone (issue #168).
        let covered_epoch = captured
            .and_then(|drain| drain.covered_epoch)
            .filter(|_| !full);
        let submitted = match if strict {
            scheduler.submit_strict(self.canonical_root.clone(), options, reason)
        } else {
            scheduler.submit(self.canonical_root.clone(), options, reason)
        } {
            Ok(submitted) => submitted,
            Err(error) => {
                // A later narrow batch cannot repair changes rejected by the queue.
                state.required_epoch += 1;
                return Err(error);
            }
        };
        // A reused job only earns the submitter's claim when it actually
        // carries (or, for a full-scope request, covers) the submitted
        // options: a queued narrow Manual job that silently swallowed a
        // full-scope request must not inherit its `full` proof, and a
        // dropped scope must not advance the covered revision (issue #168,
        // round-3 blocker).
        if !submitted.reused || (submitted.job.state == JobState::Queued && submitted.carried) {
            let proof = state.jobs.entry(submitted.job.id).or_insert(Proof {
                revision,
                full_epoch,
                covered_epoch,
                full,
            });
            proof.revision = proof.revision.max(revision);
            proof.full_epoch = proof.full_epoch.max(full_epoch);
            proof.covered_epoch = proof.covered_epoch.max(covered_epoch);
            // The skip-merge-into-full arm executes a whole-tree scan: the
            // proof must credit the full scan even though this submit's own
            // options were narrow (issue #168).
            proof.full |= full || submitted.target_full;
        }
        Ok(submitted)
    }

    pub(super) fn complete_job(&self, completed: &IndexJobCompletion) {
        let job = &completed.job;
        let mut state = lock(&self.freshness);
        let Some(proof) = state.jobs.remove(&job.id) else {
            return;
        };
        if job.state == JobState::Succeeded
            && completed
                .result
                .as_ref()
                .is_some_and(|result| result.files_failed == 0)
        {
            self.indexed_revision
                .fetch_max(proof.revision, Ordering::AcqRel);
            if let Some(epoch) = proof.full_epoch {
                state.reconciled_epoch = state.reconciled_epoch.max(epoch);
                state.probe_required = false;
            }
            // A watcher-covered job reconciles only while no repair debt
            // arrived while it ran: an epoch bump (watcher restart, failed
            // batch) leaves the probe armed so the next refresh falls back to
            // the full-scan path instead of trusting the dirty set.
            if let Some(epoch) = proof.covered_epoch
                && state.required_epoch == epoch
            {
                state.reconciled_epoch = state.reconciled_epoch.max(epoch);
                state.probe_required = false;
            }
            // Dirty-set bookkeeping (issue #168): a completed full scan clears
            // the periodic-verification debt and any overflow raised at or
            // before its submit; a narrow job draws the debt down.
            let mut dirty = lock(&self.dirty_changes);
            if proof.full {
                dirty.last_full_scan = Some(std::time::Instant::now());
                dirty.narrow_jobs_since_full = 0;
                if dirty.overflow_revision <= proof.revision {
                    dirty.overflow = false;
                }
                // The full scan covered every entry drained at or before its
                // submit revision; entries received while it ran stay for the
                // next job (their revisions are higher).
                if self.dirty_revision.load(Ordering::Acquire) <= proof.revision {
                    dirty.clear_entries();
                }
            } else {
                dirty.narrow_jobs_since_full = dirty.narrow_jobs_since_full.saturating_add(1);
            }
        } else {
            state.required_epoch += 1;
        }
        self.invalidate_status();
    }

    pub(super) fn forget_job_proof(&self, id: Uuid) {
        let mut state = lock(&self.freshness);
        if state.jobs.remove(&id).is_some() {
            state.required_epoch += 1;
        }
    }

    pub(super) fn settle_completed_jobs(&self, scheduler: &IndexJobScheduler) -> bool {
        let jobs = lock(&self.freshness)
            .jobs
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for id in jobs {
            if let Some(result) = scheduler.wait(id).now_or_never() {
                match result {
                    Ok(completed) => self.complete_job(&completed),
                    Err(_) => {
                        self.forget_job_proof(id);
                    }
                }
            }
        }
        lock(&self.freshness).jobs.is_empty()
    }

    #[cfg(test)]
    pub(super) async fn settle_jobs(
        &self,
        scheduler: &IndexJobScheduler,
        reporter: Option<zg_engine::api::index::progress::IndexProgressReporter>,
    ) {
        loop {
            let jobs = lock(&self.freshness)
                .jobs
                .keys()
                .copied()
                .collect::<Vec<_>>();
            if jobs.is_empty() {
                return;
            }
            for id in jobs {
                match scheduler.wait_with_progress(id, reporter.clone()).await {
                    Ok(completed) => self.complete_job(&completed),
                    Err(_) => {
                        self.forget_job_proof(id);
                    }
                }
            }
        }
    }
}
