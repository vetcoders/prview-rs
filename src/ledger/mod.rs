//! Run-wide task ledger: one record per unit of work the run considered.
//!
//! A run does the same work twice for structural reasons, not accidental ones:
//! a gate and a context artifact can be the same tool reading the same tree
//! under two different names ("TypeScript" the check, a `tsc` trace the
//! artifact), and nothing in the pipeline holds a record that could pair them.
//! The ledger is that record — every task states WHAT tool ran and WHICH
//! substrate it read, so a second request for the same pair is answerable
//! without re-running the tool.
//!
//! Equivalence is the whole point, so the key is deliberately semantic rather
//! than literal. [`TaskKey::new`] normalises the tool name through
//! [`crate::check_id::check_id_from_name`] — the repository's existing canon for
//! "which gate is this" — instead of introducing a second alias table that would
//! be free to drift from the first one.
//!
//! # Naming a task that is not a gate
//!
//! A context command names the GATE it stands in for when one exists (`eslint
//! json` is recorded as `ESLint`, the same name the planner asked the ledger
//! about), so one tool cannot land under two ids depending on which surface
//! resolved it. A command with no gate counterpart (`cargo tree`, `tauri info`,
//! `npm sbom`) is recorded under its own label, which
//! [`crate::check_id::check_id_from_name`] slugs (`cargo tree` → `cargo_tree`).
//! That is the whole rule — there is no per-command alias table, because the
//! plan site already knows which gate it is compensating for and hands that name
//! over instead of leaving the label to be reverse-engineered here.
//!
//! This module records outcomes, answers lookups, and retains read-only snapshot
//! observations. It never executes, skips, or caches a check itself.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::checks::{ScanSubstrate, TreeState};
use crate::git::WorktreeSnapshot;

/// Semantic equivalence key: "the same work, on the same substrate".
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TaskKey {
    /// Canonical tool id, normalised the same way check ids are, so a check and
    /// a context artifact backed by the same tool land on one key.
    pub tool: String,
    pub substrate: SubstrateKey,
}

impl TaskKey {
    /// Build a key from a tool's display name (`"TypeScript"`, `"Cargo check"`)
    /// and the substrate it read.
    #[must_use]
    pub fn new(tool_name: &str, substrate: SubstrateKey) -> Self {
        Self {
            tool: crate::check_id::check_id_from_name(tool_name),
            substrate,
        }
    }
}

/// The tree a task read, reduced to the two facts that decide equivalence: the
/// commit whose bytes were scanned, and whether that tree was a snapshot, the
/// live working tree, or something else entirely.
///
/// Both fields are optional for the same reason [`ScanSubstrate`] makes them
/// optional: a substrate that could not be resolved stays visibly unknown
/// instead of being certified as anything. Two unknown substrates are equal as
/// keys — which is correct, because an unknown substrate carries no evidence
/// that two tasks read different trees, and a caller that needs certainty must
/// check the fields rather than the key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct SubstrateKey {
    pub target_sha: Option<String>,
    pub tree_state: Option<TreeState>,
}

impl From<ScanSubstrate> for SubstrateKey {
    fn from(substrate: ScanSubstrate) -> Self {
        Self {
            target_sha: substrate.target_sha,
            tree_state: substrate.tree_state,
        }
    }
}

/// How a task was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    /// The tool executed.
    Run { duration: Duration },
    /// A stored result was replayed instead of executing the tool. `origin` is
    /// the substrate the ORIGINAL execution read, which is what makes a replay
    /// auditable: it may differ from the substrate of the run replaying it.
    Cached {
        cache_age_secs: Option<u64>,
        origin: SubstrateKey,
    },
    /// The same-run gate already produced this signal, so the context stage did
    /// not spawn the tool again. `origin` is the substrate that live execution
    /// read. This is not a cache replay: nothing was read back from disk.
    Reused { origin: SubstrateKey },
    /// The task was applicable but ruled out for this run (disabled gate,
    /// missing tool, unreachable root).
    Skipped { reason: String },
    /// The task does not apply to this repository at all.
    NotApplicable { reason: String },
}

impl TaskState {
    /// Stable wire name of the state, for the `ledger` view in `RUN.json`.
    #[must_use]
    pub fn lifecycle(&self) -> &'static str {
        match self {
            Self::Run { .. } => "run",
            Self::Cached { .. } => "cached",
            Self::Reused { .. } => "reused",
            Self::Skipped { .. } => "skipped",
            Self::NotApplicable { .. } => "not_applicable",
        }
    }
}

/// Which surface asked for the work. Two kinds can share one [`TaskKey`] — that
/// is precisely the duplication the ledger exists to make visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskKind {
    Check,
    ContextArtifact,
}

impl TaskKind {
    /// Stable wire name of the kind, for the `ledger` view in `RUN.json`.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::ContextArtifact => "context_artifact",
        }
    }
}

/// One recorded task.
#[derive(Debug, Clone)]
pub struct TaskEntry {
    pub key: TaskKey,
    pub kind: TaskKind,
    pub state: TaskState,
    /// When the task entered the execution queue.
    pub queued_at: Option<Instant>,
    /// When the task actually started running.
    pub started_at: Option<Instant>,
}

/// The run's ledger.
///
/// Shared across the run's concurrent tasks by reference (`&TaskLedger`), so
/// every field sits behind its own mutex and no lock is ever held across an
/// `await`. Poisoning is recovered from rather than propagated: a panicking
/// task must not turn the whole ledger into a run-ending error.
#[derive(Default)]
pub struct TaskLedger {
    /// Immutable selection intent captured by the run's entry point.
    explicit_bases: bool,
    entries: Mutex<Vec<TaskEntry>>,
    caller_guard: Mutex<Option<Arc<crate::checks::caller_integrity::CallerGuard>>>,
    /// The one target snapshot the run shares. Materialising it stays the
    /// dispatcher's job, but OWNING it is the ledger's: the ledger outlives
    /// every stage, so a snapshot parked here is still on disk when the artifact
    /// stage asks for [`TaskLedger::scan_dir`], instead of having been dropped
    /// with the frame that created it.
    shared_snapshot: Mutex<Option<WorktreeSnapshot>>,
    execution_repo: Mutex<Option<Arc<crate::review_workspace::IndependentReview>>>,
    resolved_substrate: Mutex<Option<SubstrateKey>>,
    /// How much of each test suite this run decided had to execute.
    ///
    /// The ledger owns it for the same reason it owns the shared snapshot: the
    /// decision is made inside the check dispatcher, on a CLONED config that
    /// dies with that frame, and the artifact stage still has to publish what
    /// was decided. Reading it from anywhere else would mean recomputing it,
    /// and a second computation is a second answer.
    test_scope: Mutex<Option<crate::checks::scope::ScopeDecisions>>,
    snapshot_observations: Mutex<Vec<crate::checks::snapshot_integrity::SnapshotObservation>>,
    // One blocking diff at a time per run; waiting never parks an async worker.
    snapshot_observation_gate: Arc<tokio::sync::Mutex<()>>,
    /// What a check's command had printed before its time limit stopped it,
    /// rendered for its log. Kept beside the result rather than in it, so no
    /// parser of check output can ever read it as findings or a verdict.
    partial_outputs: Mutex<std::collections::BTreeMap<String, String>>,
    /// One target scan per run. Keep diagnostics off the public result so
    /// library users can continue constructing it with the original fields.
    heuristics_failure: std::sync::OnceLock<String>,
}

impl TaskLedger {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record_heuristics_failure(&self, cause: String) {
        let _ = self.heuristics_failure.set(cause);
    }

    pub(crate) fn heuristics_failure(&self) -> Option<&str> {
        self.heuristics_failure.get().map(String::as_str)
    }

    /// Record explicit versus automatic base selection before starting the run.
    #[must_use]
    pub fn with_explicit_bases(mut self, explicit_bases: bool) -> Self {
        self.explicit_bases = explicit_bases;
        self
    }

    pub(crate) fn explicit_bases(&self) -> bool {
        self.explicit_bases
    }

    /// Keep the rendered partial output of a check whose command was stopped.
    pub(crate) fn record_partial_output(&self, check: &str, rendered: String) {
        self.partial_outputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(check.to_string(), rendered);
    }

    pub(crate) fn clear_partial_output(&self, check: &str) {
        self.partial_outputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(check);
    }

    /// The rendered partial output kept for `check`, if its command was stopped.
    pub(crate) fn partial_output(&self, check: &str) -> Option<String> {
        self.partial_outputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(check)
            .cloned()
    }

    pub(crate) fn output_scope(
        &self,
        pack_root: Option<std::path::PathBuf>,
    ) -> Option<crate::owned_output::Scope> {
        self.caller_guard
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .map(|guard| crate::owned_output::enter(guard, pack_root))
    }

    /// Launcher logs can already be growing before the first quality check.
    pub(crate) async fn initialize_caller_guard_config(
        &self,
        config: &crate::config::Config,
    ) -> anyhow::Result<()> {
        let missing = self
            .caller_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none();
        if missing {
            let paths = crate::artifacts::caller_launcher_outputs(config)?;
            if !paths.is_empty() {
                let root = config.repo_root.clone();
                let diagnostics = crate::checks::caller_integrity::diagnostic_parent(
                    &root,
                    crate::config::prview_home().join("diagnostics"),
                );
                let guard = tokio::task::spawn_blocking(move || {
                    crate::checks::caller_integrity::CallerGuard::capture_sync_with_launcher(
                        root,
                        diagnostics,
                        &paths,
                    )
                })
                .await??;
                self.caller_guard
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(guard);
            }
        }
        self.initialize_caller_guard(&config.repo_root).await
    }

    pub(crate) fn initialize_caller_guard_config_sync(
        &self,
        config: &crate::config::Config,
    ) -> anyhow::Result<()> {
        let missing = self
            .caller_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none();
        if missing {
            let paths = crate::artifacts::caller_launcher_outputs(config)?;
            if !paths.is_empty() {
                let diagnostics = crate::checks::caller_integrity::diagnostic_parent(
                    &config.repo_root,
                    crate::config::prview_home().join("diagnostics"),
                );
                let guard =
                    crate::checks::caller_integrity::CallerGuard::capture_sync_with_launcher(
                        config.repo_root.clone(),
                        diagnostics,
                        &paths,
                    )?;
                self.caller_guard
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(guard);
            }
        }
        self.initialize_caller_guard_sync(&config.repo_root)
    }

    /// Freeze the caller before cache selection or external check admission.
    /// The caller root remains distinct from any shared target snapshot.
    pub(crate) async fn initialize_caller_guard(
        &self,
        root: &std::path::Path,
    ) -> anyhow::Result<()> {
        let existing = self
            .caller_guard
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let guard = if let Some(guard) = existing {
            guard
        } else {
            // Resolve on the async caller's thread: tests may scope PRVIEW_HOME
            // there, and native observation workers must not rediscover it.
            let diagnostics = crate::checks::caller_integrity::diagnostic_parent(
                root,
                crate::config::prview_home().join("diagnostics"),
            );
            let guard = crate::checks::caller_integrity::CallerGuard::capture(
                root.to_path_buf(),
                diagnostics,
            )
            .await;
            *self
                .caller_guard
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(Arc::clone(&guard));
            guard
        };
        if let Some((caller, _)) = self.execution_roots() {
            guard.protect_output_source(caller);
        }
        guard.verify("before-checks", None).await
    }

    /// Synchronous artifact/context bridge. Existing quality-stage baseline
    /// and first failure survive quick/publication entry points unchanged.
    pub(crate) fn initialize_caller_guard_sync(
        &self,
        root: &std::path::Path,
    ) -> anyhow::Result<()> {
        let mut slot = self
            .caller_guard
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let guard = slot
            .get_or_insert_with(|| {
                crate::checks::caller_integrity::CallerGuard::capture_sync(
                    root.to_path_buf(),
                    crate::checks::caller_integrity::diagnostic_parent(
                        root,
                        crate::config::prview_home().join("diagnostics"),
                    ),
                )
            })
            .clone();
        drop(slot);
        if let Some((caller, _)) = self.execution_roots() {
            guard.protect_output_source(caller);
        }
        guard.verify_sync("before-artifacts", None)
    }

    pub(crate) fn verify_caller_sync(
        &self,
        phase: &'static str,
        check: Option<&str>,
    ) -> anyhow::Result<()> {
        let guard = self
            .caller_guard
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(guard) = guard {
            guard.verify_sync(phase, check)?;
        }
        Ok(())
    }

    pub(crate) async fn verify_caller(
        &self,
        phase: &'static str,
        check: Option<&str>,
    ) -> anyhow::Result<()> {
        let guard = self
            .caller_guard
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(guard) = guard {
            guard.verify(phase, check).await?;
        }
        Ok(())
    }

    pub(crate) fn ensure_caller_valid(&self) -> anyhow::Result<()> {
        if let Some(guard) = self
            .caller_guard
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            guard.ensure_valid()?;
        }
        Ok(())
    }

    /// Record a resolved task.
    pub fn record(&self, entry: TaskEntry) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(entry);
    }

    /// The most recent entry recorded under `key`, or `None`.
    ///
    /// Returns an owned snapshot rather than a reference: handing out a
    /// borrow would mean handing out the lock guard with it, and a caller
    /// holding that across an `await` would deadlock the run.
    #[must_use]
    pub fn lookup(&self, key: &TaskKey) -> Option<TaskEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .rev()
            .find(|entry| &entry.key == key)
            .cloned()
    }

    /// The most recent entry for `tool_name`, matched on substrate but tolerant
    /// of a run that never resolved a substrate of its own.
    ///
    /// Entries recorded before [`TaskLedger::set_substrate`] are adopted onto the
    /// run's substrate the moment it is resolved, so the unknown key survives
    /// only where the run genuinely has no answer: nothing needed a shared
    /// snapshot, so none was materialised and no substrate was resolved. A later
    /// stage reading a tree of its own still resolves a real substrate for it, so
    /// an exact-key lookup would miss precisely the entries that say "this work
    /// was ruled out" — the answer that stage most needs before repeating the
    /// work itself.
    ///
    /// So: an exact match first, then an entry recorded under an unknown
    /// substrate for the same tool. Never the reverse — a task recorded against
    /// a DIFFERENT known substrate stays a miss, because a different tree is
    /// evidence of different work, not of the same work under another name.
    #[must_use]
    pub fn lookup_tool(&self, tool_name: &str, substrate: &SubstrateKey) -> Option<TaskEntry> {
        if let Some(entry) = self.lookup(&TaskKey::new(tool_name, substrate.clone())) {
            return Some(entry);
        }
        if substrate == &SubstrateKey::default() {
            return None;
        }
        self.lookup(&TaskKey::new(tool_name, SubstrateKey::default()))
    }

    /// Every recorded entry, in the order it was recorded.
    #[must_use]
    pub fn entries(&self) -> Vec<TaskEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Install the substrate this run resolved once, for tasks that have no
    /// provenance of their own to report — and adopt the entries recorded
    /// before the run could state it, all onto that one key.
    ///
    /// Correct only where every entry would read the tree the same way. Where
    /// they would not, use [`TaskLedger::set_substrate_keyed`].
    pub fn set_substrate(&self, substrate: SubstrateKey) {
        let one = substrate.clone();
        self.set_substrate_keyed(substrate, &move |_| one.clone());
    }

    /// [`TaskLedger::set_substrate`], with each adopted entry re-keyed onto the
    /// substrate ITS OWN tool would resolve for the same tree.
    ///
    /// `resolved` is still the run-wide claim — the answer for a task with no
    /// tool identity to ask about. `for_tool` is asked per entry, by canonical
    /// tool id, and belongs to the caller because the ledger holds no knowledge
    /// of tools: which dependency links a command can consume is a fact about
    /// that command, and moving the table in here to save an argument would put
    /// the checks stage's tool table inside the data model that records it.
    pub fn set_substrate_keyed(
        &self,
        resolved: SubstrateKey,
        for_tool: &dyn Fn(&str) -> SubstrateKey,
    ) {
        self.adopt_unknown_substrate(for_tool);
        *self
            .resolved_substrate
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(resolved);
    }

    /// Re-key every entry recorded under an unknown substrate onto the substrate
    /// `for_tool` names for it.
    ///
    /// Eligibility skips and cache replays are decided in the checks stage's
    /// FIRST pass, and that order is not incidental: which checks are runnable is
    /// exactly what decides whether a shared snapshot is materialised at all, so
    /// the decisions necessarily predate the substrate. They are not
    /// substrate-less work, though — they are this run's decisions about the tree
    /// this run went on to read, and once that tree is known the ledger says so
    /// instead of leaving a later stage to guess through a fallback.
    ///
    /// PER ENTRY, because one tree does not have one identity. A snapshot carries
    /// prview's own `node_modules` link whoever runs there, so the same directory
    /// is `snapshot` to a cargo gate and `snapshot-borrowed-deps` to an ESLint
    /// one — and the substrate a later stage computes for ESLint is the second of
    /// those. Adopting every entry onto a single run-wide key filed the ESLint
    /// skip under the first, the exact-key lookup then missed, and the
    /// unknown-substrate fallback that was supposed to catch it had just been
    /// spent by this very adoption. The context stage read `Uncovered` and
    /// repeated the gate's work — the regression the dedup exists to prevent.
    ///
    /// Only the KEY moves. [`TaskState::Cached`]'s `origin` names the ORIGINAL
    /// execution and is read back from the provenance stored with the cache
    /// entry; the substrate of the run REPLAYING it is not evidence about it, and
    /// overwriting it would turn "replayed from some other tree" into a claim
    /// about this one.
    fn adopt_unknown_substrate(&self, for_tool: &dyn Fn(&str) -> SubstrateKey) {
        let unknown = SubstrateKey::default();
        for entry in self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter_mut()
            .filter(|entry| entry.key.substrate == unknown)
        {
            entry.key.substrate = for_tool(&entry.key.tool);
        }
    }

    #[must_use]
    pub fn resolved_substrate(&self) -> Option<SubstrateKey> {
        self.resolved_substrate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Record the run's test-scope decision. Written once, by the check
    /// dispatcher, at the moment the reviewed tree becomes known.
    pub fn set_test_scope(&self, decisions: crate::checks::scope::ScopeDecisions) {
        *self.test_scope.lock().unwrap_or_else(|e| e.into_inner()) = Some(decisions);
    }

    /// The run's test-scope decision, or `None` when no check that owns a test
    /// scope was runnable — in which case there was nothing to decide.
    #[must_use]
    pub fn test_scope(&self) -> Option<crate::checks::scope::ScopeDecisions> {
        self.test_scope
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Hand the run's shared target snapshot to the ledger, which keeps it
    /// alive for as long as the ledger lives.
    pub(crate) fn retain_execution_repo(
        &self,
        repo: Option<Arc<crate::review_workspace::IndependentReview>>,
    ) {
        *self
            .execution_repo
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = repo;
    }

    pub(crate) fn execution_roots(&self) -> Option<(PathBuf, PathBuf)> {
        self.execution_repo
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|repo| (repo.caller_root.clone(), repo.repo_root.clone()))
    }

    pub fn set_shared_snapshot(&self, snapshot: Option<WorktreeSnapshot>) {
        *self
            .shared_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = snapshot;
    }

    /// Observe against the snapshot's immutable creation target, outside locks.
    pub(crate) fn current_snapshot_observation(
        &self,
    ) -> Option<crate::checks::snapshot_integrity::SnapshotObservation> {
        self.snapshot_observation_source()
            .map(|(path, root, target)| {
                crate::checks::snapshot_integrity::SnapshotObservation::observe(
                    &path, &root, &target,
                )
            })
    }

    fn snapshot_observation_source(&self) -> Option<(PathBuf, PathBuf, String)> {
        self.shared_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|snapshot| {
                (
                    snapshot.worktree_path.clone(),
                    snapshot.repo_root.clone(),
                    snapshot.original_target_sha.clone(),
                )
            })
    }

    /// Observe outside the ledger locks; retain only non-clean boundaries.
    #[cfg(test)]
    pub(crate) fn observe_snapshot(&self, phase: &'static str, check_name: Option<&str>) {
        if let Some(observation) = self.current_snapshot_observation() {
            self.retain_snapshot_observation(observation, phase, check_name);
        }
    }

    /// Keep libgit2's synchronous tree walk off the async check dispatcher.
    /// Await the observation before starting the check or deciding cache safety.
    pub(crate) async fn observe_snapshot_async(
        &self,
        phase: &'static str,
        check_name: Option<&str>,
    ) {
        self.observe_snapshot_with(
            phase,
            check_name,
            crate::checks::snapshot_integrity::SnapshotObservation::observe,
        )
        .await;
    }

    async fn observe_snapshot_with(
        &self,
        phase: &'static str,
        check_name: Option<&str>,
        observe: impl FnOnce(
            &std::path::Path,
            &std::path::Path,
            &str,
        ) -> crate::checks::snapshot_integrity::SnapshotObservation
        + Send
        + 'static,
    ) {
        let Some((path, root, target)) = self.snapshot_observation_source() else {
            return;
        };
        let permit = Arc::clone(&self.snapshot_observation_gate)
            .lock_owned()
            .await;
        let expected_target = target.clone();
        let observation = tokio::task::spawn_blocking(move || {
            // Retain admission until the native walk ends even if its waiter
            // is cancelled. Native libgit2 calls are not preemptible.
            let _permit = permit;
            observe(&path, &root, &target)
        })
        .await
        .unwrap_or_else(
            |error| crate::checks::snapshot_integrity::SnapshotObservation {
                expected_target_sha: expected_target,
                observed_head_sha: None,
                status: crate::checks::snapshot_integrity::SnapshotIntegrityStatus::Unknown,
                changed_paths: None,
                error: Some(format!("snapshot observation worker failed: {error}")),
                phase,
                check_name: None,
            },
        );
        self.retain_snapshot_observation(observation, phase, check_name);
    }

    fn retain_snapshot_observation(
        &self,
        mut observation: crate::checks::snapshot_integrity::SnapshotObservation,
        phase: &'static str,
        check_name: Option<&str>,
    ) {
        observation.phase = phase;
        observation.check_name = check_name.map(str::to_owned);
        if observation.requires_review() {
            self.snapshot_observations
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(observation);
        }
    }

    pub(crate) fn snapshot_integrity_epoch(&self) -> usize {
        self.snapshot_observations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub(crate) fn snapshot_observations(
        &self,
    ) -> Vec<crate::checks::snapshot_integrity::SnapshotObservation> {
        self.snapshot_observations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Explicitly clean the shared snapshot while the run scope and its
    /// cancellation registry are still alive. Drop remains a best-effort
    /// backstop for early-return paths, not the normal lifecycle.
    pub fn cleanup_shared_snapshot(&self) -> anyhow::Result<()> {
        let snapshot = self
            .shared_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut snapshot) = snapshot {
            snapshot.cleanup()?;
        }
        Ok(())
    }

    /// The directory the shared snapshot was materialised into, if there is one.
    #[must_use]
    pub fn scan_dir(&self) -> Option<PathBuf> {
        self.shared_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|snapshot| snapshot.worktree_path.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;
    use std::collections::{HashMap, HashSet};
    use std::hash::{Hash, Hasher};

    fn substrate(sha: &str) -> SubstrateKey {
        SubstrateKey {
            target_sha: Some(sha.to_string()),
            tree_state: Some(TreeState::Snapshot),
        }
    }

    fn hash_of(key: &TaskKey) -> u64 {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        hasher.finish()
    }

    fn entry(key: TaskKey, state: TaskState) -> TaskEntry {
        TaskEntry {
            key,
            kind: TaskKind::Check,
            state,
            queued_at: None,
            started_at: None,
        }
    }

    /// The point of the ledger: a check and a context artifact naming the same
    /// tool differently must land on ONE key, without a second alias table.
    #[test]
    fn the_same_tool_on_the_same_substrate_is_one_key() {
        let a = TaskKey::new("TypeScript", substrate("abc"));
        let b = TaskKey::new("typescript", substrate("abc"));
        let c = TaskKey::new("tsc", substrate("abc"));

        assert_eq!(a, b, "display-name casing must not partition a tool");
        assert_eq!(a, c, "the alias and its id must be the same task");
        assert_eq!(hash_of(&a), hash_of(&c), "equal keys must hash equally");

        let mut map: HashMap<TaskKey, &str> = HashMap::new();
        map.insert(a, "first");
        map.insert(c, "second");
        assert_eq!(map.len(), 1, "one tool, one substrate, one map slot");
    }

    #[test]
    fn a_different_substrate_is_a_different_key() {
        let base = TaskKey::new("Clippy", substrate("abc"));
        let other_sha = TaskKey::new("Clippy", substrate("def"));
        let other_tree = TaskKey::new(
            "Clippy",
            SubstrateKey {
                target_sha: Some("abc".to_string()),
                tree_state: Some(TreeState::LocalDirty),
            },
        );
        let unknown = TaskKey::new("Clippy", SubstrateKey::default());

        assert_ne!(base, other_sha, "a different commit is different work");
        assert_ne!(
            base, other_tree,
            "the same commit read from a dirty local tree is different work"
        );
        assert_ne!(base, unknown, "an unresolved substrate is not a match");

        let keys: HashSet<TaskKey> = [base, other_sha, other_tree, unknown].into_iter().collect();
        assert_eq!(keys.len(), 4);
    }

    #[test]
    fn a_different_tool_on_one_substrate_is_a_different_key() {
        assert_ne!(
            TaskKey::new("Clippy", substrate("abc")),
            TaskKey::new("Rustfmt", substrate("abc")),
        );
    }

    #[test]
    fn recorded_tasks_are_looked_up_by_key() {
        let ledger = TaskLedger::new();
        let key = TaskKey::new("Cargo check", substrate("abc"));

        assert!(
            ledger.lookup(&key).is_none(),
            "an empty ledger knows nothing"
        );

        ledger.record(entry(
            key.clone(),
            TaskState::Run {
                duration: Duration::from_secs(3),
            },
        ));

        let found = ledger.lookup(&key).expect("recorded task must be found");
        assert_eq!(
            found.state,
            TaskState::Run {
                duration: Duration::from_secs(3)
            }
        );
        assert_eq!(found.kind, TaskKind::Check);
        assert!(
            ledger
                .lookup(&TaskKey::new("Cargo check", substrate("def")))
                .is_none(),
            "the same tool on another commit is not this task"
        );
        assert_eq!(ledger.entries().len(), 1);
    }

    /// A tool lookup must find the entries the checks stage could not key
    /// properly: an eligibility skip is recorded before the run resolves its
    /// substrate, so it lands under an unknown one. A consumer asking "was this
    /// tool ruled out?" on the resolved substrate must still get the answer.
    #[test]
    fn a_tool_lookup_falls_back_to_an_unknown_substrate_entry() {
        let ledger = TaskLedger::new();
        ledger.record(entry(
            TaskKey::new("ESLint", SubstrateKey::default()),
            TaskState::Skipped {
                reason: "fast remote-only preset".to_string(),
            },
        ));

        let found = ledger
            .lookup_tool("eslint", &substrate("abc"))
            .expect("an unknown-substrate skip still answers for this tool");
        assert_eq!(
            found.state,
            TaskState::Skipped {
                reason: "fast remote-only preset".to_string()
            }
        );
        assert!(
            ledger.lookup_tool("Stylelint", &substrate("abc")).is_none(),
            "the fallback must not answer for a tool nobody recorded"
        );
    }

    /// The fallback is one-directional. A task recorded against a KNOWN, and
    /// different, substrate is evidence of different work — answering with it
    /// would let a stage skip work on the tree it actually has to read.
    #[test]
    fn a_tool_lookup_never_crosses_two_known_substrates() {
        let ledger = TaskLedger::new();
        ledger.record(entry(
            TaskKey::new("TypeScript", substrate("abc")),
            TaskState::Run {
                duration: Duration::from_secs(8),
            },
        ));

        assert!(
            ledger.lookup_tool("tsc", &substrate("def")).is_none(),
            "another commit's compile is not this commit's"
        );
        assert!(
            ledger
                .lookup_tool("tsc", &SubstrateKey::default())
                .is_none(),
            "an unknown substrate must not claim a run recorded on a known one"
        );
        assert!(ledger.lookup_tool("tsc", &substrate("abc")).is_some());
    }

    #[test]
    fn every_state_survives_a_round_trip() {
        let ledger = TaskLedger::new();
        let states = [
            TaskState::Run {
                duration: Duration::from_millis(120),
            },
            TaskState::Cached {
                cache_age_secs: Some(42),
                origin: substrate("abc"),
            },
            TaskState::Reused {
                origin: substrate("abc"),
            },
            TaskState::Skipped {
                reason: "lint disabled".to_string(),
            },
            TaskState::NotApplicable {
                reason: "profile rust".to_string(),
            },
        ];

        for (i, state) in states.iter().enumerate() {
            let key = TaskKey::new(&format!("tool {i}"), substrate("abc"));
            ledger.record(entry(key.clone(), state.clone()));
            assert_eq!(&ledger.lookup(&key).expect("recorded").state, state);
        }
        assert_eq!(ledger.entries().len(), states.len());
    }

    /// A re-record under the same key answers with the LATEST outcome — the
    /// ledger reports what a task resolved to now, not what it once was.
    #[test]
    fn the_latest_record_wins_a_lookup() {
        let ledger = TaskLedger::new();
        let key = TaskKey::new("Ruff", substrate("abc"));

        ledger.record(entry(
            key.clone(),
            TaskState::Skipped {
                reason: "tool missing".to_string(),
            },
        ));
        ledger.record(entry(
            key.clone(),
            TaskState::Run {
                duration: Duration::from_secs(1),
            },
        ));

        assert_eq!(
            ledger.lookup(&key).expect("recorded").state,
            TaskState::Run {
                duration: Duration::from_secs(1)
            }
        );
        assert_eq!(
            ledger.entries().len(),
            2,
            "history is kept, not overwritten"
        );
    }

    #[test]
    fn a_scan_substrate_converts_without_loss() {
        let resolved = ScanSubstrate {
            target_sha: Some("abc".to_string()),
            tree_state: Some(TreeState::SnapshotBorrowedDeps),
        };
        assert_eq!(
            SubstrateKey::from(resolved),
            SubstrateKey {
                target_sha: Some("abc".to_string()),
                tree_state: Some(TreeState::SnapshotBorrowedDeps),
            }
        );
        assert_eq!(
            SubstrateKey::from(ScanSubstrate::default()),
            SubstrateKey::default(),
            "an unresolved substrate stays unknown rather than becoming a guess"
        );
    }

    /// The fix for "a skip is recorded before the run knows which tree it is
    /// reading": once the substrate is resolved, the entries decided under an
    /// unknown one say which tree they were decided about, instead of relying on
    /// a consumer to fall back.
    #[test]
    fn resolving_a_substrate_adopts_the_entries_recorded_without_one() {
        let ledger = TaskLedger::new();
        ledger.record(entry(
            TaskKey::new("ESLint", SubstrateKey::default()),
            TaskState::Skipped {
                reason: "fast remote-only preset".to_string(),
            },
        ));

        ledger.set_substrate(substrate("abc"));

        assert_eq!(
            ledger.entries()[0].key,
            TaskKey::new("ESLint", substrate("abc")),
            "the skip belongs to the tree this run went on to read",
        );
        assert!(
            ledger
                .lookup(&TaskKey::new("ESLint", substrate("abc")))
                .is_some(),
            "an EXACT lookup now answers, without the unknown-substrate fallback",
        );
    }

    /// Adoption moves the key and nothing else: a replay's `origin` is evidence
    /// about the execution that populated the cache, which this run did not do.
    #[test]
    fn adoption_never_rewrites_a_replays_origin() {
        let ledger = TaskLedger::new();
        ledger.record(entry(
            TaskKey::new("TypeScript", SubstrateKey::default()),
            TaskState::Cached {
                cache_age_secs: Some(90),
                origin: substrate("older"),
            },
        ));
        ledger.record(entry(
            TaskKey::new("Clippy", SubstrateKey::default()),
            TaskState::Cached {
                cache_age_secs: None,
                origin: SubstrateKey::default(),
            },
        ));

        ledger.set_substrate(substrate("abc"));

        let entries = ledger.entries();
        assert_eq!(entries[0].key.substrate, substrate("abc"));
        assert_eq!(
            entries[0].state,
            TaskState::Cached {
                cache_age_secs: Some(90),
                origin: substrate("older"),
            },
            "the substrate of the ORIGINAL execution survives the run replaying it",
        );
        assert_eq!(
            entries[1].state,
            TaskState::Cached {
                cache_age_secs: None,
                origin: SubstrateKey::default(),
            },
            "an entry whose origin was never recorded stays honestly unknown",
        );
    }

    /// One tree, two identities. Adoption asks per entry, by tool id, because
    /// the substrate a later stage will compute for a tool is that tool's own
    /// reading — and a key adopted onto anything else is a key nothing will ever
    /// look up, with the unknown-substrate fallback already spent.
    #[test]
    fn adoption_asks_per_entry_which_tree_that_tool_reads() {
        let borrowed = SubstrateKey {
            target_sha: Some("abc".to_string()),
            tree_state: Some(TreeState::SnapshotBorrowedDeps),
        };
        let ledger = TaskLedger::new();
        for tool in ["ESLint", "Clippy"] {
            ledger.record(entry(
                TaskKey::new(tool, SubstrateKey::default()),
                TaskState::Skipped {
                    reason: "fast remote-only preset".to_string(),
                },
            ));
        }

        let borrowed_for_eslint = borrowed.clone();
        ledger.set_substrate_keyed(substrate("abc"), &move |tool| {
            if tool == "eslint" {
                borrowed_for_eslint.clone()
            } else {
                substrate("abc")
            }
        });

        assert_eq!(
            ledger.entries()[0].key.substrate,
            borrowed,
            "ESLint resolves its toolchain through the linked tree, so that is its key",
        );
        assert_eq!(
            ledger.entries()[1].key.substrate,
            substrate("abc"),
            "Clippy reads nothing through the link, so the same tree is an exact scan to it",
        );
        assert_eq!(
            ledger.resolved_substrate(),
            Some(substrate("abc")),
            "the run-wide claim names no command and is unaffected",
        );
    }

    /// A substrate resolved later must not relabel work recorded against a tree
    /// that was already known — only the genuinely unknown keys move.
    #[test]
    fn adoption_leaves_a_known_substrate_alone() {
        let ledger = TaskLedger::new();
        ledger.record(entry(
            TaskKey::new("Clippy", substrate("other")),
            TaskState::Run {
                duration: Duration::from_secs(2),
            },
        ));

        ledger.set_substrate(substrate("abc"));

        assert_eq!(ledger.entries()[0].key.substrate, substrate("other"));
    }

    #[test]
    fn kind_and_lifecycle_have_stable_wire_names() {
        assert_eq!(TaskKind::Check.as_str(), "check");
        assert_eq!(TaskKind::ContextArtifact.as_str(), "context_artifact");
        assert_eq!(
            TaskState::Run {
                duration: Duration::from_secs(1)
            }
            .lifecycle(),
            "run"
        );
        assert_eq!(
            TaskState::Cached {
                cache_age_secs: None,
                origin: SubstrateKey::default()
            }
            .lifecycle(),
            "cached"
        );
        assert_eq!(
            TaskState::Reused {
                origin: SubstrateKey::default()
            }
            .lifecycle(),
            "reused"
        );
        assert_eq!(
            TaskState::Skipped {
                reason: String::new()
            }
            .lifecycle(),
            "skipped"
        );
        assert_eq!(
            TaskState::NotApplicable {
                reason: String::new()
            }
            .lifecycle(),
            "not_applicable"
        );
    }

    #[test]
    fn substrate_and_snapshot_start_unset() {
        let ledger = TaskLedger::new();
        assert!(ledger.resolved_substrate().is_none());
        assert!(
            ledger.scan_dir().is_none(),
            "no shared snapshot means no scan dir to borrow"
        );

        ledger.set_substrate(substrate("abc"));
        assert_eq!(ledger.resolved_substrate(), Some(substrate("abc")));

        ledger.set_shared_snapshot(None);
        assert!(ledger.scan_dir().is_none());
    }

    fn ledger_with_snapshot() -> (tempfile::TempDir, TaskLedger) {
        let root = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(root.path()).unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let signature = git2::Signature::now("fixture", "fixture@example.invalid").unwrap();
        let target = repo
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                "fixture",
                &repo.find_tree(tree_id).unwrap(),
                &[],
            )
            .unwrap();
        let snapshot =
            crate::git::create_worktree_snapshot(root.path(), &target.to_string()).unwrap();
        let ledger = TaskLedger::new();
        ledger.set_shared_snapshot(Some(snapshot));
        (root, ledger)
    }

    /// Once the command has returned, its captured bytes must survive even
    /// if the dispatcher runs out of settling time at the next observation.
    #[tokio::test]
    async fn partial_log_precedes_the_post_check_snapshot_observation() {
        use crate::checks::{
            Check, CheckEligibility, CheckResult, CommandTimedOut, execute_live_check,
        };
        struct Interrupted {
            gate: Arc<tokio::sync::Mutex<()>>,
            sender: tokio::sync::mpsc::UnboundedSender<tokio::sync::OwnedMutexGuard<()>>,
        }
        #[async_trait::async_trait]
        impl Check for Interrupted {
            fn name(&self) -> &str {
                "Blocked observation"
            }
            fn check_eligibility(&self, _: &crate::Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _: &crate::Config) -> anyhow::Result<CheckResult> {
                self.sender
                    .send(self.gate.clone().lock_owned().await)
                    .unwrap();
                Err(CommandTimedOut {
                    program: "sample".into(),
                    command: "sample test".into(),
                    timeout_secs: 1,
                    captured: crate::proc::CapturedBeforeStop {
                        stdout: b"marker from the stopped command".to_vec(),
                        stderr: vec![],
                    },
                }
                .into())
            }
        }
        let (_repo, ledger) = ledger_with_snapshot();
        let temp = tempfile::tempdir().unwrap();
        let cache = crate::cache::Cache::with_dir(temp.path().to_owned(), false);
        let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let config = crate::config::test_config();
        let check = Interrupted {
            gate: ledger.snapshot_observation_gate.clone(),
            sender,
        };
        let held = {
            let run = execute_live_check(Box::new(check), &config, &cache, Some(&ledger));
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => panic!("observation was not blocked: {result:?}"),
                held = tokio::time::timeout(Duration::from_secs(5), rx.recv()) => held.unwrap().unwrap(),
            }
        };
        let log = ledger.partial_output("Blocked observation");
        drop(held);
        ledger.cleanup_shared_snapshot().unwrap();
        assert!(
            log.as_deref()
                .is_some_and(|text| text.contains("marker from the stopped command"))
        );
    }

    async fn assert_snapshot_observation_does_not_block_dispatcher() {
        let (_root, ledger) = ledger_with_snapshot();
        let dispatcher_thread = std::thread::current().id();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let observe = ledger.observe_snapshot_with(
            "before-check",
            Some("fixture"),
            move |path, root, target| {
                started_tx.send(std::thread::current().id()).unwrap();
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("the async sibling must run while observation is blocked");
                crate::checks::snapshot_integrity::SnapshotObservation::observe(path, root, target)
            },
        );
        let sibling = async {
            let observer_thread = started_rx.await.unwrap();
            // Release even when the following assertion catches a regression.
            release_tx.send(()).unwrap();
            assert_ne!(dispatcher_thread, observer_thread);
        };
        tokio::join!(observe, sibling);
        assert_eq!(ledger.snapshot_integrity_epoch(), 0);
        ledger.cleanup_shared_snapshot().unwrap();
    }

    #[tokio::test]
    async fn snapshot_observation_keeps_current_thread_dispatcher_responsive() {
        assert_snapshot_observation_does_not_block_dispatcher().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn snapshot_observation_keeps_single_worker_dispatcher_responsive() {
        assert_snapshot_observation_does_not_block_dispatcher().await;
    }

    #[tokio::test]
    async fn snapshot_observation_worker_failure_retains_unknown_evidence() {
        let (_root, ledger) = ledger_with_snapshot();
        ledger
            .observe_snapshot_with("after-check", Some("fixture"), |_, _, _| {
                panic!("controlled observer failure")
            })
            .await;
        assert_eq!(ledger.snapshot_integrity_epoch(), 1);
        let observations = ledger.snapshot_observations();
        let observation = &observations[0];
        assert_eq!(
            observation.status,
            crate::checks::snapshot_integrity::SnapshotIntegrityStatus::Unknown
        );
        assert_eq!(observation.phase, "after-check");
        assert_eq!(observation.check_name.as_deref(), Some("fixture"));
        assert!(
            observation
                .error
                .as_deref()
                .unwrap()
                .contains("worker failed")
        );
        ledger.cleanup_shared_snapshot().unwrap();
    }
}
