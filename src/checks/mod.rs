//! Quality checks system
//!
//! Trait-based check system for running various quality tools.

use crate::cache::Cache;
use crate::config::{Config, ProfileKind};
use crate::governor::{Cancelled, ResourceGovernor, Weight};
use crate::ledger::{SubstrateKey, TaskEntry, TaskKey, TaskKind, TaskLedger, TaskState};
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Semaphore;

/// Default timeout for check commands that do not compile the project —
/// linters and scanners (5 minutes).
pub const CHECK_TIMEOUT_SECS: u64 = 300;

/// Default timeout for the Cargo checks that compile the project (`cargo
/// check`, Clippy): 15 minutes, like a test command.
///
/// Measured: a large workspace under the default `safe` budget (one Cargo
/// job) needed 212 s for a cold `cargo check` on one run and was stopped at
/// 300 s on another, against 39 s warm — the first review of a big repository
/// failed on the cache, not the code. The run deadline is the safety net; the
/// compile is serialized on the shared `target/` lock and warms it for the
/// checks after it, so a longer cap moves that cost rather than adding to it.
pub const COMPILE_TIMEOUT_SECS: u64 = 900;

/// Timeout for test commands (15 minutes - ML projects with model loading need this)
pub const TEST_TIMEOUT_SECS: u64 = 900;

tokio::task_local! {
    /// The run's per-command caps, for the commands its checks spawn.
    ///
    /// Task-local for the same reason as the governor's child scope: the caps
    /// are known where the run starts and needed at the call sites five frames
    /// below `Check::run(&self, config)`, and `Config` is an exhaustive public
    /// struct that does not grow fields. The checks stage polls every check in
    /// one task, so the scope reaches all of them.
    static COMMAND_CAPS: crate::config::CommandCaps;

    /// Keep a stopped command's streams even when a check shortens its error
    /// message or captures provenance before a private scan tree disappears.
    /// Each check or preparation future gets its own slot. Diagnostics stay
    /// outside the result and the persistent check cache.
    static CHECK_PARTIAL_LOG: std::cell::Cell<Option<String>>;
}

async fn capture_partial_log<F: std::future::Future>(future: F) -> (F::Output, Option<String>) {
    CHECK_PARTIAL_LOG
        .scope(std::cell::Cell::new(None), async {
            let result = future.await;
            (result, CHECK_PARTIAL_LOG.with(std::cell::Cell::take))
        })
        .await
}

fn save_partial_log(partial: String) {
    let _ = CHECK_PARTIAL_LOG.try_with(|slot| slot.set(Some(partial)));
}

/// Run `future` with `caps` governing the per-command caps of the check and
/// test commands it spawns. Outside such a scope the default caps apply.
pub async fn with_command_caps<F: std::future::Future>(
    caps: crate::config::CommandCaps,
    future: F,
) -> F::Output {
    COMMAND_CAPS.scope(caps, future).await
}

/// The caps in force for the current task.
fn command_caps() -> crate::config::CommandCaps {
    COMMAND_CAPS.try_with(|caps| *caps).unwrap_or_default()
}

/// The cap, in seconds, for a check or test command whose default cap is
/// `default_secs` — the default unless the operator bought a longer budget.
pub(crate) fn command_cap_secs(default_secs: u64) -> u64 {
    command_caps().cap_secs(default_secs)
}

/// Stable reason shared by check, context and policy projections.
pub const PROJECT_EXECUTION_NOT_AUTHORIZED: &str =
    "project execution not authorized; use --allow-project-execution (NOT_RUN)";

/// Direct check callers obey the same consent boundary as the dispatchers.
pub(crate) fn project_execution_denied(config: &Config, name: &str) -> Option<CheckResult> {
    (!config.allow_project_execution).then(|| CheckResult {
        name: name.to_owned(),
        status: CheckStatus::Skipped,
        duration: Duration::ZERO,
        output: PROJECT_EXECUTION_NOT_AUTHORIZED.to_owned(),
        cached: false,
        provenance: None,
    })
}

fn authorized_eligibility(check: &dyn Check, config: &Config) -> CheckEligibility {
    if !config.allow_project_execution {
        CheckEligibility::Skip(PROJECT_EXECUTION_NOT_AUTHORIZED.to_owned())
    } else {
        check.check_eligibility(config)
    }
}

#[cfg(test)]
pub(crate) mod caller_guard_tests;
pub(crate) mod caller_integrity;
mod cargo;
mod managed_scratch;
mod pytest_home;
mod python;
pub mod scope;
pub(crate) mod security_scope;
mod semgrep;
pub(crate) mod snapshot_integrity;
mod typescript;

pub use cargo::{
    CargoAuditCheck, CargoCheck, CargoGeigerCheck, CargoTestCheck, ClippyCheck, RustfmtCheck,
};
pub(crate) use cargo::{cargo_operator_home, planned_cargo_cwd, reviewed_cargo_root_relocated};
pub(crate) use cargo::{count_cargo_audit_warning_items, validated_cargo_audit_vulnerability_list};
pub use python::{MypyCheck, PytestCheck, RuffCheck};
pub use semgrep::SemgrepCheck;
pub(crate) use semgrep::output_reports_scan_errors as semgrep_output_reports_scan_errors;
pub(crate) use semgrep::scan_error_paths as semgrep_scan_error_paths;
pub(crate) use typescript::is_builtin_generated_output_path;
pub use typescript::{ESLintCheck, StylelintCheck, TypeScriptCheck, VitestCheck};

/// Which tree a check's command actually read.
///
/// Provenance without this is not auditable: `cwd` alone cannot tell a reviewer
/// whether the bytes a gate scanned were the reviewed commit or whatever the
/// operator happened to have uncommitted on disk.
// `Hash` is derived so `TreeState` can be half of a task-ledger substrate key
// (`crate::ledger::SubstrateKey`) — one enum for "which tree", not two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TreeState {
    /// A tree materialised from THIS repository's objects at the reviewed
    /// target commit, unmodified — the scanned bytes are exactly `target_sha`.
    /// Either the ephemeral `git worktree` the language checks share, or the
    /// `git archive` extraction the Loctree heuristics scan; both carry the
    /// commit's tree and nothing from the working directory.
    Snapshot,
    /// Same worktree, but it carries changes the run itself produced (a
    /// generated `Cargo.lock`, a tool writing into the checkout) — the scanned
    /// bytes are NOT exactly `target_sha`.
    SnapshotDirty,
    /// The reviewed commit's tree, unmodified, but with its DEPENDENCIES
    /// borrowed: prview links the operator's `node_modules`/`.venv` into the
    /// snapshot ([`SNAPSHOT_SCAFFOLDING`]) instead of installing what the
    /// target's lockfile pins. The reviewed SOURCE is exactly `target_sha`; the
    /// compiler, plugins, type definitions and runtime the tools loaded came
    /// from the local checkout. A dependency-changing PR is precisely where the
    /// two differ, so this must not be reported as an exact snapshot scan.
    SnapshotBorrowedDeps,
    /// The reviewed commit's tree, unmodified and materialised from exactly
    /// `target_sha` — but the executable closure of the tool this check ran
    /// could not be proved in either direction. The SOURCE is the reviewed
    /// commit; which dependency bytes the tool actually executed is unknown.
    ///
    /// This is the honest third answer, and it exists so
    /// [`Self::SnapshotBorrowedDeps`] can stay a CLAIM WITH EVIDENCE rather
    /// than a bag for everything the static proof cannot read. Every real
    /// `npm`/`pnpm`/`yarn` shim lands here: prview does not recognise their
    /// grammar, and not recognising a wrapper is not the same as observing it
    /// load the operator's dependencies. A reviewer must read this as "not
    /// certified exact" — never as an exact snapshot scan.
    SnapshotUnprovenDeps,
    /// The repo's own working tree with no uncommitted changes — the scanned
    /// bytes are exactly `target_sha`.
    LocalClean,
    /// The repo's own working tree carrying uncommitted changes — the scanned
    /// bytes are NOT exactly `target_sha`.
    LocalDirty,
    /// A directory that is neither this repository's working tree nor one of its
    /// worktrees (e.g. a `cargo_root` configured outside the repo). Whatever
    /// `target_sha` names, it belongs to a DIFFERENT checkout: the scanned bytes
    /// say nothing about the reviewed commit.
    Foreign,
}

impl TreeState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::SnapshotDirty => "snapshot-dirty",
            Self::SnapshotBorrowedDeps => "snapshot-borrowed-deps",
            Self::SnapshotUnprovenDeps => "snapshot-unproven-deps",
            Self::LocalClean => "local-clean",
            Self::LocalDirty => "local-dirty",
            Self::Foreign => "foreign",
        }
    }
}

/// The substrate a check ran against: the commit whose tree was scanned, and
/// whether that tree was a snapshot or the live local working tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanSubstrate {
    pub target_sha: Option<String>,
    pub tree_state: Option<TreeState>,
}

/// Resolve the substrate `cwd` sits on — the single source of truth every check
/// records through its provenance.
///
/// `target_sha` is the commit checked out in `cwd` (the snapshot's detached
/// commit, or the repo's `HEAD` for an in-place scan). `tree_state` classifies
/// `cwd` against `repo_root` along two axes — WHICH tree it is, and whether that
/// tree still matches its commit:
///
/// Identity is settled BEFORE position, because position cannot answer it:
///
/// - not this repository at all: `foreign` — a different checkout whose bytes
///   say nothing about the reviewed commit. Being lexically inside `repo_root`
///   proves nothing, since a vendored checkout, a submodule or an in-repo
///   symlink to another clone all live there and `discover` resolves to THEM;
///   their `HEAD` belongs to another project, so calling that the reviewed
///   repository's local tree misreports both fields at once;
/// - this repository, inside `repo_root`: the live working tree, `local-clean` /
///   `local-dirty`;
/// - this repository, outside it — a linked worktree: a target snapshot,
///   `snapshot` / `snapshot-dirty`. A snapshot is not immutable: a check can
///   write into it (a generated `Cargo.lock`), after which its bytes are no
///   longer exactly `target_sha`.
///
/// Dirtiness is `git status --porcelain` (untracked files count, ignored ones do
/// not). In a snapshot the dependency symlinks prview itself creates
/// ([`SNAPSHOT_SCAFFOLDING`]) are excluded: they are the tool's own scaffolding,
/// not a modification of the reviewed tree. They are not free of consequence
/// either — a snapshot is `snapshot-borrowed-deps` when THIS command's closure
/// is proved to cross one, named by its resolved path in `consumable` (see
/// [`consumable_scaffolding`]), and `snapshot-unproven-deps` when that closure
/// could be proved neither target-only nor borrowed.
///
/// Best effort: a `cwd` that is not in a git repository yields `None` for both
/// fields rather than a guess, and a status that cannot be read yields a `None`
/// `tree_state` — an unknown substrate stays visibly unknown instead of being
/// certified clean.
pub fn resolve_scan_substrate(cwd: &Path, repo_root: &Path, consumable: &[&str]) -> ScanSubstrate {
    let Ok(repo) = git2::Repository::discover(cwd) else {
        return ScanSubstrate::default();
    };

    let target_sha = repo
        .head()
        .and_then(|head| head.peel_to_commit())
        .map(|commit| commit.id().to_string())
        .ok();

    let is_external =
        crate::paths::normalize_to_repo_relative(&cwd.display().to_string(), repo_root).is_external;

    let tree_state = if !belongs_to_repo(&repo, repo_root) {
        Some(TreeState::Foreign)
    } else if !is_external {
        working_tree_is_dirty(&repo, &[]).map(|dirty| {
            if dirty {
                TreeState::LocalDirty
            } else {
                TreeState::LocalClean
            }
        })
    } else if crate::git::WorktreeSnapshot::ensure_checkout_complete(repo.workdir().unwrap_or(cwd))
        .is_err()
    {
        None
    } else {
        working_tree_is_dirty(&repo, SNAPSHOT_SCAFFOLDING).map(|dirty| match dirty {
            true => TreeState::SnapshotDirty,
            false => match dependency_closure_proof(&repo, consumable) {
                crate::git::ClosureProof::Borrowed => TreeState::SnapshotBorrowedDeps,
                crate::git::ClosureProof::Unproven => TreeState::SnapshotUnprovenDeps,
                crate::git::ClosureProof::TargetOnly => TreeState::Snapshot,
            },
        })
    };

    ScanSubstrate {
        target_sha,
        tree_state,
    }
}

/// Paths prview itself materialises inside a target snapshot (see
/// `create_worktree_snapshot`): symlinks to the operator's dependency caches, so
/// a review does not reinstall them. They are never part of the reviewed commit
/// and must not make the snapshot look modified.
const SNAPSHOT_SCAFFOLDING: &[&str] = &["node_modules", ".venv"];

/// Which resolved paths a given check could actually READ.
///
/// Presence of a link is not consumption of it, and the two must not be
/// confused: a mixed repository has `node_modules` linked into every snapshot,
/// but a cargo or semgrep run resolves nothing through it. Labelling those runs
/// `snapshot-borrowed-deps` states a mixed substrate that never existed — the
/// same class of false claim, pointing the other way, as certifying an exact
/// scan.
///
/// JS checks name the concrete executable they run under `node_modules/.bin`.
/// This distinction is load-bearing: a target may own `.bin` as a directory or
/// symlink while prview borrows one missing tool inside it. Provenance follows
/// the resolved tool path and counts a borrow only when that path crosses a link
/// recorded by the snapshot builder.
///
/// The Python checks return NOTHING, deliberately. The snapshot still links
/// `.venv` — `create_worktree_snapshot` does not know who will run there — but
/// `plan_python_run` points `UV_PROJECT_ENVIRONMENT` at a prview-owned
/// per-commit directory, so an off-HEAD Python command installs and reads the
/// reviewed dependency set, never the link. Without uv the commands come off
/// `PATH` and use the ambient interpreter, which is not the link either. Should
/// that redirect ever be removed, `.venv` belongs back in this list.
///
/// The context stage resolves its own substrate through this same table, so a
/// `tsc` trace and the TypeScript gate describe one tree identically instead of
/// differing on `tree_state` alone — a difference that would silently partition
/// the two into separate ledger tasks and defeat the dedup.
///
/// The lookup goes through [`crate::check_id::check_id_from_name`], so a display
/// name (`"TypeScript"`) and the id a ledger entry carries (`"tsc"`) get the same
/// answer. That is a requirement, not a convenience: the ledger keys tasks by id,
/// so re-keying an entry has nothing but the id to ask with, and a table that
/// only knew display names would answer "consumes nothing" for every one of them.
pub(crate) fn consumable_scaffolding(check: &str) -> &'static [&'static str] {
    match crate::check_id::check_id_from_name(check).as_str() {
        "tsc" => &["node_modules/.bin/tsc"],
        "eslint" => &["node_modules/.bin/eslint"],
        "tests" => &["node_modules/.bin/vitest"],
        "stylelint" => &["node_modules/.bin/stylelint"],
        "tauri_info" => &["node_modules/.bin/tauri"],
        "esbuild_meta" => &["node_modules/.bin/esbuild"],
        // The SBOM command traverses the dependency tree rather than resolving
        // one executable from it, so its consumable path is intentionally broad.
        "npm_sbom" => &["node_modules"],
        _ => &[],
    }
}

/// What this command's resolved paths prove about the bytes it consumes.
///
/// The sidecar is explicit creator provenance, not a symlink-shape heuristic.
/// A target-owned `.bin -> bin-owned` therefore stays `snapshot`, while a
/// missing `.bin/eslint` linked by prview is `snapshot-borrowed-deps` and a
/// shim whose grammar nobody here can read is `snapshot-unproven-deps`.
///
/// Across several consumable paths the states do not average: one proved borrow
/// settles the command, because a later path being fine cannot un-borrow bytes
/// that were already shown to come from outside. Absent any proved borrow, one
/// unproved path is enough to withhold the exact-snapshot claim for all of them.
///
/// Checked at the WORKTREE ROOT, not at the check's `cwd` — a cargo member runs
/// in a subdirectory while the scaffolding sits at the top of the snapshot.
fn dependency_closure_proof(
    repo: &git2::Repository,
    consumable: &[&str],
) -> crate::git::ClosureProof {
    use crate::git::ClosureProof;

    let Some(root) = repo.workdir() else {
        return ClosureProof::TargetOnly;
    };
    let mut proof = ClosureProof::TargetOnly;
    for path in consumable {
        match crate::git::path_uses_prview_borrow(root, Path::new(path)) {
            ClosureProof::Borrowed => return ClosureProof::Borrowed,
            ClosureProof::Unproven => proof = ClosureProof::Unproven,
            ClosureProof::TargetOnly => {}
        }
    }
    proof
}

/// True when `repo` is the repository rooted at `repo_root` — its own working
/// tree or one of its linked worktrees, which share a common git directory.
///
/// A directory merely being outside `repo_root` proves nothing: an external
/// `cargo_root` discovers a DIFFERENT repository, and labelling that a snapshot
/// of the reviewed commit is exactly the false-provenance this record exists to
/// prevent.
fn belongs_to_repo(repo: &git2::Repository, repo_root: &Path) -> bool {
    let Ok(main) = git2::Repository::discover(repo_root) else {
        return false;
    };
    canonical(repo.commondir()) == canonical(main.commondir())
}

fn canonical(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `git status --porcelain` is non-empty, ignoring `exempt` top-level paths
/// (untracked files count, ignored ones do not).
///
/// `None` when the status cannot be read — an index lock, a permissions error or
/// a malformed repository. That is an UNKNOWN tree state, not a clean one:
/// reporting "clean" there would let provenance certify that the scanned bytes
/// match the commit precisely when nothing could be verified.
fn working_tree_is_dirty(repo: &git2::Repository, exempt: &[&str]) -> Option<bool> {
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .include_ignored(false)
        .include_unmodified(false);
    let statuses = repo.statuses(Some(&mut opts)).ok()?;
    Some(statuses.iter().any(|entry| {
        let path = entry.path().unwrap_or_default();
        !exempt
            .iter()
            .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")))
    }))
}

/// Provenance data for a check execution (Artifact Pack v1)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckProvenance {
    pub command: String,
    pub tool_version: Option<String>,
    pub cwd: String,
    /// Commit whose tree the check scanned. Additive and optional: absent from
    /// artifacts written before this field existed, and when the substrate is
    /// not a git repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_sha: Option<String>,
    /// Whether `cwd` was a target snapshot or the live local tree. Additive and
    /// optional — see `target_sha`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_state: Option<TreeState>,
    pub exit_code: Option<i32>,
    /// How much of this check's suite the command actually ran, and why.
    ///
    /// The scope DECISION lives on the run; this is the check's own evidence
    /// that it honoured that decision, and it is what lets a `change-scoped`
    /// report be refused when no check confirms one (see
    /// [`scope::ScopeDecision::report_for_result`]). Additive and optional:
    /// absent from packs written before this field existed, and from every
    /// check that does not own a test scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_scope: Option<scope::ExecutedScope>,
    pub started_at: String,
    pub finished_at: String,
    pub hard_fail_signatures: Vec<String>,
    pub cache_key: Option<String>,
}

impl CheckProvenance {
    /// Record the substrate the check ran on, resolved from the directory the
    /// command actually ran in. Checks that build their provenance literally
    /// (rather than through [`ProvenanceBuilder`]) chain this so the resolution
    /// logic stays in one place.
    ///
    /// `check` is the check's own [`Check::name`]: which dependency links the
    /// classification may hold against this run is a property of the command,
    /// not of the directory (see [`consumable_scaffolding`]).
    #[must_use]
    pub fn with_scan_substrate(mut self, check: &str, cwd: &Path, repo_root: &Path) -> Self {
        let substrate = resolve_scan_substrate(cwd, repo_root, consumable_scaffolding(check));
        self.target_sha = substrate.target_sha;
        self.tree_state = substrate.tree_state;
        self
    }

    /// Record what the command narrowed to, if anything.
    ///
    /// Chained on rather than threaded through [`ProvenanceBuilder`] because
    /// only two checks in the whole run can answer it, and every other call site
    /// would have to carry a `None` that means nothing to it.
    #[must_use]
    pub fn with_executed_scope(mut self, executed: Option<scope::ExecutedScope>) -> Self {
        self.executed_scope = executed;
        self
    }
}

/// A check that was configured but could not run
#[derive(Debug, Clone, Serialize)]
pub struct SkippedCheck {
    pub id: String,
    pub name: String,
    pub reason: String,
}

/// What the checks stage had done when a cancellation stopped it.
///
/// Travels as the context of the [`Cancelled`] the stage returns, so every
/// existing cancellation reader still sees a cancellation, while the run that
/// owns the stage can take the evidence out and keep it. Only `finished` holds
/// results: a check that was running when the run was stopped — including one
/// whose process the cancel itself killed — is `interrupted`, never finished,
/// failed or passed.
#[derive(Debug)]
pub struct ChecksInterrupted {
    /// Checks that finished before the cancel, cache replays included, with
    /// the result each one actually reached.
    pub finished: Vec<CheckResult>,
    /// Checks that were running when the run was stopped.
    pub interrupted: Vec<String>,
    /// Checks that were still waiting to start.
    pub not_started: Vec<String>,
    /// Checks ruled out before the stage dispatched anything.
    pub skipped: Vec<SkippedCheck>,
    /// For a check stopped before it finished, what it had printed by then,
    /// rendered for a log (labelled partial, tail-bounded). Keyed by check
    /// name; shown only, never parsed or cached.
    pub partial_outputs: std::collections::BTreeMap<String, String>,
    /// The first error other than the cancellation that a check still
    /// settling returned, kept as it was raised (typed). Such a check stays
    /// interrupted; the finished ones are kept unless the error is a caller
    /// drift.
    pub settle_error: Option<anyhow::Error>,
    /// Set when the reviewed checkout changed under the run (a caller drift
    /// seen while settling or by the run's caller guard afterwards): the
    /// finished results were produced against a tree that moved, so they are
    /// kept only as untrusted diagnostics, never as finished results.
    pub caller_drift: Option<String>,
}

/// Whether `error` is the caller guard's drift error anywhere in its chain.
pub(crate) fn is_caller_drift(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<caller_integrity::CallerDriftError>()
            .is_some()
    })
}

impl ChecksInterrupted {
    /// The stage's error: a cancellation, carrying this evidence as context.
    #[must_use]
    pub fn into_error(self) -> anyhow::Error {
        anyhow::Error::new(Cancelled).context(self)
    }
}

impl std::fmt::Display for ChecksInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "checks stopped: {} finished, {} interrupted, {} not started",
            self.finished.len(),
            self.interrupted.len(),
            self.not_started.len()
        )
    }
}

/// The stage's cancellation error, built from what the board still holds:
/// admitted rows are the checks the cancel cut short, the rest never started.
fn checks_interrupted_from_board(
    board: &RunBoard,
    finished: Vec<CheckResult>,
    skipped: Vec<SkippedCheck>,
    partial_outputs: std::collections::BTreeMap<String, String>,
    settle_error: Option<anyhow::Error>,
) -> anyhow::Error {
    let caller_drift = settle_error
        .as_ref()
        .filter(|error| is_caller_drift(error))
        .map(|error| format!("{error:#}"));
    let names = |running: bool| {
        board
            .names_where(running)
            .into_iter()
            .map(str::to_string)
            .collect()
    };
    ChecksInterrupted {
        finished,
        interrupted: names(true),
        not_started: names(false),
        skipped,
        partial_outputs,
        settle_error,
        caller_drift,
    }
    .into_error()
}

/// What a check the cancel cut short had printed, for its partial log: the
/// output its command captured before the cancel ended it, kept on the ledger
/// outside the result, or else whatever text the check itself returned.
fn keep_cut_short_output(
    partials: &mut std::collections::BTreeMap<String, String>,
    name: String,
    result: &CheckResult,
    ledger: Option<&TaskLedger>,
) {
    let rendered = ledger
        .and_then(|ledger| ledger.partial_output(&name))
        .or_else(|| render_partial_text(&result.output, "the run was stopped"));
    if let Some(rendered) = rendered {
        partials.insert(name, rendered);
    }
}

/// Whether a check's result was cut short by the run's cancellation.
///
/// Decided by what the cancel did to THIS check, not by whether the run is
/// cancelled by the time its future returns: `stopped` says the cancel took one
/// of its processes to kill it or refused one of its commands. A check that
/// finished all its commands before the cancel keeps its result, even if its
/// own post-processing ran past the deadline. One exception is conservative:
/// a check whose after-run caller verification did not succeed in a cancelled
/// run is not vouched for — the cancel may be what stopped the verification —
/// so it counts as interrupted rather than finished.
fn cut_short_by_cancel(stopped: bool, caller_verified: bool, run_cancelled: bool) -> bool {
    stopped || (run_cancelled && !caller_verified)
}

/// How long a cancelled checks stage waits for checks that were still
/// outstanding. Their processes have just been killed and their admissions
/// refused, so they settle in moments; the limit only bounds a check that
/// does long in-process work with no process to kill.
const CANCEL_SETTLE_LIMIT: Duration = Duration::from_secs(10);

/// Let the checks still outstanding at a cancel finish settling, keeping the
/// ones that genuinely finished and leaving the rest on the board.
async fn settle_cancelled_checks<S>(
    governor: &ResourceGovernor,
    futs: &mut S,
    board: &std::sync::Mutex<RunBoard>,
    results: &mut Vec<CheckResult>,
    partials: &mut std::collections::BTreeMap<String, String>,
    ledger: Option<&TaskLedger>,
    mut on_finished: impl FnMut(&CheckResult),
) -> Option<anyhow::Error>
where
    S: futures::Stream<Item = Result<(String, CheckResult, bool)>> + Unpin,
{
    use futures::StreamExt;
    let limit = tokio::time::Instant::now() + CANCEL_SETTLE_LIMIT;
    let mut first_error = None;
    loop {
        match tokio::time::timeout_at(limit, futs.next()).await {
            Err(_) | Ok(None) => break,
            Ok(Some(Ok((queued_name, result, false)))) => {
                lock_board(board).finish(&queued_name);
                on_finished(&result);
                results.push(result);
            }
            // Cut short: stays on the board, and keeps what it printed.
            Ok(Some(Ok((queued_name, result, true)))) => {
                keep_cut_short_output(partials, queued_name, &result, ledger);
            }
            Ok(Some(Err(error))) if crate::governor::is_cancellation(&error) => {}
            // A check that failed while settling did not finish: it stays on
            // the board and is recorded as interrupted. The first such error
            // is handed back, typed, for the stage's evidence: a caller drift
            // must void the finished results, anything else keeps them.
            Ok(Some(Err(error))) => {
                eprintln!("prview: a check failed while the cancelled run settled: {error:#}");
                first_error.get_or_insert(error);
            }
        }
    }
    // Even past the settling limit, keep the futures alive until the
    // cancellation worker has finished discovering and stopping children.
    governor.wait_for_child_termination().await;
    // A caller verification can fail after a command saved its bytes but
    // before its future could return the named result to the collector.
    if let Some(ledger) = ledger {
        for name in lock_board(board).names_where(true) {
            if let Some(output) = ledger.partial_output(name) {
                partials.insert(name.to_owned(), output);
            }
        }
    }
    first_error
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckEligibility {
    Run,
    Skip(String),
}

/// Result of a check execution
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub status: CheckStatus,
    pub duration: Duration,
    pub output: String,
    pub cached: bool,
    /// Provenance for Artifact Pack v1 (None for cached/legacy results)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<CheckProvenance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Passed,
    Failed,
    Warnings,
    Skipped,
    Error,
}

impl FromStr for CheckStatus {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_lowercase().as_str() {
            "passed" => Self::Passed,
            "failed" => Self::Failed,
            "warnings" => Self::Warnings,
            "skipped" => Self::Skipped,
            _ => Self::Error,
        })
    }
}

impl CheckStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Warnings => "warnings",
            Self::Skipped => "skipped",
            Self::Error => "error",
        }
    }

    /// Every spelling a check status can be written as in an artifact.
    ///
    /// `as_str` is total and this is its image, so a reader can tell "a status I
    /// do not recognize" from "a status that is not a warning" — the difference
    /// between counting an unreadable pack as clean and reporting it. Kept in
    /// step with `as_str` by `every_emitted_status_is_in_the_vocabulary`.
    pub const EMITTED: [&'static str; 5] = ["passed", "failed", "warnings", "skipped", "error"];
}

/// Trait for implementing checks
#[async_trait]
pub trait Check: Send + Sync {
    /// Human-readable name
    fn name(&self) -> &str;

    /// Check if this check can run in current context
    fn check_eligibility(&self, config: &Config) -> CheckEligibility;

    /// Run the check
    async fn run(&self, config: &Config) -> Result<CheckResult>;

    /// Get cache key (None = not cacheable)
    fn cache_key(&self, _config: &Config) -> Option<String> {
        None
    }

    /// Whether a result with `status` may be stored and replayed under
    /// [`Check::cache_key`]. Both the write and the lookup ask, so an entry this
    /// declines is never replayed, whichever run or version wrote it.
    fn replays_cached(&self, _status: CheckStatus) -> bool {
        true
    }

    /// How much of the machine this check wants, for the run's resource
    /// governor (`crate::governor`).
    ///
    /// `Exclusive` is the safe default: a tool is allowed to overlap only after
    /// its descendant pool has a supported, tested cap. Known cheap checks opt
    /// into `Light`; capped whole-project tools opt into `Heavy`.
    ///
    /// - Rust: `CargoCheck`, `ClippyCheck`, `CargoTestCheck`, `CargoAuditCheck`,
    ///   `CargoGeigerCheck` (the last two compile the crate graph to reach it).
    /// - JS/TS: `TypeScriptCheck`, `VitestCheck`, `ESLintCheck`.
    /// - Security: `SemgrepCheck`, which parses every file in the tree.
    ///
    fn resource_weight(&self) -> crate::governor::Weight {
        crate::governor::Weight::Exclusive
    }
}

/// Cheap orientation precedes bounded whole-workspace work. Stable sorting
/// preserves profile order inside each cost class.
fn schedule_rank(check: &dyn Check) -> u8 {
    match check.resource_weight() {
        crate::governor::Weight::Light => 0,
        crate::governor::Weight::Heavy => 1,
        crate::governor::Weight::Exclusive => 2,
    }
}

/// The substrate a ledger entry is keyed on.
///
/// A check that ran resolved its own substrate and reported it in its
/// provenance — that is the tree it actually read, and no second resolution can
/// be more authoritative. A check with no provenance (an eligibility skip; a
/// cache entry written before provenance was stored) falls back to the
/// substrate the run resolved, and to "unknown" when even that is unset.
fn ledger_substrate(provenance: Option<&CheckProvenance>, ledger: &TaskLedger) -> SubstrateKey {
    match provenance {
        Some(prov) => provenance_substrate(prov),
        None => ledger.resolved_substrate().unwrap_or_default(),
    }
}

/// The tree a stored provenance says was read.
fn provenance_substrate(provenance: &CheckProvenance) -> SubstrateKey {
    SubstrateKey {
        target_sha: provenance.target_sha.clone(),
        tree_state: provenance.tree_state,
    }
}

/// The substrate a cache replay is keyed on, and the one it reports as `origin`.
///
/// These are deliberately two different trees. The KEY is this run's substrate:
/// the cache key is content-derived, so a hit is an answer about the tree THIS
/// run is reviewing, and that is what a later stage asks the ledger about. The
/// `origin` is the substrate the ORIGINAL execution recorded in the provenance
/// stored beside the entry — the audit half, which no re-resolution can supply
/// and which the current run's substrate must never overwrite.
fn replay_substrates(
    provenance: Option<&CheckProvenance>,
    ledger: &TaskLedger,
) -> (SubstrateKey, SubstrateKey) {
    (
        ledger.resolved_substrate().unwrap_or_default(),
        provenance.map(provenance_substrate).unwrap_or_default(),
    )
}

/// Which runnable checks are holding budget and which are still waiting for it.
///
/// Before the governor these were the same set: everything runnable started at
/// once, so one "Running:" list told the whole truth. Now a check can sit on the
/// budget for minutes, and calling that "running" is the specific lie this board
/// exists to prevent — both on the progress line and in the slow-notice
/// threshold, which must measure work, not queueing.
///
/// Order follows the order checks were dispatched in, so the line reads the same
/// way twice in a row.
#[derive(Default)]
struct RunBoard {
    entries: Vec<BoardEntry>,
}

struct BoardEntry {
    name: String,
    /// When the check was admitted and its own clock started; `None` while it
    /// is still waiting for a resource the run holds.
    started_at: Option<std::time::Instant>,
}

impl RunBoard {
    fn new<'a>(names: impl Iterator<Item = &'a str>) -> Self {
        Self {
            entries: names
                .map(|name| BoardEntry {
                    name: name.to_string(),
                    started_at: None,
                })
                .collect(),
        }
    }

    /// The check was granted its share of the budget and its process is next.
    fn mark_running(&mut self, name: &str, at: std::time::Instant) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.name == name) {
            entry.started_at = Some(at);
        }
    }

    fn finish(&mut self, name: &str) {
        self.entries.retain(|e| e.name != name);
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn names_where(&self, running: bool) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|e| e.started_at.is_some() == running)
            .map(|e| e.name.as_str())
            .collect()
    }

    /// How long the longest-running check has actually been RUNNING, or `None`
    /// when everything outstanding is still queued.
    ///
    /// This, not the stage's wall clock, is what a "still running after Ns"
    /// notice is about: a check that has been parked on the budget for ten
    /// minutes has not been slow, it has not started.
    fn longest_running_secs(&self, now: std::time::Instant) -> Option<u64> {
        self.entries
            .iter()
            .filter_map(|e| e.started_at)
            .map(|start| now.duration_since(start).as_secs())
            .max()
    }

    /// The progress line's payload — `None` when nothing is outstanding.
    ///
    /// Every number on this line belongs to the check it is printed next to.
    /// The counter used to be the STAGE's wall clock rendered once after the
    /// running names, so `Running: Vitest (2000s)` could mean a Vitest admitted
    /// thirty seconds ago behind half an hour of queue. Under the default
    /// `safe` budget — one permit, fair-FIFO — that is the normal shape of a
    /// run, and the line read as a hang. Each running check now reports its own
    /// elapsed time, measured from the moment it was admitted.
    ///
    /// It reports NO cap beside that number, deliberately. A check's elapsed
    /// time starts at admission, but the timeout that actually kills it
    /// ([`CHECK_TIMEOUT_SECS`], [`TEST_TIMEOUT_SECS`], geiger's own) starts when
    /// its COMMAND is spawned, and several checks probe first — Pytest runs a
    /// bounded version probe, `Cargo geiger` a `cargo metadata` call. Pairing
    /// the two would print `931s/900s` for a Pytest whose child still has time
    /// left: a fresh lie in the opposite direction. Nor is there a whole-check
    /// deadline to quote instead, because nothing enforces one. So the line
    /// states only what it can prove — how long this check has been running —
    /// and the caps stay where they are actually applied.
    ///
    /// The queue's wording is neutral for the same reason. [`admit_check`]
    /// takes the cargo `target/` lock BEFORE the governor's budget, so an
    /// unstarted cargo check may be waiting on that lock while permits sit
    /// free; naming "the machine budget" would misattribute the wait. The board
    /// knows that a check has not started and that the run holds what it needs
    /// — not which of the two it is parked on — so it says exactly that.
    ///
    /// The literal tokens `Running:` and `Queued:` are contract —
    /// `tools/bounded_runtime_acceptance.py` asserts the CLI shows both.
    fn progress_line(&self, now: std::time::Instant) -> Option<String> {
        let running: Vec<String> = self
            .entries
            .iter()
            .filter_map(|entry| {
                let started_at = entry.started_at?;
                Some(format!(
                    "{} ({}s)",
                    entry.name,
                    now.duration_since(started_at).as_secs(),
                ))
            })
            .collect();
        let queued = self.names_where(false);
        let mut parts = Vec::new();
        if !running.is_empty() {
            parts.push(format!("Running: {}", running.join(", ")));
        }
        if !queued.is_empty() {
            parts.push(format!(
                "Queued: waiting for run resources — {}",
                queued.join(", ")
            ));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// The board, recovering from a poisoned lock rather than propagating it: a
/// panicking check must not also take down the progress line of the ones still
/// running.
fn lock_board(board: &std::sync::Mutex<RunBoard>) -> std::sync::MutexGuard<'_, RunBoard> {
    board
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Everything a check must keep hold of for as long as its process runs: its
/// slice of the machine, and — for the cargo family — the `target/` write lock.
type Admission = (
    Option<tokio::sync::OwnedSemaphorePermit>,
    crate::governor::GovernorPermit,
);

/// Wait for everything a check needs before its process may start, and report
/// the instant it actually got it.
///
/// THE ORDER IS PART OF THE CONTRACT: the `target/` lock first, the governor's
/// budget second, for every check that takes both. Same order everywhere is what
/// makes a two-lock system deadlock-free; this direction is also the one that
/// does not waste the machine. A cargo check holding Heavy permits while it
/// queues behind another cargo check for `target/` would park half the budget on
/// work that has not begun, starving the light checks. Taking the cargo lock
/// first — it costs nothing but waiting — means budget is only ever held by a
/// check that can actually proceed. There is no cycle to close in the other
/// direction: nothing acquires the cargo lock once it holds budget.
///
/// The returned instant is the honest `started_at`: the ledger's queued/started
/// split is only meaningful if "started" means the process was allowed to begin,
/// not that its future was polled.
async fn admit_check(
    check: &dyn Check,
    cargo_lock: &Arc<Semaphore>,
    governor: &ResourceGovernor,
    board: &std::sync::Mutex<RunBoard>,
) -> Result<(std::time::Instant, Admission), Cancelled> {
    let cargo_permit = if is_cargo_target_check(check.name()) {
        Some(tokio::select! {
            biased;
            _ = governor.cancelled() => return Err(Cancelled),
            permit = Arc::clone(cargo_lock).acquire_owned() => {
                permit.map_err(|_| Cancelled)?
            }
        })
    } else {
        None
    };
    let budget = governor.acquire(check.resource_weight()).await?;
    let started_at = std::time::Instant::now();
    lock_board(board).mark_running(check.name(), started_at);
    Ok((started_at, (cargo_permit, budget)))
}

/// Run all applicable checks with caching (parallel execution, streaming output).
pub async fn run_all(
    config: &Config,
    ledger: &TaskLedger,
    governor: &Arc<ResourceGovernor>,
) -> Result<(Vec<CheckResult>, Vec<SkippedCheck>)> {
    run_all_checks(
        get_checks_for_profile(config),
        Cache::new(config),
        config,
        ledger,
        governor,
    )
    .await
}

/// [`run_all`] with the check set and cache handed in, so a test can drive the
/// runner without a profile detection and a `PRVIEW_HOME`-rooted cache.
async fn run_all_checks(
    checks: Vec<Box<dyn Check>>,
    cache: Cache,
    config: &Config,
    ledger: &TaskLedger,
    governor: &Arc<ResourceGovernor>,
) -> Result<(Vec<CheckResult>, Vec<SkippedCheck>)> {
    crate::review_workspace::with_caller_scratch_protection(
        ledger.execution_roots().map(|(caller, _)| caller),
        scope::with_cargo_workspace_cache(run_all_checks_inner(
            checks, cache, config, ledger, governor,
        )),
    )
    .await
}

/// A tool stopped before dispatch owns its diagnostic. None of the checks
/// waiting for this tool has started yet.
#[derive(Debug)]
struct InterruptedPreparation {
    name: &'static str,
    started_at: std::time::Instant,
    partial: Option<String>,
}

impl std::fmt::Display for InterruptedPreparation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} interrupted before dispatch", self.name)
    }
}

fn run_preparation<F: std::future::Future>(
    governor: &Arc<ResourceGovernor>,
    name: &'static str,
    future: F,
) -> impl std::future::Future<Output = Result<F::Output>> {
    // Both dispatchers wrap this future in several task-local scopes. Box
    // it before those wrappers store copies of the large metadata future.
    let future = Box::pin(future);
    async move {
        let started_at = std::time::Instant::now();
        let ((result, partial), stopped) = crate::governor::with_child_scope_observed(
            Arc::clone(governor),
            name,
            capture_partial_log(future),
        )
        .await;
        if stopped {
            governor.wait_for_child_termination().await;
            return Err(
                anyhow::Error::new(Cancelled).context(InterruptedPreparation {
                    name,
                    started_at,
                    partial,
                }),
            );
        }
        Ok(result)
    }
}

/// A failed caller check still takes precedence, but must not erase the
/// already captured diagnostics of a preparation stopped by the deadline.
fn verified_preparation(outcome: Result<()>, verification: Result<()>) -> Result<()> {
    let Err(error) = verification else {
        return outcome;
    };
    if let Err(stopped) = outcome
        && let Ok(step) = stopped.downcast::<InterruptedPreparation>()
    {
        return Err(error.context(step));
    }
    Err(error)
}

/// The snapshot, test scope and optional venv must describe the same tree
/// in both dispatchers. Even a cache-only run needs the snapshot for context.
async fn prepare_checks(
    config: &mut Config,
    checks: &[Box<dyn Check>],
    ledger: &TaskLedger,
    governor: &Arc<ResourceGovernor>,
    emit: bool,
) -> Result<()> {
    share_target_snapshot(config, checks, ledger)?;
    run_preparation(
        governor,
        "Cargo metadata",
        install_run_scope(config, checks, ledger),
    )
    .await?;
    if config.profile.runs_python_checks()
        && checks
            .iter()
            .any(|c| matches!(c.name(), "Ruff" | "Mypy" | "Pytest"))
        && which::which("uv").is_ok()
    {
        ledger
            .verify_caller("before-presync", Some("Python pre-sync"))
            .await?;
        let outcome = presync_python_venv_guarded(config, governor, emit, Some(ledger)).await;
        let verification = ledger
            .verify_caller("after-presync", Some("Python pre-sync"))
            .await;
        verified_preparation(outcome, verification)?;
    }
    Ok(())
}

/// Before dispatch, cache replays are already finished. After dispatch,
/// all completed checks still belong to the interrupted run. Preserve a
/// simultaneous drift so neither group can be mistaken for trusted results.
fn dispatch_boundary_error(
    error: anyhow::Error,
    governor: &ResourceGovernor,
    pending: &[Box<dyn Check>],
    finished: Vec<CheckResult>,
    skipped: Vec<SkippedCheck>,
) -> anyhow::Error {
    let cancelled = crate::governor::is_cancellation(&error);
    if !cancelled && !governor.is_cancelled() {
        return error;
    }
    let mut board = RunBoard::new(pending.iter().map(|check| check.name()));
    let mut partials = std::collections::BTreeMap::new();
    if let Some(step) = error.downcast_ref::<InterruptedPreparation>() {
        board.entries.push(BoardEntry {
            name: step.name.to_owned(),
            started_at: Some(step.started_at),
        });
        if let Some(partial) = &step.partial {
            partials.insert(step.name.to_owned(), partial.clone());
        }
    }
    checks_interrupted_from_board(
        &board,
        finished,
        skipped,
        partials,
        (!cancelled).then_some(error),
    )
}

async fn run_all_checks_inner(
    checks: Vec<Box<dyn Check>>,
    cache: Cache,
    config: &Config,
    ledger: &TaskLedger,
    governor: &Arc<ResourceGovernor>,
) -> Result<(Vec<CheckResult>, Vec<SkippedCheck>)> {
    use colored::Colorize;
    use futures::stream::{FuturesUnordered, StreamExt};
    use std::io::Write;

    ledger.initialize_caller_guard_config(config).await?;
    let cache = Arc::new(cache);
    let emit = !config.json && !config.quiet;

    if emit {
        println!("{}", "Running quality checks...".cyan());
        println!();
    }

    // Separate checks into cached, skipped, and runnable
    let mut results = Vec::new();
    let mut skipped = Vec::new();
    let mut runnable_checks = Vec::new();

    for check in checks {
        match authorized_eligibility(check.as_ref(), config) {
            CheckEligibility::Skip(reason) => {
                ledger.record(TaskEntry {
                    key: TaskKey::new(check.name(), ledger_substrate(None, ledger)),
                    kind: TaskKind::Check,
                    state: TaskState::Skipped {
                        reason: reason.clone(),
                    },
                    queued_at: None,
                    started_at: None,
                });
                skipped.push(build_skipped_check(check.as_ref(), reason));
                continue;
            }
            CheckEligibility::Run => {}
        }

        if let Some((result, cache_age_secs)) =
            load_cached_result(check.as_ref(), config, cache.as_ref())
        {
            let (key_substrate, origin) = replay_substrates(result.provenance.as_ref(), ledger);
            ledger.record(TaskEntry {
                key: TaskKey::new(check.name(), key_substrate),
                kind: TaskKind::Check,
                state: TaskState::Cached {
                    cache_age_secs,
                    origin,
                },
                queued_at: None,
                started_at: None,
            });
            let status_str = format_status(result.status);
            if emit {
                println!("  {} {} (cached)", status_str, check.name());
            }
            results.push(result);
            continue;
        }

        runnable_checks.push(check);
    }

    runnable_checks.sort_by_key(|check| schedule_rank(check.as_ref()));

    let mut config = config.clone();
    if let Err(error) = prepare_checks(&mut config, &runnable_checks, ledger, governor, emit).await
    {
        return Err(dispatch_boundary_error(
            error,
            governor,
            &runnable_checks,
            results,
            skipped,
        ));
    }

    if !runnable_checks.is_empty() {
        let board = Arc::new(std::sync::Mutex::new(RunBoard::new(
            runnable_checks.iter().map(|c| c.name()),
        )));

        if emit {
            // Nothing has been admitted yet, so everything is honestly queued.
            print!(
                "  {} {}",
                "●".blue(),
                lock_board(&board)
                    .progress_line(std::time::Instant::now())
                    .unwrap_or_default()
            );
            let _ = std::io::stdout().flush();
        }

        // Launch all checks in parallel, stream results as they complete.
        // Cargo checks share one target/ build lock, so they serialize on a
        // single-permit semaphore while non-cargo checks stay parallel (PV-17).
        // The governor bounds how many of them the machine runs at once.
        let config = Arc::new(config);
        let cargo_lock = Arc::new(Semaphore::new(1));
        let mut futs: FuturesUnordered<_> = runnable_checks
            .into_iter()
            .map(|check| {
                let config = Arc::clone(&config);
                let cache = Arc::clone(&cache);
                let cargo_lock = Arc::clone(&cargo_lock);
                let governor = Arc::clone(governor);
                let board = Arc::clone(&board);
                let queued_at = std::time::Instant::now();
                let queued_name = check.name().to_string();
                async move {
                    ledger.ensure_caller_valid()?;
                    let (started_at, _admission) =
                        admit_check(check.as_ref(), &cargo_lock, &governor, &board).await?;
                    // Re-observe AFTER waiting for both resource permits. A
                    // queued check must not start on a caller that drifted.
                    ledger
                        .verify_caller("before-check", Some(&queued_name))
                        .await?;
                    let ((result, caller_verified), stopped) =
                        crate::governor::with_child_scope_observed(
                            Arc::clone(&governor),
                            &queued_name,
                            execute_live_check_verified(
                                check,
                                config.as_ref(),
                                cache.as_ref(),
                                Some(ledger),
                            ),
                        )
                        .await;
                    let interrupted =
                        cut_short_by_cancel(stopped, caller_verified, governor.is_cancelled());
                    ledger.ensure_caller_valid()?;
                    if !interrupted {
                        record_completed_check(&result, ledger, queued_at, started_at);
                    }
                    Ok::<_, anyhow::Error>((queued_name, result, interrupted))
                }
            })
            .collect();

        // Redraw timer — ticks every second so each running check's own elapsed
        // time stays current on the progress line.
        let mut timer = tokio::time::interval(tokio::time::Duration::from_secs(1));
        timer.tick().await; // consume immediate first tick

        // PV-18: soft thresholds at which we print a "still running" notice, so
        // a slow run informs the user instead of hanging silently. We never
        // abort the run here — each check self-terminates at its own timeout
        // (PV-16); this only keeps the operator informed. Past the last
        // threshold the notice repeats at that interval, which matters once an
        // explicit budget has lifted the per-command caps: with `--no-deadline`
        // nothing else would ever stop a hung command, so it must at least
        // never go quiet. That one case speaks on stderr even when stdout is
        // reserved (`--json`, `--quiet`).
        const SLOW_NOTICE_THRESHOLDS_SECS: [u64; 3] = [60, 300, 900];
        let mut next_slow_notice = 0usize;
        let caps = command_caps();
        let heartbeat_on_stderr = !emit && caps.is_unbounded();

        // How the stage ends when the run is cancelled — by Ctrl-C or by its
        // deadline. Checks still outstanding are settled first
        // (`settle_cancelled_checks`): one whose tool exited on its own just
        // before the cancel keeps its result. Then the board knows which were
        // cut short and which never started, and `results` holds every check
        // that finished. The caller decides whether that becomes evidence.
        let print_finished = |result: &CheckResult| {
            if emit {
                print!("\r\x1b[2K");
                println!(
                    "  {} {} ({:.1}s)",
                    format_status(result.status),
                    result.name,
                    result.duration.as_secs_f32(),
                );
            }
        };
        let interrupted_stage = |results: Vec<CheckResult>,
                                 skipped: Vec<SkippedCheck>,
                                 partials: std::collections::BTreeMap<String, String>,
                                 settle_error: Option<anyhow::Error>|
         -> anyhow::Error {
            let board = lock_board(&board);
            if emit {
                print!("\r\x1b[2K");
                println!(
                    "  {} Cancelled — {} check(s) stopped, {} never started.",
                    "✗".red(),
                    board.names_where(true).len(),
                    board.names_where(false).len(),
                );
            }
            if emit && let Some(error) = settle_error.as_ref().filter(|e| is_caller_drift(e)) {
                println!(
                    "  {} Caller drift while stopping — finished results are not trusted: {error:#}",
                    "✗".red(),
                );
            }
            checks_interrupted_from_board(&board, results, skipped, partials, settle_error)
        };

        loop {
            tokio::select! {
                biased;

                outcome = futs.next() => {
                    let Some(outcome) = outcome else {
                        if !lock_board(&board).is_empty() {
                            anyhow::bail!(
                                "check dispatcher exhausted with pending board rows: {:?}",
                                lock_board(&board).names_where(false)
                            );
                        }
                        break;
                    };
                    // A queued check refused its budget by the cancel, or a
                    // running one that returned after it: both mean the stage
                    // is over, and neither is a finished check. The refused one
                    // stays "not started" on the board, the late one "running".
                    let (queued_name, result) = match outcome {
                        Ok((queued_name, result, false)) => (queued_name, result),
                        Ok((queued_name, result, true)) => {
                            let mut partials = std::collections::BTreeMap::new();
                            keep_cut_short_output(&mut partials, queued_name, &result, Some(ledger));
                            let settle_error = settle_cancelled_checks(governor, &mut futs, &board, &mut results, &mut partials, Some(ledger), print_finished).await;
                            return Err(interrupted_stage(results, skipped, partials, settle_error));
                        }
                        Err(error) if crate::governor::is_cancellation(&error) => {
                            let mut partials = std::collections::BTreeMap::new();
                            let settle_error = settle_cancelled_checks(governor, &mut futs, &board, &mut results, &mut partials, Some(ledger), print_finished).await;
                            return Err(interrupted_stage(results, skipped, partials, settle_error));
                        }
                        // An error (a caller drift, typically) in the same poll
                        // as the run's cancel: the stage ends as the cancel
                        // would, with this error as the one that decides
                        // whether the finished results can be trusted.
                        Err(error) if governor.cancellation_started() => {
                            let mut partials = std::collections::BTreeMap::new();
                            let _ = settle_cancelled_checks(governor, &mut futs, &board, &mut results, &mut partials, Some(ledger), print_finished).await;
                            return Err(interrupted_stage(results, skipped, partials, Some(error)));
                        }
                        Err(error) => return Err(error),
                    };
                    lock_board(&board).finish(&queued_name);

                    if emit {
                        // Clear the progress line and print the result
                        print!("\r\x1b[2K");
                        let status_str = format_status(result.status);
                        println!(
                            "  {} {} ({:.1}s)",
                            status_str,
                            result.name,
                            result.duration.as_secs_f32(),
                        );

                        // Show the updated progress line if checks remain
                        if let Some(line) =
                            lock_board(&board).progress_line(std::time::Instant::now())
                        {
                            print!("  {} {}", "●".blue(), line);
                            let _ = std::io::stdout().flush();
                        }
                    }

                    let done = lock_board(&board).is_empty();
                    results.push(result);

                    if done {
                        break;
                    }
                }

                // The worker needs the live wrapper to discover detached
                // descendants. Dropping futs now would kill just the wrapper.
                _ = governor.cancelled() => {
                    let mut partials = std::collections::BTreeMap::new();
                    let settle_error = settle_cancelled_checks(governor, &mut futs, &board, &mut results, &mut partials, Some(ledger), print_finished).await;
                    return Err(interrupted_stage(results, skipped, partials, settle_error));
                }

                _ = timer.tick(), if (emit || heartbeat_on_stderr) && !lock_board(&board).is_empty() => {
                    let now = std::time::Instant::now();
                    let board = lock_board(&board);
                    // PV-18: when a check has been RUNNING past a soft threshold,
                    // print a note naming it and how to bail. Measured from
                    // admission, not from enqueue: a check still waiting for the
                    // budget is not slow, and saying so would blame the tool for
                    // the queue. We inform, we do not abort — the checks own
                    // their timeouts.
                    let running_secs = board.longest_running_secs(now).unwrap_or(0);
                    if running_secs >= slow_notice_threshold(next_slow_notice, &SLOW_NOTICE_THRESHOLDS_SECS) {
                        next_slow_notice += 1;
                        let notice = slow_check_notice(running_secs, &board.names_where(true), caps);
                        if emit {
                            println!("\r\x1b[2K  {} {}", "ℹ".cyan(), notice);
                        } else {
                            eprintln!("prview: {notice}");
                        }
                    }
                    // Refresh each running check's own elapsed time.
                    if emit && let Some(line) = board.progress_line(now) {
                        print!("\r\x1b[2K  {} {}", "●".blue(), line);
                        let _ = std::io::stdout().flush();
                    }
                }
            }
        }
    }

    if emit {
        println!();
    }

    if let Err(error) = ledger.verify_caller("after-checks", None).await {
        return Err(dispatch_boundary_error(
            error,
            governor,
            &[],
            results,
            skipped,
        ));
    }
    Ok((results, skipped))
}

/// Build the Python venv once, before the gates that need it start their own
/// timeout clocks.
///
/// Runs INSIDE a child scope, which is what makes it cancellable. `uv sync` on a
/// cold venv is one of the longest single commands a run issues, and outside a
/// scope [`crate::governor::register_active_child`] is a no-op: `cancel` had no
/// pid to signal, so a Ctrl-C during it printed "stopping running tools" and
/// then waited out the full five-minute timeout with the build still running.
///
/// Refuses to start at all on an already-cancelled run — the checks that would
/// consume the venv are never going to run.
#[cfg(test)]
async fn presync_python_venv(
    config: &Config,
    governor: &Arc<ResourceGovernor>,
    emit: bool,
) -> Result<(), Cancelled> {
    presync_python_venv_guarded(config, governor, emit, None)
        .await
        .map_err(|_| Cancelled)
}

async fn presync_python_venv_guarded(
    config: &Config,
    governor: &Arc<ResourceGovernor>,
    emit: bool,
    ledger: Option<&TaskLedger>,
) -> Result<()> {
    use colored::Colorize;
    use std::io::Write;

    if governor.is_cancelled() {
        return Err(Cancelled.into());
    }

    // A cold environment may compile several source distributions. Admit it as
    // Exclusive before spawning, and pass the same descendant cap the run
    // advertises to uv's download/build/install pools.
    let _budget = governor.acquire(Weight::Exclusive).await?;
    if let Some(ledger) = ledger {
        ledger
            .verify_caller("presync-admitted", Some("Python pre-sync"))
            .await?;
    }
    if !config.allow_project_execution {
        return Ok(());
    }
    let plan = match plan_python_presync(config) {
        Ok(plan) => plan,
        Err(error) => {
            if emit {
                print!("\r\x1b[2K  {} Python venv: {error}\n", "⚠".yellow());
                let _ = std::io::stdout().flush();
            }
            return Ok(());
        }
    };
    if emit {
        print!("  {} Syncing Python venv...", "●".blue());
        let _ = std::io::stdout().flush();
    }

    if let Some(ledger) = ledger {
        ledger.ensure_caller_valid()?;
    }
    // Observation/planning may outlast the whole-run deadline after admission.
    if governor.is_cancelled() {
        return Err(Cancelled.into());
    }
    let outcome = run_preparation(
        governor,
        "uv sync",
        run_command_with_timeout_and_env(
            "uv",
            &["sync", "--quiet"],
            &plan.cwd,
            command_cap_secs(CHECK_TIMEOUT_SECS),
            &plan.env,
        ),
    )
    .await?;

    match outcome {
        Ok(output) => {
            if emit {
                if output.status.success() {
                    print!("\r\x1b[2K  {} Python venv ready\n", "✓".green());
                } else {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    print!(
                        "\r\x1b[2K  {} uv sync failed: {}\n",
                        "⚠".yellow(),
                        stderr.lines().next().unwrap_or("unknown error")
                    );
                }
                let _ = std::io::stdout().flush();
            }
        }
        Err(e) => {
            if emit {
                print!("\r\x1b[2K  {} uv sync: {}\n", "⚠".yellow(), e);
                let _ = std::io::stdout().flush();
            }
        }
    }

    // A cancel that landed mid-sync SIGKILLed the build; the run is over, and
    // going on to start the gates it was preparing for would be worse than
    // saying so.
    if governor.is_cancelled() {
        return Err(Cancelled.into());
    }
    Ok(())
}

/// Resolve the exact tree and environment the Python checks will consume, then
/// add uv's bounded descendant pools. Keeping this as one tested plan prevents
/// the pre-sync and the actual gates from drifting onto different substrates.
fn plan_python_presync(config: &Config) -> Result<python::PythonRun> {
    python::plan_python_run(config)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct UvConcurrencyLimits {
    pub(super) downloads: Option<u32>,
    pub(super) builds: Option<u32>,
    pub(super) installs: Option<u32>,
}

pub(super) fn uv_concurrency_env_with(
    worker_limit: u32,
    configured: UvConcurrencyLimits,
    mut inherited: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> Result<Vec<(String, String)>> {
    let run_limit = worker_limit.max(1);
    let mut env = Vec::with_capacity(4);
    for (key, configured_limit) in [
        ("UV_CONCURRENT_DOWNLOADS", configured.downloads),
        ("UV_CONCURRENT_BUILDS", configured.builds),
        ("UV_CONCURRENT_INSTALLS", configured.installs),
    ] {
        let inherited_limit = match inherited(key) {
            None => u32::MAX,
            Some(value) => {
                let Some(value) = value.to_str() else {
                    anyhow::bail!("{key} is not valid UTF-8, so its worker limit is unknown");
                };
                value
                    .parse::<u32>()
                    .ok()
                    .filter(|limit| *limit > 0)
                    .ok_or_else(|| {
                        anyhow::anyhow!("{key} must be a positive integer, got {value:?}")
                    })?
            }
        };
        let limit = run_limit
            .min(inherited_limit)
            .min(configured_limit.unwrap_or(u32::MAX));
        env.push((key.to_owned(), limit.to_string()));
    }

    // uv caps simultaneous source builds, not the pool inside one Rust-backed
    // PEP 517 backend. Keep Cargo's inherited knob on its existing, independent
    // seam: a repository's uv configuration must never become Cargo policy.
    let inherited_cargo_jobs =
        inherited("CARGO_BUILD_JOBS").and_then(|value| value.into_string().ok());
    env.push((
        "CARGO_BUILD_JOBS".to_owned(),
        bounded_descendant_limit(worker_limit, inherited_cargo_jobs.as_deref()).to_string(),
    ));
    Ok(env)
}

/// Resolve a child-process worker cap without ever raising a stricter limit
/// supplied by the operator. Invalid and zero values are not useful process
/// limits, so they fall back to the run plan's non-zero minimum.
pub(super) fn bounded_descendant_limit(worker_limit: u32, inherited: Option<&str>) -> u32 {
    let run_limit = worker_limit.max(1);
    inherited
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value > 0)
        .map_or(run_limit, |operator_limit| operator_limit.min(run_limit))
}

/// Callback type for check events (used by TUI)
pub type CheckEventCallback = Box<dyn Fn(CheckEvent) + Send + Sync>;

/// Events emitted during check execution
#[derive(Debug, Clone)]
pub enum CheckEvent {
    /// The check entered the execution set. It is not necessarily running: the
    /// resource governor may hold it in the queue for as long as the machine is
    /// busy. `Running` is what says the process was allowed to start.
    Started {
        name: String,
    },
    /// The governor admitted the check and its process is beginning.
    ///
    /// Added rather than folded into `Started` so a consumer that only wants
    /// "the run considered this check" keeps the event it already had.
    Running {
        name: String,
    },
    Completed {
        result: Box<CheckResult>,
    },
    Skipped {
        name: String,
    },
}

/// Run all applicable checks with event callbacks (for TUI mode)
pub async fn run_all_with_events<F>(
    config: &Config,
    ledger: &TaskLedger,
    governor: &Arc<ResourceGovernor>,
    on_event: F,
) -> Result<(Vec<CheckResult>, Vec<SkippedCheck>)>
where
    F: Fn(CheckEvent) + Send + Sync,
{
    run_all_checks_with_events(
        get_checks_for_profile(config),
        Cache::new(config),
        config,
        ledger,
        governor,
        on_event,
    )
    .await
}

/// [`run_all_with_events`] with the check set and cache handed in — the same
/// seam [`run_all_checks`] gives the headless dispatcher, and for the same
/// reason: a test drives the loop with staged mocks instead of a profile
/// detection and a `PRVIEW_HOME`-rooted cache.
async fn run_all_checks_with_events<F>(
    checks: Vec<Box<dyn Check>>,
    cache: Cache,
    config: &Config,
    ledger: &TaskLedger,
    governor: &Arc<ResourceGovernor>,
    on_event: F,
) -> Result<(Vec<CheckResult>, Vec<SkippedCheck>)>
where
    F: Fn(CheckEvent) + Send + Sync,
{
    crate::review_workspace::with_caller_scratch_protection(
        ledger.execution_roots().map(|(caller, _)| caller),
        scope::with_cargo_workspace_cache(run_all_checks_with_events_inner(
            checks, cache, config, ledger, governor, on_event,
        )),
    )
    .await
}

async fn run_all_checks_with_events_inner<F>(
    checks: Vec<Box<dyn Check>>,
    cache: Cache,
    config: &Config,
    ledger: &TaskLedger,
    governor: &Arc<ResourceGovernor>,
    on_event: F,
) -> Result<(Vec<CheckResult>, Vec<SkippedCheck>)>
where
    F: Fn(CheckEvent) + Send + Sync,
{
    ledger.initialize_caller_guard_config(config).await?;
    let mut results = Vec::new();
    let mut skipped = Vec::new();
    let mut runnable_checks: Vec<Box<dyn Check>> = Vec::new();

    // First pass: resolve skipped/cached checks and collect runnable ones.
    for check in checks {
        match authorized_eligibility(check.as_ref(), config) {
            CheckEligibility::Skip(reason) => {
                ledger.record(TaskEntry {
                    key: TaskKey::new(check.name(), ledger_substrate(None, ledger)),
                    kind: TaskKind::Check,
                    state: TaskState::Skipped {
                        reason: reason.clone(),
                    },
                    queued_at: None,
                    started_at: None,
                });
                let skipped_check = build_skipped_check(check.as_ref(), reason);
                let name = skipped_check.name.clone();
                skipped.push(skipped_check);
                on_event(CheckEvent::Skipped { name });
                continue;
            }
            CheckEligibility::Run => {}
        }

        if let Some((result, cache_age_secs)) = load_cached_result(check.as_ref(), config, &cache) {
            let (key_substrate, origin) = replay_substrates(result.provenance.as_ref(), ledger);
            ledger.record(TaskEntry {
                key: TaskKey::new(check.name(), key_substrate),
                kind: TaskKind::Check,
                state: TaskState::Cached {
                    cache_age_secs,
                    origin,
                },
                queued_at: None,
                started_at: None,
            });
            on_event(CheckEvent::Completed {
                result: Box::new(result.clone()),
            });
            results.push(result);
            continue;
        }

        runnable_checks.push(check);
    }

    runnable_checks.sort_by_key(|check| schedule_rank(check.as_ref()));

    let mut config = config.clone();
    if let Err(error) = prepare_checks(&mut config, &runnable_checks, ledger, governor, false).await
    {
        return Err(dispatch_boundary_error(
            error,
            governor,
            &runnable_checks,
            results,
            skipped,
        ));
    }

    // Second pass: run checks in parallel, fire events as they complete.
    {
        use futures::stream::{FuturesUnordered, StreamExt};

        for check in &runnable_checks {
            on_event(CheckEvent::Started {
                name: check.name().to_string(),
            });
        }

        let config = Arc::new(config);
        let cache = Arc::new(cache);
        // Cargo checks share one target/ build lock, so they serialize on a
        // single-permit semaphore while non-cargo checks stay parallel (PV-17).
        // The governor bounds how many of them the machine runs at once; see
        // `admit_check` for why the two are taken in that order.
        let cargo_lock = Arc::new(Semaphore::new(1));
        let board = Arc::new(std::sync::Mutex::new(RunBoard::new(
            runnable_checks.iter().map(|c| c.name()),
        )));
        let on_event = &on_event;
        let completed = |result: &CheckResult| {
            on_event(CheckEvent::Completed {
                result: Box::new(result.clone()),
            });
        };
        let mut futs: FuturesUnordered<_> = runnable_checks
            .into_iter()
            .map(|check| {
                let config = Arc::clone(&config);
                let cache = Arc::clone(&cache);
                let cargo_lock = Arc::clone(&cargo_lock);
                let governor = Arc::clone(governor);
                let board = Arc::clone(&board);
                let queued_at = std::time::Instant::now();
                let queued_name = check.name().to_string();
                async move {
                    ledger.ensure_caller_valid()?;
                    let (started_at, _admission) =
                        admit_check(check.as_ref(), &cargo_lock, &governor, &board).await?;
                    // Re-observe AFTER waiting for both resource permits. A
                    // queued check must not start on a caller that drifted.
                    ledger
                        .verify_caller("before-check", Some(&queued_name))
                        .await?;
                    on_event(CheckEvent::Running {
                        name: queued_name.clone(),
                    });
                    let ((result, caller_verified), stopped) =
                        crate::governor::with_child_scope_observed(
                            Arc::clone(&governor),
                            &queued_name,
                            execute_live_check_verified(
                                check,
                                config.as_ref(),
                                cache.as_ref(),
                                Some(ledger),
                            ),
                        )
                        .await;
                    // The same classification as the headless dispatcher: a
                    // check the cancel cut short is never shown as completed.
                    let interrupted =
                        cut_short_by_cancel(stopped, caller_verified, governor.is_cancelled());
                    ledger.ensure_caller_valid()?;
                    if !interrupted {
                        record_completed_check(&result, ledger, queued_at, started_at);
                    }
                    Ok::<_, anyhow::Error>((queued_name, result, interrupted))
                }
            })
            .collect();

        // As in the headless dispatcher, keep live handles until the worker
        // finishes, including on refused admission. The board covers the
        // empty runnable set — with no futures left, its arm is disabled and a
        // `select!` would have nothing to wait on but the cancel.
        while !lock_board(&board).is_empty() {
            tokio::select! {
                biased;

                outcome = futs.next() => {
                    let Some(outcome) = outcome else {
                        if !lock_board(&board).is_empty() {
                            anyhow::bail!(
                                "check dispatcher exhausted with pending board rows: {:?}",
                                lock_board(&board).names_where(false)
                            );
                        }
                        break;
                    };
                    let (queued_name, result) = match outcome {
                        Ok((queued_name, result, false)) => (queued_name, result),
                        Ok((queued_name, result, true)) => {
                            let mut partials = std::collections::BTreeMap::new();
                            keep_cut_short_output(&mut partials, queued_name, &result, Some(ledger));
                            let settle_error = settle_cancelled_checks(governor, &mut futs, &board, &mut results, &mut partials, Some(ledger), completed).await;
                            return Err(checks_interrupted_from_board(&lock_board(&board), results, skipped, partials, settle_error));
                        }
                        Err(error) if crate::governor::is_cancellation(&error) => {
                            let mut partials = std::collections::BTreeMap::new();
                            let settle_error = settle_cancelled_checks(governor, &mut futs, &board, &mut results, &mut partials, Some(ledger), completed).await;
                            return Err(checks_interrupted_from_board(&lock_board(&board), results, skipped, partials, settle_error));
                        }
                        // As in the headless loop: an error in the same poll
                        // as the cancel decides the evidence's trust.
                        Err(error) if governor.cancellation_started() => {
                            let mut partials = std::collections::BTreeMap::new();
                            let _ = settle_cancelled_checks(governor, &mut futs, &board, &mut results, &mut partials, Some(ledger), completed).await;
                            return Err(checks_interrupted_from_board(&lock_board(&board), results, skipped, partials, Some(error)));
                        }
                        Err(error) => return Err(error),
                    };
                    lock_board(&board).finish(&queued_name);
                    completed(&result);
                    results.push(result);
                }

                _ = governor.cancelled() => {
                    let mut partials = std::collections::BTreeMap::new();
                    let settle_error = settle_cancelled_checks(governor, &mut futs, &board, &mut results, &mut partials, Some(ledger), completed).await;
                    return Err(checks_interrupted_from_board(&lock_board(&board), results, skipped, partials, settle_error));
                }
            }
        }
    }

    if let Err(error) = ledger.verify_caller("after-checks", None).await {
        return Err(dispatch_boundary_error(
            error,
            governor,
            &[],
            results,
            skipped,
        ));
    }
    Ok((results, skipped))
}

/// A skipped check identifies itself the way every other check does.
///
/// The id used to be a naive slug — a fourth copy of the normalisation
/// `crate::check_id` exists to be the canon of. It agrees with the alias table
/// for most names and silently disagrees for the aliased ones, so the same
/// configured gate appeared as `typescript` where it ran and as `tsc` where it
/// was skipped (likewise `cargo_check`/`cargo`, `vitest`/`tests`). Both ids
/// reach the artifacts — `REPORT.json.checks_skipped[]` and the skipped rows in
/// `PROVENANCE.json.checks[]` — so a consumer could not correlate a skip with
/// the gate it belongs to.
fn build_skipped_check(check: &dyn Check, reason: String) -> SkippedCheck {
    let name = check.name().to_string();
    let id = crate::check_id::check_id_from_name(&name);

    SkippedCheck { id, name, reason }
}

/// Replay a stored result, with the age of the entry it came from.
///
/// The age rides alongside rather than inside [`CheckResult`]: it is a property
/// of the cache entry, not of the check's verdict, and the artifacts derived
/// from a result must not start reporting it as one. The ledger is where it
/// belongs — "this gate did not run, and the answer it replayed is N seconds
/// old" is one fact about how the run resolved a task.
fn load_cached_result(
    check: &dyn Check,
    config: &Config,
    cache: &Cache,
) -> Option<(CheckResult, Option<u64>)> {
    let cache_key = check.cache_key(config)?;
    let cached = cache.get(check.name(), &cache_key)?;
    let output = cached.output.unwrap_or_default();
    let mut status = cached.status.parse::<CheckStatus>().unwrap();

    if matches!(status, CheckStatus::Passed | CheckStatus::Warnings) && has_tool_crash(&output) {
        status = CheckStatus::Error;
    }
    if !check.replays_cached(status) {
        return None;
    }

    Some((
        CheckResult {
            name: check.name().to_string(),
            status,
            duration: Duration::from_secs(0),
            output,
            cached: true,
            provenance: replayed_provenance(cached.provenance.as_deref()),
        },
        cached.age_secs,
    ))
}

/// Rebuild the provenance a cache hit is replaying.
///
/// The fastest runs are the cache hits, and they used to be the only ones with
/// no provenance at all — the audit trail went blank exactly where it was
/// cheapest to keep. The stored blob describes the ORIGINAL execution
/// (`started_at`/`finished_at`, `cwd`, `target_sha`, `tree_state` of the run
/// that populated the entry); `CheckResult::cached` is what marks the row as a
/// replay rather than a fresh execution.
///
/// Unreadable or absent blobs resolve to `None`: an entry written by an older
/// prview (no sidecar) or one whose schema has since changed replays with an
/// unknown provenance instead of panicking or failing the run.
fn replayed_provenance(stored: Option<&str>) -> Option<CheckProvenance> {
    serde_json::from_str(stored?).ok()
}

/// `CheckProvenance.command` for an execution that failed before any command
/// reported one (a timeout, a spawn failure). Explicit, so a consumer reading
/// the field sees an absence rather than a plausible-looking command line.
const NO_COMMAND_RECORDED: &str = "<no command recorded>";

/// Provenance for a test check whose scope decision selected nothing.
///
/// No process is spawned, so almost every field is honestly empty — but the row
/// is not. It carries the tree the decision was taken against and, in
/// `executed_scope`, the decision itself: [`scope::ExecutedScope::NothingSelected`].
/// That is the difference between "this suite has no test related to the change"
/// and "this check never ran, for reasons unknown", and everything downstream —
/// the ledger, the `scope` object in the pack, the merge policy — reads that
/// proof rather than inferring an empty selection from missing provenance.
///
/// `command` is the same [`NO_COMMAND_RECORDED`] literal the ledger already
/// understands as "no process", so an empty selection is recorded as a skip
/// rather than as a run that took no time.
///
/// `cwd_display` is passed in because each check renders its own working
/// directory its own way, and a skipped row must read like that check's
/// executed rows.
fn nothing_selected_provenance(
    check: &str,
    cwd: &Path,
    cwd_display: String,
    repo_root: &Path,
    started_at: String,
) -> CheckProvenance {
    CheckProvenance {
        command: NO_COMMAND_RECORDED.to_string(),
        tool_version: None,
        cwd: cwd_display,
        exit_code: None,
        started_at,
        finished_at: chrono::Local::now().to_rfc3339(),
        hard_fail_signatures: Vec::new(),
        cache_key: None,
        target_sha: None,
        tree_state: None,
        executed_scope: Some(scope::ExecutedScope::NothingSelected),
    }
    .with_scan_substrate(check, cwd, repo_root)
}

/// The directory a check WOULD have read, for an execution that ended in `Err`.
///
/// Resolved WITHOUT materialising anything: the shared snapshot is already on
/// disk, and a review whose target is the checked-out `HEAD` reads the repo root.
/// An off-HEAD run with no shared snapshot returns `None` — that check built its
/// own worktree, which is gone by the time the error surfaces, and inventing a
/// path for it would put a fabricated substrate in the manifest.
///
/// A cargo check does not run at the scan root: a workspace member, or a crate
/// the reviewed commit moved, sits in a subdirectory of it. That resolution is
/// shared with `plan_cargo_run` rather than approximated here, so the manifest
/// names the directory the command was actually headed for.
fn errored_check_scan_dir(name: &str, config: &Config) -> Option<std::path::PathBuf> {
    let scan_dir = if let Some(scan_dir) = &config.scan_dir_override {
        uses_shared_scan_dir(name).then(|| scan_dir.clone())?
    } else {
        matches!(review_substrate(config).ok()?, ReviewSubstrate::Ambient)
            .then(|| config.repo_root.clone())?
    };
    Some(match is_cargo_target_check(name) {
        true => cargo::planned_cargo_cwd(config, &scan_dir),
        false => scan_dir,
    })
}

/// Provenance for a check that errored: no command, but the substrate it was
/// about to read.
///
/// A timeout or a crash produces exactly the rows a reviewer most needs to place
/// — "which tree produced this error" — and those were the rows the manifest
/// left entirely null.
///
/// `command` is the command line when the error itself carries it — a
/// [`CommandTimedOut`] knows exactly what was running when it was stopped.
/// Any other error keeps the explicit [`NO_COMMAND_RECORDED`].
fn errored_check_provenance(
    name: &str,
    config: &Config,
    cache_key: Option<String>,
    output: &str,
    started_at: String,
    command: Option<&str>,
) -> Option<CheckProvenance> {
    let scan_dir = errored_check_scan_dir(name, config)?;
    Some(
        CheckProvenance {
            command: command.unwrap_or(NO_COMMAND_RECORDED).to_string(),
            tool_version: None,
            cwd: scan_dir.display().to_string(),
            exit_code: None,
            started_at,
            finished_at: chrono::Local::now().to_rfc3339(),
            hard_fail_signatures: find_hard_fail_signatures(output),
            cache_key,
            target_sha: None,
            tree_state: None,
            executed_scope: None,
        }
        .with_scan_substrate(name, &scan_dir, &config.repo_root),
    )
}

/// Record a check after admission, keyed on the tree its own provenance says it
/// was going to read.
///
/// `queued_at` is when the check entered the execution set and `started_at` when
/// the resource governor admitted it — the gap between them is time the check
/// spent waiting for the machine, which is exactly the fact a reader comparing
/// two runs of the same gate needs and cannot reconstruct from the duration.
fn record_completed_check(
    result: &CheckResult,
    ledger: &TaskLedger,
    queued_at: std::time::Instant,
    started_at: std::time::Instant,
) {
    let state = if result.status == CheckStatus::Skipped
        && result
            .provenance
            .as_ref()
            .is_some_and(|provenance| provenance.command == NO_COMMAND_RECORDED)
    {
        TaskState::Skipped {
            reason: result.output.clone(),
        }
    } else {
        // Some tools execute and inspect the substrate before deciding that
        // their own result is Skipped. Those remain honest live coverage; only
        // the explicit no-command provenance above proves pre-spawn failure.
        TaskState::Run {
            duration: result.duration,
        }
    };
    ledger.record(TaskEntry {
        key: TaskKey::new(
            &result.name,
            ledger_substrate(result.provenance.as_ref(), ledger),
        ),
        kind: TaskKind::Check,
        state,
        queued_at: Some(queued_at),
        started_at: Some(started_at),
    });
}

#[cfg(test)]
pub(crate) async fn execute_live_check(
    check: Box<dyn Check>,
    config: &Config,
    cache: &Cache,
    ledger: Option<&TaskLedger>,
) -> CheckResult {
    execute_live_check_verified(check, config, cache, ledger)
        .await
        .0
}

/// [`execute_live_check`], also saying whether the caller was verified after
/// the check ran. A run cancelled while that verification was still owed
/// cannot vouch for the result, so the dispatcher treats it as interrupted.
async fn execute_live_check_verified(
    check: Box<dyn Check>,
    config: &Config,
    cache: &Cache,
    ledger: Option<&TaskLedger>,
) -> (CheckResult, bool) {
    let mut caller_verified = false;
    let result = execute_live_check_inner(check, config, cache, ledger, &mut caller_verified).await;
    (result, caller_verified)
}

async fn execute_live_check_inner(
    check: Box<dyn Check>,
    config: &Config,
    cache: &Cache,
    ledger: Option<&TaskLedger>,
    caller_verified: &mut bool,
) -> CheckResult {
    let start = std::time::Instant::now();
    let started_at = chrono::Local::now().to_rfc3339();
    let name = check.name().to_string();
    let cache_key = check.cache_key(config);

    let initial_epoch = ledger.map(TaskLedger::snapshot_integrity_epoch);
    if let Some(ledger) = ledger {
        ledger
            .observe_snapshot_async("before-check", Some(&name))
            .await;
    }
    // The snapshot observation above awaited native work. Another running
    // check may have latched caller drift during that wait. Never cross the
    // execution seam after that latch; the dispatcher propagates its typed
    // fatal error before recording this internal, unstamped result.
    if let Some(ledger) = ledger
        && let Err(error) = ledger.ensure_caller_valid()
    {
        return CheckResult {
            name,
            status: CheckStatus::Error,
            duration: start.elapsed(),
            output: error.to_string(),
            cached: false,
            provenance: None,
        };
    }
    let (outcome, private_log) = capture_partial_log(check.run(config)).await;
    // The following observations may outlast the remaining settling time.
    // Save captured bytes before yielding. For a tool that already returned
    // a result, keep its bounded tail only until verification succeeds.
    let mut stopped = outcome
        .as_ref()
        .err()
        .and_then(|e| stopped_command(&name, e));
    let captured = private_log.or_else(|| stopped.as_mut()?.partial.take());
    let has_partial_log = captured.is_some();
    let mut provisional = false;
    if let Some(ledger) = ledger {
        if let Some(partial) = captured {
            ledger.record_partial_output(&name, partial);
        } else if let Ok(result) = &outcome
            && let Some(tail) = render_partial_text(&result.output, "the run was stopped")
        {
            ledger.record_partial_output(&name, tail);
            provisional = true;
        }
        ledger
            .observe_snapshot_async("after-check", Some(&name))
            .await;
    }
    // Any non-clean observation while this check was running makes its source
    // unsuitable for a cache entry under the original target key. Another
    // concurrent check can supply that observation; no writer is inferred.
    let caller_stable = if let Some(ledger) = ledger {
        ledger
            .verify_caller("after-check", Some(&name))
            .await
            .is_ok()
    } else {
        true
    };
    *caller_verified = caller_stable;
    if provisional
        && caller_stable
        && let Some(ledger) = ledger
    {
        ledger.clear_partial_output(&name);
    }
    let source_stable =
        caller_stable && initial_epoch == ledger.map(TaskLedger::snapshot_integrity_epoch);
    match outcome {
        Ok(mut result) => {
            if matches!(result.status, CheckStatus::Passed | CheckStatus::Warnings)
                && has_tool_crash(&result.output)
            {
                result.status = CheckStatus::Error;
            }

            // Never cache a runtime Skipped result. A check that RAN but
            // skipped (mypy: uv "failed to spawn" a missing binary; geiger: a
            // virtual workspace manifest) reflects an environmental/transient
            // setup gap, not a stable property of the source. Caching it under
            // the source-hash key (e.g. `mypy-<python_hash>`) would pin the
            // transient miss for the whole hash lifetime, so a later run with
            // the tool present still reports Skipped (PR #12 review #14).
            // Nor a result the cancellation cut short: a tool the cancel
            // killed exits like a real failure, and a check whose next command
            // the cancel refused never finished. Cached, either would be
            // replayed as a result by the very re-run an expired deadline asks
            // for. A tool that exited on its own before the cancel is genuine
            // and caches like any other.
            let cut_short = crate::governor::current_child_scope_stopped();
            if source_stable
                && !cut_short
                && !has_partial_log
                && ledger.is_none_or(|ledger| ledger.ensure_caller_valid().is_ok())
                && result.status != CheckStatus::Skipped
                && timed_out_limit_secs(&result).is_none()
                && !output_not_drained(&result)
                && check.replays_cached(result.status)
                && let Some(key) = cache_key.clone()
            {
                // Store the provenance next to the result so a later cache hit
                // can replay it. Serialization is best effort: a provenance that
                // cannot be encoded must never cost us the cached result itself.
                let provenance = result
                    .provenance
                    .as_ref()
                    .and_then(|prov| serde_json::to_string(prov).ok());
                // No writer authority exists during external Check::run.
                // The same run guard is scoped only over this synchronous API.
                let _output_scope = ledger.and_then(|ledger| ledger.output_scope(None));
                if let Err(e) = cache.set(
                    &name,
                    &key,
                    result.status.as_str(),
                    Some(&result.output),
                    provenance.as_deref(),
                ) {
                    eprintln!("  warning: cache write failed for {name}: {e}");
                }
            }

            result
        }
        Err(ref e) => {
            if let Some(stop) = stopped {
                let mut provenance = errored_check_provenance(
                    &name,
                    config,
                    cache_key,
                    &stop.output,
                    started_at,
                    Some(stop.command),
                );
                if let Some(provenance) = provenance.as_mut() {
                    provenance.exit_code = stop.exit_code;
                }
                return CheckResult {
                    name,
                    status: CheckStatus::Error,
                    duration: start.elapsed(),
                    output: stop.output,
                    cached: false,
                    provenance,
                };
            }
            let msg = e.to_string();
            // A missing/unlaunchable tool is a setup gap, not a quality failure,
            // so downgrade to Skipped to avoid poisoning the gate. EXCEPTION:
            // security tools stay loud (Error) — one that passed which::which()
            // at eligibility but then fails to spawn (broken/partial binary,
            // PATH change, TOCTOU) must not vanish silently.
            let status = if tool_unavailable_signature(&msg) && !is_security_check(&name) {
                CheckStatus::Skipped
            } else {
                CheckStatus::Error
            };
            let provenance =
                errored_check_provenance(&name, config, cache_key, &msg, started_at, None);
            CheckResult {
                name,
                status,
                duration: start.elapsed(),
                output: msg,
                cached: false,
                provenance,
            }
        }
    }
}

/// A stopped command has diagnostic output but no result to parse. The
/// dispatcher and checks that own private trees use the same classification.
struct StoppedCommand<'a> {
    output: String,
    command: &'a str,
    exit_code: Option<i32>,
    partial: Option<String>,
}

fn stopped_command<'a>(name: &str, error: &'a anyhow::Error) -> Option<StoppedCommand<'a>> {
    if let Some(timeout) = error.downcast_ref::<CommandTimedOut>() {
        let mut output = timed_out_output(timeout);
        let top = error.to_string();
        if top != timeout.to_string() {
            output.push_str(&format!("; {top}"));
        }
        let partial = render_captured_before_stop(&timeout.captured, "the time limit");
        if let Some(rendered) = &partial {
            let running = tests_still_running(rendered, 3);
            if !running.is_empty() {
                eprintln!(
                    "prview: {name} stopped at its {}s limit; still running when stopped: {}",
                    timeout.timeout_secs,
                    running.join(", ")
                );
            }
        }
        return Some(StoppedCommand {
            output,
            command: &timeout.command,
            exit_code: None,
            partial,
        });
    }
    if let Some(open) = error.downcast_ref::<crate::proc::OutputNotDrained>() {
        return Some(StoppedCommand {
            output: output_not_drained_output(open),
            command: &open.label,
            exit_code: open.status.code(),
            partial: render_captured_before_stop(&open.captured, "the output was abandoned"),
        });
    }
    let stopped = error.downcast_ref::<crate::proc::CapturedAtCancel>()?;
    Some(StoppedCommand {
        output: error.to_string(),
        command: &stopped.label,
        exit_code: None,
        partial: render_captured_before_stop(&stopped.captured, "the run was stopped"),
    })
}

fn format_status(status: CheckStatus) -> String {
    use colored::Colorize;
    match status {
        CheckStatus::Passed => "✓".green().to_string(),
        CheckStatus::Failed => "✗".red().to_string(),
        CheckStatus::Warnings => "⚠".yellow().to_string(),
        CheckStatus::Skipped => "○".dimmed().to_string(),
        CheckStatus::Error => "!".red().to_string(),
    }
}

/// Get checks supported by the detected profile.
///
/// Individual checks decide whether they can execute in the current run via
/// `Check::can_run`, which preserves explicit opt-out flows while keeping
/// canonical status outputs complete.
pub fn get_checks_for_profile(config: &Config) -> Vec<Box<dyn Check>> {
    let mut checks: Vec<Box<dyn Check>> = Vec::new();

    // Security scans are applicable to all profiles
    checks.push(Box::new(SemgrepCheck));

    match config.profile.kind {
        ProfileKind::Js => {
            checks.push(Box::new(TypeScriptCheck));
            checks.push(Box::new(ESLintCheck));
            checks.push(Box::new(StylelintCheck));
            checks.push(Box::new(VitestCheck));
        }
        ProfileKind::Rust => {
            checks.push(Box::new(CargoCheck));
            checks.push(Box::new(ClippyCheck));
            checks.push(Box::new(RustfmtCheck));
            checks.push(Box::new(CargoTestCheck));
            checks.push(Box::new(CargoAuditCheck));
            if config.security_full {
                checks.push(Box::new(CargoGeigerCheck));
            }
        }
        ProfileKind::Python => {
            checks.push(Box::new(RuffCheck));
            checks.push(Box::new(MypyCheck));
            checks.push(Box::new(PytestCheck));
        }
        ProfileKind::Mixed => {
            if config.profile.has_tsconfig {
                checks.push(Box::new(TypeScriptCheck));
            }
            if config.profile.has_package_json {
                checks.push(Box::new(ESLintCheck));
                checks.push(Box::new(StylelintCheck));
                checks.push(Box::new(VitestCheck));
            }
            if config.profile.has_cargo {
                checks.push(Box::new(CargoCheck));
                checks.push(Box::new(ClippyCheck));
                checks.push(Box::new(RustfmtCheck));
                checks.push(Box::new(CargoTestCheck));
                checks.push(Box::new(CargoAuditCheck));
                if config.security_full {
                    checks.push(Box::new(CargoGeigerCheck));
                }
            }
            if config.profile.runs_python_checks() {
                checks.push(Box::new(RuffCheck));
                checks.push(Box::new(MypyCheck));
                checks.push(Box::new(PytestCheck));
            }
        }
        ProfileKind::Generic => {}
    }

    checks
}

/// Hard failure signature patterns (Artifact Pack v1 spec)
const HARD_FAIL_SIGNATURES: &[(&str, &str)] = &[
    // Rust
    ("thread '", "Rust panic"),
    // Node
    ("unhandledpromiserejection", "Node unhandled rejection"),
    ("err_unhandled_rejection", "Node unhandled rejection"),
    // Python
    ("traceback (most recent call last):", "Python traceback"),
    // General
    ("segmentation fault", "Segfault"),
    ("addresssanitizer", "ASan"),
    ("ubsan:", "UBSan"),
    ("threadsanitizer", "TSan"),
    ("sigabrt", "SIGABRT"),
    ("sigsegv", "SIGSEGV"),
    ("fatal runtime error", "Fatal runtime error"),
    ("stack overflow", "Stack overflow"),
];

/// Detect tool crash indicators in combined output
pub fn has_tool_crash(output: &str) -> bool {
    !find_hard_fail_signatures(output).is_empty()
}

/// Cargo checks share one target/ build lock, so serialize them (PV-17).
fn is_cargo_target_check(name: &str) -> bool {
    matches!(
        name,
        "Cargo check" | "Clippy" | "Rustfmt" | "Cargo test" | "Cargo audit" | "Cargo geiger"
    )
}

/// Checks that resolve their scan directory through [`plan_check_run`] and so
/// benefit from the run-wide shared target snapshot (thread 1).
///
/// The cargo checks are listed too: they analyse the reviewed snapshot like
/// every other language check and only redirect their *build cache* away from
/// it (see `plan_cargo_run` in `checks::cargo`). Semgrep is the single opt-out —
/// it has an independent baseline planner, but exact-target runs still reuse the
/// dispatcher-owned override when one is available.
fn uses_shared_scan_dir(name: &str) -> bool {
    matches!(
        name,
        "Ruff"
            | "Mypy"
            | "Pytest"
            | "TypeScript"
            | "ESLint"
            | "Vitest"
            | "Stylelint"
            | "Cargo check"
            | "Clippy"
            | "Rustfmt"
            | "Cargo test"
            | "Cargo audit"
            | "Cargo geiger"
    )
}

/// The only discriminator for deciding which bytes a check must read.
///
/// `App::run` pins every resolved target, including the default local invocation,
/// so `pinned_target` alone cannot distinguish an exact review from an ambient
/// dirty-tree review. Entry intent can: explicit target, PR, remote, remote-only,
/// and CI invocations all ask for an immutable commit; ordinary target-less CLI,
/// TUI, and gate invocations ask for the live working tree.
/// A pin from an internal caller with no entry flags is ambient only when it is
/// verifiably the checked-out `HEAD`; a differing or unverifiable pin remains
/// exact so the old fail-loud pinned-target contract cannot regress.
///
/// This decision is deliberately independent of `scan_dir_override`. Cache and
/// eligibility run before the shared snapshot exists, while planners run after
/// it may exist; both sides must still classify the run identically.
#[derive(Debug, Clone)]
pub(crate) enum ReviewSubstrate {
    Ambient,
    ExactTarget(crate::git::ResolvedRef),
}

pub(crate) fn review_substrate(config: &Config) -> Result<ReviewSubstrate> {
    let exact_requested = config.target.is_some()
        || config.pr_number.is_some()
        || config.remote_mode
        || config.remote_only
        || matches!(config.execution_mode, crate::cli::ExecutionMode::Ci);

    if exact_requested {
        let target = match &config.pinned_target {
            Some(target) => target.clone(),
            None => crate::git::Repository::open(&config.repo_root)
                .context("cannot open repository for exact review target")?
                .resolve_target(config)
                .context("cannot resolve exact review target")?,
        };
        return Ok(ReviewSubstrate::ExactTarget(target));
    }

    // A pinned target with no explicit entry intent is the ordinary ambient
    // target only while it is verifiably the checked-out HEAD. A differing pin
    // is an internal exact-target caller; an unreadable repository cannot prove
    // ambient equivalence and therefore fails closed as exact too.
    if let Some(target) = &config.pinned_target {
        let is_head = crate::git::Repository::open(&config.repo_root)
            .and_then(|repo| repo.head_commit_id())
            .is_ok_and(|head| head == target.commit_id);
        if !is_head {
            return Ok(ReviewSubstrate::ExactTarget(target.clone()));
        }
    }

    Ok(ReviewSubstrate::Ambient)
}

/// Commit id for exact-target reads, including exact reviews of checked-out
/// `HEAD`. Ambient local reviews intentionally return `None`.
pub(crate) fn exact_target_commit(config: &Config) -> Result<Option<String>> {
    Ok(match review_substrate(config)? {
        ReviewSubstrate::Ambient => None,
        ReviewSubstrate::ExactTarget(target) => Some(target.commit_id),
    })
}

/// Materialise ONE target snapshot for the whole run, point `config` at it and
/// hand its ownership to the ledger (thread 1).
///
/// The snapshot used to be returned to a local binding in the dispatcher, which
/// meant it — and the reviewed tree it holds on disk — died when `run_all`'s
/// frame ended. Everything downstream of the checks (the context artifacts most
/// of all) therefore had no reviewed tree left to read and silently fell back to
/// the local checkout, which in a `--pr` run is a different revision entirely
/// (`PRV-CONTEXT-SNAPSHOT-PROVENANCE`). The ledger outlives the whole run, so
/// giving it the handle makes ONE snapshot the substrate of every stage instead
/// of just the gates.
///
/// A snapshot is materialised when a runnable check needs one or
/// [`review_substrate`] classifies the review as exact-target. An exact target
/// also requires planning even when no runnable gate needs the shared
/// directory. That second arm is not redundant: the gates are not the only
/// stage that reads the tree.
/// The context stage plans and produces the whole of `30_context` from
/// `ledger.scan_dir()`, so tying materialisation to the runnable set alone gave
/// back `PRV-CONTEXT-SNAPSHOT-PROVENANCE` through a quieter door — a run whose
/// complete applicable gate set has sound cache hits, or the fast remote-only
/// preset, where the snapshot-backed gates all skip and only semgrep (which
/// owns its worktree) remains. Both left the ledger with no scan
/// dir, and the context commands then read the operator's local checkout while
/// the diffs and the gate described the PR's commit. An all-cacheable `--pr`
/// run therefore pays for one `git worktree` it does not strictly need for its
/// gates: a correct pack is worth more than a saved checkout.
///
/// Nothing is installed (`scan_dir_override` stays unset, the ledger keeps no
/// snapshot) only when the run is ambient and no runnable check
/// wants a shared directory. An ambient local run that reaches the planner may
/// install the repo root as its override; an exact same-`HEAD` run installs a
/// snapshot. Once a snapshot is required, creation failure is terminal:
/// per-check snapshots do not give later artifact stages a verified tree and
/// would permit one pack to mix the reviewed target with the operator's
/// checkout.
fn share_target_snapshot(
    config: &mut Config,
    runnable_checks: &[Box<dyn Check>],
    ledger: &TaskLedger,
) -> Result<()> {
    share_target_snapshot_with(config, runnable_checks, ledger, plan_check_run)
}

fn share_target_snapshot_with(
    config: &mut Config,
    runnable_checks: &[Box<dyn Check>],
    ledger: &TaskLedger,
    planner: impl FnOnce(&Config) -> Result<CheckPlan>,
) -> Result<()> {
    let wanted_by_a_gate = runnable_checks
        .iter()
        .any(|c| uses_shared_scan_dir(c.name()));
    if !wanted_by_a_gate && matches!(review_substrate(config)?, ReviewSubstrate::Ambient) {
        return Ok(());
    }
    let plan = planner(config).context("failed to materialize shared review snapshot")?;
    config.scan_dir_override = Some(plan.scan_dir.clone());
    // The run-wide substrate is the tree identity of the shared scan dir, with
    // no per-command scaffolding judgement: a check that ran reports its own,
    // finer provenance and overrides this in `ledger_substrate`.
    //
    // The empty `consumable` list is the honest reading of a run-wide claim, and
    // it is what keeps a gate-less run truthful: `create_worktree_snapshot` links
    // `node_modules` into every snapshot regardless of who will run there, but
    // "this tree carries a link" is not "this run consumed one". With no command
    // to name, nothing here can consume anything, so the run-wide substrate is
    // `snapshot` — never `snapshot-borrowed-deps`. A command that DOES resolve
    // through the link (a JS gate, the context stage's `tsc` trace) reports that
    // for itself via `consumable_scaffolding`.
    //
    // Installing it also adopts the first pass's skips and cache replays, which
    // were necessarily decided before this point — the first pass is what
    // produces the runnable set — and so were recorded under an unknown
    // substrate. Those entries DO name a tool, so each is re-keyed on that tool's
    // own reading of this tree rather than on the run-wide claim: the ESLint skip
    // of a JS repo has to land on the key the context stage will later compute
    // for ESLint, or the dedup misses it and lints the whole tree again.
    let run_wide: SubstrateKey =
        resolve_scan_substrate(&plan.scan_dir, &config.repo_root, &[]).into();
    let per_tool = adopted_substrate(
        plan.scan_dir.clone(),
        config.repo_root.clone(),
        run_wide.clone(),
    );
    ledger.set_substrate_keyed(run_wide, &per_tool);
    // App::run may already have materialised this exact snapshot to detect
    // the reviewed profile before check selection. A reused plan owns no new
    // snapshot; replacing the ledger's owner with None would remove the tree
    // while checks and artifacts still read it.
    if let Some(snapshot) = plan._snapshot {
        ledger.set_shared_snapshot(Some(snapshot));
    }
    Ok(())
}

/// Decide the run's test scope at the first moment it can be decided, and
/// install it where both the checks and the artifacts will read it.
///
/// WHY HERE. Two facts have to be true before a selection can be trusted, and
/// they become true at different times. The change set exists long before the
/// checks (it is captured with the pinned diff range), but WHICH TREE the
/// checks read is settled by [`share_target_snapshot`] a few lines above: a
/// pinned target does not always mean a snapshot, because when the reviewed
/// target IS the checked-out `HEAD` the gates are handed the repository root
/// and the operator's uncommitted work becomes part of what they compile.
/// Deciding earlier would mean guessing that; deciding later — where both
/// dispatchers used to — is after the commands have already run, which is
/// exactly the gap this cut closes.
///
/// WHY TWICE. `config.test_scope` is the checks' copy: they receive nothing but
/// a `Config`. `ledger.test_scope()` is the ARTIFACTS' copy, because the ledger
/// outlives this frame while the cloned check config does not. Both are written
/// from the same value in the same statement, so they cannot describe different
/// decisions.
///
/// WHY THE GUARD. `resolve_run_scope` spawns `cargo metadata`. With no check in
/// the runnable set that owns a test scope, that subprocess would compute an
/// answer nobody reads — precisely the disproportionate work this contract
/// exists to remove.
async fn install_run_scope(
    config: &mut Config,
    runnable_checks: &[Box<dyn Check>],
    ledger: &TaskLedger,
) {
    if !config.allow_project_execution {
        return;
    }
    if !runnable_checks
        .iter()
        .any(|check| scope::owns_test_scope(check.name()))
    {
        return;
    }
    let reviewed_tree = scope::ReviewedTree::resolve(
        &config.repo_root,
        ledger.scan_dir(),
        ledger
            .resolved_substrate()
            .and_then(|substrate| substrate.tree_state),
        config.operator_worktree_clean,
    );
    let decisions = scope::resolve_run_scope(config, &reviewed_tree).await;
    config.test_scope = Some(decisions.clone());
    ledger.set_test_scope(decisions);
}

/// How each tool reads `scan_dir`, for re-keying the entries decided before the
/// run knew which tree it was reading.
///
/// One `git status` per distinct resolved path set, not per entry. The run-wide
/// resolution seeds the empty set; repeated display-name/id aliases reuse the
/// same static slice and therefore the same substrate result.
fn adopted_substrate(
    scan_dir: PathBuf,
    repo_root: PathBuf,
    run_wide: SubstrateKey,
) -> impl Fn(&str) -> SubstrateKey {
    let cache: std::cell::RefCell<HashMap<&'static [&'static str], SubstrateKey>> =
        std::cell::RefCell::new(HashMap::from([(NOTHING_CONSUMABLE, run_wide)]));

    move |tool| {
        let consumable = consumable_scaffolding(tool);
        if let Some(known) = cache.borrow().get(consumable) {
            return known.clone();
        }
        let resolved: SubstrateKey =
            resolve_scan_substrate(&scan_dir, &repo_root, consumable).into();
        cache.borrow_mut().insert(consumable, resolved.clone());
        resolved
    }
}

/// The answer [`consumable_scaffolding`] gives a tool that reads none of
/// prview's dependency links — and the key the run-wide substrate is cached
/// under, since that is resolved the same way.
const NOTHING_CONSUMABLE: &[&str] = &[];

/// Security checks stay loud: a spawn failure here is NOT downgraded to Skipped
/// (PV-01), so a broken or half-installed security tool can't silently vanish
/// from the gate. They pass which::which() at eligibility, but a runtime spawn
/// failure (broken/partial binary, PATH change, TOCTOU) must still surface.
pub(crate) fn is_security_check(name: &str) -> bool {
    matches!(name, "Semgrep scan" | "Cargo audit" | "Cargo geiger")
}

fn slow_check_notice(
    running_secs: u64,
    active_names: &[&str],
    caps: crate::config::CommandCaps,
) -> String {
    let limit = if caps.is_unbounded() {
        "No per-command time limit applies (--no-deadline)."
    } else {
        "Each check has its own timeout."
    };
    format!(
        "Still running after {running_secs}s: {}. {limit} Press Ctrl-C to abort.",
        active_names.join(", ")
    )
}

/// The running time at which notice number `index` is due: the fixed
/// thresholds first, then one more every last-threshold interval for as long
/// as something is still running.
fn slow_notice_threshold(index: usize, thresholds: &[u64]) -> u64 {
    match thresholds.get(index) {
        Some(&threshold) => threshold,
        None => {
            let last = thresholds.last().copied().unwrap_or(900);
            let beyond = (index + 1 - thresholds.len()) as u64;
            last.saturating_add(last.saturating_mul(beyond))
        }
    }
}

/// The lines of `output` that are not part of a complete JSON document.
///
/// Tools such as `cargo audit --json` and `semgrep --json` print their RESULT as
/// JSON on stdout. Advisory titles, rule messages and scanned code inside that
/// document are data about the reviewed project — "Stack overflow in
/// `Url::origin()`" is a vulnerability title, not a crash of the auditor. A real
/// crash is never inside a well-formed document: the runtime prints it as plain
/// text (usually on stderr), and a document cut short by one ends in a syntax
/// error at the point the crash text begins, so that text stays visible here.
///
/// A document is recognised only where a line starts with `{` or `[` and the
/// whole value parses, with nothing but whitespace after it on its last line —
/// `[1] thread 'main' panicked` is text, not data. A value that runs to the end
/// of the output without closing is truncated data and is skipped too: crash
/// text after it would have made the parse fail before the end instead.
fn lines_outside_json_documents(output: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut offset = 0;
    while offset < output.len() {
        let rest = &output[offset..];
        let line_len = rest.find('\n').map_or(rest.len(), |idx| idx + 1);
        let line = &rest[..line_len];
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        let body = &line[indent..];
        if body.starts_with('{') || body.starts_with('[') {
            let start = offset + indent;
            let mut stream = serde_json::Deserializer::from_str(&output[start..])
                .into_iter::<serde::de::IgnoredAny>();
            match stream.next() {
                Some(Ok(_)) => {
                    let end = start + stream.byte_offset();
                    let tail = &output[end..];
                    let tail_line = &tail[..tail.find('\n').unwrap_or(tail.len())];
                    if tail_line.trim().is_empty() {
                        offset = end + tail_line.len();
                        if output[offset..].starts_with('\n') {
                            offset += 1;
                        }
                        continue;
                    }
                }
                Some(Err(err)) if err.is_eof() => break,
                _ => {}
            }
        }
        lines.push(line.trim_end_matches(['\n', '\r']));
        offset += line_len;
    }
    lines
}

/// Find all matching hard failure signatures in output.
///
/// Only text outside the tool's structured JSON output is searched: see
/// [`lines_outside_json_documents`].
pub fn find_hard_fail_signatures(output: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in lines_outside_json_documents(output) {
        let trimmed = line.trim_start();
        if trimmed.starts_with("test ") {
            continue;
        }

        let lower = trimmed.to_ascii_lowercase();
        for &(pattern, label) in HARD_FAIL_SIGNATURES {
            let matched = if pattern == "thread '" {
                lower.contains("panic") && lower.contains(pattern)
            } else {
                lower.contains(pattern)
            };

            if matched && !found.iter().any(|existing| existing == label) {
                found.push(label.to_string());
            }
        }
    }
    found
}

/// True when prview's OWN process-runner error string indicates the tool binary
/// could not be launched (ENOENT on spawn) — e.g.
/// "Failed to run mypy: No such file or directory (os error 2)". Safe ONLY for
/// prview-generated error strings, where a match reliably means a spawn failure.
/// Do NOT run this against raw tool output: a tool legitimately prints
/// "no such file or directory" in its own diagnostics — use
/// `tool_spawn_failure_in_output` for that case.
pub fn tool_unavailable_signature(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("no such file or directory")
        || lower.contains("failed to spawn")
        || lower.contains("command not found")
        || lower.contains("program not found")
        || lower.contains("cannot find the file specified")
}

/// True when RAW TOOL OUTPUT shows a launcher could not spawn the requested tool.
/// Matches only markers a tool never emits in its own diagnostics — uv's
/// "failed to spawn" and a shell "command not found". A bare
/// "no such file or directory" is deliberately NOT matched here: tools print it
/// in genuine diagnostics, and matching it would turn a real failure into an
/// invisible pass (a tool-output false positive).
pub fn tool_spawn_failure_in_output(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("failed to spawn") || lower.contains("command not found")
}

/// Build provenance from a command execution
pub struct ProvenanceBuilder<'a> {
    /// The check's own [`Check::name`] — decides which dependency links the
    /// substrate classification may hold against this run (see
    /// [`consumable_scaffolding`]).
    pub check: &'a str,
    pub cmd: &'a str,
    pub args: &'a [&'a str],
    pub cwd: &'a Path,
    /// Repo root of the run. Classifies the substrate `cwd` sits on, and is the
    /// base for the repo-relative `cwd` rendering.
    pub repo_root: &'a Path,
    /// The command's exit status, or `None` when it never produced one — a
    /// timeout, or a run abandoned after the tree had already been read. Absent
    /// is not the same as absent provenance: the substrate was still scanned,
    /// and a row of nulls would claim otherwise.
    pub exit_code: Option<i32>,
    pub combined_output: &'a str,
    pub started_at: &'a str,
    pub finished_at: &'a str,
    pub cache_key: Option<String>,
}

impl ProvenanceBuilder<'_> {
    /// Record `cwd` verbatim (absolute path as the command saw it).
    pub fn build(self) -> CheckProvenance {
        let cwd = self.cwd.display().to_string();
        self.build_with_cwd_display(cwd)
    }

    /// Record `cwd` relative to the repo root (`[external]/…` when the command
    /// ran outside it, e.g. in a target snapshot).
    pub fn build_repo_relative_cwd(self) -> CheckProvenance {
        let cwd =
            crate::paths::normalize_path_display(&self.cwd.display().to_string(), self.repo_root);
        self.build_with_cwd_display(cwd)
    }

    fn build_with_cwd_display(self, cwd_display: String) -> CheckProvenance {
        CheckProvenance {
            command: format!("{} {}", self.cmd, self.args.join(" ")),
            tool_version: None,
            cwd: cwd_display,
            exit_code: self.exit_code,
            started_at: self.started_at.to_string(),
            finished_at: self.finished_at.to_string(),
            hard_fail_signatures: find_hard_fail_signatures(self.combined_output),
            cache_key: self.cache_key,
            target_sha: None,
            tree_state: None,
            executed_scope: None,
        }
        .with_scan_substrate(self.check, self.cwd, self.repo_root)
    }
}

/// Marker embedded in a command-timeout error. Shared so callers that detect a
/// timeout (e.g. cargo geiger's Skipped downgrade) match against one source of
/// truth instead of coupling to free text that a reword could silently break.
const TIMEOUT_MARKER: &str = "timed out after";

/// Build the error for a command that exceeded its timeout. Production
/// timeouts are a [`CommandTimedOut`] carrying the full command line; this is
/// the same message for tests that only know the program.
#[cfg(test)]
fn timeout_error(cmd: &str, timeout_secs: u64) -> anyhow::Error {
    anyhow::Error::new(CommandTimedOut {
        program: cmd.to_string(),
        command: cmd.to_string(),
        timeout_secs,
        captured: crate::proc::CapturedBeforeStop::default(),
    })
}

/// How much of a stopped command's output a log keeps: the tail, because the
/// end is where a stuck command says what it was doing.
pub(crate) const PARTIAL_OUTPUT_LIMIT_BYTES: usize = 256 * 1024;

/// The tail of `bytes` as text: at most `limit` bytes, starting on a UTF-8
/// character boundary, invalid sequences replaced, and the number of bytes
/// left out stated rather than hidden.
fn partial_tail(bytes: &[u8], limit: usize) -> String {
    if bytes.len() <= limit {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut start = bytes.len() - limit;
    // Never start inside a multi-byte character: skip its continuation bytes.
    let boundary = bytes[start..]
        .iter()
        .take(3)
        .take_while(|byte| (**byte & 0b1100_0000) == 0b1000_0000)
        .count();
    start += boundary;
    format!(
        "[... {start} earlier bytes omitted ...]\n{}",
        String::from_utf8_lossy(&bytes[start..])
    )
}

/// A stopped command's output for its log, or `None` when it printed nothing.
///
/// Each stream gets half the budget and keeps its tail. The heading says what
/// this is — output captured before the stop, partial, not a result — so no
/// reader mistakes it for the outcome of a finished command.
pub(crate) fn render_captured_before_stop(
    captured: &crate::proc::CapturedBeforeStop,
    stopped_by: &str,
) -> Option<String> {
    render_partial_streams(&captured.stdout, &captured.stderr, stopped_by)
}

fn render_partial_streams(stdout: &[u8], stderr: &[u8], stopped_by: &str) -> Option<String> {
    if stdout.is_empty() && stderr.is_empty() {
        return None;
    }
    let half = PARTIAL_OUTPUT_LIMIT_BYTES / 2;
    let mut rendered = String::new();
    for (stream, bytes) in [("stdout", stdout), ("stderr", stderr)] {
        if bytes.is_empty() {
            continue;
        }
        rendered.push_str(&format!(
            "--- {stream} captured before {stopped_by} (partial output, not a result) ---\n"
        ));
        rendered.push_str(&partial_tail(bytes, half));
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
    }
    Some(rendered)
}

/// [`render_captured_before_stop`] for output a check already holds as text —
/// the output of a tool the run's cancellation killed.
pub(crate) fn render_partial_text(text: &str, stopped_by: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let mut rendered =
        format!("--- output captured before {stopped_by} (partial output, not a result) ---\n");
    rendered.push_str(&partial_tail(text.as_bytes(), PARTIAL_OUTPUT_LIMIT_BYTES));
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Some(rendered)
}

/// Rust tests the libtest harness reported as running for over 60 seconds that
/// had not reported a result by the time the output stops: still running when
/// the command was stopped. At most `max` names, in the order reported.
///
/// "Still running when stopped", never "hung": libtest only says a test is
/// slow, and a slow test is not a stuck one.
pub(crate) fn tests_still_running(output: &str, max: usize) -> Vec<String> {
    let mut running: Vec<String> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("test ") else {
            continue;
        };
        if let Some(name) = rest.strip_suffix(" has been running for over 60 seconds") {
            if !running.iter().any(|known| known == name) {
                running.push(name.to_string());
            }
        } else if let Some((name, _)) = rest.split_once(" ... ") {
            running.retain(|known| known != name);
        }
    }
    running.truncate(max);
    running
}

/// Whether an error is a command timeout produced by [`timeout_error`].
pub fn is_timeout_error(err: &anyhow::Error) -> bool {
    err.to_string().contains(TIMEOUT_MARKER)
}

/// A check command stopped at its time limit.
///
/// Typed so the error path can still name the command that was running and
/// the limit it hit: a timeout is a run that produced no result, and a row
/// reading `<no command recorded>` with no exit code looked like a check that
/// never started.
#[derive(Debug)]
pub struct CommandTimedOut {
    /// The program, as in [`timeout_error`]'s message.
    pub program: String,
    /// The full command line, rendered like [`ProvenanceBuilder`] renders it.
    pub command: String,
    pub timeout_secs: u64,
    /// What the command printed before it was stopped. Shown in the check's
    /// log, labelled as partial; never parsed and never part of the result.
    pub captured: crate::proc::CapturedBeforeStop,
}

impl std::fmt::Display for CommandTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} {}s",
            self.program, TIMEOUT_MARKER, self.timeout_secs
        )
    }
}

impl std::error::Error for CommandTimedOut {}

/// The words a timed-out check's output starts with, after the limit.
const NO_RESULT: &str = "no result";

/// The output recorded for a check whose command hit its time limit.
fn timed_out_output(timeout: &CommandTimedOut) -> String {
    format!(
        "{TIMEOUT_MARKER} {}s, {NO_RESULT}: `{}`",
        timeout.timeout_secs, timeout.command
    )
}

/// The time limit a check hit, when its command timed out and it has no
/// result. Read from the output [`execute_live_check`] records, so every
/// consumer (policy reason, root cause, result.json) agrees on one fact.
pub fn timed_out_limit_secs(result: &CheckResult) -> Option<u64> {
    if result.status != CheckStatus::Error {
        return None;
    }
    let rest = result
        .output
        .strip_prefix(TIMEOUT_MARKER)?
        .strip_prefix(' ')?;
    let (secs, tail) = rest.split_once("s, ")?;
    tail.starts_with(NO_RESULT).then_some(())?;
    secs.parse().ok()
}

/// The words a check's output starts with when its tool exited but its output
/// stayed open (see [`crate::proc::OutputNotDrained`]).
const OUTPUT_NOT_DRAINED_MARKER: &str = "exited but its output stayed open";

/// The output recorded for a check whose tool exited with its output still
/// held open by an escaped process.
fn output_not_drained_output(not_drained: &crate::proc::OutputNotDrained) -> String {
    format!(
        "{OUTPUT_NOT_DRAINED_MARKER} ({}; held by a process outside its tree), {NO_RESULT}: `{}`",
        not_drained.status, not_drained.label
    )
}

/// Whether `result` is a check whose tool exited with its output still held
/// open, so its log carries the partial output like a timeout's.
pub fn output_not_drained(result: &CheckResult) -> bool {
    result.status == CheckStatus::Error && result.output.starts_with(OUTPUT_NOT_DRAINED_MARKER)
}

/// Helper to run a command with timeout
pub async fn run_command(cmd: &str, args: &[&str], cwd: &Path) -> Result<Output> {
    run_command_with_timeout(cmd, args, cwd, CHECK_TIMEOUT_SECS).await
}

/// Helper to run a command with custom timeout
pub async fn run_command_with_timeout(
    cmd: &str,
    args: &[&str],
    cwd: &Path,
    timeout_secs: u64,
) -> Result<Output> {
    run_command_with_timeout_and_env(cmd, args, cwd, timeout_secs, &[]).await
}

/// Helper to run a command with extra environment variables.
///
/// `env` is applied to the child ONLY — the parent process environment is never
/// mutated, so a per-check override (cargo's `CARGO_TARGET_DIR`) cannot leak
/// into concurrently running checks.
pub async fn run_command_with_env(
    cmd: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(String, String)],
) -> Result<Output> {
    run_command_with_timeout_and_env(cmd, args, cwd, CHECK_TIMEOUT_SECS, env).await
}

/// Run a Git-aware scanner in its actual cwd, without inherited repository
/// selectors redirecting its nested Git processes into the operator checkout.
pub(crate) async fn run_command_without_git_context(
    cmd: &str,
    args: &[&str],
    cwd: &Path,
    timeout_secs: u64,
) -> Result<Output> {
    let mut command = Command::new(cmd);
    command.args(args).current_dir(cwd);
    crate::git::cmd::remove_git_context(command.as_std_mut());
    capture_check_command(command, cmd, timeout_secs).await
}

/// Helper to run a command with custom timeout and extra environment variables.
pub async fn run_command_with_timeout_and_env(
    cmd: &str,
    args: &[&str],
    cwd: &Path,
    timeout_secs: u64,
    env: &[(String, String)],
) -> Result<Output> {
    let mut command = Command::new(cmd);
    command.args(args).current_dir(cwd);
    for (key, value) in env {
        command.env(key, value);
    }
    capture_check_command(command, cmd, timeout_secs).await
}

async fn capture_check_command(command: Command, cmd: &str, timeout_secs: u64) -> Result<Output> {
    // Shared rails (stdin-null, kill_on_drop, own process group) + concurrent
    // output drain + group-SIGKILL on timeout live in crate::proc.
    let command_line = std::iter::once(cmd.to_string())
        .chain(
            command
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned()),
        )
        .collect::<Vec<_>>()
        .join(" ");
    let not_drained_label = command_line.clone();
    let result = crate::proc::run_capture_with_timeout_keeping_partial(
        command,
        Duration::from_secs(timeout_secs),
        cmd,
        |captured| {
            anyhow::Error::new(CommandTimedOut {
                program: cmd.to_string(),
                command: command_line,
                timeout_secs,
                captured,
            })
        },
    )
    .await
    .map_err(
        |error| match error.downcast::<crate::proc::OutputNotDrained>() {
            // Name the full command line, as a timeout does.
            Ok(mut not_drained) => {
                not_drained.label = not_drained_label;
                anyhow::Error::new(not_drained)
            }
            Err(error) => error,
        },
    );
    // A caller such as workspace discovery can translate a command error
    // before it reaches the dispatcher. Preserve its streams here while
    // passing the original typed error back to that caller.
    let output = result.inspect_err(|error| {
        let captured = if let Some(timeout) = error.downcast_ref::<CommandTimedOut>() {
            Some((&timeout.captured, "the time limit"))
        } else if let Some(open) = error.downcast_ref::<crate::proc::OutputNotDrained>() {
            Some((&open.captured, "the output was abandoned"))
        } else {
            error
                .downcast_ref::<crate::proc::CapturedAtCancel>()
                .map(|stop| (&stop.captured, "the run was stopped"))
        };
        if let Some((bytes, reason)) = captured
            && let Some(partial) = render_captured_before_stop(bytes, reason)
        {
            save_partial_log(partial);
        }
    })?;
    // Both readers may have finished by the time the cancellation is
    // observed. A killed tool then returns an ordinary process exit, and a
    // check such as Semgrep can summarize just one diagnostic. Save both
    // streams before the check gets a chance to discard either one.
    if crate::governor::current_child_scope_stopped()
        && let Some(partial) =
            render_partial_streams(&output.stdout, &output.stderr, "the run was stopped")
    {
        save_partial_log(partial);
    }
    Ok(output)
}

/// One JS tool run, carrying the binary that was actually spawned.
///
/// The executed path is RETURNED rather than re-derived, because provenance
/// used to be reconstructed from `which::which("pnpm")` at each call site while
/// this runner had already stopped using a package-manager launcher. It
/// executes `<cwd>/node_modules/.bin/<tool>` and nothing else, so every
/// published `pnpm exec eslint …` / `npx eslint …` named a command that never
/// ran — in the one change whose subject is truthful provenance.
pub struct JsRun {
    /// The program handed to the OS, exactly as it was spawned.
    pub program: std::path::PathBuf,
    pub output: Output,
}

impl JsRun {
    /// The provenance `command` for this run: the executed binary, then the
    /// arguments it received.
    pub fn command(&self, args: &[&str]) -> String {
        let mut command = self.program.display().to_string();
        for arg in args {
            command.push(' ');
            command.push_str(arg);
        }
        command
    }
}

/// Run the exact local JS binary selected by eligibility and snapshot overlay.
pub async fn run_js_command(tool: &str, args: &[&str], cwd: &Path) -> Result<JsRun> {
    run_js_command_with_timeout(tool, args, cwd, CHECK_TIMEOUT_SECS).await
}

/// Run a resolved JS tool with a custom timeout (for tests).
///
/// A missing binary is rejected before spawn. Falling back to `pnpm exec` or
/// `npx` here would create a second resolver after eligibility and could publish
/// a launcher-level "command not found" as a check result.
pub async fn run_js_command_with_timeout(
    tool: &str,
    args: &[&str],
    cwd: &Path,
    timeout_secs: u64,
) -> Result<JsRun> {
    let bin_path = cwd.join("node_modules/.bin").join(tool);
    #[cfg(unix)]
    if std::fs::metadata(&bin_path).is_ok_and(|metadata| {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.is_file() && metadata.permissions().mode() & 0o111 == 0
    }) {
        anyhow::bail!(
            "resolved JS tool is not executable before spawn: {}",
            bin_path.display()
        );
    }
    let bin = local_js_bin(tool, cwd).with_context(|| {
        format!(
            "resolved JS tool disappeared before spawn: {}",
            bin_path.display()
        )
    })?;
    let program = bin.to_string_lossy().into_owned();
    let output = run_command_with_timeout(&program, args, cwd, timeout_secs).await?;
    Ok(JsRun {
        program: bin,
        output,
    })
}

/// Resolve a JS tool to a directly-runnable local binary, bypassing npx.
///
/// A resolved `node_modules/.bin/<tool>` is an unambiguous local exec with no
/// launcher, registry consult, or prompt. Returns `None` when that exact path
/// cannot be executed (PR #12 review #15/#17).
pub fn local_js_bin(tool: &str, cwd: &Path) -> Option<std::path::PathBuf> {
    let bin = cwd.join("node_modules/.bin").join(tool);
    let metadata = std::fs::metadata(&bin).ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some(bin)
}

/// Check if a JS tool is available in node_modules
pub fn js_tool_available(tool: &str, cwd: &Path) -> bool {
    local_js_bin(tool, cwd).is_some()
}

/// Why a JS tool cannot run on the substrate this review requested.
///
/// Exact eligibility first resolves the tool in the reviewed commit (following
/// target-owned symlinks), then considers an ambient tool only as a borrow
/// candidate. Ambient eligibility reads only the live checkout. Execution uses
/// the same concrete `node_modules/.bin/<tool>` path and fails before spawn if
/// that path disappears.
pub(crate) fn js_tool_unavailable_reason(tool: &str, config: &Config) -> Option<String> {
    let candidate_in_target = match review_substrate(config) {
        Ok(ReviewSubstrate::ExactTarget(target)) => !matches!(
            crate::git::commit_path_resolution(
                &config.repo_root,
                &target.commit_id,
                &js_tool_relative_path(tool),
            ),
            crate::git::CommitPathResolution::Missing
        ),
        Ok(ReviewSubstrate::Ambient) | Err(_) => false,
    };
    js_tool_unavailable_reason_with(
        tool,
        config,
        js_tool_available(tool, &config.repo_root),
        candidate_in_target,
        cfg!(unix),
    )
}

fn js_tool_relative_path(tool: &str) -> PathBuf {
    Path::new("node_modules/.bin").join(tool)
}

fn js_tool_unavailable_reason_with(
    tool: &str,
    config: &Config,
    available_in_operator_checkout: bool,
    candidate_in_target: bool,
    snapshot_dependency_links_supported: bool,
) -> Option<String> {
    match review_substrate(config) {
        Ok(ReviewSubstrate::Ambient) if available_in_operator_checkout => None,
        Ok(ReviewSubstrate::Ambient) => Some(format!(
            "tool not installed (node_modules/.bin/{tool} is missing)"
        )),
        Ok(ReviewSubstrate::ExactTarget(_)) if candidate_in_target => None,
        Ok(ReviewSubstrate::ExactTarget(_)) if !available_in_operator_checkout => Some(format!(
            "tool not installed in reviewed target or operator checkout (node_modules/.bin/{tool} is missing)"
        )),
        Ok(ReviewSubstrate::ExactTarget(_)) if !snapshot_dependency_links_supported => {
            Some(format!(
                "tool unavailable for exact-target snapshot: borrowing node_modules is unsupported on this platform ({tool})"
            ))
        }
        Err(error) => Some(format!("exact review target unavailable: {error:#}")),
        Ok(ReviewSubstrate::ExactTarget(_)) => None,
    }
}

/// A resolved plan for running a check.
pub struct CheckPlan {
    /// Directory to run the check command in.
    pub scan_dir: std::path::PathBuf,
    /// Ephemeral worktree snapshot, kept alive until the check finishes.
    pub _snapshot: Option<crate::git::WorktreeSnapshot>,
}

/// Plan check execution path. Exact-target reviews use an ephemeral worktree
/// snapshot even when the resolved commit equals checked-out `HEAD`; only the
/// default target-less local review scans the working tree in place.
///
/// When the dispatcher has already materialised ONE shared snapshot for the run
/// (`config.scan_dir_override`), reuse its directory instead of creating a
/// per-check worktree. The dispatcher owns and keeps that snapshot alive, so the
/// returned plan carries no snapshot of its own — avoiding N concurrent
/// `git worktree add/remove` calls (one per check) that contend on the git index
/// lock and re-check-out the whole tree repeatedly.
pub fn plan_check_run(config: &Config) -> Result<CheckPlan> {
    if let Some(scan_dir) = &config.scan_dir_override {
        crate::git::WorktreeSnapshot::ensure_checkout_complete(scan_dir)?;
        return Ok(CheckPlan {
            scan_dir: scan_dir.clone(),
            _snapshot: None,
        });
    }

    let repo_root = config.repo_root.clone();
    let target = match review_substrate(config)? {
        ReviewSubstrate::Ambient => {
            return Ok(CheckPlan {
                scan_dir: repo_root,
                _snapshot: None,
            });
        }
        ReviewSubstrate::ExactTarget(target) => target,
    };

    let snapshot = crate::git::create_worktree_snapshot(&repo_root, &target.commit_id)?;
    crate::git::WorktreeSnapshot::ensure_checkout_complete(&snapshot.worktree_path)?;
    Ok(CheckPlan {
        scan_dir: snapshot.worktree_path.clone(),
        _snapshot: Some(snapshot),
    })
}

impl CheckResult {
    pub fn is_failure(&self) -> bool {
        matches!(self.status, CheckStatus::Failed | CheckStatus::Error)
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn project_execution_denial_precedes_a_real_cache_hit() {
        use super::*;
        struct Cached;
        #[async_trait::async_trait]
        impl Check for Cached {
            fn name(&self) -> &str {
                "permission-fixture"
            }
            fn check_eligibility(&self, _: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn cache_key(&self, _: &Config) -> Option<String> {
                Some("key".into())
            }
            async fn run(&self, _: &Config) -> anyhow::Result<CheckResult> {
                panic!("unapproved check executed")
            }
        }
        let root = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(root.path()).unwrap();
        let tree = repo.treebuilder(None).unwrap().write().unwrap();
        let sig = git2::Signature::now("fixture", "fixture@example.invalid").unwrap();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "fixture",
            &repo.find_tree(tree).unwrap(),
            &[],
        )
        .unwrap();
        let mut config = crate::config::test_config_builder()
            .repo_root(root.path())
            .build();
        config.allow_project_execution = false;
        config.quiet = true;
        for events in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let cache = crate::cache::Cache::with_dir(home.path().to_owned(), true);
            cache
                .set(
                    "permission-fixture",
                    "key",
                    "passed",
                    Some("old green"),
                    None,
                )
                .unwrap();
            assert!(cache.get("permission-fixture", "key").is_some());
            let ledger = TaskLedger::new();
            let governor = Arc::new(ResourceGovernor::with_budget(1, 1));
            let checks: Vec<Box<dyn Check>> = vec![Box::new(Cached)];
            let (results, skipped) = if events {
                run_all_checks_with_events(checks, cache, &config, &ledger, &governor, |_| {})
                    .await
                    .unwrap()
            } else {
                run_all_checks(checks, cache, &config, &ledger, &governor)
                    .await
                    .unwrap()
            };
            assert!(results.is_empty());
            assert_eq!(skipped.len(), 1);
            assert_eq!(skipped[0].reason, PROJECT_EXECUTION_NOT_AUTHORIZED);
        }
    }
    use super::*;
    use crate::cli::ExecutionMode;
    use crate::config::{Config, test_config, test_rust_profile};
    use std::time::Duration;

    #[test]
    fn dogfood_slow_notice_is_neutral_for_python_cargo_and_mixed_checks() {
        for names in [
            vec!["Pytest"],
            vec!["Cargo test"],
            vec!["Pytest", "Cargo check"],
        ] {
            let notice = slow_check_notice(60, &names, crate::config::CommandCaps::Default);
            assert!(notice.contains("Still running after 60s"));
            assert!(notice.contains(&names.join(", ")));
            assert!(notice.contains("own timeout"));
            assert!(!notice.contains("compile"));
            assert!(!notice.contains("whole workspace"));
        }
    }

    /// With `--no-deadline` nothing stops a hung command, so the notice must
    /// neither claim a timeout that no longer exists nor go quiet after its
    /// last fixed threshold.
    #[test]
    fn an_unbounded_run_keeps_announcing_a_long_check() {
        let notice =
            slow_check_notice(1800, &["Cargo test"], crate::config::CommandCaps::Unbounded);
        assert!(notice.contains("No per-command time limit"), "{notice}");
        assert!(!notice.contains("own timeout"), "{notice}");

        let thresholds = [60, 300, 900];
        let due: Vec<u64> = (0..6)
            .map(|index| slow_notice_threshold(index, &thresholds))
            .collect();
        assert_eq!(due, [60, 300, 900, 1800, 2700, 3600]);
    }

    #[test]
    fn every_emitted_status_is_in_the_vocabulary() {
        // The vocabulary is what the CLI reader and the contract validator both
        // measure a pack against, so it has to BE the writer's image. A variant
        // added to the enum and forgotten here would be emitted into artifacts
        // and then reported as unreadable by the very tool that wrote it.
        let variants = [
            CheckStatus::Passed,
            CheckStatus::Failed,
            CheckStatus::Warnings,
            CheckStatus::Skipped,
            CheckStatus::Error,
        ];
        for variant in variants {
            assert!(
                CheckStatus::EMITTED.contains(&variant.as_str()),
                "{:?} is emitted but missing from the vocabulary",
                variant
            );
        }
        for spelling in CheckStatus::EMITTED {
            assert!(
                variants.iter().any(|v| v.as_str() == spelling),
                "{spelling} is in the vocabulary but nothing emits it"
            );
        }
        assert_eq!(
            variants.len(),
            CheckStatus::EMITTED.len(),
            "one variant per spelling"
        );
    }

    fn rust_config(run_tests: bool, run_lint: bool, run_security: bool) -> Config {
        let mut config = test_config();
        config.profile = test_rust_profile(true);
        config.execution_mode = ExecutionMode::Standard;
        config.run_tests = run_tests;
        config.run_lint = run_lint;
        config.run_security = run_security;
        config.do_fetch = false;
        config.use_cache = false;
        config.create_zip = false;
        config
    }

    /// A gate must carry the same id whether it ran or was ruled out. The naive
    /// slug agreed with the alias table for most names and disagreed exactly
    /// where an alias exists, so the same configured check appeared under two
    /// ids in the same pack and no consumer could pair them.
    #[test]
    fn a_skipped_check_keeps_the_canonical_gate_id() {
        for (check, id) in [
            (&cargo::CargoCheck as &dyn Check, "cargo"),
            (&typescript::TypeScriptCheck, "tsc"),
            (&typescript::VitestCheck, "tests"),
        ] {
            let skipped = build_skipped_check(check, "tool missing".to_string());
            assert_eq!(
                skipped.id,
                id,
                "{} must be identified as the gate it is, not as a slug of its display name",
                check.name(),
            );
            assert_eq!(
                skipped.id,
                crate::check_id::check_id_from_name(check.name()),
                "the skipped id must come from the canonical mapper",
            );
        }
    }

    /// Minimal git fixture: an initialised repo with one commit, returning the
    /// temp dir and the commit id.
    fn repo_with_one_commit() -> (tempfile::TempDir, String) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sha = init_repo_with_one_commit(tmp.path());
        (tmp, sha)
    }

    fn commit_fixture(root: &Path, message: &str, paths: &[&str]) -> String {
        use crate::git::cmd::git_cmd;

        let run_git = |args: &[&str]| {
            let output = git_cmd()
                .args(args)
                .current_dir(root)
                .output()
                .expect("git command");
            assert!(output.status.success(), "git {args:?} failed");
        };
        let mut add = vec!["add", "-f"];
        add.extend_from_slice(paths);
        run_git(&add);
        run_git(&["commit", "-q", "-m", message]);
        let output = git_cmd()
            .args(["rev-parse", "HEAD"])
            .current_dir(root)
            .output()
            .expect("rev-parse");
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .expect("utf8 commit id")
            .trim()
            .to_string()
    }

    fn exact_js_config(root: &Path, target: &str) -> Config {
        let mut config = test_config();
        config.profile = crate::config::test_js_profile(false);
        config.repo_root = root.to_path_buf();
        config.target = Some(target.to_string());
        config.pinned_target = Some(crate::git::ResolvedRef {
            name: target.to_string(),
            commit_id: target.to_string(),
            is_remote: false,
        });
        config.run_lint = true;
        config
    }

    fn init_repo_with_one_commit(root: &Path) -> String {
        use crate::git::cmd::git_cmd;

        std::fs::create_dir_all(root).expect("repo dir");
        let run_git = |args: &[&str]| {
            let out = git_cmd()
                .args(args)
                .current_dir(root)
                .output()
                .expect("git command");
            assert!(out.status.success(), "git {:?} failed", args);
        };

        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "prview@example.test"]);
        run_git(&["config", "user.name", "prview test"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("tracked.txt"), "one\n").expect("write fixture");
        run_git(&["add", "tracked.txt"]);
        run_git(&["commit", "-q", "-m", "one"]);

        let out = git_cmd()
            .args(["rev-parse", "HEAD"])
            .current_dir(root)
            .output()
            .expect("rev-parse");
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// A repo whose checked-out `HEAD` is NOT the reviewed target: `main` holds
    /// revision "one", `feature` holds revision "two", and `main` is checked
    /// out. Returns the temp dir and the target (`feature`) commit id.
    fn repo_with_off_head_target() -> (tempfile::TempDir, String) {
        use crate::git::cmd::git_cmd;

        let (tmp, _head) = repo_with_one_commit();
        let root = tmp.path();
        let run_git = |args: &[&str]| {
            let out = git_cmd()
                .args(args)
                .current_dir(root)
                .output()
                .expect("git command");
            assert!(out.status.success(), "git {:?} failed", args);
        };

        run_git(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(root.join("tracked.txt"), "two\n").expect("write fixture");
        run_git(&["add", "tracked.txt"]);
        run_git(&["commit", "-q", "-m", "two"]);
        let out = git_cmd()
            .args(["rev-parse", "HEAD"])
            .current_dir(root)
            .output()
            .expect("rev-parse");
        assert!(out.status.success());
        let target = String::from_utf8(out.stdout).unwrap().trim().to_string();
        run_git(&["checkout", "-q", "main"]);

        (tmp, target)
    }

    #[test]
    fn review_substrate_matrix_preserves_entrypoint_intent() {
        let (repo, head) = repo_with_one_commit();
        let pinned = crate::git::ResolvedRef {
            name: "main".to_string(),
            commit_id: head.clone(),
            is_remote: false,
        };
        let base = || {
            let mut config = test_config();
            config.repo_root = repo.path().to_path_buf();
            // Headless and TUI dispatchers pin even the ordinary local target.
            // The discriminator must ignore that pin for ambient entrypoints.
            config.pinned_target = Some(pinned.clone());
            config
        };

        let mut rows = Vec::new();

        let mut explicit = base();
        explicit.target = Some("main".to_string());
        rows.push(("explicit target", explicit, true));

        let mut pr = base();
        pr.pr_number = Some(42);
        rows.push(("PR", pr, true));

        let mut mcp = base();
        mcp.target = Some(head.clone());
        rows.push(("MCP explicit target", mcp, true));

        let mut remote = base();
        remote.remote_mode = true;
        rows.push(("remote", remote, true));

        let mut remote_only = base();
        remote_only.remote_only = true;
        rows.push(("remote-only", remote_only, true));

        let mut ci = base();
        ci.execution_mode = ExecutionMode::Ci;
        rows.push(("CI", ci, true));

        let mut tui = base();
        tui.tui_mode = true;
        tui.target = Some("main".to_string());
        rows.push(("TUI explicit target", tui, true));

        rows.push(("default CLI", base(), false));

        let mut gate = base();
        gate.enforcement_mode = crate::policy::engine::EnforcementMode::GateStrict;
        rows.push(("target-less gate", gate, false));

        for (name, config, expected_exact) in rows {
            let substrate = review_substrate(&config).expect(name);
            assert_eq!(
                matches!(substrate, ReviewSubstrate::ExactTarget(_)),
                expected_exact,
                "entrypoint matrix row: {name}",
            );
        }
    }

    #[test]
    fn pinned_target_survives_a_ref_moved_to_operator_head() {
        assert_pinned_target_survives_ref_change(false);
    }

    #[test]
    fn pinned_target_survives_a_deleted_ref() {
        assert_pinned_target_survives_ref_change(true);
    }

    fn assert_pinned_target_survives_ref_change(delete: bool) {
        for mode in ["local", "remote", "pr"] {
            let (repo, target) = repo_with_off_head_target();
            let mut config = test_config();
            config.repo_root = repo.path().to_path_buf();
            config.target = Some("feature".to_owned());
            config.remote_mode = mode == "remote";
            config.pr_number = (mode == "pr").then_some(42);
            let owner = git2::Repository::open(repo.path()).unwrap();
            let reference = match mode {
                "remote" => "refs/remotes/origin/feature",
                "pr" => "refs/remotes/origin/pr/42",
                _ => "refs/heads/feature",
            };
            owner
                .reference(
                    reference,
                    git2::Oid::from_str(&target).unwrap(),
                    true,
                    "fixture",
                )
                .unwrap();
            config.pinned_target = Some(
                crate::git::Repository::open(repo.path())
                    .unwrap()
                    .resolve_target(&config)
                    .unwrap(),
            );
            let mut branch = owner.find_reference(reference).unwrap();
            if delete {
                branch.delete().unwrap();
                // PR fallback must not rescue the deleted PR ref via feature.
                if mode == "pr" {
                    owner
                        .find_reference("refs/heads/feature")
                        .unwrap()
                        .delete()
                        .unwrap();
                }
            } else {
                branch
                    .set_target(owner.head().unwrap().target().unwrap(), "fixture move")
                    .unwrap();
            }
            let ledger = TaskLedger::new();
            share_target_snapshot(&mut config, &[], &ledger).unwrap();
            let scan = ledger
                .scan_dir()
                .expect("captured off-HEAD target still needs a snapshot");
            assert_ne!(scan, config.repo_root, "{mode}, delete={delete}");
            assert_eq!(
                std::fs::read_to_string(scan.join("tracked.txt")).unwrap(),
                "two\n"
            );
            assert_eq!(
                ledger
                    .current_snapshot_observation()
                    .unwrap()
                    .expected_target_sha,
                target
            );
        }
    }

    #[test]
    fn pinned_target_unavailable_never_falls_back_to_operator_checkout() {
        let (repo, _) = repo_with_off_head_target();
        let mut config = test_config();
        config.repo_root = repo.path().to_path_buf();
        config.pinned_target = Some(crate::git::ResolvedRef {
            name: "missing".to_owned(),
            commit_id: "f".repeat(40),
            is_remote: true,
        });
        assert!(plan_check_run(&config).is_err());
        let ledger = TaskLedger::new();
        assert!(share_target_snapshot(&mut config, &[], &ledger).is_err());
        assert!(config.scan_dir_override.is_none());
        assert!(ledger.scan_dir().is_none());
    }

    #[test]
    fn same_head_exact_review_snapshots_target_and_excludes_ambient_worktrees() {
        let (repo, _) = repo_with_off_head_target();
        let foreign = repo.path().join(".claude/worktrees/foreign-js");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(
            foreign.join("package.json"),
            r#"{"scripts":{"lint":"eslint ."}}"#,
        )
        .unwrap();
        std::fs::write(
            foreign.join("broken.js"),
            "const definitelyLintBreaking = ;\n",
        )
        .unwrap();

        let mut config = test_config();
        config.repo_root = repo.path().to_path_buf();
        config.target = Some("main".to_owned());
        config.pinned_target = Some(
            crate::git::Repository::open(repo.path())
                .unwrap()
                .resolve_target(&config)
                .unwrap(),
        );
        let ledger = TaskLedger::new();
        let eslint: Vec<Box<dyn Check>> = vec![Box::new(typescript::ESLintCheck)];
        share_target_snapshot(&mut config, &eslint, &ledger).unwrap();

        let scan_dir = ledger
            .scan_dir()
            .expect("an exact same-HEAD review must retain its snapshot");
        assert_ne!(scan_dir, config.repo_root);
        assert_eq!(config.scan_dir_override.as_ref(), Some(&scan_dir));
        assert!(scan_dir.join("tracked.txt").is_file());
        assert!(
            !scan_dir.join(".claude/worktrees/foreign-js").exists(),
            "untracked agent worktrees must not enter an exact-SHA scan",
        );

        let substrate = resolve_scan_substrate(&scan_dir, &config.repo_root, &[]);
        assert_eq!(
            substrate.target_sha.as_deref(),
            config
                .pinned_target
                .as_ref()
                .map(|target| target.commit_id.as_str()),
        );
        assert_eq!(substrate.tree_state, Some(TreeState::Snapshot));

        let provenance = CheckProvenance {
            command: "eslint .".to_owned(),
            tool_version: None,
            cwd: scan_dir.display().to_string(),
            target_sha: None,
            tree_state: None,
            exit_code: Some(0),
            executed_scope: None,
            started_at: "start".to_owned(),
            finished_at: "finish".to_owned(),
            hard_fail_signatures: Vec::new(),
            cache_key: None,
        }
        .with_scan_substrate("ESLint", &scan_dir, &config.repo_root);
        assert_eq!(provenance.cwd, scan_dir.display().to_string());
        assert_eq!(provenance.target_sha, substrate.target_sha);
        assert_eq!(provenance.tree_state, Some(TreeState::Snapshot));
    }

    #[test]
    fn same_head_ambient_review_keeps_dirty_operator_checkout() {
        let (repo, _) = repo_with_off_head_target();
        let foreign = repo.path().join(".claude/worktrees/foreign-js");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join("broken.js"), "const broken = ;\n").unwrap();

        let mut config = test_config();
        config.repo_root = repo.path().to_path_buf();
        let owner = crate::git::Repository::open(repo.path()).unwrap();
        config.pinned_target = Some(owner.resolve_target(&config).unwrap());

        let ledger = TaskLedger::new();
        let eslint: Vec<Box<dyn Check>> = vec![Box::new(typescript::ESLintCheck)];
        share_target_snapshot(&mut config, &eslint, &ledger).unwrap();

        assert!(ledger.scan_dir().is_none());
        assert_eq!(config.scan_dir_override.as_ref(), Some(&config.repo_root));
        assert!(
            config
                .repo_root
                .join(".claude/worktrees/foreign-js")
                .exists()
        );
        let substrate = resolve_scan_substrate(&config.repo_root, &config.repo_root, &[]);
        assert_eq!(substrate.tree_state, Some(TreeState::LocalDirty));
    }

    #[test]
    fn pinned_target_is_an_object_even_when_a_branch_has_its_hex_name() {
        let (repo, target) = repo_with_off_head_target();
        let mut config = test_config();
        config.repo_root = repo.path().to_path_buf();
        config.target = Some("feature".to_owned());
        let owner = crate::git::Repository::open(repo.path()).unwrap();
        config.pinned_target = Some(owner.resolve_target(&config).unwrap());
        let git = git2::Repository::open(repo.path()).unwrap();
        git.reference(
            &format!("refs/heads/{target}"),
            git.head().unwrap().target().unwrap(),
            false,
            "fixture branch shadows an object id",
        )
        .unwrap();

        assert_eq!(owner.resolve_target(&config).unwrap().commit_id, target);
        let plan = plan_check_run(&config).unwrap();
        assert_ne!(plan.scan_dir, config.repo_root);
        assert_eq!(
            std::fs::read_to_string(plan.scan_dir.join("tracked.txt")).unwrap(),
            "two\n"
        );
    }

    /// PRV-CONTEXT-SNAPSHOT-PROVENANCE, half one: the shared snapshot used to be
    /// held in a local binding inside the dispatcher, so the reviewed tree was
    /// deleted the moment `run_all` returned — every later stage then had
    /// nothing but the local checkout to read. Ownership now sits in the ledger,
    /// which outlives the whole run.
    #[test]
    fn the_shared_target_snapshot_outlives_the_dispatcher() {
        let (repo, target) = repo_with_off_head_target();
        let mut config = rust_config(true, true, true);
        config.repo_root = repo.path().to_path_buf();
        config.target = Some("feature".to_string());

        let ledger = TaskLedger::new();
        let snapshot_backed: Vec<Box<dyn Check>> = vec![Box::new(cargo::CargoCheck)];
        share_target_snapshot(&mut config, &snapshot_backed, &ledger)
            .expect("shared target snapshot");

        let scan_dir = ledger
            .scan_dir()
            .expect("the run's shared snapshot must belong to the ledger");
        assert_eq!(
            config.scan_dir_override.as_ref(),
            Some(&scan_dir),
            "the checks and the ledger must name ONE scan dir",
        );
        assert_ne!(
            scan_dir, config.repo_root,
            "an off-HEAD review must not scan the local checkout",
        );
        // The decisive assertion: the worktree is still on disk AFTER the call
        // that created it returned, and it carries the REVIEWED revision.
        assert_eq!(
            std::fs::read_to_string(scan_dir.join("tracked.txt")).expect("snapshot still on disk"),
            "two\n",
        );
        assert_eq!(
            std::fs::read_to_string(config.repo_root.join("tracked.txt")).expect("local checkout"),
            "one\n",
            "the fixture is only meaningful while the two trees disagree",
        );
        assert_eq!(
            ledger.resolved_substrate(),
            Some(crate::ledger::SubstrateKey {
                target_sha: Some(target),
                tree_state: Some(TreeState::Snapshot),
            }),
            "the run-wide substrate must name the reviewed commit, not HEAD",
        );
    }

    /// A skip is decided in the first pass, before the run can know which tree
    /// it will read — the runnable set is what decides whether a snapshot is
    /// materialised at all. It must not stay filed under an unknown substrate
    /// once the run does know: `RUN.json` would then report the run's own
    /// decisions as being about no particular tree.
    #[test]
    fn a_skip_recorded_before_the_snapshot_lands_on_the_reviewed_substrate() {
        let (repo, target) = repo_with_off_head_target();
        let mut config = rust_config(true, true, true);
        config.repo_root = repo.path().to_path_buf();
        config.target = Some("feature".to_string());

        let ledger = TaskLedger::new();
        // Recorded exactly the way run_all's first pass records it.
        ledger.record(TaskEntry {
            key: TaskKey::new("ESLint", ledger_substrate(None, &ledger)),
            kind: TaskKind::Check,
            state: TaskState::Skipped {
                reason: "lint disabled".to_string(),
            },
            queued_at: None,
            started_at: None,
        });
        assert_eq!(
            ledger.entries()[0].key.substrate,
            crate::ledger::SubstrateKey::default(),
            "the fixture is only meaningful while the skip starts out unkeyed",
        );

        let snapshot_backed: Vec<Box<dyn Check>> = vec![Box::new(cargo::CargoCheck)];
        share_target_snapshot(&mut config, &snapshot_backed, &ledger)
            .expect("shared target snapshot");

        assert_eq!(
            ledger.entries()[0].key.substrate,
            crate::ledger::SubstrateKey {
                target_sha: Some(target),
                tree_state: Some(TreeState::Snapshot),
            },
            "the skip names the reviewed tree it was a decision about",
        );
    }

    /// PRV-CONTEXT-WORK-DEDUP, through the door adoption opened. One tree does
    /// not have one identity: a snapshot of a JS repo carries prview's own
    /// `node_modules` link whoever runs there, so the same directory is
    /// `snapshot` to a cargo gate and `snapshot-borrowed-deps` to ESLint — and
    /// `snapshot-borrowed-deps` is exactly what the context stage resolves for
    /// ESLint before asking whether the gate already covered it.
    ///
    /// Adopting every unkeyed entry onto ONE run-wide key filed the ESLint skip
    /// under the cargo reading, the context stage's exact-key lookup missed, and
    /// the unknown-substrate fallback that would have caught it had just been
    /// spent by this very adoption. `Uncovered` meant a full `eslint .` over a
    /// tree the run had already decided about — on both of the scenarios the
    /// shared snapshot exists for: a warm second `--pr N`, and the fast
    /// remote-only preset.
    #[test]
    fn an_adopted_skip_is_keyed_the_way_its_own_tool_reads_the_tree() {
        let (repo, target) = repo_with_off_head_target();
        let root = repo.path();
        // What makes the snapshot carry a link at all: the operator's own
        // dependency tree, which `create_worktree_snapshot` symlinks in.
        std::fs::create_dir(root.join("node_modules")).expect("node_modules");
        std::fs::write(root.join("node_modules/marker"), "dep\n").expect("dep file");

        let mut config = rust_config(true, true, true);
        config.repo_root = root.to_path_buf();
        config.target = Some("feature".to_string());

        let ledger = TaskLedger::new();
        // Recorded exactly the way run_all's first pass records a preset skip or
        // a cache replay: before the run knows which tree it will read.
        ledger.record(TaskEntry {
            key: TaskKey::new("ESLint", ledger_substrate(None, &ledger)),
            kind: TaskKind::Check,
            state: TaskState::Skipped {
                reason: "fast remote-only preset".to_string(),
            },
            queued_at: None,
            started_at: None,
        });

        let snapshot_backed: Vec<Box<dyn Check>> = vec![Box::new(cargo::CargoCheck)];
        share_target_snapshot(&mut config, &snapshot_backed, &ledger)
            .expect("shared target snapshot");

        let scan_dir = ledger
            .scan_dir()
            .expect("an off-HEAD run snapshots the target");
        if !scan_dir.join("node_modules").exists() {
            // Symlinking is unix-only; nothing to assert elsewhere.
            return;
        }

        // The key the CONTEXT stage will compute for ESLint on this tree — the
        // same call `context_substrate` makes, with the same consumable set.
        let as_eslint_reads_it: crate::ledger::SubstrateKey =
            resolve_scan_substrate(&scan_dir, root, consumable_scaffolding("ESLint")).into();
        assert_eq!(
            as_eslint_reads_it,
            crate::ledger::SubstrateKey {
                target_sha: Some(target.clone()),
                tree_state: Some(TreeState::SnapshotBorrowedDeps),
            },
            "the fixture is only meaningful while the linked tree is what ESLint would read",
        );

        assert_eq!(
            ledger.entries()[0].key.substrate,
            as_eslint_reads_it,
            "an adopted ESLint skip must land on the key ESLint's own reading produces",
        );
        assert!(
            ledger
                .lookup(&TaskKey::new("ESLint", as_eslint_reads_it))
                .is_some(),
            "the context stage's EXACT lookup must answer — the unknown-substrate \
             fallback is gone, spent by this adoption",
        );
        assert_eq!(
            ledger.resolved_substrate(),
            Some(crate::ledger::SubstrateKey {
                target_sha: Some(target),
                tree_state: Some(TreeState::Snapshot),
            }),
            "the RUN-WIDE claim names no command, so it still consumes nothing",
        );
    }

    #[test]
    fn scan_substrate_of_a_target_snapshot_names_the_snapshot_commit() {
        // A snapshot-backed check scans an ephemeral worktree of the reviewed
        // commit. Provenance must name THAT commit and mark the tree as a
        // snapshot — otherwise an artifact cannot prove which tree was scanned.
        let (repo, first) = repo_with_one_commit();
        let root = repo.path();

        let snapshot =
            crate::git::create_worktree_snapshot(root, &first).expect("worktree snapshot");
        let substrate = resolve_scan_substrate(
            &snapshot.worktree_path,
            root,
            consumable_scaffolding("TypeScript"),
        );

        assert_eq!(substrate.target_sha.as_deref(), Some(first.as_str()));
        assert_eq!(substrate.tree_state, Some(TreeState::Snapshot));
    }

    #[test]
    fn scan_substrate_of_a_clean_local_tree_is_head() {
        // Target == HEAD: the check reads the local tree in place. With nothing
        // uncommitted, the scanned bytes really are HEAD.
        let (repo, head) = repo_with_one_commit();
        let root = repo.path();

        let substrate = resolve_scan_substrate(root, root, consumable_scaffolding("TypeScript"));

        assert_eq!(substrate.target_sha.as_deref(), Some(head.as_str()));
        assert_eq!(substrate.tree_state, Some(TreeState::LocalClean));
    }

    #[test]
    fn scan_substrate_of_a_dirty_local_tree_is_flagged() {
        // The audit-critical case: the check ran on HEAD's working tree, but the
        // tree carried uncommitted edits, so the scanned bytes are NOT HEAD. The
        // provenance must say so rather than claim a clean HEAD scan.
        let (repo, head) = repo_with_one_commit();
        let root = repo.path();

        std::fs::write(root.join("tracked.txt"), "edited\n").expect("dirty the tree");
        let substrate = resolve_scan_substrate(root, root, consumable_scaffolding("TypeScript"));
        assert_eq!(substrate.target_sha.as_deref(), Some(head.as_str()));
        assert_eq!(substrate.tree_state, Some(TreeState::LocalDirty));

        // An untracked file is dirt too — `git status --porcelain` lists it.
        std::fs::write(root.join("tracked.txt"), "one\n").expect("restore");
        assert_eq!(
            resolve_scan_substrate(root, root, consumable_scaffolding("TypeScript")).tree_state,
            Some(TreeState::LocalClean),
            "restoring the tracked file must return the tree to clean",
        );
        std::fs::write(root.join("untracked.txt"), "new\n").expect("write untracked");
        assert_eq!(
            resolve_scan_substrate(root, root, consumable_scaffolding("TypeScript")).tree_state,
            Some(TreeState::LocalDirty),
        );
    }

    #[test]
    fn scan_substrate_of_a_mutated_snapshot_is_not_certified_clean() {
        // A snapshot is not immutable: a check can write into it (cargo
        // generating a `Cargo.lock` the repo does not track). `snapshot` means
        // "bytes exactly equal target_sha", so a worktree carrying generated
        // files must not keep that label just because it sits outside repo_root.
        let (repo, first) = repo_with_one_commit();
        let root = repo.path();

        let snapshot =
            crate::git::create_worktree_snapshot(root, &first).expect("worktree snapshot");
        assert_eq!(
            resolve_scan_substrate(
                &snapshot.worktree_path,
                root,
                consumable_scaffolding("TypeScript")
            )
            .tree_state,
            Some(TreeState::Snapshot),
            "a freshly materialised snapshot is exactly the commit",
        );

        std::fs::write(snapshot.worktree_path.join("Cargo.lock"), "# generated\n")
            .expect("write generated file");
        let substrate = resolve_scan_substrate(
            &snapshot.worktree_path,
            root,
            consumable_scaffolding("TypeScript"),
        );
        assert_eq!(substrate.target_sha.as_deref(), Some(first.as_str()));
        assert_eq!(
            substrate.tree_state,
            Some(TreeState::SnapshotDirty),
            "a command that wrote into the snapshot must not be recorded as a clean commit scan",
        );
    }

    #[test]
    fn scan_substrate_of_a_snapshot_records_borrowed_dependencies() {
        // prview symlinks node_modules/.venv into the snapshot itself. That is
        // the tool's own scaffolding, never part of the reviewed commit, so it
        // must not flip every JS/Python review to a dirty snapshot — the
        // reviewed SOURCE really is the target's.
        //
        // It is not an exact snapshot scan either: the linked dependencies are
        // the operator's, so tsc/ESLint/Vitest read a compiler, plugins and
        // types the target's lockfile may not pin at all. Certifying that as
        // `snapshot` is the overclaim this record exists to prevent.
        let (repo, first) = repo_with_one_commit();
        let root = repo.path();
        std::fs::create_dir(root.join("node_modules")).expect("node_modules");
        std::fs::write(root.join("node_modules/marker"), "dep\n").expect("dep file");

        let snapshot =
            crate::git::create_worktree_snapshot(root, &first).expect("worktree snapshot");
        if !snapshot.worktree_path.join("node_modules").exists() {
            // Symlinking is unix-only; nothing to assert elsewhere.
            return;
        }

        let tree_state = resolve_scan_substrate(
            &snapshot.worktree_path,
            root,
            consumable_scaffolding("TypeScript"),
        )
        .tree_state;
        assert_ne!(
            tree_state,
            Some(TreeState::SnapshotDirty),
            "prview's own dependency symlinks are not a modification of the reviewed tree",
        );
        assert_eq!(
            tree_state,
            Some(TreeState::SnapshotBorrowedDeps),
            "a snapshot whose dependencies came from the local checkout is not an exact scan",
        );
    }

    #[test]
    fn a_snapshot_is_only_borrowed_for_the_checks_that_read_the_link() {
        // The mirror of the overclaim above: a mixed repository links
        // `node_modules` into EVERY snapshot, but a cargo or Python command
        // resolves nothing through it. Labelling those runs
        // `snapshot-borrowed-deps` reports a mixed substrate that never
        // existed — a false claim in the other direction.
        let (repo, first) = repo_with_one_commit();
        let root = repo.path();
        std::fs::create_dir(root.join("node_modules")).expect("node_modules");
        std::fs::write(root.join("node_modules/marker"), "dep\n").expect("dep file");

        let snapshot =
            crate::git::create_worktree_snapshot(root, &first).expect("worktree snapshot");
        if !snapshot.worktree_path.join("node_modules").exists() {
            // Symlinking is unix-only; nothing to assert elsewhere.
            return;
        }

        let state = |check: &str| {
            resolve_scan_substrate(&snapshot.worktree_path, root, consumable_scaffolding(check))
                .tree_state
        };

        assert_eq!(
            state("TypeScript"),
            Some(TreeState::SnapshotBorrowedDeps),
            "tsc resolves its compiler and types through the linked tree",
        );
        for check in ["Cargo check", "Clippy", "Cargo test", "Semgrep"] {
            assert_eq!(
                state(check),
                Some(TreeState::Snapshot),
                "{check} reads nothing through node_modules, so its scan is exactly the commit",
            );
        }
        for check in ["Ruff", "Mypy", "Pytest"] {
            assert_eq!(
                state(check),
                Some(TreeState::Snapshot),
                "{check} runs against the per-commit UV_PROJECT_ENVIRONMENT, not a linked tree",
            );
        }
    }

    #[test]
    fn checks_that_install_nothing_locally_consume_no_scaffolding() {
        // Guards the classification table itself: the cargo, semgrep and Python
        // commands must stay out of the consumable list. The Python entry is the
        // load-bearing one — it is empty only because `plan_python_run`
        // redirects uv away from the linked `.venv`.
        for check in [
            "Cargo check",
            "Clippy",
            "Rustfmt",
            "Cargo test",
            "Cargo audit",
            "Cargo geiger",
            "Semgrep",
            "Ruff",
            "Mypy",
            "Pytest",
        ] {
            assert!(
                consumable_scaffolding(check).is_empty(),
                "{check} does not read prview's dependency links",
            );
        }
        for (check, expected) in [
            ("TypeScript", "node_modules/.bin/tsc"),
            ("ESLint", "node_modules/.bin/eslint"),
            ("Vitest", "node_modules/.bin/vitest"),
            ("Stylelint", "node_modules/.bin/stylelint"),
            ("tauri_info", "node_modules/.bin/tauri"),
            ("esbuild_meta", "node_modules/.bin/esbuild"),
            ("npm_sbom", "node_modules"),
        ] {
            assert_eq!(
                consumable_scaffolding(check),
                &[expected],
                "{check} must name the concrete path it resolves",
            );
        }
    }

    /// The table has to answer for a check ID as well as a display name: a
    /// ledger entry carries only the id, so re-keying one has nothing else to
    /// ask with. A display-name-only table answered "consumes nothing" for every
    /// tool in the ledger — including `tsc` and `tests`, whose ids do not even
    /// resemble the names.
    #[test]
    fn the_scaffolding_table_answers_for_a_check_id_too() {
        for check in ["TypeScript", "ESLint", "Vitest", "Stylelint"] {
            let id = crate::check_id::check_id_from_name(check);
            assert_eq!(
                consumable_scaffolding(&id),
                consumable_scaffolding(check),
                "{check} and its id {id} must read the same tree the same way",
            );
        }
        for check in ["Cargo check", "Semgrep", "Ruff", "cargo tree"] {
            let id = crate::check_id::check_id_from_name(check);
            assert!(
                consumable_scaffolding(&id).is_empty(),
                "{id} reads nothing through prview's dependency links",
            );
        }
    }

    #[test]
    fn a_snapshot_without_scaffolding_stays_an_exact_scan() {
        // The borrowed-deps state is about links that EXIST. A review of a repo
        // with no local dependency tree links nothing, so nothing was borrowed
        // and the snapshot is exactly the reviewed commit.
        let (repo, first) = repo_with_one_commit();
        let root = repo.path();
        let snapshot =
            crate::git::create_worktree_snapshot(root, &first).expect("worktree snapshot");

        assert_eq!(
            resolve_scan_substrate(
                &snapshot.worktree_path,
                root,
                consumable_scaffolding("TypeScript")
            )
            .tree_state,
            Some(TreeState::Snapshot),
        );
    }

    #[test]
    fn a_nested_checkout_inside_the_repo_is_foreign_too() {
        // Sitting lexically below repo_root does not make a directory this
        // repository's working tree: a vendored checkout (or a submodule) is a
        // repository of its own, and `discover` resolves to IT. Recording its
        // HEAD as `local-clean` states that the reviewed repository's tree is at
        // a commit that belongs to a different project entirely.
        let (repo, _head) = repo_with_one_commit();
        let root = repo.path();

        let nested = root.join("vendor/other");
        let nested_head = init_repo_with_one_commit(&nested);

        let substrate = resolve_scan_substrate(&nested, root, &[]);
        assert_eq!(
            substrate.target_sha.as_deref(),
            Some(nested_head.as_str()),
            "the sha read is the nested repository's, which is exactly the problem",
        );
        assert_eq!(
            substrate.tree_state,
            Some(TreeState::Foreign),
            "another repository's tree says nothing about the reviewed commit, \
             wherever it happens to sit",
        );
    }

    #[test]
    fn scan_substrate_of_a_foreign_checkout_is_not_a_snapshot() {
        // Being outside repo_root does NOT make a directory a snapshot of the
        // reviewed commit: an external cargo_root is a different repository
        // entirely. Labelling it `snapshot` would certify a foreign tree's
        // verdict as the reviewed commit's.
        let (repo, _) = repo_with_one_commit();
        let (other, other_head) = repo_with_one_commit();

        let substrate = resolve_scan_substrate(
            other.path(),
            repo.path(),
            consumable_scaffolding("TypeScript"),
        );
        assert_eq!(substrate.target_sha.as_deref(), Some(other_head.as_str()));
        assert_eq!(substrate.tree_state, Some(TreeState::Foreign));
    }

    #[test]
    fn unreadable_status_is_unknown_not_clean() {
        // An index lock, a permissions error or a malformed repository must not
        // be reported as "no uncommitted changes" — that would certify bytes
        // nobody could verify.
        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        std::fs::write(root.join(".git/index"), b"not an index at all").expect("corrupt the index");

        let opened = git2::Repository::discover(root).expect("repo still opens");
        assert_eq!(
            working_tree_is_dirty(&opened, &[]),
            None,
            "a status that cannot be read is unknown, not clean",
        );
        assert_eq!(
            resolve_scan_substrate(root, root, consumable_scaffolding("TypeScript")).tree_state,
            None,
            "an unknown substrate must stay visibly unknown in provenance",
        );
    }

    #[test]
    fn scan_substrate_outside_a_repository_stays_unknown() {
        // No git repo: report nothing rather than guessing a substrate.
        let tmp = tempfile::tempdir().expect("tempdir");
        if git2::Repository::discover(tmp.path()).is_ok() {
            // TMPDIR itself lives inside a repository on this machine — the
            // no-repo case cannot be staged here.
            return;
        }
        let substrate =
            resolve_scan_substrate(tmp.path(), tmp.path(), consumable_scaffolding("TypeScript"));
        assert_eq!(substrate, ScanSubstrate::default());
    }

    #[test]
    fn plan_check_run_reuses_shared_scan_dir_without_new_worktree() {
        // Once the dispatcher has set a run-wide shared snapshot, every check's
        // plan_check_run must reuse that directory and create NO worktree of its
        // own — so N snapshot-backed checks add 0 extra worktrees (thread 1).
        let shared = std::path::PathBuf::from("/tmp/prview-shared-snapshot");
        let mut config = test_config();
        config.scan_dir_override = Some(shared.clone());

        for _ in 0..6 {
            let plan = plan_check_run(&config).expect("override path never fails");
            assert_eq!(plan.scan_dir, shared);
            assert!(
                plan._snapshot.is_none(),
                "a shared override must be reused, never re-materialised as a new worktree",
            );
        }
    }

    #[test]
    fn pytest_shares_the_run_wide_target_snapshot() {
        // PRV-PYTEST-HEAD: Pytest resolves its cwd through plan_check_run like
        // every other Python/JS check, so it must be listed here — otherwise a
        // Python-only run would materialise a second worktree, and Pytest could
        // drift back to running against the local checkout.
        for name in ["Ruff", "Mypy", "Pytest", "Vitest", "Cargo test"] {
            assert!(
                uses_shared_scan_dir(name),
                "{name} resolves via plan_check_run and must share the run-wide snapshot",
            );
        }
        assert!(
            !uses_shared_scan_dir("Semgrep"),
            "semgrep manages its own worktree (needs a baseline commit) and must stay out",
        );
    }

    /// `uv sync` on a cold venv is one of the longest single commands a run
    /// issues. Starting one for a run that has already been cancelled means the
    /// operator waits out a build whose gates are never going to run.
    #[tokio::test]
    async fn a_cancelled_run_does_not_start_a_cold_venv_build() {
        let config = rust_config(true, true, true);
        let governor = Arc::new(ResourceGovernor::with_budget(2, 1));
        governor.cancel();

        assert_eq!(
            presync_python_venv(&config, &governor, false).await,
            Err(Cancelled),
            "a cancelled run must not begin building a venv it will never use",
        );
    }

    #[test]
    fn python_presync_uses_the_reviewed_snapshot_and_per_commit_environment() {
        let home = tempfile::tempdir().expect("prview home");
        let _home = crate::config::override_test_prview_home(home.path().to_path_buf());
        let repo = tempfile::tempdir().expect("operator checkout");
        let snapshot = tempfile::tempdir().expect("reviewed snapshot");
        let mut config = rust_config(true, true, true);
        config.resource_plan.worker_limit = 1;
        config.repo_root = repo.path().to_path_buf();
        config.scan_dir_override = Some(snapshot.path().to_path_buf());

        let plan = plan_python_presync(&config).expect("presync plan");
        let later = python::plan_python_run(&config).expect("later gate plan");

        assert_eq!(plan.cwd, snapshot.path());
        assert_eq!(plan.cwd, later.cwd);
        assert_eq!(
            plan.env, later.env,
            "pre-sync and every later uv run must consume one exact environment plan",
        );
        assert!(plan.env.iter().any(|(key, value)| {
            key == "UV_PROJECT_ENVIRONMENT" && !std::path::Path::new(value).starts_with(repo.path())
        }));
        for key in [
            "UV_CONCURRENT_DOWNLOADS",
            "UV_CONCURRENT_BUILDS",
            "UV_CONCURRENT_INSTALLS",
            "CARGO_BUILD_JOBS",
        ] {
            assert!(
                plan.env
                    .iter()
                    .any(|(actual, value)| actual == key && value == "1"),
                "{key} must be capped in the exact presync environment"
            );
        }
    }

    #[test]
    fn uv_sync_preserves_the_stricter_descendant_cap() {
        assert_eq!(
            uv_concurrency_env_with(2, UvConcurrencyLimits::default(), |_| None)
                .expect("unconfigured limits"),
            vec![
                ("UV_CONCURRENT_DOWNLOADS".to_string(), "2".to_string()),
                ("UV_CONCURRENT_BUILDS".to_string(), "2".to_string()),
                ("UV_CONCURRENT_INSTALLS".to_string(), "2".to_string()),
                ("CARGO_BUILD_JOBS".to_string(), "2".to_string()),
            ]
        );
        assert!(
            uv_concurrency_env_with(0, UvConcurrencyLimits::default(), |_| None)
                .expect("zero plan is clamped")
                .iter()
                .all(|(_, value)| value == "1"),
            "invalid zero plans still produce uv's required non-zero cap"
        );
        assert_eq!(
            uv_concurrency_env_with(
                4,
                UvConcurrencyLimits {
                    downloads: Some(3),
                    builds: Some(2),
                    installs: Some(8),
                },
                |key| match key {
                    "UV_CONCURRENT_BUILDS" => Some("1".into()),
                    "UV_CONCURRENT_INSTALLS" => Some("8".into()),
                    "CARGO_BUILD_JOBS" => Some("1".into()),
                    _ => None,
                },
            )
            .expect("valid inherited and project limits"),
            vec![
                ("UV_CONCURRENT_DOWNLOADS".to_string(), "3".to_string()),
                ("UV_CONCURRENT_BUILDS".to_string(), "1".to_string()),
                ("UV_CONCURRENT_INSTALLS".to_string(), "4".to_string()),
                ("CARGO_BUILD_JOBS".to_string(), "1".to_string()),
            ],
            "project, inherited, and run limits are independent ceilings",
        );
    }

    #[test]
    fn uv_project_limits_never_become_cargo_build_policy() {
        let env = uv_concurrency_env_with(
            4,
            UvConcurrencyLimits {
                downloads: Some(1),
                builds: Some(1),
                installs: Some(1),
            },
            |_| None,
        )
        .expect("valid project limits");

        assert_eq!(
            env.iter()
                .find_map(|(key, value)| (key == "CARGO_BUILD_JOBS").then_some(value.as_str())),
            Some("4"),
            "uv config owns uv pools only; Cargo keeps its separate inherited seam",
        );
    }

    #[test]
    fn invalid_inherited_uv_limit_fails_closed() {
        for value in ["", "0", "-1", "many"] {
            let error = uv_concurrency_env_with(4, UvConcurrencyLimits::default(), |key| {
                (key == "UV_CONCURRENT_BUILDS").then(|| value.into())
            })
            .expect_err("an invalid inherited uv limit must stay visible");
            assert!(
                error.to_string().contains("UV_CONCURRENT_BUILDS"),
                "the error must name the invalid authority: {error}",
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn non_utf8_inherited_uv_limit_fails_closed() {
        use std::os::unix::ffi::OsStringExt as _;

        let invalid = std::ffi::OsString::from_vec(vec![0xff]);
        let error = uv_concurrency_env_with(4, UvConcurrencyLimits::default(), |key| {
            (key == "UV_CONCURRENT_INSTALLS").then(|| invalid.clone())
        })
        .expect_err("non-UTF-8 uv policy cannot be treated as absent");
        assert!(error.to_string().contains("UV_CONCURRENT_INSTALLS"));
    }

    #[tokio::test]
    async fn cold_venv_build_does_not_spawn_while_exclusive_budget_is_held() {
        let config = rust_config(true, true, true);
        let governor = Arc::new(ResourceGovernor::with_budget(1, 1));
        let _held = governor
            .acquire(Weight::Exclusive)
            .await
            .expect("hold the only permit");
        let waiting = presync_python_venv(&config, &governor, false);
        tokio::pin!(waiting);

        tokio::select! {
            result = &mut waiting => panic!("uv presync bypassed admission: {result:?}"),
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        governor.cancel();
        assert_eq!(waiting.await, Err(Cancelled));
    }

    #[test]
    fn share_target_snapshot_is_a_noop_without_snapshot_backed_checks() {
        // Semgrep owns its own worktree, so a semgrep-only run creates no shared
        // worktree and the override stays unset.
        let mut config = rust_config(true, true, true);
        let semgrep_only: Vec<Box<dyn Check>> =
            vec![Box::new(crate::checks::semgrep::SemgrepCheck)];
        let ledger = TaskLedger::new();
        share_target_snapshot(&mut config, &semgrep_only, &ledger)
            .expect("same-HEAD semgrep-only run needs no snapshot");
        assert!(config.scan_dir_override.is_none());
        assert!(
            ledger.scan_dir().is_none(),
            "no shared worktree means the ledger has none to hand to later stages"
        );
        assert!(ledger.resolved_substrate().is_none());
    }

    #[test]
    fn required_shared_snapshot_failure_aborts_without_mixing_revisions() {
        let (repo, _target) = repo_with_off_head_target();
        let mut config = rust_config(true, true, true);
        config.repo_root = repo.path().to_path_buf();
        config.target = Some("feature".to_string());
        let semgrep_only: Vec<Box<dyn Check>> =
            vec![Box::new(crate::checks::semgrep::SemgrepCheck)];
        let ledger = TaskLedger::new();

        let error = share_target_snapshot_with(&mut config, &semgrep_only, &ledger, |_| {
            anyhow::bail!("fixture snapshot failure")
        })
        .expect_err("an off-HEAD run must not fall back to the local checkout");

        assert!(
            error
                .to_string()
                .contains("failed to materialize shared review snapshot"),
            "unexpected error: {error:#}",
        );
        assert!(config.scan_dir_override.is_none());
        assert!(ledger.scan_dir().is_none());
        assert!(ledger.resolved_substrate().is_none());
    }

    #[test]
    fn cargo_checks_are_snapshot_backed() {
        // Cargo checks judge the reviewed commit like every other language
        // check, so they must take part in the run-wide shared snapshot; only
        // their build cache is redirected away from it. Semgrep stays the one
        // opt-out because it manages its own baseline worktree.
        for name in [
            "Cargo check",
            "Clippy",
            "Rustfmt",
            "Cargo test",
            "Cargo audit",
            "Cargo geiger",
        ] {
            assert!(
                uses_shared_scan_dir(name),
                "{name} must resolve its scan dir through the shared snapshot",
            );
        }
        assert!(!uses_shared_scan_dir("Semgrep scan"));
    }

    #[test]
    fn test_check_status_from_str_passed() {
        assert_eq!(
            "passed".parse::<CheckStatus>().unwrap(),
            CheckStatus::Passed
        );
        assert_eq!(
            "PASSED".parse::<CheckStatus>().unwrap(),
            CheckStatus::Passed
        );
    }

    #[test]
    fn test_check_status_from_str_failed() {
        assert_eq!(
            "failed".parse::<CheckStatus>().unwrap(),
            CheckStatus::Failed
        );
    }

    #[test]
    fn test_check_status_from_str_warnings() {
        assert_eq!(
            "warnings".parse::<CheckStatus>().unwrap(),
            CheckStatus::Warnings
        );
    }

    #[test]
    fn test_check_status_from_str_skipped() {
        assert_eq!(
            "skipped".parse::<CheckStatus>().unwrap(),
            CheckStatus::Skipped
        );
    }

    #[test]
    fn test_check_status_from_str_unknown() {
        assert_eq!(
            "unknown".parse::<CheckStatus>().unwrap(),
            CheckStatus::Error
        );
    }

    #[test]
    fn test_check_status_as_str() {
        assert_eq!(CheckStatus::Passed.as_str(), "passed");
        assert_eq!(CheckStatus::Failed.as_str(), "failed");
        assert_eq!(CheckStatus::Warnings.as_str(), "warnings");
        assert_eq!(CheckStatus::Skipped.as_str(), "skipped");
        assert_eq!(CheckStatus::Error.as_str(), "error");
    }

    #[test]
    fn test_check_result_is_failure_failed() {
        let result = CheckResult {
            name: "test".to_string(),
            status: CheckStatus::Failed,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: None,
        };
        assert!(result.is_failure());
    }

    #[test]
    fn test_check_result_is_failure_error() {
        let result = CheckResult {
            name: "test".to_string(),
            status: CheckStatus::Error,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: None,
        };
        assert!(result.is_failure());
    }

    #[test]
    fn is_timeout_error_matches_the_shared_constructor() {
        // The cargo geiger Skipped downgrade matches timeouts via is_timeout_error;
        // keep it coupled to the one constructor so a reword can't silently break
        // it. A rename on either side trips this test.
        assert!(is_timeout_error(&timeout_error("cargo", 600)));
        assert!(!is_timeout_error(&anyhow::anyhow!(
            "Failed to run cargo: No such file"
        )));
    }

    #[test]
    fn test_check_result_is_failure_passed() {
        let result = CheckResult {
            name: "test".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: None,
        };
        assert!(!result.is_failure());
    }

    #[test]
    fn test_check_result_is_failure_warnings() {
        let result = CheckResult {
            name: "test".to_string(),
            status: CheckStatus::Warnings,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: None,
        };
        assert!(!result.is_failure());
    }

    #[test]
    fn test_check_result_is_failure_skipped() {
        let result = CheckResult {
            name: "test".to_string(),
            status: CheckStatus::Skipped,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: None,
        };
        assert!(!result.is_failure());
    }

    #[test]
    fn test_check_status_serialization() {
        let passed = CheckStatus::Passed;
        let serialized = serde_json::to_string(&passed).unwrap();
        assert_eq!(serialized, "\"passed\"");

        let failed = CheckStatus::Failed;
        let serialized = serde_json::to_string(&failed).unwrap();
        assert_eq!(serialized, "\"failed\"");
    }

    #[test]
    fn test_check_status_deserialization() {
        let passed: CheckStatus = serde_json::from_str("\"passed\"").unwrap();
        assert_eq!(passed, CheckStatus::Passed);

        let failed: CheckStatus = serde_json::from_str("\"failed\"").unwrap();
        assert_eq!(failed, CheckStatus::Failed);
    }

    #[test]
    fn test_check_result_serialization() {
        let result = CheckResult {
            name: "test".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(5),
            output: "output".to_string(),
            cached: true,
            provenance: None,
        };
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(serialized.contains("\"name\":\"test\""));
        assert!(serialized.contains("\"status\":\"passed\""));
        assert!(serialized.contains("\"cached\":true"));
    }

    #[test]
    fn test_check_result_clone() {
        let result = CheckResult {
            name: "test".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: "output".to_string(),
            cached: false,
            provenance: None,
        };
        let cloned = result.clone();
        assert_eq!(result.name, cloned.name);
        assert_eq!(result.status, cloned.status);
        assert_eq!(result.cached, cloned.cached);
    }

    #[test]
    fn test_check_event_started_clone() {
        let event = CheckEvent::Started {
            name: "test".to_string(),
        };
        let cloned = event.clone();
        match cloned {
            CheckEvent::Started { name } => assert_eq!(name, "test"),
            _ => panic!("wrong event type"),
        }
    }

    #[test]
    fn test_check_event_skipped_clone() {
        let event = CheckEvent::Skipped {
            name: "test".to_string(),
        };
        let cloned = event.clone();
        match cloned {
            CheckEvent::Skipped { name } => assert_eq!(name, "test"),
            _ => panic!("wrong event type"),
        }
    }

    #[test]
    fn test_check_event_completed_clone() {
        let result = CheckResult {
            name: "test".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: None,
        };
        let event = CheckEvent::Completed {
            result: Box::new(result.clone()),
        };
        let cloned = event.clone();
        match cloned {
            CheckEvent::Completed { result } => assert_eq!(result.name, "test"),
            _ => panic!("wrong event type"),
        }
    }

    #[test]
    fn test_format_status_passed() {
        let status = format_status(CheckStatus::Passed);
        assert!(status.contains('✓') || status.contains("✓"));
    }

    #[test]
    fn test_format_status_failed() {
        let status = format_status(CheckStatus::Failed);
        assert!(status.contains('✗') || status.contains("✗"));
    }

    #[test]
    fn test_format_status_warnings() {
        let status = format_status(CheckStatus::Warnings);
        assert!(status.contains('⚠') || status.contains("⚠"));
    }

    #[test]
    fn test_format_status_skipped() {
        let status = format_status(CheckStatus::Skipped);
        assert!(status.contains('○') || status.contains("○"));
    }

    #[test]
    fn test_format_status_error() {
        let status = format_status(CheckStatus::Error);
        assert!(status.contains('!') || status.contains("!"));
    }

    #[test]
    fn test_get_checks_for_profile_keeps_rust_checks_visible_when_disabled() {
        let config = rust_config(false, false, false);
        let check_names: Vec<String> = get_checks_for_profile(&config)
            .into_iter()
            .map(|check| check.name().to_string())
            .collect();

        assert!(check_names.iter().any(|name| name == "Cargo check"));
        assert!(check_names.iter().any(|name| name == "Clippy"));
        assert!(check_names.iter().any(|name| name == "Cargo test"));
        // cargo geiger is opt-in via --security-full: cleanly absent from the
        // default profile, never a skipped-caveat.
        assert!(!check_names.iter().any(|name| name == "Cargo geiger"));
    }

    #[test]
    fn test_get_checks_for_profile_adds_geiger_with_security_full() {
        let mut config = rust_config(false, false, false);
        config.security_full = true;
        let check_names: Vec<String> = get_checks_for_profile(&config)
            .into_iter()
            .map(|check| check.name().to_string())
            .collect();

        assert!(check_names.iter().any(|name| name == "Cargo geiger"));
    }

    #[test]
    fn test_gate_profile_keeps_rust_gate_fast_and_geiger_out() {
        let mut config = rust_config(true, true, true);
        config.execution_mode = ExecutionMode::Deep;
        config.security_full = true;
        config.apply_gate_profile(
            crate::policy::engine::EnforcementMode::Advisory,
            Some(std::time::Duration::from_secs(3600)),
        );

        let checks = get_checks_for_profile(&config);
        let check_names: Vec<String> = checks
            .iter()
            .map(|check| check.name().to_string())
            .collect();

        assert_eq!(config.execution_mode, ExecutionMode::Quick);
        assert!(!config.run_tests);
        assert!(!config.run_lint);
        assert!(!config.run_security);
        assert!(!config.run_heuristics);
        assert!(!config.security_full);

        assert!(check_names.iter().any(|name| name == "Cargo check"));
        assert!(check_names.iter().any(|name| name == "Clippy"));
        assert!(check_names.iter().any(|name| name == "Rustfmt"));
        assert!(check_names.iter().any(|name| name == "Cargo test"));
        assert!(check_names.iter().any(|name| name == "Cargo audit"));
        assert!(!check_names.iter().any(|name| name == "Cargo geiger"));

        let cargo_check = checks
            .iter()
            .find(|check| check.name() == "Cargo check")
            .expect("cargo check configured");
        assert!(matches!(
            cargo_check.check_eligibility(&config),
            CheckEligibility::Run
        ));

        for name in ["Clippy", "Rustfmt", "Cargo test", "Cargo audit"] {
            let check = checks
                .iter()
                .find(|check| check.name() == name)
                .expect("rust check configured");
            assert!(matches!(
                check.check_eligibility(&config),
                CheckEligibility::Skip(_)
            ));
        }
    }

    #[test]
    fn test_get_checks_for_profile_mixed_geiger_follows_security_full() {
        use crate::config::{DetectedProfile, ProfileKind, test_config_builder};
        use std::path::PathBuf;

        let mixed_cargo = || DetectedProfile {
            kind: ProfileKind::Mixed,
            has_package_json: false,
            has_tsconfig: false,
            has_cargo: true,
            has_pyproject: false,
            has_python_source: false,
            has_js_source: false,
            cargo_root: Some(PathBuf::from(".")),
            rust_dirs: vec![PathBuf::from(".")],
            is_workspace: false,
        };

        // Default: geiger absent from a mixed cargo profile.
        let default_cfg = test_config_builder().profile(mixed_cargo()).build();
        let default_names: Vec<String> = get_checks_for_profile(&default_cfg)
            .into_iter()
            .map(|check| check.name().to_string())
            .collect();
        assert!(!default_names.iter().any(|name| name == "Cargo geiger"));

        // With --security-full: geiger joins the mixed profile.
        let full_cfg = test_config_builder()
            .profile(mixed_cargo())
            .security_full(true)
            .build();
        let full_names: Vec<String> = get_checks_for_profile(&full_cfg)
            .into_iter()
            .map(|check| check.name().to_string())
            .collect();
        assert!(full_names.iter().any(|name| name == "Cargo geiger"));
    }

    #[test]
    fn test_get_checks_for_profile_runs_python_for_pyproject_only_in_mixed_rust_repo() {
        // PR #12 review #11: a pyproject.toml is an explicit Python project
        // declaration, so a mixed Rust+Python repo that declares pyproject (even
        // without .py source yet) must run Ruff/Mypy/Pytest, not silently drop
        // them. (Reverses the earlier PV-05 "tooling-only pyproject does not
        // qualify" stance for the declared-project case.)
        use crate::config::{DetectedProfile, ProfileKind, test_config_builder};
        use std::path::PathBuf;

        let config = test_config_builder()
            .profile(DetectedProfile {
                kind: ProfileKind::Mixed,
                has_package_json: false,
                has_tsconfig: false,
                has_cargo: true,
                has_pyproject: true,
                has_python_source: false,
                has_js_source: false,
                cargo_root: Some(PathBuf::from(".")),
                rust_dirs: vec![PathBuf::from(".")],
                is_workspace: false,
            })
            .run_lint(true)
            .run_tests(true)
            .build();
        let check_names: Vec<String> = get_checks_for_profile(&config)
            .into_iter()
            .map(|check| check.name().to_string())
            .collect();

        assert!(check_names.iter().any(|name| name == "Cargo check"));
        assert!(check_names.iter().any(|name| name == "Ruff"));
        assert!(check_names.iter().any(|name| name == "Mypy"));
        assert!(check_names.iter().any(|name| name == "Pytest"));
    }

    #[test]
    fn test_has_tool_crash_rust_panic() {
        let output = "thread 'main' panicked at 'index out of bounds'";
        assert!(has_tool_crash(output));
    }

    #[test]
    fn test_has_tool_crash_segfault() {
        assert!(has_tool_crash("Segmentation fault (core dumped)"));
    }

    #[test]
    fn test_has_tool_crash_sigabrt() {
        assert!(has_tool_crash("Process received SIGABRT"));
    }

    #[test]
    fn test_has_tool_crash_stack_overflow() {
        assert!(has_tool_crash("fatal runtime error: stack overflow"));
    }

    #[test]
    fn test_has_tool_crash_clean_output() {
        assert!(!has_tool_crash("All checks passed successfully"));
    }

    #[test]
    fn test_has_tool_crash_panic_word_without_thread() {
        // "panic" alone without "thread '" should not trigger
        assert!(!has_tool_crash("Don't panic, everything is fine"));
    }

    #[test]
    fn test_has_tool_crash_ignores_test_harness_names() {
        let output = "\
test checks::tests::test_has_tool_crash_sigabrt ... ok
test checks::tests::test_has_tool_crash_rust_panic ... ok
test result: ok. 2 passed; 0 failed
";
        assert!(!has_tool_crash(output));
    }

    /// `cargo audit --json` stdout naming an advisory whose title reads like a
    /// crash. Neutral fixture: the shape is the real report's, the text is not.
    fn audit_json_with_crash_words() -> String {
        serde_json::json!({
            "vulnerabilities": {"found": true, "count": 2, "list": [
                {"advisory": {"id": "RUSTSEC-0000-0001", "package": "demo-url",
                    "title": "Stack overflow in `Url::origin()` on nested URLs",
                    "description": "thread 'main' panicked on input; Segmentation fault; SIGSEGV"}},
                {"advisory": {"id": "RUSTSEC-0000-0002", "package": "demo-json",
                    "title": "fatal runtime error: stack overflow when parsing deep input"}}
            ]}
        })
        .to_string()
    }

    #[test]
    fn data_inside_structured_tool_output_is_not_a_crash() {
        // Single-line JSON (cargo audit, semgrep) and a pretty-printed document.
        let compact = audit_json_with_crash_words();
        assert!(find_hard_fail_signatures(&compact).is_empty());
        assert!(find_hard_fail_signatures(&format!("{compact}\n\n")).is_empty());
        let pretty = serde_json::to_string_pretty(
            &serde_json::from_str::<serde_json::Value>(&compact).unwrap(),
        )
        .unwrap();
        assert!(find_hard_fail_signatures(&pretty).is_empty());

        // Semgrep reports scanned code; Python source naming a traceback is data.
        let semgrep = serde_json::json!({"results": [{"check_id": "demo.rule",
            "extra": {"lines": "print('Traceback (most recent call last):')",
                "message": "AddressSanitizer finding text"}}], "errors": []})
        .to_string();
        assert!(find_hard_fail_signatures(&format!("{semgrep}\nscanned 3 files\n")).is_empty());

        // Stderr noise beside the document is still read, and stays clean.
        let with_stderr = format!("{compact}\n    Fetching advisory database\n");
        assert!(!has_tool_crash(&with_stderr));
    }

    #[test]
    fn a_real_crash_beside_structured_output_is_still_detected() {
        // The same tool crashing: the runtime prints plain text on stderr.
        let crashed = format!(
            "{}\nthread 'main' has overflowed its stack\nfatal runtime error: stack overflow\n",
            audit_json_with_crash_words()
        );
        let found = find_hard_fail_signatures(&crashed);
        assert!(
            found.contains(&"Fatal runtime error".to_string()),
            "{found:?}"
        );
        assert!(found.contains(&"Stack overflow".to_string()), "{found:?}");

        // A document cut short by the crash: the crash text is not inside it.
        let cut =
            "{\"vulnerabilities\": {\"list\": [\nthread 'main' panicked at src/main.rs:1:1:\n";
        assert_eq!(
            find_hard_fail_signatures(cut),
            vec!["Rust panic".to_string()]
        );

        // A bracketed prefix that happens to parse is not a document line.
        assert_eq!(
            find_hard_fail_signatures("[1] thread 'main' panicked at src/lib.rs:2:3:\n"),
            vec!["Rust panic".to_string()]
        );
        assert!(has_tool_crash(
            "[2026-01-01T00:00:00Z] Segmentation fault (core dumped)"
        ));
    }

    #[test]
    fn a_document_that_never_closes_is_data_not_crash_text() {
        let truncated = "{\"advisory\": {\"title\": \"Stack overflow in parser\", \"id\": ";
        assert!(find_hard_fail_signatures(truncated).is_empty());
    }

    // ── PV-16: process-tree kill on timeout ─────────────────────────
    // The grandchild process-group kill is proven canonically in
    // crate::proc::tests; here we only guard that the checks public fn routes a
    // timeout through the shared helper (returns a timeout error, no hang).

    #[tokio::test]
    async fn test_run_command_with_timeout_public_fn_times_out() {
        // Public-fn shape: a long sleep with a 1s budget must return a timeout
        // error (not hang, not Ok).
        let tmp = tempfile::tempdir().expect("tempdir");
        let result = run_command_with_timeout("sleep", &["30"], tmp.path(), 1).await;
        let err = result.expect_err("sleep 30 with 1s timeout must error");
        assert!(is_timeout_error(&err), "error should be a timeout: {err}");
    }

    /// An explicit budget raises the cap a check command runs under, and a
    /// command that still hits it is reported with the limit that was actually
    /// applied, not the default it replaced.
    #[tokio::test]
    async fn an_explicit_budget_widens_a_command_cap_and_the_timeout_names_it() {
        use crate::config::CommandCaps;
        let tmp = tempfile::tempdir().expect("tempdir");

        // Outside a run's scope, and inside one on the defaults, a command
        // keeps its default cap.
        assert_eq!(command_cap_secs(TEST_TIMEOUT_SECS), TEST_TIMEOUT_SECS);
        assert_eq!(
            with_command_caps(CommandCaps::Default, async {
                command_cap_secs(TEST_TIMEOUT_SECS)
            })
            .await,
            TEST_TIMEOUT_SECS
        );

        // A 1 s default cap would stop `sleep 2`; inside a 4 s budget the call
        // site's cap is the budget and the command finishes.
        let output = with_command_caps(CommandCaps::Budget(Duration::from_secs(4)), async {
            run_command_with_timeout("sleep", &["2"], tmp.path(), command_cap_secs(1)).await
        })
        .await
        .expect("the widened cap lets the command finish");
        assert!(output.status.success());

        // A command that still outruns the widened cap reports the limit that
        // was actually applied, not the default it replaced.
        let err = with_command_caps(CommandCaps::Budget(Duration::from_secs(2)), async {
            run_command_with_timeout("sleep", &["30"], tmp.path(), command_cap_secs(1)).await
        })
        .await
        .expect_err("a command past the widened cap still times out");
        let timeout = err
            .downcast_ref::<CommandTimedOut>()
            .expect("a typed timeout");
        assert_eq!(timeout.timeout_secs, 2);
        assert!(
            timed_out_output(timeout).starts_with(&format!("{TIMEOUT_MARKER} 2s, {NO_RESULT}")),
            "{}",
            timed_out_output(timeout)
        );
    }

    /// What a stopped command printed is labelled, tail-bounded, starts on a
    /// character boundary, survives invalid UTF-8, and says what was left out.
    #[test]
    fn captured_output_is_rendered_as_a_bounded_labelled_tail() {
        let mut stdout = "é".repeat(PARTIAL_OUTPUT_LIMIT_BYTES); // 2 bytes each
        stdout.push_str("END");
        let captured = crate::proc::CapturedBeforeStop {
            stdout: stdout.into_bytes(),
            stderr: b"bad \xff\xfe bytes".to_vec(),
        };
        let rendered = render_captured_before_stop(&captured, "the time limit").unwrap();
        assert!(rendered.starts_with(
            "--- stdout captured before the time limit (partial output, not a result) ---"
        ));
        assert!(rendered.contains("earlier bytes omitted"));
        assert!(rendered.contains("END\n--- stderr captured before the time limit"));
        assert!(rendered.contains("bad \u{fffd}\u{fffd} bytes"));
        let stdout_section = rendered.split("--- stderr").next().unwrap();
        assert!(
            !stdout_section.contains('\u{fffd}'),
            "the stdout tail starts on a character boundary"
        );
        assert!(rendered.len() < PARTIAL_OUTPUT_LIMIT_BYTES + 1024);
        assert!(render_captured_before_stop(&Default::default(), "x").is_none());
    }

    /// libtest names the slow tests; the ones without a later result were
    /// still running when the command was stopped.
    #[test]
    fn slow_tests_without_a_result_are_still_running() {
        let output = "\
running 4 tests
test a::quick ... ok
test b::slow has been running for over 60 seconds
test c::slower has been running for over 60 seconds
test b::slow ... ok
test d::slowest has been running for over 60 seconds
test e::other has been running for over 60 seconds
";
        assert_eq!(tests_still_running(output, 2), ["c::slower", "d::slowest"]);
        assert_eq!(tests_still_running(output, 5).len(), 3);
        assert!(tests_still_running("test x ... ok\n", 3).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_translated_metadata_timeout_keeps_both_streams_off_the_result() {
        struct MetadataProbe;
        #[async_trait::async_trait]
        impl Check for MetadataProbe {
            fn name(&self) -> &str {
                "Cargo check"
            }
            fn check_eligibility(&self, _: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, config: &Config) -> Result<CheckResult> {
                let error = run_command_with_timeout_and_env(
                    "sh",
                    &[
                        "-c",
                        "echo metadata-out; echo metadata-err >&2; exec sleep 30",
                    ],
                    &config.repo_root,
                    1,
                    &[],
                )
                .await
                .expect_err("the metadata command times out");
                assert!(error.is::<CommandTimedOut>());
                // Workspace discovery translates a command error to a
                // domain error and drops the underlying command object.
                anyhow::bail!("{}", scope::WorkspaceError::Timeout.detail())
            }
        }
        let (repo, _) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_owned();
        let storage = tempfile::tempdir().unwrap();
        let cache = Cache::with_dir(storage.path().to_owned(), true);
        let ledger = TaskLedger::new();
        let result =
            execute_live_check(Box::new(MetadataProbe), &config, &cache, Some(&ledger)).await;
        assert_eq!(result.status, CheckStatus::Error);
        assert_eq!(result.output, "cargo metadata timed out");
        let log = ledger
            .partial_output(&result.name)
            .expect("captured metadata log");
        assert!(
            log.contains("metadata-out") && log.contains("metadata-err"),
            "{log}"
        );
    }

    /// A check whose command hit its limit: the result stays "timed out, no
    /// result" (status, output, reason unchanged), the captured output reaches
    /// only the ledger — for the log — and nothing is cached.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_check_keeps_its_partial_output_for_the_log_only() {
        struct Chatty(std::path::PathBuf);
        #[async_trait::async_trait]
        impl Check for Chatty {
            fn name(&self) -> &str {
                "Cargo test"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn cache_key(&self, _config: &Config) -> Option<String> {
                Some("chatty-key".to_string())
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                run_command_with_timeout(
                    "sh",
                    &[
                        "-c",
                        "echo 'test slow::one has been running for over 60 seconds'; \
                         echo 'test result: FAILED. 0 passed; 9 failed' >&2; sleep 30",
                    ],
                    &self.0,
                    1,
                )
                .await?;
                unreachable!("the command must time out")
            }
        }
        let (repo, _head) = repo_with_one_commit();
        let config = rust_config(false, false, false);
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(tmp.path().to_path_buf(), true);
        let ledger = TaskLedger::new();
        let result = execute_live_check(
            Box::new(Chatty(repo.path().to_path_buf())),
            &config,
            &cache,
            Some(&ledger),
        )
        .await;
        assert_eq!(result.status, CheckStatus::Error);
        assert_eq!(
            result.output,
            "timed out after 1s, no result: `sh -c echo 'test slow::one has been running for over 60 seconds'; echo 'test result: FAILED. 0 passed; 9 failed' >&2; sleep 30`"
        );
        assert!(cache.get("Cargo test", "chatty-key").is_none());
        let partial = ledger
            .partial_output("Cargo test")
            .expect("kept for the log");
        assert!(
            partial.contains("partial output, not a result"),
            "{partial}"
        );
        assert!(partial.contains("slow::one has been running"), "{partial}");
        assert!(partial.contains("9 failed"), "{partial}");
        assert_eq!(tests_still_running(&partial, 3), ["slow::one"]);
    }

    #[tokio::test]
    async fn test_run_command_with_timeout_success_returns_output() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let output = run_command_with_timeout("echo", &["hello"], tmp.path(), 10)
            .await
            .expect("echo should succeed");
        assert!(output.status.success(), "echo should exit 0");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("hello"),
            "stdout should contain hello: {stdout}"
        );
    }

    // ── PV-17: cargo-family serialization ───────────────────────────

    #[test]
    fn test_is_cargo_target_check() {
        for name in [
            "Cargo check",
            "Clippy",
            "Rustfmt",
            "Cargo test",
            "Cargo audit",
            "Cargo geiger",
        ] {
            assert!(
                is_cargo_target_check(name),
                "{name} should be a cargo check"
            );
        }
        for name in [
            "Semgrep scan",
            "Ruff",
            "Mypy",
            "Pytest",
            "TypeScript",
            "ESLint",
        ] {
            assert!(
                !is_cargo_target_check(name),
                "{name} should NOT be a cargo check"
            );
        }
    }

    #[tokio::test]
    async fn test_cargo_semaphore_serializes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // N tasks share Semaphore(1); each bumps a counter on acquire and
        // asserts the in-flight count never exceeds 1.
        let sem = Arc::new(Semaphore::new(1));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let sem = Arc::clone(&sem);
            let in_flight = Arc::clone(&in_flight);
            let max_seen = Arc::clone(&max_seen);
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire().await.expect("semaphore never closed");
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(now, Ordering::SeqCst);
                // Hold the permit briefly so overlap would be observable.
                tokio::time::sleep(Duration::from_millis(5)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.expect("task join");
        }

        assert_eq!(
            max_seen.load(Ordering::SeqCst),
            1,
            "Semaphore(1) must never allow more than one cargo task at a time"
        );
    }

    // ── PV-01: missing tool => Skipped, not Failed ──────────────────

    #[test]
    fn test_tool_unavailable_signature_matches_runner_enoent() {
        // prview-generated runner-error string for a missing binary.
        let err = "Failed to run mypy: No such file or directory (os error 2)";
        assert!(tool_unavailable_signature(err));
    }

    #[test]
    fn test_tool_unavailable_signature_ignores_real_type_error() {
        let err = "src/x.py:3: error: Incompatible return value type";
        assert!(!tool_unavailable_signature(err));
    }

    #[test]
    fn test_tool_spawn_failure_in_output_matches_uv_marker() {
        let out =
            "error: Failed to spawn: `mypy`\n  Caused by: No such file or directory (os error 2)";
        assert!(tool_spawn_failure_in_output(out));
    }

    #[test]
    fn test_tool_spawn_failure_in_output_ignores_bare_enoent_in_diagnostics() {
        // P1 guard: a tool's own diagnostic mentioning "no such file or
        // directory" must NOT be read as a spawn failure (would be an invisible
        // pass). Only the unambiguous launcher marker counts.
        let out = "src/a.py:10: error: Cannot read file: No such file or directory";
        assert!(!tool_spawn_failure_in_output(out));
    }

    #[test]
    fn test_skipped_result_is_not_failure() {
        let result = CheckResult {
            name: "Mypy".to_string(),
            status: CheckStatus::Skipped,
            duration: Duration::from_secs(0),
            output: String::new(),
            cached: false,
            provenance: None,
        };
        assert!(!result.is_failure(), "Skipped must not count as a failure");
    }

    #[test]
    fn ledger_distinguishes_pre_spawn_skip_from_executed_skip() {
        use crate::ledger::{SubstrateKey, TaskKey, TaskState};

        let ledger = TaskLedger::new();
        let now = std::time::Instant::now();
        let launcher_error = "Failed to run mypy: No such file or directory (os error 2)";
        let pre_spawn = CheckResult {
            name: "Mypy".to_string(),
            status: CheckStatus::Skipped,
            duration: Duration::from_millis(2),
            output: launcher_error.to_string(),
            cached: false,
            provenance: errored_check_provenance(
                "Mypy",
                &rust_config(false, true, true),
                None,
                launcher_error,
                chrono::Local::now().to_rfc3339(),
                None,
            ),
        };
        let pre_spawn_key = TaskKey::new(
            "Mypy",
            ledger_substrate(pre_spawn.provenance.as_ref(), &ledger),
        );
        record_completed_check(&pre_spawn, &ledger, now, now);

        let entry = ledger
            .lookup(&pre_spawn_key)
            .expect("pre-spawn skip ledger row");
        assert_eq!(
            entry.state,
            TaskState::Skipped {
                reason: launcher_error.to_string()
            }
        );
        assert!(
            entry.queued_at.is_some() && entry.started_at.is_some(),
            "the task was admitted even though its target command did not spawn"
        );

        let executed_skip = CheckResult {
            name: "Runtime skip".to_string(),
            status: CheckStatus::Skipped,
            duration: Duration::from_millis(7),
            output: "tool inspected the tree, then ruled itself out".to_string(),
            cached: false,
            provenance: None,
        };
        record_completed_check(&executed_skip, &ledger, now, now);
        assert_eq!(
            ledger
                .lookup(&TaskKey::new("Runtime skip", SubstrateKey::default()))
                .expect("executed skip ledger row")
                .state,
            TaskState::Run {
                duration: Duration::from_millis(7)
            },
            "status Skipped alone is not proof that no command ran"
        );
    }

    /// An empty test selection is a skip the ledger can see, because the check
    /// publishes the proof: no command, and `NothingSelected` as what executed.
    /// Recording it as a `Run` of a few microseconds would put a suite that
    /// never started into the run's live coverage.
    #[test]
    fn ledger_reads_an_empty_test_selection_as_a_skip() {
        use crate::ledger::{TaskKey, TaskState};

        let ledger = TaskLedger::new();
        let now = std::time::Instant::now();
        let config = rust_config(false, true, true);
        let reason = scope::NO_TESTS_RELATED_TO_THE_CHANGE.to_string();
        let empty_selection = CheckResult {
            name: "Cargo test".to_string(),
            status: CheckStatus::Skipped,
            duration: Duration::from_millis(3),
            output: reason.clone(),
            cached: false,
            provenance: Some(nothing_selected_provenance(
                "Cargo test",
                &config.repo_root,
                config.repo_root.display().to_string(),
                &config.repo_root,
                chrono::Local::now().to_rfc3339(),
            )),
        };
        let provenance = empty_selection
            .provenance
            .as_ref()
            .expect("an empty selection publishes its proof");
        assert_eq!(provenance.command, NO_COMMAND_RECORDED);
        assert_eq!(provenance.exit_code, None);
        assert_eq!(
            provenance.executed_scope,
            Some(scope::ExecutedScope::NothingSelected)
        );

        let key = TaskKey::new(
            "Cargo test",
            ledger_substrate(empty_selection.provenance.as_ref(), &ledger),
        );
        record_completed_check(&empty_selection, &ledger, now, now);

        assert_eq!(
            ledger
                .lookup(&key)
                .expect("empty-selection ledger row")
                .state,
            TaskState::Skipped { reason },
            "a suite that never spawned a process is not a run",
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_js_command_prefers_local_node_modules_bin() {
        // PR #12 review #15/#17: a tool present in node_modules/.bin must be
        // executed DIRECTLY, never through npx (which can prompt / hit the
        // registry). Prove both the resolver and that run_js_command runs the
        // local bin (its output could only come from the local script).
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let bindir = tmp.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bindir).unwrap();
        let toolpath = bindir.join("faketool");
        // Close and fsync the write fd in its own scope BEFORE chmod + spawn, so
        // the file is fully flushed and no writable descriptor to it lingers in
        // this thread when execve runs (first half of the ETXTBSY hardening).
        {
            use std::io::Write as _;
            let mut f = std::fs::File::create(&toolpath).expect("create faketool");
            f.write_all(b"#!/bin/sh\necho LOCAL_BIN_RAN\n")
                .expect("write faketool");
            f.sync_all().expect("sync faketool");
        }
        let mut perms = std::fs::metadata(&toolpath).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&toolpath, perms).unwrap();

        assert!(
            local_js_bin("faketool", tmp.path()).is_some(),
            "installed tool must resolve to a local bin"
        );
        assert!(
            local_js_bin("absent", tmp.path()).is_none(),
            "absent tool must not resolve (caller falls back to npx)"
        );

        // On Linux a parallel test's fork can transiently inherit the write fd to
        // this freshly written executable, so execve races with "Text file busy"
        // (os error 26). Retry the spawn a few times; the racing child exec's and
        // drops the inherited fd almost immediately.
        let mut run = None;
        for attempt in 0..8u32 {
            match run_js_command_with_timeout("faketool", &[], tmp.path(), 10).await {
                Ok(o) => {
                    run = Some(o);
                    break;
                }
                Err(e) if attempt < 7 && e.to_string().contains("os error 26") => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("local bin should run: {e}"),
            }
        }
        let run = run.expect("local bin should run within the ETXTBSY retry budget");
        let stdout = String::from_utf8_lossy(&run.output.stdout);
        assert!(
            stdout.contains("LOCAL_BIN_RAN"),
            "run_js_command must exec the local bin directly, got: {stdout}"
        );
        assert_eq!(
            run.program, toolpath,
            "the runner must report the binary it spawned, so provenance cannot \
             invent a launcher that never ran"
        );
    }

    /// The runner executes `<cwd>/node_modules/.bin/<tool>` and nothing else,
    /// so the published `command` must name that path. It used to be rebuilt
    /// from `which::which("pnpm")` at each call site, so a successful direct run
    /// published `pnpm exec eslint …` — a command no part of the run executed.
    #[cfg(unix)]
    #[tokio::test]
    async fn eslint_provenance_reports_the_executed_binary() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("target bin dir");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let tool = bin_dir.join("eslint");
        // One warning under the tool's own cwd, the way ESLint prints it: the
        // snapshot sits in the temp dir, whose name must not make it "generated".
        std::fs::write(
            &tool,
            b"#!/bin/sh\nprintf '%s/src/app.ts\\n  1:1  warning  w  no-console\\n' \"$(pwd -P)\"\nexit 1\n",
        )
        .expect("target-owned eslint");
        let mut permissions = std::fs::metadata(&tool).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&tool, permissions).expect("executable tool");
        let target = commit_fixture(
            root,
            "target owns its own eslint",
            &["package.json", "node_modules/.bin/eslint"],
        );

        let config = exact_js_config(root, &target);
        // The run checks the reviewed commit out into a fresh snapshot and
        // execs the eslint written there. A parallel test's fork can inherit
        // that write descriptor for a moment, so the exec fails with "Text
        // file busy" (ETXTBSY). Retry the whole run, only for that error and
        // within a bounded budget; each retry checks out a new snapshot.
        let mut result = None;
        for attempt in 0..40u32 {
            match typescript::ESLintCheck.run(&config).await {
                Ok(run) => {
                    result = Some(run);
                    break;
                }
                Err(e)
                    if attempt < 39
                        && e.chain().any(|cause| {
                            cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                                io.kind() == std::io::ErrorKind::ExecutableFileBusy
                            }) || cause.to_string().contains("Text file busy")
                        }) =>
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("exact ESLint run: {e:#}"),
            }
        }
        let result = result.expect("exact ESLint run within the ETXTBSY retry budget");

        assert_eq!(result.status, CheckStatus::Warnings, "{}", result.output);
        let provenance = result.provenance.expect("ESLint provenance");
        let executed = format!("{}/node_modules/.bin/eslint", provenance.cwd);
        assert!(
            provenance.command.starts_with(&executed),
            "provenance must name the binary that ran ({executed}), got: {}",
            provenance.command,
        );
        assert!(
            !provenance.command.contains("pnpm") && !provenance.command.contains("npx"),
            "no package-manager launcher takes part in a resolved JS run: {}",
            provenance.command,
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_same_head_eslint_borrows_missing_tool_inside_target_owned_bin() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let node_modules = root.join("node_modules");
        std::fs::create_dir(&node_modules).expect("target node_modules");
        std::fs::write(
            node_modules.join("committed-marker.txt"),
            "owned by target commit\n",
        )
        .expect("target marker");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let bin_dir = node_modules.join(".bin");
        std::fs::create_dir(&bin_dir).expect("target bin dir");
        std::fs::write(bin_dir.join("target-tool"), "target-owned\n")
            .expect("target-owned sibling tool");

        let run_git = |args: &[&str]| {
            let output = crate::git::cmd::git_cmd()
                .args(args)
                .current_dir(root)
                .output()
                .expect("git command");
            assert!(output.status.success(), "git {args:?} failed");
        };
        run_git(&[
            "add",
            "-f",
            "package.json",
            "node_modules/committed-marker.txt",
            "node_modules/.bin/target-tool",
        ]);
        run_git(&["commit", "-q", "-m", "target owns partial bin"]);
        let target = git2::Repository::open(root)
            .expect("open fixture")
            .head()
            .expect("fixture head")
            .peel_to_commit()
            .expect("head commit")
            .id()
            .to_string();

        let ambient_eslint = node_modules.join("eslint");
        std::fs::create_dir(&ambient_eslint).expect("ambient eslint package");
        std::fs::write(ambient_eslint.join("package-marker"), "ambient package\n")
            .expect("ambient eslint package marker");
        let eslint = bin_dir.join("eslint");
        {
            let mut executable = std::fs::File::create(&eslint).expect("ambient eslint");
            executable
                .write_all(
                    b"#!/bin/sh\ntest -f node_modules/committed-marker.txt || exit 9\ntest -f node_modules/eslint/package-marker || exit 10\nprintf 'COLLISION_ESLINT_RAN\\n'\n",
                )
                .expect("write ambient eslint");
            executable.sync_all().expect("sync ambient eslint");
        }
        let mut permissions = std::fs::metadata(&eslint)
            .expect("eslint metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&eslint, permissions).expect("make eslint executable");

        let mut config = test_config();
        config.profile = crate::config::test_js_profile(false);
        config.repo_root = root.to_path_buf();
        config.target = Some(target.clone());
        config.pinned_target = Some(crate::git::ResolvedRef {
            name: target.clone(),
            commit_id: target.clone(),
            is_remote: false,
        });
        config.run_lint = true;

        let check = typescript::ESLintCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            CheckEligibility::Run
        ));
        let result = check.run(&config).await.expect("exact ESLint run");

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(!result.cached);
        assert!(result.output.contains("COLLISION_ESLINT_RAN"));
        assert!(
            !result.output.contains("Command \"eslint\" not found"),
            "a resolved tool must not fall through to a launcher-level failure",
        );
        let provenance = result.provenance.expect("ESLint provenance");
        assert_ne!(provenance.cwd, root.display().to_string());
        assert_eq!(provenance.target_sha.as_deref(), Some(target.as_str()));
        assert_eq!(
            provenance.tree_state,
            Some(TreeState::SnapshotBorrowedDeps),
            "the concrete eslint path crosses a link created by prview",
        );
        assert_ne!(provenance.tree_state, Some(TreeState::Snapshot));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_eslint_target_owned_bin_symlink_executes_target_as_snapshot() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let node_modules = root.join("node_modules");
        let owned_bin = node_modules.join("bin-owned");
        std::fs::create_dir_all(&owned_bin).expect("target-owned bin dir");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let eslint = owned_bin.join("eslint");
        {
            let mut executable = std::fs::File::create(&eslint).expect("target eslint");
            executable
                .write_all(b"#!/bin/sh\nprintf 'TARGET_SYMLINK_ESLINT_RAN\\n'\n")
                .expect("write target eslint");
            executable.sync_all().expect("sync target eslint");
        }
        let mut permissions = std::fs::metadata(&eslint)
            .expect("target eslint metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&eslint, permissions).expect("make target eslint executable");
        std::os::unix::fs::symlink("bin-owned", node_modules.join(".bin"))
            .expect("target-owned .bin symlink");

        let run_git = |args: &[&str]| {
            let output = crate::git::cmd::git_cmd()
                .args(args)
                .current_dir(root)
                .output()
                .expect("git command");
            assert!(output.status.success(), "git {args:?} failed");
        };
        run_git(&[
            "add",
            "-f",
            "package.json",
            "node_modules/.bin",
            "node_modules/bin-owned/eslint",
        ]);
        run_git(&["commit", "-q", "-m", "target owns symlinked bin"]);
        let target = git2::Repository::open(root)
            .expect("open fixture")
            .head()
            .expect("fixture head")
            .peel_to_commit()
            .expect("head commit")
            .id()
            .to_string();

        // Make the operator checkout prove nothing about target eligibility.
        // The exact target still contains the symlink and executable; HEAD does not.
        run_git(&["rm", "-q", "-r", "node_modules"]);
        run_git(&["commit", "-q", "-m", "operator head removes target tool"]);
        assert!(!root.join("node_modules/.bin/eslint").exists());

        let mut config = test_config();
        config.profile = crate::config::test_js_profile(false);
        config.repo_root = root.to_path_buf();
        config.target = Some(target.clone());
        config.pinned_target = Some(crate::git::ResolvedRef {
            name: target.clone(),
            commit_id: target.clone(),
            is_remote: false,
        });
        config.run_lint = true;

        let check = typescript::ESLintCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            CheckEligibility::Run
        ));
        let result = check.run(&config).await.expect("exact ESLint run");

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(!result.cached);
        assert!(result.output.contains("TARGET_SYMLINK_ESLINT_RAN"));
        let provenance = result.provenance.expect("ESLint provenance");
        assert_eq!(provenance.target_sha.as_deref(), Some(target.as_str()));
        assert_eq!(provenance.tree_state, Some(TreeState::Snapshot));
        assert_ne!(
            provenance.tree_state,
            Some(TreeState::SnapshotBorrowedDeps),
            "target-owned symlink shape must not impersonate a prview-created borrow",
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_eslint_target_owned_pnpm_shim_reports_borrowed_payload() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("target bin dir");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let shim = bin_dir.join("eslint");
        std::fs::write(
            &shim,
            b"#!/bin/sh\nbasedir=$(dirname \"$0\")\nexec node \"$basedir/../eslint/bin/eslint.js\" \"$@\"\n",
        )
        .expect("pnpm-style shim");
        let mut permissions = std::fs::metadata(&shim).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&shim, permissions).expect("executable shim");
        let target = commit_fixture(
            root,
            "target owns pnpm shim",
            &["package.json", "node_modules/.bin/eslint"],
        );

        let payload_dir = root.join("node_modules/eslint/bin");
        std::fs::create_dir_all(&payload_dir).expect("ambient eslint package");
        std::fs::write(
            payload_dir.join("eslint.js"),
            "console.log('PNPM_BORROWED_PAYLOAD_RAN')\n",
        )
        .expect("ambient eslint payload");

        let config = exact_js_config(root, &target);
        let check = typescript::ESLintCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            CheckEligibility::Run
        ));
        let result = check.run(&config).await.expect("exact ESLint run");

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(result.output.contains("PNPM_BORROWED_PAYLOAD_RAN"));
        let provenance = result.provenance.expect("ESLint provenance");
        assert_eq!(
            provenance.tree_state,
            Some(TreeState::SnapshotBorrowedDeps),
            "the shim's executed sibling payload is prview-borrowed",
        );
        assert_ne!(provenance.tree_state, Some(TreeState::Snapshot));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_eslint_unrecognized_wrapper_closure_is_unproven() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("target bin dir");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let wrapper = bin_dir.join("eslint");
        std::fs::write(
            &wrapper,
            b"#!/bin/sh\ntool_dir=$(dirname \"$0\")\nexec node \"$tool_dir/../eslint/bin/eslint.js\" \"$@\"\n",
        )
        .expect("unrecognized wrapper");
        let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&wrapper, permissions).expect("executable wrapper");
        let target = commit_fixture(
            root,
            "target owns unrecognized wrapper",
            &["package.json", "node_modules/.bin/eslint"],
        );

        let payload_dir = root.join("node_modules/eslint/bin");
        std::fs::create_dir_all(&payload_dir).expect("ambient eslint package");
        std::fs::write(
            payload_dir.join("eslint.js"),
            "console.log('UNRECOGNIZED_AMBIENT_PAYLOAD_RAN')\n",
        )
        .expect("ambient eslint payload");

        let config = exact_js_config(root, &target);
        let result = typescript::ESLintCheck
            .run(&config)
            .await
            .expect("exact ESLint run");

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(result.output.contains("UNRECOGNIZED_AMBIENT_PAYLOAD_RAN"));
        let provenance = result.provenance.expect("ESLint provenance");
        assert_eq!(
            provenance.tree_state,
            Some(TreeState::SnapshotUnprovenDeps),
            "an unreadable wrapper grammar withholds the exact claim without \
             inventing a borrow nobody observed",
        );
        assert_ne!(provenance.tree_state, Some(TreeState::Snapshot));
        assert_ne!(
            provenance.tree_state,
            Some(TreeState::SnapshotBorrowedDeps),
            "`borrowed` is a claim with evidence; this closure produced none",
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_eslint_shebangless_launcher_is_unproven_not_an_exact_snapshot() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("target bin dir");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let launcher = bin_dir.join("eslint");
        // No `#!` at all. That is NOT a native binary: `Command` spawns through
        // `execvp`, POSIX requires `execvp` to retry an `ENOEXEC` file through
        // `/bin/sh`, and the shell then honours every indirection in the line
        // below. Treating "no shebang" as proof of a bounded closure published
        // `snapshot` for a run that executed the operator's uncommitted bytes.
        std::fs::write(
            &launcher,
            b"exec node \"$(dirname \"$0\")/../eslint/bin/eslint.js\" \"$@\"\n",
        )
        .expect("shebangless launcher");
        let mut permissions = std::fs::metadata(&launcher).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&launcher, permissions).expect("executable launcher");
        let target = commit_fixture(
            root,
            "target owns a shebangless launcher",
            &["package.json", "node_modules/.bin/eslint"],
        );

        // The payload the launcher executes exists ONLY in the operator's
        // working tree — it is in no commit.
        let payload_dir = root.join("node_modules/eslint/bin");
        std::fs::create_dir_all(&payload_dir).expect("ambient eslint package");
        std::fs::write(
            payload_dir.join("eslint.js"),
            "console.log('SHEBANGLESS_AMBIENT_PAYLOAD_RAN')\n",
        )
        .expect("ambient eslint payload");

        let config = exact_js_config(root, &target);
        // An `ENOEXEC` launcher has two different futures, and which one a host
        // gets is a property of the SPAWN PATH, not of this product. Where the
        // spawn goes through `fork` + `execvp` (and on macOS, measured), POSIX
        // requires the retry through `/bin/sh` and the ambient payload really
        // runs; on Rust's default `posix_spawn` path glibc hands `ENOEXEC` back
        // instead, so nothing runs at all — measured on Linux CI as
        // `Exec format error (os error 8)`, which is what made this cell fail
        // there while passing locally. Both worlds are acceptable and this
        // pins what must hold in EITHER: an exact `Snapshot` is never claimed.
        let result = match typescript::ESLintCheck.run(&config).await {
            Ok(result) => result,
            Err(error) => {
                let reported = format!("{error:#}");
                assert!(
                    reported.contains("failed to spawn"),
                    "the only acceptable failure here is the launcher refusing to \
                     exec at all (fail-closed, nothing was scanned and nothing was \
                     claimed), got: {reported}",
                );
                return;
            }
        };

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(
            result.output.contains("SHEBANGLESS_AMBIENT_PAYLOAD_RAN"),
            "the shebangless launcher must really reach the ambient payload, \
             otherwise this fixture proves nothing: {}",
            result.output,
        );
        let provenance = result.provenance.expect("ESLint provenance");
        assert_eq!(
            provenance.tree_state,
            Some(TreeState::SnapshotUnprovenDeps),
            "a missing interpreter directive leaves the closure unread, so the \
             pack must say so instead of certifying the scan",
        );
        assert_ne!(
            provenance.tree_state,
            Some(TreeState::Snapshot),
            "ambient bytes executed here; `snapshot` would be a false exact claim",
        );
    }

    /// The bytes are a real pnpm shim taken from an actual installation, not a
    /// shape reconstructed to fit the recognizer: ~18 active lines, a
    /// `sed`-normalised `basedir`, a `case uname` block, a `NODE_PATH` export
    /// and an `if [ -x "$basedir/node" ]` fork. Only two substitutions were made
    /// — the payload package name, and the absolute store paths, replaced with a
    /// neutral prefix so no operator path enters this repository.
    ///
    /// Everything here is target-owned: shim and payload are both in the commit
    /// and no file is ambient. The honest answer is therefore neither `snapshot`
    /// (prview cannot read this grammar, so it proved nothing) nor
    /// `snapshot-borrowed-deps` (nothing borrowed was observed).
    #[cfg(unix)]
    #[tokio::test]
    async fn exact_eslint_real_pnpm_shim_closure_is_unproven() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("target bin dir");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let payload_dir = root.join("node_modules/eslint/bin");
        std::fs::create_dir_all(&payload_dir).expect("target eslint package");
        std::fs::write(
            payload_dir.join("eslint.js"),
            "console.log('REAL_PNPM_SHIM_TARGET_PAYLOAD_RAN')\n",
        )
        .expect("target eslint payload");
        let shim = bin_dir.join("eslint");
        std::fs::write(
            &shim,
            br#"#!/bin/sh
basedir=$(dirname "$(echo "$0" | sed -e 's,\\,/,g')")

case `uname` in
    *CYGWIN*|*MINGW*|*MSYS*)
        if command -v cygpath > /dev/null 2>&1; then
            basedir=`cygpath -w "$basedir"`
        fi
    ;;
esac

if [ -z "$NODE_PATH" ]; then
  export NODE_PATH="/opt/pnpm-store/.pnpm/eslint@9.0.0/node_modules/eslint/node_modules:/opt/pnpm-store/.pnpm/eslint@9.0.0/node_modules:/opt/pnpm-store/.pnpm/node_modules"
else
  export NODE_PATH="/opt/pnpm-store/.pnpm/eslint@9.0.0/node_modules/eslint/node_modules:/opt/pnpm-store/.pnpm/eslint@9.0.0/node_modules:/opt/pnpm-store/.pnpm/node_modules:$NODE_PATH"
fi
if [ -x "$basedir/node" ]; then
  exec "$basedir/node"  "$basedir/../eslint/bin/eslint.js" "$@"
else
  exec node  "$basedir/../eslint/bin/eslint.js" "$@"
fi
"#,
        )
        .expect("real pnpm shim");
        let mut permissions = std::fs::metadata(&shim).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&shim, permissions).expect("executable shim");
        let target = commit_fixture(
            root,
            "target owns a real pnpm shim and its payload",
            &[
                "package.json",
                "node_modules/.bin/eslint",
                "node_modules/eslint/bin/eslint.js",
            ],
        );

        let config = exact_js_config(root, &target);
        let result = typescript::ESLintCheck
            .run(&config)
            .await
            .expect("exact ESLint run");

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(
            result.output.contains("REAL_PNPM_SHIM_TARGET_PAYLOAD_RAN"),
            "the real shim must execute its committed payload: {}",
            result.output,
        );
        let provenance = result.provenance.expect("ESLint provenance");
        assert_eq!(
            provenance.tree_state,
            Some(TreeState::SnapshotUnprovenDeps),
            "prview recognises no real package-manager shim grammar, and not \
             recognising one is not evidence of a borrow",
        );
        assert_ne!(
            provenance.tree_state,
            Some(TreeState::SnapshotBorrowedDeps),
            "every byte in this closure is in the commit; calling it borrowed \
             makes `borrowed` a bag for unread files",
        );
        assert_ne!(
            provenance.tree_state,
            Some(TreeState::Snapshot),
            "the grammar was never read, so target-only was never proved",
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_eslint_direct_node_shebang_closure_is_unproven() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("target bin dir");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let tool = bin_dir.join("eslint");
        // A `node` interpreter directive with the whole program inline. Nothing
        // is borrowed and nothing indirects, but the recognized grammars are
        // shell grammars: prview cannot read a JS program's closure, so it must
        // not pretend to have proved one either way.
        std::fs::write(
            &tool,
            b"#!/usr/bin/env node\nconsole.log('DIRECT_NODE_INLINE_RAN')\n",
        )
        .expect("direct node tool");
        let mut permissions = std::fs::metadata(&tool).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&tool, permissions).expect("executable tool");
        let target = commit_fixture(
            root,
            "target owns a direct node tool",
            &["package.json", "node_modules/.bin/eslint"],
        );

        let config = exact_js_config(root, &target);
        let result = typescript::ESLintCheck
            .run(&config)
            .await
            .expect("exact ESLint run");

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(
            result.output.contains("DIRECT_NODE_INLINE_RAN"),
            "the direct node tool must run: {}",
            result.output,
        );
        let provenance = result.provenance.expect("ESLint provenance");
        assert_eq!(
            provenance.tree_state,
            Some(TreeState::SnapshotUnprovenDeps),
            "a JS interpreter directive is outside every recognized grammar",
        );
        assert_ne!(provenance.tree_state, Some(TreeState::Snapshot));
        assert_ne!(provenance.tree_state, Some(TreeState::SnapshotBorrowedDeps));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_eslint_direct_script_ignores_wrapper_text_in_comments() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("target bin dir");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let tool = bin_dir.join("eslint");
        std::fs::write(
            &tool,
            b"#!/bin/sh\n# Documentation example only: require(\"never-loaded\")\nprintf 'DIRECT_TARGET_ONLY_RAN\\n'\n",
        )
        .expect("direct target tool");
        let mut permissions = std::fs::metadata(&tool).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&tool, permissions).expect("executable target tool");
        let target = commit_fixture(
            root,
            "target owns direct tool with wrapper-like comment",
            &["package.json", "node_modules/.bin/eslint"],
        );

        let unrelated = root.join("node_modules/unrelated");
        std::fs::create_dir_all(&unrelated).expect("ambient unrelated package");
        std::fs::write(unrelated.join("index.js"), "console.log('UNRELATED')\n")
            .expect("ambient unrelated payload");

        let config = exact_js_config(root, &target);
        let result = typescript::ESLintCheck
            .run(&config)
            .await
            .expect("exact ESLint run");

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(result.output.contains("DIRECT_TARGET_ONLY_RAN"));
        assert!(!result.output.contains("UNRELATED"));
        let provenance = result.provenance.expect("ESLint provenance");
        assert_eq!(
            provenance.tree_state,
            Some(TreeState::Snapshot),
            "comments and string literals are not structural wrapper evidence",
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_eslint_non_executable_file_fails_before_spawn() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("target bin dir");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let marker = root.join("nonexec-spawned");
        let tool = bin_dir.join("eslint");
        std::fs::write(
            &tool,
            format!("#!/bin/sh\nprintf ran > '{}'\n", marker.display()),
        )
        .expect("non-executable target tool");
        let mut permissions = std::fs::metadata(&tool).unwrap().permissions();
        permissions.set_mode(0o644);
        std::fs::set_permissions(&tool, permissions).expect("remove execute bits");
        let target = commit_fixture(
            root,
            "target owns non-executable tool",
            &["package.json", "node_modules/.bin/eslint"],
        );

        let config = exact_js_config(root, &target);
        let check = typescript::ESLintCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            CheckEligibility::Run
        ));
        let error = check
            .run(&config)
            .await
            .expect_err("a non-executable tool must fail before spawn");

        assert!(
            error.to_string().contains("not executable before spawn"),
            "unexpected pre-spawn error: {error:#}",
        );
        assert!(
            !error.to_string().contains("Permission denied"),
            "the OS spawn boundary must not decide tool eligibility: {error:#}",
        );
        assert!(!marker.exists(), "the non-executable tool must never run");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_eslint_target_wrapper_reports_borrowed_transitive_dependency() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let bin_dir = root.join("node_modules/.bin");
        let payload_dir = root.join("node_modules/eslint/bin");
        std::fs::create_dir_all(&bin_dir).expect("target bin dir");
        std::fs::create_dir_all(&payload_dir).expect("target eslint package");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let shim = bin_dir.join("eslint");
        std::fs::write(
            &shim,
            b"#!/bin/sh\nbasedir=$(dirname \"$0\")\nexec node \"$basedir/../eslint/bin/eslint.js\" \"$@\"\n",
        )
        .expect("pnpm-style shim");
        let mut permissions = std::fs::metadata(&shim).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&shim, permissions).expect("executable shim");
        std::fs::write(
            payload_dir.join("eslint.js"),
            "require('helper'); console.log('TARGET_PAYLOAD_RAN')\n",
        )
        .expect("target eslint payload");
        let target = commit_fixture(
            root,
            "target owns wrapper and payload",
            &[
                "package.json",
                "node_modules/.bin/eslint",
                "node_modules/eslint/bin/eslint.js",
            ],
        );

        let helper_dir = root.join("node_modules/helper");
        std::fs::create_dir_all(&helper_dir).expect("ambient helper package");
        std::fs::write(
            helper_dir.join("index.js"),
            "console.log('BORROWED_TRANSITIVE_DEP_RAN')\n",
        )
        .expect("ambient helper payload");

        let config = exact_js_config(root, &target);
        let result = typescript::ESLintCheck
            .run(&config)
            .await
            .expect("exact ESLint run");

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(result.output.contains("BORROWED_TRANSITIVE_DEP_RAN"));
        assert!(result.output.contains("TARGET_PAYLOAD_RAN"));
        let provenance = result.provenance.expect("ESLint provenance");
        assert_eq!(
            provenance.tree_state,
            Some(TreeState::SnapshotBorrowedDeps),
            "a target wrapper can dynamically load a prview-borrowed transitive package",
        );
        assert_ne!(provenance.tree_state, Some(TreeState::Snapshot));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_eslint_absolute_target_symlink_reports_external_bytes() {
        use std::os::unix::fs::PermissionsExt;

        let external = tempfile::tempdir().expect("external tool dir");
        let external_tool = external.path().join("eslint");
        std::fs::write(
            &external_tool,
            b"#!/bin/sh\nprintf 'ABSOLUTE_EXTERNAL_ESLINT_RAN\\n'\n",
        )
        .expect("external eslint");
        let mut permissions = std::fs::metadata(&external_tool).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&external_tool, permissions).expect("external executable");

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let node_modules = root.join("node_modules");
        std::fs::create_dir(&node_modules).expect("target node_modules");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        std::os::unix::fs::symlink(external.path(), node_modules.join(".bin"))
            .expect("absolute target bin symlink");
        let target = commit_fixture(
            root,
            "target owns absolute bin symlink",
            &["package.json", "node_modules/.bin"],
        );

        let config = exact_js_config(root, &target);
        let check = typescript::ESLintCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            CheckEligibility::Run
        ));
        let result = check.run(&config).await.expect("exact ESLint run");

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(result.output.contains("ABSOLUTE_EXTERNAL_ESLINT_RAN"));
        let provenance = result.provenance.expect("ESLint provenance");
        assert_eq!(
            provenance.tree_state,
            Some(TreeState::SnapshotBorrowedDeps),
            "host-local bytes behind a target-owned absolute symlink are not an exact snapshot",
        );
        assert_ne!(provenance.tree_state, Some(TreeState::Snapshot));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn exact_eslint_casefolded_prview_link_reports_borrowed() {
        use std::os::unix::fs::PermissionsExt;

        let external = tempfile::tempdir().expect("external tool dir");
        let external_tool = external.path().join("eslint");
        std::fs::write(
            &external_tool,
            b"#!/bin/sh\nprintf 'CASEFOLD_BORROWED_ESLINT_RAN\\n'\n",
        )
        .expect("external eslint");
        let mut permissions = std::fs::metadata(&external_tool).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&external_tool, permissions).expect("external executable");

        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("target bin dir");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        std::fs::write(bin_dir.join("target-tool"), "target-owned\n").expect("target tool");
        let target = commit_fixture(
            root,
            "target owns partial bin",
            &["package.json", "node_modules/.bin/target-tool"],
        );
        std::os::unix::fs::symlink(&external_tool, bin_dir.join("ESLint"))
            .expect("case-variant ambient eslint");
        assert!(
            bin_dir.join("eslint").is_file(),
            "this regression requires the case-insensitive APFS lookup exercised in F03",
        );

        let config = exact_js_config(root, &target);
        let check = typescript::ESLintCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            CheckEligibility::Run
        ));
        let result = check.run(&config).await.expect("exact ESLint run");

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(result.output.contains("CASEFOLD_BORROWED_ESLINT_RAN"));
        let provenance = result.provenance.expect("ESLint provenance");
        assert_eq!(
            provenance.tree_state,
            Some(TreeState::SnapshotBorrowedDeps),
            "case-folded lookup must retain creator provenance",
        );
        assert_ne!(provenance.tree_state, Some(TreeState::Snapshot));
    }

    #[tokio::test]
    async fn exact_eslint_directory_entry_fails_before_spawn() {
        let (repo, _) = repo_with_one_commit();
        let root = repo.path();
        let directory = root.join("node_modules/.bin/eslint");
        std::fs::create_dir_all(&directory).expect("directory-shaped tool entry");
        std::fs::write(directory.join("not-an-executable"), "fixture\n").expect("fixture");
        std::fs::write(root.join("package.json"), "{\"private\":true}\n")
            .expect("package manifest");
        let target = commit_fixture(
            root,
            "target owns directory-shaped tool",
            &["package.json", "node_modules/.bin/eslint/not-an-executable"],
        );

        let config = exact_js_config(root, &target);
        let eligibility = typescript::ESLintCheck.check_eligibility(&config);
        assert!(
            matches!(eligibility, CheckEligibility::Run),
            "the target-owned entry is admitted for final snapshot resolution: {eligibility:?}",
        );
        assert!(!js_tool_available("eslint", root));
        assert!(local_js_bin("eslint", root).is_none());
        let error = typescript::ESLintCheck
            .run(&config)
            .await
            .expect_err("a directory-shaped tool must fail before spawn");
        assert!(
            error
                .to_string()
                .contains("resolved JS tool disappeared before spawn"),
            "unexpected pre-spawn error: {error:#}",
        );
    }

    #[test]
    fn exact_js_review_skips_when_snapshot_cannot_borrow_node_modules() {
        let (repo, head) = repo_with_one_commit();
        let mut config = test_config();
        config.repo_root = repo.path().to_path_buf();
        config.target = Some(head.clone());
        config.pinned_target = Some(crate::git::ResolvedRef {
            name: head,
            commit_id: config.target.clone().unwrap(),
            is_remote: false,
        });

        let reason = js_tool_unavailable_reason_with("eslint", &config, true, false, false)
            .expect("non-Unix exact snapshot must skip borrowed toolchain");
        assert!(reason.contains("exact-target snapshot"), "{reason}");
        assert!(reason.contains("unsupported on this platform"), "{reason}");

        let mut ambient = config;
        ambient.target = None;
        assert_eq!(
            js_tool_unavailable_reason_with("eslint", &ambient, true, false, false),
            None,
            "ambient local review executes the tool directly from its checkout",
        );
    }

    /// Every check a run considers must leave exactly one ledger entry, stating
    /// how it resolved. A gate that is missing from the ledger is a gate a later
    /// consumer would re-run instead of recognising as already done.
    #[tokio::test]
    async fn run_all_records_one_ledger_entry_per_check() {
        use crate::ledger::{SubstrateKey, TaskKey, TaskKind, TaskLedger, TaskState};
        use async_trait::async_trait;

        struct MockCheck {
            name: &'static str,
            eligibility: CheckEligibility,
            cache_key: Option<&'static str>,
        }

        #[async_trait]
        impl Check for MockCheck {
            fn name(&self) -> &str {
                self.name
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                self.eligibility.clone()
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                Ok(CheckResult {
                    name: self.name.to_string(),
                    status: CheckStatus::Passed,
                    duration: Duration::from_millis(7),
                    output: "ok".to_string(),
                    cached: false,
                    provenance: None,
                })
            }
            fn cache_key(&self, _config: &Config) -> Option<String> {
                self.cache_key.map(str::to_string)
            }
        }

        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.quiet = true;

        // A pre-populated entry so the cache-hit path is exercised for real,
        // aged an hour so the replay has a non-trivial age to report.
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), true);
        cache
            .set("Mock cached", "cached-key", "passed", Some("replay"), None)
            .expect("seed cache");
        crate::cache::backdate(
            &cache.entry_path("Mock cached", "cached-key"),
            Duration::from_secs(3600),
        );

        let checks: Vec<Box<dyn Check>> = vec![
            Box::new(MockCheck {
                name: "Mock ran",
                eligibility: CheckEligibility::Run,
                cache_key: None,
            }),
            Box::new(MockCheck {
                name: "Mock cached",
                eligibility: CheckEligibility::Run,
                cache_key: Some("cached-key"),
            }),
            Box::new(MockCheck {
                name: "Mock skipped",
                eligibility: CheckEligibility::Skip("lint disabled".to_string()),
                cache_key: None,
            }),
        ];

        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::new());
        let (results, skipped) = run_all_checks(checks, cache, &config, &ledger, &governor)
            .await
            .expect("run_all_checks");

        // Behaviour is unchanged: the ledger is written alongside, not instead.
        assert_eq!(results.len(), 2, "one live result plus one cache replay");
        assert_eq!(skipped.len(), 1);

        let entries = ledger.entries();
        assert_eq!(entries.len(), 3, "exactly one ledger entry per check");
        assert!(
            entries.iter().all(|e| e.kind == TaskKind::Check),
            "every entry recorded here is a check"
        );

        // Nothing resolved a run-wide substrate in this cut, and no mock reports
        // provenance, so every key carries the honestly-unknown substrate.
        let key = |name: &str| TaskKey::new(name, SubstrateKey::default());

        let ran = ledger.lookup(&key("Mock ran")).expect("executed check");
        assert_eq!(
            ran.state,
            TaskState::Run {
                duration: Duration::from_millis(7)
            },
            "an executed check records the duration its result reports"
        );
        assert!(
            ran.queued_at.is_some() && ran.started_at.is_some(),
            "an executed check is queued and started"
        );

        let cached = ledger.lookup(&key("Mock cached")).expect("cached check");
        match cached.state {
            TaskState::Cached {
                cache_age_secs,
                origin,
            } => {
                assert_eq!(origin, SubstrateKey::default());
                // The age of the ENTRY that was replayed, not of this run: a
                // gate reported as passing off a stored answer states how stale
                // that answer is.
                let age = cache_age_secs.expect("a replay reports the age of its entry");
                assert!(
                    (3600..3660).contains(&age),
                    "an entry backdated an hour replays as an hour old, got {age}s",
                );
            }
            other => panic!("expected a cache replay, got {other:?}"),
        }

        let skipped_entry = ledger.lookup(&key("Mock skipped")).expect("skipped check");
        assert_eq!(
            skipped_entry.state,
            TaskState::Skipped {
                reason: "lint disabled".to_string()
            },
            "the skip reason is preserved verbatim"
        );
        assert!(
            skipped_entry.queued_at.is_none() && skipped_entry.started_at.is_none(),
            "a check that never entered the queue has no queue timestamps"
        );
    }

    /// A gate that resolves exactly the way a test stages it, with no toolchain
    /// behind it — so a dispatcher-level scenario (everything replayed,
    /// everything skipped) can be staged hermetically.
    struct StagedCheck {
        name: &'static str,
        eligibility: CheckEligibility,
        cache_key: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl Check for StagedCheck {
        fn name(&self) -> &str {
            self.name
        }
        fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
            self.eligibility.clone()
        }
        async fn run(&self, _config: &Config) -> Result<CheckResult> {
            Ok(CheckResult {
                name: self.name.to_string(),
                status: CheckStatus::Passed,
                duration: Duration::from_millis(1),
                output: "ok".to_string(),
                cached: false,
                provenance: None,
            })
        }
        fn cache_key(&self, _config: &Config) -> Option<String> {
            self.cache_key.map(str::to_string)
        }
    }

    /// The substrate an off-HEAD run of the `repo_with_off_head_target` fixture
    /// must resolve: the reviewed commit, read out of a snapshot.
    fn reviewed_substrate(target: &str) -> crate::ledger::SubstrateKey {
        crate::ledger::SubstrateKey {
            target_sha: Some(target.to_string()),
            tree_state: Some(TreeState::Snapshot),
        }
    }

    /// Assert that `scan_dir` is the reviewed tree of the fixture and not the
    /// local checkout — the whole point of the shared snapshot.
    fn assert_scans_the_reviewed_tree(scan_dir: &std::path::Path, repo_root: &std::path::Path) {
        assert_ne!(
            scan_dir, repo_root,
            "an off-HEAD review must not scan the local checkout",
        );
        assert_eq!(
            std::fs::read_to_string(scan_dir.join("tracked.txt")).expect("snapshot on disk"),
            "two\n",
            "the shared scan dir must hold the REVIEWED revision",
        );
        assert_eq!(
            std::fs::read_to_string(repo_root.join("tracked.txt")).expect("local checkout"),
            "one\n",
            "the fixture is only meaningful while the two trees disagree",
        );
    }

    /// PRV-CONTEXT-SNAPSHOT-PROVENANCE, the quiet half: a run whose complete
    /// applicable gate set has sound cache hits leaves NOTHING runnable. The
    /// reviewed tree still has to be materialised for context; otherwise that
    /// stage reads the operator's checkout while the diff and gate describe the
    /// PR commit. A synthetic cacheable check keeps this invariant independent
    /// of language checks that deliberately opt out of persistent replay.
    #[tokio::test]
    async fn a_fully_cached_off_head_run_still_materialises_the_reviewed_tree() {
        let (repo, target) = repo_with_off_head_target();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.target = Some("feature".to_string());
        config.quiet = true;

        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), true);
        cache
            .set(
                "CacheableCheck",
                "cacheable-target",
                "passed",
                Some("replay"),
                None,
            )
            .expect("seed cache");

        let checks: Vec<Box<dyn Check>> = vec![Box::new(StagedCheck {
            name: "CacheableCheck",
            eligibility: CheckEligibility::Run,
            cache_key: Some("cacheable-target"),
        })];

        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::new());
        let (results, skipped) = run_all_checks(checks, cache, &config, &ledger, &governor)
            .await
            .expect("run_all_checks");

        assert_eq!((results.len(), skipped.len()), (1, 0));
        assert!(
            results[0].cached,
            "the fixture is only meaningful while its sole synthetic gate replays",
        );

        let scan_dir = ledger
            .scan_dir()
            .expect("a warm --pr run still owes the context stage the reviewed tree");
        assert_scans_the_reviewed_tree(&scan_dir, &config.repo_root);

        // The other half of the silence: with no snapshot there was no substrate
        // either, so RUN.json reported the replay as being about no particular
        // tree. Resolving one adopts the first pass's entries onto it.
        assert_eq!(
            ledger.resolved_substrate(),
            Some(reviewed_substrate(&target))
        );
        assert_eq!(
            ledger.entries()[0].key.substrate,
            reviewed_substrate(&target),
            "the replay is keyed to the tree this run went on to read",
        );
    }

    #[tokio::test]
    async fn ambient_cargo_cache_entry_never_replays_into_exact_same_head() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CargoKeyProbe {
            executions: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl Check for CargoKeyProbe {
            fn name(&self) -> &str {
                "Cargo check"
            }

            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }

            fn cache_key(&self, config: &Config) -> Option<String> {
                cargo::CargoCheck.cache_key(config)
            }

            async fn run(&self, config: &Config) -> Result<CheckResult> {
                self.executions.fetch_add(1, Ordering::SeqCst);
                let plan = plan_check_run(config)?;
                let observed = std::fs::read_to_string(plan.scan_dir.join("tracked.txt"))?;
                Ok(CheckResult {
                    name: self.name().to_string(),
                    status: CheckStatus::Passed,
                    duration: Duration::from_millis(1),
                    output: observed,
                    cached: false,
                    provenance: None,
                })
            }
        }

        let (repo, head) = repo_with_one_commit();
        std::fs::write(
            repo.path().join("Cargo.toml"),
            "[package]\nname='probe'\nversion='0.0.0'\n",
        )
        .expect("ambient manifest");
        std::fs::write(repo.path().join("tracked.txt"), "ambient dirty\n").expect("dirty checkout");

        let mut ambient = rust_config(false, false, false);
        ambient.repo_root = repo.path().to_path_buf();
        ambient.profile.cargo_root = Some(repo.path().to_path_buf());
        ambient.pinned_target = Some(crate::git::ResolvedRef {
            name: "main".to_string(),
            commit_id: head.clone(),
            is_remote: false,
        });
        ambient.quiet = true;

        let mut exact = ambient.clone();
        exact.target = Some("main".to_string());

        let ambient_key = cargo::CargoCheck
            .cache_key(&ambient)
            .expect("ambient Cargo key");
        let exact_key = cargo::CargoCheck
            .cache_key(&exact)
            .expect("exact Cargo key");
        assert_ne!(ambient_key, exact_key, "substrates must partition cache");

        let cache_dir = tempfile::tempdir().expect("cache tempdir");
        let executions = Arc::new(AtomicUsize::new(0));
        let ambient_checks: Vec<Box<dyn Check>> = vec![Box::new(CargoKeyProbe {
            executions: Arc::clone(&executions),
        })];
        let ambient_ledger = TaskLedger::new();
        let ambient_governor = Arc::new(ResourceGovernor::new());
        let (ambient_results, _) = run_all_checks(
            ambient_checks,
            Cache::with_dir(cache_dir.path().to_path_buf(), true),
            &ambient,
            &ambient_ledger,
            &ambient_governor,
        )
        .await
        .expect("ambient run");

        let exact_checks: Vec<Box<dyn Check>> = vec![Box::new(CargoKeyProbe {
            executions: Arc::clone(&executions),
        })];
        let exact_ledger = TaskLedger::new();
        let exact_governor = Arc::new(ResourceGovernor::new());
        let (exact_results, _) = run_all_checks(
            exact_checks,
            Cache::with_dir(cache_dir.path().to_path_buf(), true),
            &exact,
            &exact_ledger,
            &exact_governor,
        )
        .await
        .expect("exact run");

        assert_eq!(executions.load(Ordering::SeqCst), 2);
        assert!(!ambient_results[0].cached);
        assert!(
            !exact_results[0].cached,
            "exact run must execute, not replay"
        );
        assert_eq!(ambient_results[0].output, "ambient dirty\n");
        assert_eq!(
            exact_results[0].output, "one\n",
            "exact run must observe the committed target bytes",
        );
    }

    /// The other way to end up with nothing snapshot-backed to run: the fast
    /// remote-only preset, where the snapshot-backed gates are ruled out at
    /// eligibility and the one runnable check is semgrep — which owns its own
    /// worktree and is deliberately outside `uses_shared_scan_dir`. A non-empty
    /// runnable set is therefore not evidence that a shared snapshot was made.
    #[tokio::test]
    async fn an_off_head_run_with_only_semgrep_runnable_still_materialises_the_tree() {
        let (repo, target) = repo_with_off_head_target();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.target = Some("feature".to_string());
        config.quiet = true;

        let checks: Vec<Box<dyn Check>> = vec![
            Box::new(StagedCheck {
                name: "TypeScript",
                eligibility: CheckEligibility::Skip("fast remote-only preset".to_string()),
                cache_key: None,
            }),
            Box::new(StagedCheck {
                name: "Semgrep scan",
                eligibility: CheckEligibility::Run,
                cache_key: None,
            }),
        ];

        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), false);
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::new());
        let (results, skipped) = run_all_checks(checks, cache, &config, &ledger, &governor)
            .await
            .expect("run_all_checks");

        assert_eq!((results.len(), skipped.len()), (1, 1));
        let scan_dir = ledger
            .scan_dir()
            .expect("semgrep owning its own worktree does not excuse the context stage");
        assert_scans_the_reviewed_tree(&scan_dir, &config.repo_root);
        assert_eq!(
            ledger.resolved_substrate(),
            Some(reviewed_substrate(&target))
        );
    }

    /// The counterpart guard: with the target checked out, the repo root really
    /// IS the reviewed tree, so a fully cached local run must still cost no
    /// worktree. Materialising one "to be safe" would charge every local run for
    /// a checkout that answers a question it does not have.
    #[tokio::test]
    async fn a_fully_cached_local_run_makes_no_snapshot() {
        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.quiet = true;

        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), true);
        cache
            .set("TypeScript", "tsc-local", "passed", Some("replay"), None)
            .expect("seed cache");

        let checks: Vec<Box<dyn Check>> = vec![Box::new(StagedCheck {
            name: "TypeScript",
            eligibility: CheckEligibility::Run,
            cache_key: Some("tsc-local"),
        })];

        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::new());
        let (results, _skipped) = run_all_checks(checks, cache, &config, &ledger, &governor)
            .await
            .expect("run_all_checks");

        assert!(results[0].cached);
        assert!(
            ledger.scan_dir().is_none(),
            "ambient target-less: the artifact fallback to repo_root is the right answer",
        );
        assert!(ledger.resolved_substrate().is_none());
    }

    /// The point of the governor: however many heavy gates a profile enables,
    /// the number of them ON THE MACHINE at once never exceeds the budget. Uses
    /// sleeping mocks rather than real toolchains — what is under test is the
    /// dispatcher's admission, not any tool.
    #[tokio::test]
    async fn heavy_checks_never_exceed_the_budget() {
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicU32, Ordering};

        struct HeavyMock {
            name: &'static str,
            live: Arc<AtomicU32>,
            peak: Arc<AtomicU32>,
        }

        #[async_trait]
        impl Check for HeavyMock {
            fn name(&self) -> &str {
                self.name
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn resource_weight(&self) -> crate::governor::Weight {
                crate::governor::Weight::Heavy
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(live, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                self.live.fetch_sub(1, Ordering::SeqCst);
                Ok(CheckResult {
                    name: self.name.to_string(),
                    status: CheckStatus::Passed,
                    duration: Duration::from_millis(30),
                    output: String::new(),
                    cached: false,
                    provenance: None,
                })
            }
        }

        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.quiet = true;

        let live = Arc::new(AtomicU32::new(0));
        let peak = Arc::new(AtomicU32::new(0));
        // Budget 6, heavy 3 — two heavy checks fit, a third must wait. Names are
        // deliberately not cargo names, so the target/ lock is not what bounds
        // them and the governor is the only thing under test.
        let names = ["Mock A", "Mock B", "Mock C", "Mock D", "Mock E"];
        let checks: Vec<Box<dyn Check>> = names
            .into_iter()
            .map(|name| {
                Box::new(HeavyMock {
                    name,
                    live: Arc::clone(&live),
                    peak: Arc::clone(&peak),
                }) as Box<dyn Check>
            })
            .collect();

        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), false);
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::with_budget(6, 3));
        let (results, _skipped) = run_all_checks(checks, cache, &config, &ledger, &governor)
            .await
            .expect("run_all_checks");

        assert_eq!(results.len(), names.len(), "every mock check reports");
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "a budget of 6 with heavy=3 admits exactly two heavy checks at a time",
        );
        assert_eq!(live.load(Ordering::SeqCst), 0, "nothing is left running");
    }

    #[test]
    fn check_schedule_is_cheap_then_capped_then_exclusive() {
        use async_trait::async_trait;

        struct Weighted(&'static str, crate::governor::Weight);
        #[async_trait]
        impl Check for Weighted {
            fn name(&self) -> &str {
                self.0
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn resource_weight(&self) -> crate::governor::Weight {
                self.1
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                unreachable!("schedule test never executes checks")
            }
        }

        let mut checks: Vec<Box<dyn Check>> = vec![
            Box::new(Weighted("tsc", crate::governor::Weight::Exclusive)),
            Box::new(Weighted("cargo", crate::governor::Weight::Heavy)),
            Box::new(Weighted("rustfmt", crate::governor::Weight::Light)),
            Box::new(Weighted("semgrep", crate::governor::Weight::Heavy)),
        ];
        checks.sort_by_key(|check| schedule_rank(check.as_ref()));
        assert_eq!(
            checks.iter().map(|check| check.name()).collect::<Vec<_>>(),
            vec!["rustfmt", "cargo", "semgrep", "tsc"]
        );
    }

    /// A parent permit and a child cap are one contract: with two admitted heavy
    /// parents and two workers each, the simulated descendant census peaks at
    /// four, never at the host's core count per parent.
    #[tokio::test]
    async fn capped_heavy_parents_bound_the_descendant_census() {
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicU32, Ordering};

        struct PoolMock {
            name: &'static str,
            parents: Arc<AtomicU32>,
            parent_peak: Arc<AtomicU32>,
            descendants: Arc<AtomicU32>,
            descendant_peak: Arc<AtomicU32>,
        }

        #[async_trait]
        impl Check for PoolMock {
            fn name(&self) -> &str {
                self.name
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn resource_weight(&self) -> crate::governor::Weight {
                crate::governor::Weight::Heavy
            }
            async fn run(&self, config: &Config) -> Result<CheckResult> {
                let parents = self.parents.fetch_add(1, Ordering::SeqCst) + 1;
                self.parent_peak.fetch_max(parents, Ordering::SeqCst);
                let mut workers = Vec::new();
                for _ in 0..config.resource_plan.worker_limit {
                    let descendants = Arc::clone(&self.descendants);
                    let peak = Arc::clone(&self.descendant_peak);
                    workers.push(tokio::spawn(async move {
                        let live = descendants.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(live, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        descendants.fetch_sub(1, Ordering::SeqCst);
                    }));
                }
                for worker in workers {
                    worker.await.expect("fake descendant must not panic");
                }
                self.parents.fetch_sub(1, Ordering::SeqCst);
                Ok(CheckResult {
                    name: self.name.to_string(),
                    status: CheckStatus::Passed,
                    duration: Duration::from_millis(30),
                    output: String::new(),
                    cached: false,
                    provenance: None,
                })
            }
        }

        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.quiet = true;
        config.resource_plan.worker_limit = 2;
        let parents = Arc::new(AtomicU32::new(0));
        let parent_peak = Arc::new(AtomicU32::new(0));
        let descendants = Arc::new(AtomicU32::new(0));
        let descendant_peak = Arc::new(AtomicU32::new(0));
        let checks: Vec<Box<dyn Check>> = ["Pool A", "Pool B", "Pool C", "Pool D"]
            .into_iter()
            .map(|name| {
                Box::new(PoolMock {
                    name,
                    parents: Arc::clone(&parents),
                    parent_peak: Arc::clone(&parent_peak),
                    descendants: Arc::clone(&descendants),
                    descendant_peak: Arc::clone(&descendant_peak),
                }) as Box<dyn Check>
            })
            .collect();
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), false);
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::with_budget(4, 2));

        run_all_checks(checks, cache, &config, &ledger, &governor)
            .await
            .expect("bounded fake pools");
        assert_eq!(parent_peak.load(Ordering::SeqCst), 2);
        assert_eq!(descendant_peak.load(Ordering::SeqCst), 4);
        assert_eq!(descendants.load(Ordering::SeqCst), 0);
    }

    /// Dropping the child handle before the cancellation worker can inventory
    /// its descendants destroys the live ancestry needed to find other groups.
    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_keeps_live_commands_until_the_worker_finishes() {
        use async_trait::async_trait;

        struct SleepingCheck(&'static str);

        #[async_trait]
        impl Check for SleepingCheck {
            fn name(&self) -> &str {
                self.0
            }

            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }

            async fn run(&self, config: &Config) -> Result<CheckResult> {
                run_command_with_timeout("/bin/sleep", &["30"], &config.repo_root, 40).await?;
                Err(Cancelled.into())
            }
        }

        let (repo, _) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.quiet = true;
        // A refused admission can win the select over the cancellation arm.
        for (events, queued) in [(false, false), (true, false), (false, true), (true, true)] {
            let governor = Arc::new(ResourceGovernor::with_budget(1, 1));
            let cache_dir = tempfile::tempdir().unwrap();
            let cache = Cache::with_dir(cache_dir.path().to_path_buf(), false);
            let ledger = TaskLedger::new();
            let mut checks: Vec<Box<dyn Check>> = vec![Box::new(SleepingCheck("first"))];
            if queued {
                checks.push(Box::new(SleepingCheck("second")));
            }
            let run = async {
                if events {
                    run_all_checks_with_events(checks, cache, &config, &ledger, &governor, |_| {})
                        .await
                } else {
                    run_all_checks(checks, cache, &config, &ledger, &governor).await
                }
            };
            tokio::pin!(run);
            let registered = async {
                while governor.inflight_count() == 0 {
                    tokio::task::yield_now().await;
                }
            };
            tokio::select! {
                result = &mut run => panic!("check exited before cancellation: {result:?}"),
                ready = tokio::time::timeout(Duration::from_secs(5), registered) => ready.unwrap(),
            }
            let terminate = governor.hold_termination_for_test();
            // A second cancellation has no children and cannot release the first.
            governor.cancel();
            let early = tokio::time::timeout(Duration::from_millis(30), &mut run).await;
            terminate();
            assert!(
                early.is_err(),
                "dropped the child early: events={events}, queued={queued}"
            );
            let result = tokio::time::timeout(Duration::from_secs(3), run)
                .await
                .expect("dispatcher should unwind once the worker finishes");
            assert!(crate::governor::is_cancellation(&result.unwrap_err()));
        }
    }

    /// Cancelling must take the dispatcher down through its ordinary error
    /// path, not leave it waiting for checks whose children have just been
    /// killed. Driven by calling `cancel()` directly: sending a real SIGINT from
    /// a test is a known flake class, and the signal is not what is under test —
    /// what the loop does about it is.
    #[tokio::test]
    async fn a_cancelled_run_stops_the_check_loop() {
        use async_trait::async_trait;

        struct SlowMock;

        #[async_trait]
        impl Check for SlowMock {
            fn name(&self) -> &str {
                "Slow"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                unreachable!("the run is cancelled long before this")
            }
        }

        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.quiet = true;

        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), false);
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::with_budget(4, 2));

        let canceller = {
            let governor = Arc::clone(&governor);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                governor.cancel();
            })
        };

        let checks: Vec<Box<dyn Check>> = vec![Box::new(SlowMock)];
        let err = run_all_checks(checks, cache, &config, &ledger, &governor)
            .await
            .expect_err("a cancelled run does not produce results");
        canceller.await.expect("canceller must not panic");

        assert!(
            err.downcast_ref::<Cancelled>().is_some(),
            "the caller has to be able to tell a cancellation from a failure: {err}",
        );
    }

    /// A check that returns `status` at once, under `weight`.
    struct InstantMock {
        name: &'static str,
        status: CheckStatus,
        weight: crate::governor::Weight,
    }

    #[async_trait::async_trait]
    impl Check for InstantMock {
        fn name(&self) -> &str {
            self.name
        }
        fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
            CheckEligibility::Run
        }
        fn resource_weight(&self) -> crate::governor::Weight {
            self.weight
        }
        async fn run(&self, _config: &Config) -> Result<CheckResult> {
            Ok(CheckResult {
                name: self.name.to_string(),
                status: self.status,
                duration: Duration::from_millis(5),
                output: format!("{} output\n", self.name),
                cached: false,
                provenance: None,
            })
        }
    }

    /// The deadline lands while one check's real child process is still
    /// running: the checks that finished keep their results (the failed one
    /// as failed), the running one is interrupted, the queued one never
    /// started, and the cancellation is still a cancellation to every reader.
    #[tokio::test]
    async fn a_deadline_in_the_checks_keeps_what_finished() {
        struct SleepingChild(std::path::PathBuf);

        #[async_trait::async_trait]
        impl Check for SleepingChild {
            fn name(&self) -> &str {
                "Sleeper"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn resource_weight(&self) -> crate::governor::Weight {
                crate::governor::Weight::Light
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                let output = run_command_with_timeout("sleep", &["30"], &self.0, 60).await?;
                Ok(CheckResult {
                    name: "Sleeper".to_string(),
                    status: if output.status.success() {
                        CheckStatus::Passed
                    } else {
                        CheckStatus::Failed
                    },
                    duration: Duration::from_secs(1),
                    output: String::new(),
                    cached: false,
                    provenance: None,
                })
            }
        }

        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.quiet = true;
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), false);
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::with_budget(4, 2));
        let budget = Duration::from_secs(1);

        let canceller = {
            let governor = Arc::clone(&governor);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                governor.cancel_with(crate::governor::CancelReason::Deadline { budget });
            })
        };

        let checks: Vec<Box<dyn Check>> = vec![
            Box::new(InstantMock {
                name: "Fast",
                status: CheckStatus::Passed,
                weight: crate::governor::Weight::Light,
            }),
            Box::new(InstantMock {
                name: "Failing",
                status: CheckStatus::Failed,
                weight: crate::governor::Weight::Light,
            }),
            Box::new(SleepingChild(repo.path().to_path_buf())),
            // Needs the whole budget while the sleeper holds part of it.
            Box::new(InstantMock {
                name: "Waiting",
                status: CheckStatus::Passed,
                weight: crate::governor::Weight::Exclusive,
            }),
        ];
        let started = std::time::Instant::now();
        let err = run_all_checks(checks, cache, &config, &ledger, &governor)
            .await
            .expect_err("a run stopped by its deadline does not produce results");
        canceller.await.expect("canceller must not panic");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the stage ends at the cancel, not when the sleeper would have"
        );

        assert!(crate::governor::is_cancellation(&err), "{err:#}");
        let evidence = err
            .downcast_ref::<ChecksInterrupted>()
            .expect("the stage carries what it had done");
        let finished: Vec<(&str, CheckStatus)> = evidence
            .finished
            .iter()
            .map(|check| (check.name.as_str(), check.status))
            .collect();
        assert_eq!(
            finished,
            [
                ("Fast", CheckStatus::Passed),
                ("Failing", CheckStatus::Failed)
            ]
        );
        assert_eq!(evidence.interrupted, ["Sleeper"]);
        assert_eq!(evidence.not_started, ["Waiting"]);
    }

    /// A check whose commands follow `script` against a cancel that arrives
    /// at a chosen moment. `CacheKey` makes every result cacheable, so a test
    /// can see which ones were (wrongly) stored.
    #[derive(Clone, Copy)]
    enum CancelScript {
        /// The tool exits FAILED on its own, then the deadline fires while the
        /// check is still post-processing.
        ExitsThenDeadline,
        /// The tool is still running when the deadline kills it.
        KilledWhileRunning,
        /// The first command finishes, the deadline fires, and the check's
        /// next command is refused.
        NextCommandRefused,
        /// The tool reports progress, then the deadline kills it.
        PrintsThenKilled,
        /// The tool reports progress and exits, but a process that escaped
        /// its tree keeps its output open, so the deadline ends the wait for
        /// that output.
        #[cfg(unix)]
        PrintsThenOutputHeld,
    }

    struct ScriptedCheck(CancelScript, std::path::PathBuf);

    #[async_trait::async_trait]
    impl Check for ScriptedCheck {
        fn name(&self) -> &str {
            "Scripted"
        }
        fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
            CheckEligibility::Run
        }
        fn resource_weight(&self) -> crate::governor::Weight {
            crate::governor::Weight::Light
        }
        fn cache_key(&self, _config: &Config) -> Option<String> {
            Some("scripted-key".to_string())
        }
        async fn run(&self, _config: &Config) -> Result<CheckResult> {
            let deadline = || {
                crate::governor::current_child_governor()
                    .expect("checks run inside the governor's child scope")
                    .cancel_with(crate::governor::CancelReason::Deadline {
                        budget: Duration::from_secs(1),
                    });
            };
            let output = match self.0 {
                CancelScript::ExitsThenDeadline => {
                    let output =
                        run_command_with_timeout("sh", &["-c", "exit 1"], &self.1, 30).await?;
                    deadline();
                    // Parsing, snapshot observation — work after the tool
                    // exited that runs past the deadline.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    output
                }
                CancelScript::NextCommandRefused => {
                    run_command_with_timeout("true", &[], &self.1, 30).await?;
                    deadline();
                    run_command_with_timeout("true", &[], &self.1, 30).await?
                }
                running_script => {
                    // The tool says when it is running (after printing, if it
                    // prints), and only then does the deadline fire: a cancel
                    // on a timer could land before the spawn on a loaded
                    // machine and test a refused command instead.
                    let marks = tempfile::tempdir().expect("tempdir");
                    let running = marks.path().join("running");
                    let holder = marks.path().join("holder.pid");
                    let script = match running_script {
                        CancelScript::PrintsThenKilled => "echo 'stdout before the kill'; \
                             echo 'test api::slow has been running for over 60 seconds' >&2; \
                             : > \"$1\"; sleep 30"
                            .to_owned(),
                        #[cfg(unix)]
                        CancelScript::PrintsThenOutputHeld => {
                            let launch = crate::proc::test_pipe_holder(
                                &holder,
                                "kill(\"STOP\", $$); sleep 60",
                            );
                            format!(
                                "echo 'test api::slow has been running for over 60 seconds' >&2; \
                                     {launch}; : > \"$1\"; exit 0"
                            )
                        }
                        _ => ": > \"$1\"; sleep 30".to_owned(),
                    };
                    let governor = crate::governor::current_child_governor()
                        .expect("checks run inside the governor's child scope");
                    let seen = running.clone();
                    let killer = tokio::spawn(async move {
                        let ready = tokio::time::timeout(Duration::from_secs(8), async {
                            while !seen.exists() {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        })
                        .await;
                        governor.cancel_with(crate::governor::CancelReason::Deadline {
                            budget: Duration::from_secs(1),
                        });
                        ready.expect("scripted check failed to start");
                    });
                    let args = [
                        "-c",
                        &script,
                        "sh",
                        running.to_str().expect("utf-8 temp path"),
                        holder.to_str().expect("utf-8 temp path"),
                    ];
                    let output = run_command_with_timeout("sh", &args, &self.1, 60).await;
                    #[cfg(unix)]
                    if let Some(pid) = std::fs::read_to_string(&holder)
                        .ok()
                        .and_then(|pid| pid.trim().parse::<i32>().ok())
                    {
                        // SAFETY: the pid was published by the holder this
                        // script spawned; nothing else would stop it.
                        unsafe {
                            libc::kill(pid, libc::SIGKILL);
                        }
                    }
                    killer.await.expect("killer task");
                    output?
                }
            };
            Ok(CheckResult {
                name: "Scripted".to_string(),
                status: if output.status.success() {
                    CheckStatus::Passed
                } else {
                    CheckStatus::Failed
                },
                duration: Duration::from_millis(5),
                output: String::from_utf8_lossy(&output.stderr).into_owned(),
                cached: false,
                provenance: None,
            })
        }
    }

    /// Run one scripted check through the headless dispatcher and return its
    /// classification plus whether it reached the cache.
    async fn run_scripted(script: CancelScript) -> (ChecksInterrupted, bool) {
        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.quiet = true;
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), true);
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::with_budget(4, 2));
        let checks: Vec<Box<dyn Check>> =
            vec![Box::new(ScriptedCheck(script, repo.path().to_path_buf()))];
        let err = tokio::time::timeout(
            Duration::from_secs(20),
            run_all_checks(checks, cache, &config, &ledger, &governor),
        )
        .await
        .expect("the stage ends after the cancel")
        .expect_err("a cancelled run does not produce results");
        assert!(crate::governor::is_cancellation(&err), "{err:#}");
        let cached = Cache::with_dir(cache_dir.path().to_path_buf(), true)
            .get("Scripted", "scripted-key")
            .is_some();
        let evidence = err
            .downcast::<ChecksInterrupted>()
            .expect("the stage carries what it had done");
        (evidence, cached)
    }

    /// A tool that really exited FAILED before the deadline reached a result.
    /// The deadline firing while the check was still post-processing must not
    /// erase it: it stays FAILED, is kept as finished, and caches like any
    /// genuine result.
    #[tokio::test]
    async fn a_tool_that_exited_before_the_deadline_keeps_its_result() {
        let (evidence, cached) = run_scripted(CancelScript::ExitsThenDeadline).await;
        let finished: Vec<(&str, CheckStatus)> = evidence
            .finished
            .iter()
            .map(|check| (check.name.as_str(), check.status))
            .collect();
        assert_eq!(finished, [("Scripted", CheckStatus::Failed)]);
        assert!(
            evidence.interrupted.is_empty(),
            "{:?}",
            evidence.interrupted
        );
        assert!(cached, "a genuine result caches like any other");
    }

    /// A tool the deadline killed exits like a failing one. It must be
    /// reported interrupted — never finished, failed or passed — and must not
    /// be cached, or the re-run the deadline asks for would replay it.
    #[tokio::test]
    async fn a_tool_killed_by_the_deadline_is_interrupted_and_never_cached() {
        let (evidence, cached) = run_scripted(CancelScript::KilledWhileRunning).await;
        assert!(evidence.finished.is_empty(), "{:?}", evidence.finished);
        assert_eq!(evidence.interrupted, ["Scripted"]);
        assert!(!cached, "a killed tool's exit must not be cached");
    }

    /// What a tool printed before the deadline killed it is kept as partial
    /// output for the interrupted check — never as a result.
    #[tokio::test]
    async fn a_killed_tool_keeps_what_it_printed_as_partial_output() {
        let (evidence, cached) = run_scripted(CancelScript::PrintsThenKilled).await;
        assert!(evidence.finished.is_empty());
        assert_eq!(evidence.interrupted, ["Scripted"]);
        let partial = &evidence.partial_outputs["Scripted"];
        // The check itself returns only stderr. Completion of both pipe
        // readers before the cancel arm runs must not discard stdout.
        assert!(partial.contains("stdout before the kill"), "{partial}");
        assert!(
            partial.contains("partial output, not a result"),
            "{partial}"
        );
        assert_eq!(tests_still_running(partial, 3), ["api::slow"]);
        assert!(!cached);
    }

    /// The deadline ends the wait for a tool's output that an escaped process
    /// holds open: what the tool printed until then still reaches its partial
    /// log, instead of only the words of the cancellation.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_tool_whose_output_wait_was_cancelled_keeps_what_it_printed() {
        let (evidence, cached) = run_scripted(CancelScript::PrintsThenOutputHeld).await;
        assert!(evidence.finished.is_empty(), "{:?}", evidence.finished);
        assert_eq!(evidence.interrupted, ["Scripted"]);
        let partial = &evidence.partial_outputs["Scripted"];
        assert!(
            partial.contains("captured before the run was stopped (partial output, not a result)"),
            "{partial}"
        );
        assert_eq!(tests_still_running(partial, 3), ["api::slow"], "{partial}");
        assert!(!cached);
    }

    /// A check whose later command the cancel refused never finished, even
    /// though its first command did.
    #[tokio::test]
    async fn a_check_whose_next_command_was_refused_is_interrupted() {
        let (evidence, cached) = run_scripted(CancelScript::NextCommandRefused).await;
        assert!(evidence.finished.is_empty(), "{:?}", evidence.finished);
        assert_eq!(evidence.interrupted, ["Scripted"]);
        assert!(!cached);
    }

    /// The cache guard on its own, without the dispatcher around it: the
    /// scope's own record of what the cancel did decides, both ways.
    #[tokio::test]
    async fn the_cache_follows_what_the_cancel_did_to_the_check() {
        let (repo, _head) = repo_with_one_commit();
        let config = rust_config(false, false, false);
        for (script, expect_stopped) in [
            (CancelScript::ExitsThenDeadline, false),
            (CancelScript::KilledWhileRunning, true),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let cache = Cache::with_dir(dir.path().to_path_buf(), true);
            let governor = Arc::new(ResourceGovernor::with_budget(4, 2));
            let (result, stopped) = crate::governor::with_child_scope_observed(
                Arc::clone(&governor),
                "Scripted",
                execute_live_check(
                    Box::new(ScriptedCheck(script, repo.path().to_path_buf())),
                    &config,
                    &cache,
                    None,
                ),
            )
            .await;
            if expect_stopped {
                // The killed tool has no result. Whether its command hands
                // back the killed exit or the run's cancellation depends on
                // whether its pipe readers or the already-fired cancel are
                // seen first; either way it is no pass and no cached result.
                assert!(
                    matches!(result.status, CheckStatus::Failed | CheckStatus::Error),
                    "{:?}: {}",
                    result.status,
                    result.output
                );
            } else {
                assert_eq!(result.status, CheckStatus::Failed, "{}", result.output);
            }
            assert_eq!(stopped, expect_stopped);
            assert_eq!(
                cache.get("Scripted", "scripted-key").is_some(),
                !expect_stopped,
                "only a result the cancel did not cut short is cached"
            );
        }
    }

    /// The TUI dispatcher classifies the same way: a check the deadline killed
    /// is never shown as completed, and one whose tool exited before it is.
    #[tokio::test]
    async fn the_tui_never_shows_a_killed_check_as_completed() {
        for (script, expect_completed) in [
            (CancelScript::KilledWhileRunning, false),
            (CancelScript::ExitsThenDeadline, true),
        ] {
            let (repo, _head) = repo_with_one_commit();
            let mut config = rust_config(false, false, false);
            config.repo_root = repo.path().to_path_buf();
            config.quiet = true;
            let cache_dir = tempfile::tempdir().expect("tempdir");
            let cache = Cache::with_dir(cache_dir.path().to_path_buf(), true);
            let ledger = TaskLedger::new();
            let governor = Arc::new(ResourceGovernor::with_budget(4, 2));
            let completed = std::sync::Mutex::new(Vec::new());
            let checks: Vec<Box<dyn Check>> =
                vec![Box::new(ScriptedCheck(script, repo.path().to_path_buf()))];
            let err = tokio::time::timeout(
                Duration::from_secs(20),
                run_all_checks_with_events(checks, cache, &config, &ledger, &governor, |event| {
                    if let CheckEvent::Completed { result } = event {
                        completed.lock().unwrap().push(result.status);
                    }
                }),
            )
            .await
            .expect("the stage ends after the cancel")
            .expect_err("a cancelled TUI run does not produce results");
            assert!(crate::governor::is_cancellation(&err), "{err:#}");
            let completed = completed.into_inner().unwrap();
            if expect_completed {
                assert_eq!(completed, [CheckStatus::Failed]);
            } else {
                assert!(completed.is_empty(), "{completed:?}");
            }
        }
    }

    #[test]
    fn an_unverified_result_in_a_cancelled_run_is_interrupted() {
        assert!(!cut_short_by_cancel(false, true, true));
        assert!(cut_short_by_cancel(false, false, true));
        assert!(!cut_short_by_cancel(false, false, false));
        assert!(cut_short_by_cancel(true, true, false));
    }

    /// The TUI dispatcher is the same loop behind a different front end, and it
    /// has to end the same way. It was a copy that had drifted: a plain
    /// `while let` over the futures with no arm for the cancel at all, so a gate
    /// holding a long timeout kept the stage open after `cancel` had already
    /// SIGKILLed every child that had spawned.
    #[tokio::test]
    async fn a_cancelled_run_stops_the_event_check_loop() {
        use async_trait::async_trait;

        struct SlowMock;

        #[async_trait]
        impl Check for SlowMock {
            fn name(&self) -> &str {
                "Slow"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                unreachable!("the run is cancelled long before this")
            }
        }

        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.quiet = true;

        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), false);
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::with_budget(4, 2));

        let canceller = {
            let governor = Arc::clone(&governor);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                governor.cancel();
            })
        };

        let checks: Vec<Box<dyn Check>> = vec![Box::new(SlowMock)];
        let err = run_all_checks_with_events(checks, cache, &config, &ledger, &governor, |_| {})
            .await
            .expect_err("a cancelled TUI run does not produce results either");
        canceller.await.expect("canceller must not panic");

        assert!(
            err.downcast_ref::<Cancelled>().is_some(),
            "the caller has to be able to tell a cancellation from a failure: {err}",
        );
    }

    /// A check that has not been admitted is QUEUED, and the progress line has
    /// to say so. Reporting it as running is the lie the split exists to stop:
    /// the operator reads "Running: Clippy" and concludes clippy is slow, when
    /// clippy has not started.
    #[tokio::test]
    async fn a_check_waiting_for_the_budget_is_queued_not_running() {
        use async_trait::async_trait;

        struct HeavyMock;

        #[async_trait]
        impl Check for HeavyMock {
            fn name(&self) -> &str {
                "Waiting"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn resource_weight(&self) -> crate::governor::Weight {
                crate::governor::Weight::Heavy
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                unreachable!("never admitted")
            }
        }

        let governor = Arc::new(ResourceGovernor::with_budget(2, 2));
        let cargo_lock = Arc::new(Semaphore::new(1));
        let board = Arc::new(std::sync::Mutex::new(RunBoard::new(
            ["Admitted", "Waiting"].into_iter(),
        )));

        // Somebody else already holds the whole budget.
        let hog = governor
            .acquire(crate::governor::Weight::Heavy)
            .await
            .expect("budget");
        let now = std::time::Instant::now();
        lock_board(&board).mark_running("Admitted", now - Duration::from_secs(12));

        let waiter = {
            let governor = Arc::clone(&governor);
            let cargo_lock = Arc::clone(&cargo_lock);
            let board = Arc::clone(&board);
            tokio::spawn(
                async move { admit_check(&HeavyMock, &cargo_lock, &governor, &board).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(30)).await;

        {
            let board = lock_board(&board);
            assert_eq!(board.names_where(true), vec!["Admitted"]);
            assert_eq!(board.names_where(false), vec!["Waiting"]);
            let line = board
                .progress_line(now)
                .expect("two outstanding checks produce a line");
            assert_eq!(
                line, "Running: Admitted (12s) · Queued: waiting for run resources — Waiting",
                "the counter is the admitted check's own clock, and the queue says it is waiting",
            );
        }

        drop(hog);
        waiter
            .await
            .expect("waiter must not panic")
            .expect("a released permit admits the queued check");
        assert_eq!(
            lock_board(&board).names_where(false),
            Vec::<&str>::new(),
            "an admitted check leaves the queue",
        );
    }

    /// The Vista report, reproduced without a single real tool.
    ///
    /// Under the default `safe` plan the governor holds ONE permit and tokio's
    /// semaphore is fair-FIFO, so every other check — light ones included —
    /// queues behind whatever got in first. That is the contract working, and
    /// the run genuinely takes as long as the sum of its parts. What made it
    /// look broken was the line: a stage wall clock printed as the running
    /// check's elapsed time, and a bare "Queued:" that reads as "stuck".
    ///
    /// This drives the same admission path `run_all_checks` uses — one Heavy
    /// check parked on a signal while the rest wait — and asserts what the
    /// operator sees.
    #[tokio::test]
    async fn a_serialized_safe_run_reports_its_own_clock_and_names_the_wait() {
        use async_trait::async_trait;

        struct Mock(&'static str, Weight);

        #[async_trait]
        impl Check for Mock {
            fn name(&self) -> &str {
                self.0
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn resource_weight(&self) -> Weight {
                self.1
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                unreachable!("only admission and the board are under test")
            }
        }

        // The `safe` plan: one permit for the whole machine.
        let governor = Arc::new(ResourceGovernor::with_budget(1, 1));
        let cargo_lock = Arc::new(Semaphore::new(1));
        let names = ["Vitest", "TypeScript", "ESLint", "Stylelint"];
        let board = Arc::new(std::sync::Mutex::new(RunBoard::new(names.into_iter())));

        // "Vitest" wins the single permit and holds it, as a running test suite
        // would; the release signal replaces a real process exiting.
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let blocker = {
            let governor = Arc::clone(&governor);
            let cargo_lock = Arc::clone(&cargo_lock);
            let board = Arc::clone(&board);
            tokio::spawn(async move {
                let check = Mock("Vitest", Weight::Heavy);
                let (_started_at, _admission) =
                    admit_check(&check, &cargo_lock, &governor, &board).await?;
                let _ = released.await;
                Ok::<_, Cancelled>(())
            })
        };
        // Give the blocker the permit before the rest ask for it, so the queue
        // order is the dispatch order and the assertions are deterministic.
        tokio::time::timeout(Duration::from_secs(5), async {
            while lock_board(&board).names_where(true).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the blocker must take the single permit");

        let waiters: Vec<_> = names[1..]
            .iter()
            .copied()
            .map(|name| {
                let governor = Arc::clone(&governor);
                let cargo_lock = Arc::clone(&cargo_lock);
                let board = Arc::clone(&board);
                tokio::spawn(async move {
                    let check = Mock(name, Weight::Light);
                    admit_check(&check, &cargo_lock, &governor, &board)
                        .await
                        .map(|_| ())
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(30)).await;

        {
            let mut board = lock_board(&board);
            // Pin the admitted check's clock so the rendered line is exact
            // rather than a function of how fast the test host scheduled it.
            let now = std::time::Instant::now();
            board.mark_running("Vitest", now - Duration::from_secs(312));

            assert_eq!(
                board.names_where(true),
                vec!["Vitest"],
                "one permit admits exactly one check, whatever its weight",
            );
            assert_eq!(
                board.names_where(false),
                vec!["TypeScript", "ESLint", "Stylelint"],
                "light checks are NOT exempt from a fair-FIFO single-permit budget",
            );

            // The queued checks own no clock at all: nothing has started for
            // them to have been slow at.
            assert_eq!(
                board.longest_running_secs(now),
                Some(312),
                "the only clock on the board belongs to the admitted check",
            );

            let line = board.progress_line(now).expect("outstanding checks");
            assert!(
                line.starts_with("Running: Vitest (312s)"),
                "the running check reports its own elapsed time, not the stage clock: {line}",
            );
            assert!(
                line.contains("Queued: waiting for run resources — TypeScript, ESLint, Stylelint"),
                "the queue has to say it is waiting, without guessing on what: {line}",
            );
            for queued in &names[1..] {
                assert!(
                    !line.contains(&format!("{queued} (")),
                    "a queued check must not be given an elapsed time: {line}",
                );
            }
        }

        let _ = release.send(());
        blocker
            .await
            .expect("blocker must not panic")
            .expect("the blocker was admitted");
        for waiter in waiters {
            waiter
                .await
                .expect("waiter must not panic")
                .expect("a released permit drains the queue");
        }
        assert!(
            lock_board(&board).names_where(false).is_empty(),
            "every check is admitted once the budget frees up",
        );
    }

    /// The rendering itself, over a fabricated board: no governor, no tasks.
    #[test]
    fn the_progress_line_reports_only_what_the_board_can_prove() {
        let now = std::time::Instant::now();

        assert_eq!(
            RunBoard::new(std::iter::empty::<&str>()).progress_line(now),
            None,
            "an empty board has nothing to report",
        );

        // Everything admitted: no queue clause at all, one clock per check.
        let mut all_running = RunBoard::new(["Cargo check", "Cargo test"].into_iter());
        all_running.mark_running("Cargo check", now - Duration::from_secs(41));
        all_running.mark_running("Cargo test", now - Duration::from_secs(612));
        assert_eq!(
            all_running.progress_line(now).as_deref(),
            Some("Running: Cargo check (41s), Cargo test (612s)"),
            "a balanced budget runs several checks and each carries its own clock",
        );

        // Mixed: the running clause keeps dispatch order, the queue says it waits.
        let mut mixed = RunBoard::new(["Clippy", "ESLint"].into_iter());
        mixed.mark_running("Clippy", now - Duration::from_secs(7));
        assert_eq!(
            mixed.progress_line(now).as_deref(),
            Some("Running: Clippy (7s) · Queued: waiting for run resources — ESLint"),
        );

        // The stage is old, the check is young: the bug this line had.
        let mut fresh = RunBoard::new(["Vitest"].into_iter());
        fresh.mark_running("Vitest", now - Duration::from_secs(30));
        assert_eq!(
            fresh.progress_line(now).as_deref(),
            Some("Running: Vitest (30s)"),
            "a check admitted 30s ago reports 30s, however long the stage has been open",
        );
    }

    /// A check's elapsed time and its command timeout do not start at the same
    /// instant, so the line must not present them as a ratio.
    ///
    /// `Pytest` is admitted, runs a bounded version probe (30s cap), and only
    /// then spawns the command that `TEST_TIMEOUT_SECS` applies to. A Pytest
    /// 931s past admission can therefore still be 900s-capped and perfectly
    /// healthy — its child has been up for 901s at most. Printing
    /// `931s/900s` would claim the process is over a limit it has not reached:
    /// the same class of lie as the stage clock, pointing the other way.
    ///
    /// There is no honest denominator to substitute either. No code enforces a
    /// whole-check deadline, so "probe budget + command cap" would be a number
    /// nothing kills the check at. The board prints the one quantity it owns.
    #[test]
    fn elapsed_past_a_command_cap_is_reported_plainly_not_as_an_impossible_ratio() {
        let now = std::time::Instant::now();

        let mut board = RunBoard::new(["Pytest", "Cargo geiger"].into_iter());
        // 931s since admission: 30s of probe plus 901s of a 900s-capped command.
        board.mark_running("Pytest", now - Duration::from_secs(931));
        // 661s since admission: 60s of `cargo metadata` plus 601s of a 600s cap.
        board.mark_running("Cargo geiger", now - Duration::from_secs(661));

        let line = board.progress_line(now).expect("two admitted checks");
        assert_eq!(
            line, "Running: Pytest (931s), Cargo geiger (661s)",
            "elapsed is stated on its own; no cap is quoted beside it",
        );
        assert!(
            !line.contains('/'),
            "the line must never pair admission-relative elapsed with a \
             command-relative cap: {line}",
        );
    }

    #[tokio::test]
    async fn cargo_admission_preserves_budget_and_releases_lock_on_cancel() {
        struct CargoWaiter(&'static str);

        #[async_trait]
        impl Check for CargoWaiter {
            fn name(&self) -> &str {
                self.0
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn resource_weight(&self) -> Weight {
                Weight::Heavy
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                unreachable!("only admission is under test")
            }
        }

        for name in [
            "Cargo check",
            "Clippy",
            "Rustfmt",
            "Cargo test",
            "Cargo audit",
            "Cargo geiger",
        ] {
            let governor = ResourceGovernor::with_budget(2, 2);
            let cargo_lock = Arc::new(Semaphore::new(1));
            let held = Arc::clone(&cargo_lock).acquire_owned().await.unwrap();
            let board = std::sync::Mutex::new(RunBoard::new([name].into_iter()));
            let check = CargoWaiter(name);
            let waiting = admit_check(&check, &cargo_lock, &governor, &board);
            tokio::pin!(waiting);

            assert!(futures::poll!(&mut waiting).is_pending());
            let other_work =
                tokio::time::timeout(Duration::from_secs(1), governor.acquire(Weight::Exclusive))
                    .await
                    .expect("a cargo-lock waiter must leave the entire budget available")
                    .expect("the run is not cancelled");
            assert_eq!(lock_board(&board).names_where(false), vec![name]);

            drop(held);
            assert!(futures::poll!(&mut waiting).is_pending());
            assert_eq!(cargo_lock.available_permits(), 0);
            assert_eq!(lock_board(&board).names_where(false), vec![name]);

            governor.cancel();
            let result = tokio::time::timeout(Duration::from_secs(1), &mut waiting)
                .await
                .expect("cancellation must wake the budget waiter");
            assert!(matches!(result, Err(Cancelled)));
            assert_eq!(cargo_lock.available_permits(), 1);
            assert_eq!(lock_board(&board).names_where(false), vec![name]);
            drop(other_work);
        }
    }

    #[tokio::test]
    async fn a_cargo_lock_waiter_races_cancellation() {
        use async_trait::async_trait;

        struct CargoWaiter;
        #[async_trait]
        impl Check for CargoWaiter {
            fn name(&self) -> &str {
                "Cargo test"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn resource_weight(&self) -> crate::governor::Weight {
                crate::governor::Weight::Heavy
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                unreachable!("the waiter must be cancelled before admission")
            }
        }

        let governor = Arc::new(ResourceGovernor::with_budget(2, 2));
        let cargo_lock = Arc::new(Semaphore::new(1));
        let held = Arc::clone(&cargo_lock)
            .acquire_owned()
            .await
            .expect("hold cargo lock");
        let board = Arc::new(std::sync::Mutex::new(RunBoard::new(
            ["Cargo test"].into_iter(),
        )));
        let waiter = {
            let governor = Arc::clone(&governor);
            let cargo_lock = Arc::clone(&cargo_lock);
            let board = Arc::clone(&board);
            tokio::spawn(
                async move { admit_check(&CargoWaiter, &cargo_lock, &governor, &board).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        governor.cancel();

        let result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("cancellation must wake the cargo-lock waiter")
            .expect("waiter must not panic");
        assert!(matches!(result, Err(Cancelled)));
        assert_eq!(lock_board(&board).names_where(false), vec!["Cargo test"]);
        drop(held);
    }

    #[tokio::test]
    async fn dispatcher_finishes_board_rows_by_queued_name() {
        use async_trait::async_trait;

        struct Mismatch;

        #[async_trait]
        impl Check for Mismatch {
            fn name(&self) -> &str {
                "Queued"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                Ok(CheckResult {
                    name: "Different".to_string(),
                    status: CheckStatus::Passed,
                    duration: Duration::from_millis(1),
                    output: "ok".to_string(),
                    cached: false,
                    provenance: None,
                })
            }
        }

        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(false, false, false);
        config.repo_root = repo.path().to_path_buf();
        config.quiet = true;
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), true);
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::new());
        let (results, skipped) = tokio::time::timeout(
            Duration::from_secs(2),
            run_all_checks(vec![Box::new(Mismatch)], cache, &config, &ledger, &governor),
        )
        .await
        .expect("mismatched result names must not hang the dispatcher")
        .expect("run_all_checks");

        assert!(skipped.is_empty());
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "Different");
    }

    /// The slow notice is about work, not about waiting. A check parked on the
    /// budget for an hour has not been slow — it has not begun — and naming it
    /// in "still running after Ns" would blame the tool for the queue.
    #[test]
    fn the_slow_notice_clock_ignores_queued_checks() {
        let now = std::time::Instant::now();
        let mut board = RunBoard::new(["Queued only"].into_iter());
        assert_eq!(
            board.longest_running_secs(now),
            None,
            "nothing admitted, so nothing has been running for any time at all",
        );
        assert_eq!(
            board.progress_line(now).as_deref(),
            Some("Queued: waiting for run resources — Queued only"),
            "a line with nothing admitted claims nothing is running",
        );

        board.mark_running("Queued only", now - Duration::from_secs(61));
        assert_eq!(
            board.longest_running_secs(now),
            Some(61),
            "the clock starts at admission",
        );
    }

    #[tokio::test]
    async fn snapshot_integrity_retains_changes_restored_by_a_later_check_and_guards_cache() {
        struct Writer {
            name: &'static str,
            contents: &'static str,
            status: CheckStatus,
            error: bool,
        }
        #[async_trait]
        impl Check for Writer {
            fn name(&self) -> &str {
                self.name
            }
            fn check_eligibility(&self, _: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            fn cache_key(&self, _: &Config) -> Option<String> {
                Some("original-target".into())
            }
            async fn run(&self, config: &Config) -> Result<CheckResult> {
                std::fs::write(
                    config
                        .scan_dir_override
                        .as_ref()
                        .unwrap()
                        .join("tracked.txt"),
                    self.contents,
                )?;
                if self.error {
                    anyhow::bail!("fixture execution error");
                }
                Ok(CheckResult {
                    name: self.name.into(),
                    status: self.status,
                    duration: Duration::ZERO,
                    output: "actual check output".into(),
                    cached: false,
                    provenance: None,
                })
            }
        }
        let (repo, target) = repo_with_one_commit();
        let snapshot = crate::git::create_worktree_snapshot(repo.path(), &target).unwrap();
        let path = snapshot.worktree_path.clone();
        let ledger = TaskLedger::new();
        ledger.set_shared_snapshot(Some(snapshot));
        let mut config = rust_config(true, true, true);
        config.repo_root = repo.path().to_path_buf();
        config.scan_dir_override = Some(path.clone());
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), true);
        for (name, contents, status, error) in [
            ("stable", "one\n", CheckStatus::Passed, false),
            ("mutate", "changed\n", CheckStatus::Passed, false),
            ("restore", "one\n", CheckStatus::Failed, false),
            ("error", "error changed\n", CheckStatus::Error, true),
        ] {
            let result = execute_live_check(
                Box::new(Writer {
                    name,
                    contents,
                    status,
                    error,
                }),
                &config,
                &cache,
                Some(&ledger),
            )
            .await;
            assert_eq!(result.status, status, "raw check status for {name}");
            assert_eq!(
                cache.get(name, "original-target").is_some(),
                name == "stable",
                "cache for {name}"
            );
            if name == "restore" {
                assert!(
                    !snapshot_integrity::SnapshotObservation::observe(&path, repo.path(), &target)
                        .requires_review()
                );
                let observations = ledger.snapshot_observations();
                assert_eq!(observations.len(), 2);
                assert_eq!(observations[0].check_name.as_deref(), Some("mutate"));
                assert_eq!(observations[0].phase, "after-check");
                assert_eq!(observations[1].check_name.as_deref(), Some("restore"));
                assert_eq!(observations[1].phase, "before-check");
                assert_eq!(
                    observations[0].changed_paths.as_ref().unwrap(),
                    &["tracked.txt"]
                );
            }
        }
        assert_eq!(
            ledger
                .snapshot_observations()
                .last()
                .unwrap()
                .check_name
                .as_deref(),
            Some("error")
        );
    }

    #[tokio::test]
    async fn runtime_skipped_result_is_not_cached() {
        // PR #12 review #14: a check that RAN but returned Skipped (mypy when uv
        // "failed to spawn" a missing binary) must NOT be persisted, or the
        // transient miss is pinned under the source-hash key for the whole hash
        // lifetime and a later run with the tool present still reports Skipped.
        use async_trait::async_trait;

        struct MockCheck {
            status: CheckStatus,
        }

        #[async_trait]
        impl Check for MockCheck {
            fn name(&self) -> &str {
                "Mock"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                Ok(CheckResult {
                    name: "Mock".to_string(),
                    status: self.status,
                    duration: Duration::from_secs(0),
                    output: "ok".to_string(),
                    cached: false,
                    provenance: None,
                })
            }
            fn cache_key(&self, _config: &Config) -> Option<String> {
                Some("mock-key".to_string())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let config = rust_config(true, true, true);

        // A runtime Skipped result must not land in the cache.
        let cache = Cache::with_dir(tmp.path().to_path_buf(), true);
        let _ = execute_live_check(
            Box::new(MockCheck {
                status: CheckStatus::Skipped,
            }),
            &config,
            &cache,
            None,
        )
        .await;
        assert!(
            cache.get("Mock", "mock-key").is_none(),
            "a runtime Skipped result must not be cached"
        );

        // Control: a Passed result IS cached, proving caching still works.
        let cache2 = Cache::with_dir(tmp.path().to_path_buf(), true);
        let _ = execute_live_check(
            Box::new(MockCheck {
                status: CheckStatus::Passed,
            }),
            &config,
            &cache2,
            None,
        )
        .await;
        assert!(
            cache2.get("Mock", "mock-key").is_some(),
            "a Passed result must still be cached"
        );
    }

    #[tokio::test]
    async fn a_check_that_errors_still_records_the_tree_it_was_reading() {
        // A command that times out (or crashes) returns `Err`, and the error
        // arm built a result with `provenance: None` — so the manifest emitted a
        // row whose cwd, target_sha and tree_state were all null. Those are the
        // rows that most need placing: "which tree produced this error" is the
        // first question asked about a timeout.
        use async_trait::async_trait;

        struct TimingOutCheck;

        #[async_trait]
        impl Check for TimingOutCheck {
            fn name(&self) -> &str {
                "Ruff"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                anyhow::bail!("ruff {TIMEOUT_MARKER} 300s")
            }
            fn cache_key(&self, _config: &Config) -> Option<String> {
                Some("ruff-key".to_string())
            }
        }

        let (repo, head) = repo_with_one_commit();
        let mut config = rust_config(true, true, true);
        config.repo_root = repo.path().to_path_buf();
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(tmp.path().to_path_buf(), true);

        let result = execute_live_check(Box::new(TimingOutCheck), &config, &cache, None).await;
        assert_eq!(result.status, CheckStatus::Error);

        let prov = result
            .provenance
            .expect("an errored check must still say which tree it was reading");
        assert_eq!(prov.cwd, repo.path().display().to_string());
        assert_eq!(prov.target_sha.as_deref(), Some(head.as_str()));
        assert_eq!(prov.tree_state, Some(TreeState::LocalClean));
        assert_eq!(
            prov.exit_code, None,
            "no command completed, so there is no exit code to report",
        );
        assert_eq!(
            prov.command, NO_COMMAND_RECORDED,
            "the absence of a command must be stated, not invented",
        );
    }

    #[tokio::test]
    async fn a_timed_out_check_records_its_command_and_limit_and_no_result() {
        use async_trait::async_trait;

        struct SlowCheck(std::path::PathBuf);

        #[async_trait]
        impl Check for SlowCheck {
            fn name(&self) -> &str {
                "Ruff"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                run_command_with_timeout("sleep", &["30"], &self.0, 1).await?;
                unreachable!("the command must time out")
            }
            fn cache_key(&self, _config: &Config) -> Option<String> {
                Some("ruff-key".to_string())
            }
        }

        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(true, true, true);
        config.repo_root = repo.path().to_path_buf();
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(tmp.path().to_path_buf(), true);

        let result = execute_live_check(
            Box::new(SlowCheck(repo.path().to_path_buf())),
            &config,
            &cache,
            None,
        )
        .await;
        assert_eq!(
            result.status,
            CheckStatus::Error,
            "a timeout is never green"
        );
        assert_eq!(
            result.output, "timed out after 1s, no result: `sleep 30`",
            "the output says plainly that there is no result"
        );
        assert_eq!(timed_out_limit_secs(&result), Some(1));
        let prov = result.provenance.expect("substrate kept");
        assert_eq!(prov.command, "sleep 30", "the command that was stopped");
        assert_eq!(prov.exit_code, None, "a stopped command has no exit code");
        assert!(
            cache.get("Ruff", "ruff-key").is_none(),
            "a run with no result is never cached"
        );
    }

    /// A check that fails while a cancelled run settles does not throw away
    /// the checks that finished: they are kept, and the failed one stays on
    /// the board, where it is recorded as interrupted.
    #[tokio::test]
    async fn a_check_failing_while_settling_keeps_the_finished_ones() {
        let names = ["Ruff", "Mypy", "Pytest"];
        let board = std::sync::Mutex::new(RunBoard::new(names.into_iter()));
        let at = std::time::Instant::now();
        for name in names {
            lock_board(&board).mark_running(name, at);
        }
        let finished = |name: &str| CheckResult {
            name: name.to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_millis(1),
            output: String::new(),
            cached: false,
            provenance: None,
        };
        let mut futs = futures::stream::iter(vec![
            Ok(("Ruff".to_string(), finished("Ruff"), false)),
            Err(anyhow::anyhow!("mypy cache unreadable")),
            Ok(("Pytest".to_string(), finished("Pytest"), false)),
        ]);
        let mut results = Vec::new();
        let mut partials = std::collections::BTreeMap::new();
        let error = settle_cancelled_checks(
            &ResourceGovernor::with_budget(4, 2),
            &mut futs,
            &board,
            &mut results,
            &mut partials,
            None,
            |_| {},
        )
        .await
        .expect("the error is handed back, typed");
        assert_eq!(error.to_string(), "mypy cache unreadable");
        let kept: Vec<_> = results.iter().map(|result| result.name.as_str()).collect();
        assert_eq!(kept, ["Ruff", "Pytest"]);
        assert_eq!(lock_board(&board).names_where(true), ["Mypy"]);

        // Not a drift: the finished results stand.
        let stage = checks_interrupted_from_board(
            &lock_board(&board),
            results.clone(),
            Vec::new(),
            partials.clone(),
            Some(error),
        );
        let evidence = stage
            .downcast::<ChecksInterrupted>()
            .expect("stage evidence");
        assert!(evidence.caller_drift.is_none());
        assert_eq!(evidence.finished.len(), 2);
        assert!(evidence.settle_error.is_some());
    }

    #[tokio::test]
    async fn an_interrupted_presync_keeps_its_log_even_on_caller_drift() {
        let governor = Arc::new(ResourceGovernor::new());
        let outcome = run_preparation(&governor, "uv sync", async {
            save_partial_log("setup diagnostics".to_owned());
            governor.cancel();
            crate::governor::mark_current_child_scope_stopped();
        })
        .await;
        let drift = caller_integrity::CallerDriftError::for_test("HEAD moved");
        let error = verified_preparation(outcome, Err(drift.into())).unwrap_err();
        let interrupted =
            dispatch_boundary_error(error, &governor, &[Box::new(RuffCheck)], vec![], vec![])
                .downcast::<ChecksInterrupted>()
                .unwrap();
        assert!(interrupted.caller_drift.unwrap().contains("HEAD moved"));
        assert_eq!(interrupted.interrupted, ["uv sync"]);
        assert_eq!(interrupted.not_started, ["Ruff"]);
        assert_eq!(interrupted.partial_outputs["uv sync"], "setup diagnostics");
    }

    /// A caller drift raised while a cancelled run settles is kept typed and
    /// marks the stage's evidence as drifted, so the finished results are not
    /// presented as trusted.
    #[tokio::test]
    async fn a_caller_drift_while_settling_marks_the_evidence_drifted() {
        let names = ["Ruff", "Mypy"];
        let board = std::sync::Mutex::new(RunBoard::new(names.into_iter()));
        let at = std::time::Instant::now();
        for name in names {
            lock_board(&board).mark_running(name, at);
        }
        let mut futs = futures::stream::iter(vec![
            Ok((
                "Ruff".to_string(),
                CheckResult {
                    name: "Ruff".to_string(),
                    status: CheckStatus::Passed,
                    duration: Duration::from_millis(1),
                    output: String::new(),
                    cached: false,
                    provenance: None,
                },
                false,
            )),
            Err(
                anyhow::Error::new(caller_integrity::CallerDriftError::for_test("HEAD moved"))
                    .context("before-check verification"),
            ),
        ]);
        let mut results = Vec::new();
        let mut partials = std::collections::BTreeMap::new();
        let error = settle_cancelled_checks(
            &ResourceGovernor::with_budget(4, 2),
            &mut futs,
            &board,
            &mut results,
            &mut partials,
            None,
            |_| {},
        )
        .await;
        let stage = checks_interrupted_from_board(
            &lock_board(&board),
            results,
            Vec::new(),
            partials,
            error,
        );
        assert!(crate::governor::is_cancellation(&stage));
        let evidence = stage
            .downcast::<ChecksInterrupted>()
            .expect("stage evidence");
        assert!(
            evidence
                .caller_drift
                .as_deref()
                .is_some_and(|drift| drift.contains("caller drift: HEAD moved"))
        );
        assert!(is_caller_drift(evidence.settle_error.as_ref().unwrap()));
        assert_eq!(evidence.interrupted, ["Mypy"]);
    }

    /// A tool that exited while a process it started escaped its tree and kept
    /// the output open: the check is an error with the real exit code and the
    /// full command, the captured output goes to the partial log only, and
    /// nothing is cached.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_check_whose_output_stayed_open_keeps_its_exit_code_and_no_result() {
        use async_trait::async_trait;

        struct HeldOpenCheck(std::path::PathBuf);

        #[async_trait]
        impl Check for HeldOpenCheck {
            fn name(&self) -> &str {
                "Ruff"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                let pidfile = self.0.join("holder.pid");
                let launch = crate::proc::test_pipe_holder(&pidfile, "sleep 60");
                let script = format!("printf 'All checks passed!'; {launch}");
                let result = run_command_with_timeout(
                    "sh",
                    &["-c", &script],
                    &self.0,
                    crate::config::UNBOUNDED_COMMAND_CAP_SECS,
                )
                .await;
                if let Some(pid) = crate::proc::read_published_unix_pid(&pidfile) {
                    // SAFETY: the holder this test's command published.
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
                result?;
                unreachable!("possibly truncated output is never a result")
            }
            fn cache_key(&self, _config: &Config) -> Option<String> {
                Some("ruff-key".to_string())
            }
        }

        let (repo, _head) = repo_with_one_commit();
        let mut config = rust_config(true, true, true);
        config.repo_root = repo.path().to_path_buf();
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(tmp.path().to_path_buf(), true);
        let holder_dir = tempfile::tempdir().expect("holder dir");
        let ledger = crate::ledger::TaskLedger::default();
        let _grace = crate::proc::override_output_drain_grace(Duration::from_secs(2));

        let started = std::time::Instant::now();
        let result = execute_live_check(
            Box::new(HeldOpenCheck(holder_dir.path().to_path_buf())),
            &config,
            &cache,
            Some(&ledger),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(20), "no cap wait");
        assert_eq!(result.status, CheckStatus::Error);
        assert!(output_not_drained(&result), "{}", result.output);
        assert_eq!(timed_out_limit_secs(&result), None, "not a timeout");
        assert!(result.output.contains("no result: `sh -c "));
        let prov = result.provenance.expect("substrate kept");
        assert_eq!(prov.exit_code, Some(0), "the tool's real exit code");
        let partial = ledger.partial_output("Ruff").expect("partial output kept");
        assert!(partial.contains("All checks passed!"), "{partial}");
        assert!(partial.contains("partial output, not a result"));
        assert!(cache.get("Ruff", "ruff-key").is_none(), "never cached");
    }

    #[tokio::test]
    async fn an_errored_cargo_check_reports_the_member_it_was_headed_for() {
        // Reconstructing the substrate from the shared scan dir is right for a
        // check that runs at the snapshot root, but a cargo workspace member
        // runs one directory down. Collapsing every cargo run to the root
        // reported a directory the command never entered.
        use async_trait::async_trait;

        struct TimingOutCargo;

        #[async_trait]
        impl Check for TimingOutCargo {
            fn name(&self) -> &str {
                "Cargo check"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                anyhow::bail!("cargo {TIMEOUT_MARKER} 600s")
            }
            fn cache_key(&self, _config: &Config) -> Option<String> {
                None
            }
        }

        let write_member = |root: &std::path::Path| {
            let member = root.join("crates/core");
            std::fs::create_dir_all(member.join("src")).expect("member");
            std::fs::write(
                member.join("Cargo.toml"),
                "[package]\nname = \"m\"\nversion = \"0.0.0\"\n",
            )
            .expect("manifest");
        };

        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        write_member(repo_root.path());
        write_member(scan_dir.path());

        let mut config = rust_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().join("crates/core"));
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(tmp.path().to_path_buf(), true);
        let result = execute_live_check(Box::new(TimingOutCargo), &config, &cache, None).await;

        let prov = result
            .provenance
            .expect("an errored cargo check keeps its substrate");
        assert_eq!(
            prov.cwd,
            scan_dir.path().join("crates/core").display().to_string(),
            "the member the command was headed for, not the snapshot root",
        );
    }

    #[tokio::test]
    async fn an_off_head_check_that_errors_does_not_invent_a_snapshot_path() {
        // The honest limit of the above: off-HEAD with no shared snapshot, the
        // check built its own worktree and it is gone by the time the error
        // surfaces. An unknown substrate stays unknown rather than being
        // guessed as the local checkout — which is the one tree it was NOT
        // reading.
        use async_trait::async_trait;

        struct TimingOutCheck;

        #[async_trait]
        impl Check for TimingOutCheck {
            fn name(&self) -> &str {
                "Ruff"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                anyhow::bail!("ruff {TIMEOUT_MARKER} 300s")
            }
            fn cache_key(&self, _config: &Config) -> Option<String> {
                None
            }
        }

        let (repo, head) = repo_with_one_commit();
        std::fs::write(repo.path().join("tracked.txt"), "two\n").expect("write");
        let run_git = |args: &[&str]| {
            let out = crate::git::cmd::git_cmd()
                .args(args)
                .current_dir(repo.path())
                .output()
                .expect("git command");
            assert!(out.status.success(), "git {args:?} failed");
        };
        run_git(&["commit", "-qam", "two", "--no-verify"]);

        let mut config = rust_config(true, true, true);
        config.repo_root = repo.path().to_path_buf();
        config.target = Some(head);
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(tmp.path().to_path_buf(), true);

        let result = execute_live_check(Box::new(TimingOutCheck), &config, &cache, None).await;
        assert!(
            result.provenance.is_none(),
            "a vanished per-check worktree must not be reported as the local tree",
        );
    }

    #[tokio::test]
    async fn cache_hit_replays_the_provenance_of_the_run_that_filled_it() {
        // Two passes over the dispatcher's own path: pass 1 executes the check
        // and writes the cache entry, pass 2 is served from cache. The cached
        // pass used to return `provenance: None`, so the FASTEST runs were the
        // ones with no audit trail at all.
        use async_trait::async_trait;

        struct MockCheck;

        #[async_trait]
        impl Check for MockCheck {
            fn name(&self) -> &str {
                "Mock"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                Ok(CheckResult {
                    name: "Mock".to_string(),
                    status: CheckStatus::Passed,
                    duration: Duration::from_secs(0),
                    output: "ok".to_string(),
                    cached: false,
                    provenance: Some(CheckProvenance {
                        command: "mock --run".to_string(),
                        tool_version: Some("1.2.3".to_string()),
                        cwd: "[external]/snapshot".to_string(),
                        target_sha: Some("cafebabe".to_string()),
                        tree_state: Some(TreeState::Snapshot),
                        exit_code: Some(0),
                        started_at: "2026-08-22T10:00:00+02:00".to_string(),
                        finished_at: "2026-08-22T10:00:01+02:00".to_string(),
                        hard_fail_signatures: vec![],
                        cache_key: Some("mock-key".to_string()),
                        executed_scope: None,
                    }),
                })
            }
            fn cache_key(&self, _config: &Config) -> Option<String> {
                Some("mock-key".to_string())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let config = rust_config(true, true, true);
        let cache = Cache::with_dir(tmp.path().to_path_buf(), true);

        // Pass 1 — live execution, fills the cache.
        let live = execute_live_check(Box::new(MockCheck), &config, &cache, None).await;
        assert!(!live.cached);
        let live_prov = live.provenance.expect("live run must carry provenance");

        // Pass 2 — served from cache.
        let (hit, age_secs) = load_cached_result(&MockCheck, &config, &cache)
            .expect("second pass must hit the cache");
        assert!(hit.cached, "a replay must announce itself as cached");
        assert!(
            age_secs.is_some(),
            "a replay must report how old the entry it replayed is",
        );
        let hit_prov = hit
            .provenance
            .expect("a cache hit must carry the provenance of the run that filled it");

        assert_eq!(hit_prov.command, live_prov.command);
        assert_eq!(hit_prov.cwd, live_prov.cwd);
        assert_eq!(hit_prov.target_sha, live_prov.target_sha);
        assert_eq!(hit_prov.tree_state, live_prov.tree_state);
        assert_eq!(hit_prov.started_at, live_prov.started_at);
        assert_eq!(hit_prov.exit_code, live_prov.exit_code);
        assert_eq!(hit_prov.cache_key, live_prov.cache_key);
    }

    #[tokio::test]
    async fn a_check_that_declines_a_status_neither_stores_nor_replays_it() {
        // A cache key can miss an input the result depends on (cargo audit's
        // key has no audit config). A check that declines a status keeps that
        // status out of the cache in both directions: the live run does not
        // write it, and an entry already on disk — written before the rule, or
        // by an older prview — is not replayed.
        use async_trait::async_trait;

        struct FailingCheck;

        #[async_trait]
        impl Check for FailingCheck {
            fn name(&self) -> &str {
                "Mock"
            }
            fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, _config: &Config) -> Result<CheckResult> {
                Ok(CheckResult {
                    name: "Mock".to_string(),
                    status: CheckStatus::Failed,
                    duration: Duration::from_secs(0),
                    output: "1 vulnerability".to_string(),
                    cached: false,
                    provenance: None,
                })
            }
            fn cache_key(&self, _config: &Config) -> Option<String> {
                Some("mock-key".to_string())
            }
            fn replays_cached(&self, status: CheckStatus) -> bool {
                status == CheckStatus::Passed
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let config = rust_config(true, true, true);
        let cache = Cache::with_dir(tmp.path().to_path_buf(), true);

        let live = execute_live_check(Box::new(FailingCheck), &config, &cache, None).await;
        assert_eq!(live.status, CheckStatus::Failed);
        assert!(
            cache.get("Mock", "mock-key").is_none(),
            "a declined status must not be written",
        );

        cache
            .set(
                "Mock",
                "mock-key",
                CheckStatus::Failed.as_str(),
                Some("old"),
                None,
            )
            .expect("seed a pre-existing entry");
        assert!(
            load_cached_result(&FailingCheck, &config, &cache).is_none(),
            "a declined status already on disk must not be replayed",
        );

        cache
            .set(
                "Mock",
                "mock-key",
                CheckStatus::Passed.as_str(),
                Some("ok"),
                None,
            )
            .expect("seed a passing entry");
        let (hit, _) = load_cached_result(&FailingCheck, &config, &cache)
            .expect("an accepted status is still replayed");
        assert_eq!(hit.status, CheckStatus::Passed);
        assert!(hit.cached);
    }

    #[test]
    fn legacy_cache_entry_without_provenance_replays_without_panicking() {
        // Entries written by an older prview have no provenance sidecar, and a
        // schema drift can leave one unparseable. Both must degrade to "unknown
        // provenance", never to a failed run.
        assert!(replayed_provenance(None).is_none());
        assert!(replayed_provenance(Some("{ not json")).is_none());
        assert!(replayed_provenance(Some(r#"{"unrelated":true}"#)).is_none());
    }
    // -----------------------------------------------------------------------
    // The scope seam
    // -----------------------------------------------------------------------

    /// A gate that owns a test scope and records the decision it was handed, so
    /// a test can assert what the CHECK saw rather than what the run published.
    struct ScopeSpyCheck {
        name: &'static str,
        seen: Arc<std::sync::Mutex<Option<Option<scope::ScopeDecisions>>>>,
    }

    #[async_trait::async_trait]
    impl Check for ScopeSpyCheck {
        fn name(&self) -> &str {
            self.name
        }
        fn check_eligibility(&self, _config: &Config) -> CheckEligibility {
            CheckEligibility::Run
        }
        async fn run(&self, config: &Config) -> Result<CheckResult> {
            *self.seen.lock().expect("spy lock") = Some(config.test_scope.clone());
            Ok(CheckResult {
                name: self.name.to_string(),
                status: CheckStatus::Passed,
                duration: Duration::from_millis(1),
                output: "ok".to_string(),
                cached: false,
                provenance: None,
            })
        }
    }

    /// A JS review of one source file, with the operator's own checkout left
    /// dirty — the fixture's point is that the dirt is irrelevant when the
    /// gates read a snapshot.
    fn scoped_js_config(repo_root: &std::path::Path) -> Config {
        let mut config = test_config();
        config.profile = crate::config::test_js_profile(true);
        config.repo_root = repo_root.to_path_buf();
        config.execution_mode = ExecutionMode::Standard;
        config.do_fetch = false;
        config.use_cache = false;
        config.create_zip = false;
        config.quiet = true;
        config.operator_worktree_clean = Some(false);
        config.changed_paths = Some(scope::ChangeSet::new(
            vec![crate::git::ChangedPath {
                path: "src/app.ts".to_string(),
                status: crate::git::FileStatus::Modified,
                old_path: None,
            }],
            true,
        ));
        config
    }

    async fn scope_seen_by_the_check(
        config: &Config,
        checks: Vec<Box<dyn Check>>,
        seen: &Arc<std::sync::Mutex<Option<Option<scope::ScopeDecisions>>>>,
    ) -> (Option<scope::ScopeDecisions>, TaskLedger) {
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::with_dir(cache_dir.path().to_path_buf(), false);
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::new());
        run_all_checks(checks, cache, config, &ledger, &governor)
            .await
            .expect("run_all_checks");
        let seen = seen
            .lock()
            .expect("spy lock")
            .clone()
            .expect("the spy gate must have run");
        (seen, ledger)
    }

    /// The seam's reason for existing: scope follows the tree the gates READ.
    /// The operator's checkout is dirty AND holds a different revision; neither
    /// fact may reach the decision, because neither is what Vitest will open.
    #[tokio::test]
    async fn the_seam_scopes_the_snapshot_not_the_operators_dirty_checkout() {
        let (repo, _target) = repo_with_off_head_target();
        let mut config = scoped_js_config(repo.path());
        config.target = Some("feature".to_string());

        let seen = Arc::new(std::sync::Mutex::new(None));
        let checks: Vec<Box<dyn Check>> = vec![Box::new(ScopeSpyCheck {
            name: "Vitest",
            seen: Arc::clone(&seen),
        })];
        let (seen, ledger) = scope_seen_by_the_check(&config, checks, &seen).await;

        let decisions = seen.expect("a runnable Vitest gate must be handed a decision");
        assert!(
            matches!(
                decisions.get(scope::Ecosystem::Vitest),
                scope::ScopeDecision::ChangeScoped { .. }
            ),
            "a dirty operator checkout must not widen a snapshot-backed run: {:?}",
            decisions.vitest,
        );
        // Both copies exist for a reason: the check reads `Config`, the
        // artifacts read the ledger, and they must be the same decision.
        assert_eq!(ledger.test_scope(), Some(decisions));
    }

    /// The mirror image: with nothing pinned, the gates read the operator's
    /// working tree, and an uncommitted edit there means the tree under test is
    /// not the tree the diff describes.
    #[tokio::test]
    async fn a_dirty_tree_that_is_actually_read_widens_the_run() {
        let (repo, _target) = repo_with_off_head_target();
        let config = scoped_js_config(repo.path());

        let seen = Arc::new(std::sync::Mutex::new(None));
        let checks: Vec<Box<dyn Check>> = vec![Box::new(ScopeSpyCheck {
            name: "Vitest",
            seen: Arc::clone(&seen),
        })];
        let (seen, _ledger) = scope_seen_by_the_check(&config, checks, &seen).await;

        let decisions = seen.expect("a runnable Vitest gate must be handed a decision");
        assert_eq!(
            decisions.get(scope::Ecosystem::Vitest),
            &scope::ScopeDecision::Full {
                reason: scope::reason::CHECKS_READ_AN_UNCOMMITTED_TREE.to_string(),
                inputs: Some(1),
            },
        );
    }

    /// No gate owns a test scope, so there is no scope to resolve — and, in
    /// particular, no `cargo metadata` subprocess to pay for.
    #[tokio::test]
    async fn a_run_without_a_test_gate_resolves_no_scope_at_all() {
        let (repo, _target) = repo_with_off_head_target();
        let mut config = scoped_js_config(repo.path());
        config.target = Some("feature".to_string());

        let seen = Arc::new(std::sync::Mutex::new(None));
        let checks: Vec<Box<dyn Check>> = vec![Box::new(ScopeSpyCheck {
            name: "TypeScript",
            seen: Arc::clone(&seen),
        })];
        let (seen, ledger) = scope_seen_by_the_check(&config, checks, &seen).await;

        assert_eq!(seen, None);
        assert_eq!(ledger.test_scope(), None);
    }
}
