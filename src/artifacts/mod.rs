//! Artifact generation
//!
//! Creates PR review artifacts: patches, reports, dashboards, ZIPs.

mod dashboard;
pub mod parsers;
pub(crate) mod report;
pub(crate) mod signal;
pub use signal::{
    CoverageMatchTier, CoverageSignal, api_delta, api_surface, compute_coverage_signal,
    revision_source,
};

mod context_artifacts;
mod evidence_scope;
mod findings;
mod generator_identity;
pub(crate) mod git_artifacts;
mod merge_gate;
mod review_range;
use review_range::ReviewRange;
mod sanity;

use context_artifacts::*;
#[cfg(test)]
mod caller_guard_tests;
use evidence_scope::*;
use findings::*;
use git_artifacts::*;
use merge_gate::*;
use sanity::*;

mod ai_index;
mod audit;
mod brand;
mod context;
mod history;
pub mod interrupted;
mod lint;
mod ownership;
mod pr_review;
mod review_html;
mod root_cause;
mod verdict;

#[cfg(test)]
mod tests;

pub(crate) use ai_index::*;
pub(crate) use audit::*;
pub(crate) use context::*;
pub(crate) use history::*;
pub(crate) use lint::*;
pub(crate) use ownership::*;
pub(crate) use pr_review::*;
#[cfg(test)]
use review_html::generate_review_summary;
pub(crate) use review_html::generate_standard_review_html;
pub(crate) use root_cause::*;
pub(crate) use verdict::*;

use crate::checks::{CheckResult, CheckStatus};
use crate::config::Config;
use crate::git::git_cmd;
use crate::git::{Diff, Repository, ResolvedRef};
use crate::heuristics::HeuristicsResult;
use crate::ledger::TaskLedger;
use crate::owned_output::fs;
use crate::paths::{read_dir_within, read_to_string_within, read_within};
use crate::policy::{GateClass, PolicySeverity};
use crate::regression;
use crate::regression::tests::is_test_file;
use anyhow::{Context, Result};
use signal::{
    BreakingFinding, BreakingKind, CoverageDelta, ProvenanceConsistency, ReviewFileCategory,
    RunProvenance, classify_review_file, detect_provenance_contradictions,
};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as FmtWrite;
#[cfg(unix)]
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// Timeout for context generators (30 seconds)
const CONTEXT_GEN_TIMEOUT_SECS: u64 = 30;

/// Maximum commits for per-commit diffs (avoid huge PRs)
const MAX_COMMITS_FOR_PER_COMMIT_DIFFS: usize = 50;

/// Private one-shot hand-off used by the MCP launcher. The public CLI still
/// requires `--output-dir` to name a path that does not exist; MCP alone must
/// reserve the eventual pack directory first so it can expose liveness and
/// capture subprocess logs before the child starts generating artifacts.
pub(crate) const MCP_OUTPUT_RESERVATION_ENV: &str = "PRVIEW_INTERNAL_MCP_OUTPUT_RESERVATION";
const MCP_OUTPUT_RESERVATION_FILE: &str = ".prview-mcp-output-reservation";
const MCP_CONTROL_FILES: [&str; 3] = ["RUNNING.json", "run.log", "run.stderr.log"];

/// Maximum size for tsc-trace.log before truncation
const MAX_TSC_TRACE_BYTES: usize = 500_000;

/// Maximum combined patch text size used for in-memory regex analysis (2 MB).
/// The patch file on disk is never truncated — only the in-memory string passed to
/// breaking-changes / regression scanning.
const MAX_PATCH_TEXT_BYTES: usize = 2_097_152;

/// Batch size for grouping commits when PR has more than BATCH_THRESHOLD commits
const COMMIT_BATCH_SIZE: usize = 5;

/// Threshold above which per-commit diffs are batched instead of individual files
const COMMIT_BATCH_THRESHOLD: usize = 10;

/// Brand favicon as a self-contained `<link>` tag with a base64 data URI
/// (32x32 PNG). Embedded so generated HTML reports stay self-contained with
/// zero external requests.
pub(crate) const BRAND_FAVICON_LINK_TAG: &str = concat!(
    r#"<link rel="icon" type="image/png" sizes="32x32" href=""#,
    "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAYAAABzenr0AAABmUlEQVR4AeyUsUtCURTGP03UBouE1KHIhOpPEGxoa5BIcmgLLA36GxQbIsOtTWhIHEJrkRYjhJYgTQcjpwpUkEQMAycR3kvz3ggUHnrNxOU+uPfc8z3uOb/33ceVazSa1jiHHGN+OAB3gDvAHeAOMDmQSNwjm80glXpAuVxEofAGh2MHCsUEisUcyPtc7gWh0PnAFzsTgFY7A51uFtPTU0gmH6FWq+H3n0CvN0CpVMJkWkS1+ol0Oj0agN+qFssa7PZtRCJXVLLZNmgslUowm1cRCJzRfJCJyQFSsNVqoV6vkyVqtRqNKpWKxkrlg8a/TMwAMpkM8fgNfL4juFx7tFcsdktj57TuFKAzNjulnmtmAFEUYTQuwOncpeceDIaQz+e6is+tNLF/2oD1QOjSeyXMAIIgtH+2ZVitm22QJbjdXojiFwyGeaqRJu+vchxvTeLC+3M0ROs3mAFIIdIwk3lCo9EgqeR4vlNAZDcATADkaz2eQ8mGw4pMANHoNcLhy2F7Se5nApDc+U8iB+AOcAe4AyN3oN999Q0AAP//qztb4AAAAAZJREFUAwC/LZQBocyfmQAAAABJRU5ErkJggg==",
    r#"">"#,
);

#[derive(Debug, Clone)]
struct StageTiming {
    label: String,
    duration_secs: f32,
}

#[derive(Debug, Clone)]
struct ContextArtifactDecision {
    key: &'static str,
    path: &'static str,
    generated: bool,
    recommended: bool,
    reason: String,
}

#[derive(Debug, Clone)]
struct ContextCommandTiming {
    label: String,
    artifact: Option<String>,
    status: &'static str,
    /// Runtime truth used by the ledger. Kept internal so the established
    /// `context_commands[]` wire contract does not grow a second lifecycle.
    started: bool,
    duration_secs: f32,
    /// Exact pre-spawn/wait failure when no artifact can carry stderr.
    reason: Option<String>,
}

pub struct GenerateInput<'a> {
    pub config: &'a Config,
    /// The run's task ledger — here for the ONE fact the artifact stage cannot
    /// derive on its own: which tree the run actually reviewed. `config` never
    /// learns it, because the shared target snapshot is installed on a clone of
    /// the config inside `checks::run_all`; without the ledger the context
    /// generators fall back to the local checkout and a `--pr` pack ends up
    /// mixing two revisions (`PRV-CONTEXT-SNAPSHOT-PROVENANCE`).
    pub ledger: &'a TaskLedger,
    /// The run's test-scope decision, decided once before the checks ran.
    /// `None` when no checks ran at all (`--watch`/quick), so there was nothing
    /// to decide a scope for. See [`crate::checks::scope`].
    pub scope: Option<&'a crate::checks::scope::ScopeDecisions>,
    pub diffs: &'a [Diff],
    pub checks: &'a [CheckResult],
    pub heuristics: Option<&'a HeuristicsResult>,
    pub resolved_target: &'a ResolvedRef,
    pub resolved_bases: &'a [ResolvedRef],
    pub run_start: Instant,
    pub skipped_checks: Vec<crate::checks::SkippedCheck>,
    /// Working-tree cleanliness captured BEFORE checks ran and before any
    /// artifact was written (R4-19). Frozen here so an in-repo `--output-dir` or
    /// an untracked check cache cannot flip a clean source scan to "dirty" and
    /// suppress the pre-existing downgrade. `None` when the status could not be
    /// read — unknown, and never treated as clean.
    pub worktree_clean: Option<bool>,
    /// Digest of the working-tree status captured in the SAME read as
    /// `worktree_clean`. Recorded in `00_summary/PROVENANCE.json`; `None` when
    /// the repository could not be inspected.
    pub worktree_status_digest: Option<String>,
    /// The dirty paths from that same read, for the per-file substrate proofs
    /// the whole-tree `worktree_clean` boolean cannot answer (cargo audit's
    /// lockfile). `None` when the status could not be read.
    pub worktree_dirty_paths: Option<std::collections::BTreeSet<String>>,
    /// Operator checkout HEAD captured before checks, independently of the
    /// reviewed target. Never read again while publishing provenance.
    pub worktree_head_sha: Option<String>,
    /// The run's machine-wide budget, shared with the checks stage.
    ///
    /// The context stage shells out to the same class of tools the gates do — a
    /// project-wide `tsc`, a project-wide `eslint`, a bundler — so it must draw
    /// on the same budget rather than pick its own fan-out. It is also what a
    /// Ctrl-C reaches those children through.
    pub governor: &'a crate::governor::ResourceGovernor,
}

struct RunJsonInput<'a> {
    dir: &'a Path,
    artifacts_root: &'a Path,
    config: &'a Config,
    checks: &'a [CheckResult],
    skipped_checks: &'a [crate::checks::SkippedCheck],
    heuristics: Option<&'a HeuristicsResult>,
    resolved_target: &'a ResolvedRef,
    resolved_bases: &'a [ResolvedRef],
    review_range: Option<&'a ReviewRange>,
    run_started_at: &'a str,
    total_duration_secs: f32,
    stage_timings: &'a [StageTiming],
    context_artifacts: &'a [ContextArtifactDecision],
    context_command_timings: &'a [ContextCommandTiming],
    /// The run's task ledger, serialized as the additive `ledger` view.
    ledger: &'a TaskLedger,
    scope: Option<&'a crate::checks::scope::ScopeDecisions>,
    regression: Option<(
        &'a regression::RegressionReport,
        &'a regression::perf::LoopEvidence,
    )>,
    coverage_history: Option<&'a PreviousCoverage>,
}

struct MergeGateInput<'a> {
    dir: &'a Path,
    config: &'a Config,
    /// The run's task ledger, read for ONE fact no `CheckResult` carries: how
    /// old the stored result behind a replayed check was. Any gate row built on
    /// a days-old replay earns the advisory `stale_cache_caveats` entry because
    /// both stale failures and stale passes can support the decision.
    ledger: &'a TaskLedger,
    /// The run's test-scope decision, published on the gate rows and — once a
    /// check really runs narrower than its full suite — as an advisory review
    /// caveat. It never moves a verdict.
    scope: Option<&'a crate::checks::scope::ScopeDecisions>,
    checks: &'a [CheckResult],
    heuristics: Option<&'a HeuristicsResult>,
    inline: &'a InlineFindingsSummary,
    breaking: &'a [BreakingFinding],
    rust_api_delta: Option<&'a api_delta::ApiArtifactView>,
    coverage: &'a CoverageDelta,
    diffs: &'a [Diff],
    skipped_checks: &'a [crate::checks::SkippedCheck],
    resolved_target: &'a ResolvedRef,
    resolved_bases: &'a [ResolvedRef],
    /// Per-check clean-comparison signal gating the pre-existing downgrade
    /// (R2-9/R3-16). Computed once per run for verdict parity with the dashboard
    /// context.
    clean_comparison: CleanComparison,
    snapshot_integrity: Option<&'a signal::SnapshotIntegrity>,
}

pub(crate) struct DashboardContextInput<'a> {
    review_range: &'a ReviewRange,
    config: &'a Config,
    checks: &'a [CheckResult],
    heuristics: Option<&'a HeuristicsResult>,
    inline: &'a InlineFindingsSummary,
    breaking: Vec<BreakingFinding>,
    rust_api_delta: Option<api_delta::ApiArtifactView>,
    coverage: CoverageDelta,
    diff_dir: &'a Path,
    skipped_checks: Vec<crate::checks::SkippedCheck>,
    out_dir: &'a Path,
    diffs: &'a [Diff],
    ownership_map: Vec<(String, String)>,
    /// Mirrors `MergeGateInput::clean_comparison` — the same value feeds both so
    /// the two verdict surfaces cannot disagree on the pre-existing downgrade.
    clean_comparison: CleanComparison,
    snapshot_integrity: Option<&'a signal::SnapshotIntegrity>,
    /// The run's substrate cross-check, resolved ONCE for the whole pack.
    ///
    /// The dashboard context is what `report.json` (`gate.review_caveats`), the
    /// dashboard HTML and its "Copy PR comment" projection all read, so the
    /// contradictions have to reach it or those three surfaces stay silent about
    /// a disagreement `MERGE_GATE.json` names.
    provenance: &'a ProvenanceConsistency,
    /// The run's test-scope decision, for the same reason `provenance` is here:
    /// a narrowed test run is a review caveat, and MERGE_GATE.json already
    /// carries it. Without this the dashboard, `report.json`'s
    /// `gate.review_caveats` and the "Copy PR comment" projection would tell a
    /// reviewer the suite ran in full when one artifact says it did not.
    scope: Option<&'a crate::checks::scope::ScopeDecisions>,
}

/// Provenance for the synthetic `heuristics_loctree` result.
///
/// The gate is synthetic, the substrate is not: heuristics scan either an
/// extracted target tree or the local working tree, and PROVENANCE.json's whole
/// job is to name the tree behind every gating signal. Leaving these rows null
/// made one of the pack's gates the only unauditable one.
///
/// Three cases, and none of them guesses:
/// - an analysis root WITH the commit it was extracted from — `git archive`
///   writes the commit's tree and nothing else, so the bytes are exactly that
///   commit (`snapshot`);
/// - an analysis root with no recorded commit (a result deserialized from a
///   pack written before `analysis_sha` existed) — the directory is reported,
///   the substrate stays unknown;
/// - no analysis root — the scan ran in `repo_root`, classified like any other
///   in-place scan.
fn execution_roots_metadata(
    caller_root: &Path,
    execution_repo: &Path,
    target_root: Option<&Path>,
    output_root: &Path,
) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "path_encoding": "utf8_lossy_display",
        "caller_root": caller_root.to_string_lossy(),
        "execution_repo": execution_repo.to_string_lossy(),
        "target_root": target_root.map(|path| path.to_string_lossy()),
        "output_root": output_root.to_string_lossy(),
        "ambient_caller_dependencies_imported": false,
        "host_write_confinement": false,
    })
}

fn heuristics_provenance(
    heuristics: &HeuristicsResult,
    config: &Config,
) -> Option<crate::checks::CheckProvenance> {
    use crate::checks::{ScanSubstrate, TreeState, resolve_scan_substrate};

    let (cwd, substrate) = match heuristics.analysis_root.as_deref() {
        Some(root) => (
            root.to_string(),
            match heuristics.analysis_sha.as_deref() {
                Some(sha) => ScanSubstrate {
                    target_sha: Some(sha.to_string()),
                    tree_state: Some(TreeState::Snapshot),
                },
                None => ScanSubstrate::default(),
            },
        ),
        None => (
            config.repo_root.display().to_string(),
            // Loctree consumes no dependency tree of its own — it reads source.
            resolve_scan_substrate(&config.repo_root, &config.repo_root, &[]),
        ),
    };

    Some(crate::checks::CheckProvenance {
        // Cache creation crosses a private governed worker boundary; the
        // remaining snapshot analysis stays in the parent process.
        command: "prview loctree worker (internal)".to_string(),
        tool_version: None,
        cwd,
        target_sha: substrate.target_sha,
        tree_state: substrate.tree_state,
        exit_code: None,
        // Absent only in results built before the scan recorded its own timing
        // (older packs, hand-built fixtures).
        started_at: heuristics.started_at.clone().unwrap_or_default(),
        finished_at: heuristics.finished_at.clone().unwrap_or_default(),
        hard_fail_signatures: Vec::new(),
        cache_key: None,
        executed_scope: None,
    })
}

/// Derive the canonical check status for `heuristics_loctree` from measured
/// counts and any baseline net-count delta.
///
/// Net-count comparisons do not compare individual finding identities
/// (`finding_identities_compared: false`); that scope limit is recorded
/// explicitly in `loctree_evidence` and `diagnostic_note`, never escalated to
/// `warnings` when a baseline comparison shows improvement or no regression.
fn heuristics_gate_status(
    total_files: usize,
    dead_exports: usize,
    circular_imports: usize,
    regression: Option<&crate::heuristics::HeuristicsRegression>,
) -> crate::checks::CheckStatus {
    use crate::checks::CheckStatus;

    if total_files == 0 {
        CheckStatus::Skipped
    } else if let Some(reg) = regression.filter(|reg| has_measured_baseline(reg)) {
        if reg.regression_detected {
            CheckStatus::Warnings
        } else {
            CheckStatus::Passed
        }
    } else if dead_exports > 0 || circular_imports > 0 {
        CheckStatus::Warnings
    } else {
        CheckStatus::Passed
    }
}

/// Build a synthetic CheckResult for heuristics_loctree so it appears in
/// report.json checks[] and dashboard checks table alongside real checks.
pub(super) fn build_heuristics_check(
    heuristics: Option<&HeuristicsResult>,
    config: &Config,
) -> CheckResult {
    build_heuristics_check_with_reason(heuristics, config, None)
}

fn build_heuristics_check_with_reason(
    heuristics: Option<&HeuristicsResult>,
    config: &Config,
    failure: Option<&str>,
) -> CheckResult {
    use crate::checks::CheckStatus;
    match heuristics {
        Some(heuristics)
            if heuristics
                .loctree
                .as_ref()
                .is_some_and(|loctree| loctree.available) =>
        {
            let loctree = heuristics.loctree.as_ref().expect("checked above");
            let dead = loctree.dead_exports.len();
            let cycles = loctree.cycles.len();
            let parrots = loctree.twins.dead_parrots.len();
            let twins = loctree.twins.exact_twins.len();
            let status = heuristics_gate_status(
                heuristics.summary.total_files,
                dead,
                cycles,
                heuristics.regression.as_ref(),
            );
            let output = if status == CheckStatus::Skipped {
                format!(
                    "no files scanned; dead_exports={}, cycles={}, unused_symbols={}, exact_twins={}, total_files=0, total_loc={}",
                    dead, cycles, parrots, twins, loctree.stats.total_loc
                )
            } else if let Some(reg) = heuristics
                .regression
                .as_ref()
                .filter(|reg| has_measured_baseline(reg))
            {
                format!(
                    "dead_exports={}, cycles={}, unused_symbols={}, exact_twins={}, total_files={}, total_loc={}, net_deltas=(dead_exports={:+}, cycles={:+}, unused_symbols={:+}), finding_identities_compared=false",
                    dead,
                    cycles,
                    parrots,
                    twins,
                    loctree.stats.total_files,
                    loctree.stats.total_loc,
                    reg.dead_exports_delta,
                    reg.cycles_delta,
                    reg.unused_symbols_delta(),
                )
            } else {
                format!(
                    "dead_exports={}, cycles={}, unused_symbols={}, exact_twins={}, total_files={}, total_loc={}",
                    dead,
                    cycles,
                    parrots,
                    twins,
                    loctree.stats.total_files,
                    loctree.stats.total_loc
                )
            };
            CheckResult {
                name: "heuristics_loctree".to_string(),
                status,
                duration: std::time::Duration::ZERO,
                output,
                cached: false,
                provenance: heuristics_provenance(heuristics, config),
            }
        }
        _ => CheckResult {
            name: "heuristics_loctree".to_string(),
            status: crate::checks::CheckStatus::Skipped,
            duration: std::time::Duration::ZERO,
            output: if config.is_fast_remote_only_standard() {
                "fast remote-only preset".to_string()
            } else if !config.run_heuristics {
                "heuristics disabled".to_string()
            } else if let Some(cause) = failure {
                // The cause, already one bounded line, so the check row, its
                // log and the gate caveat all say why.
                format!("heuristics unavailable: {cause}")
            } else {
                "heuristics unavailable".to_string()
            },
            cached: false,
            provenance: None,
        },
    }
}

macro_rules! artifact_generation_seams {
    ($( $variant:ident => $label:literal ),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum ArtifactGenerationSeam {
            $( $variant ),+
        }

        impl ArtifactGenerationSeam {
            #[cfg(test)]
            const ALL: [Self; artifact_generation_seams!(@count $( $variant )+)] = [
                $( Self::$variant ),+
            ];

            const fn label(self) -> &'static str {
                match self {
                    $( Self::$variant => $label ),+
                }
            }
        }
    };
    (@count $( $variant:ident )+) => {
        <[()]>::len(&[$(artifact_generation_seams!(@unit $variant)),+])
    };
    (@unit $variant:ident) => { () };
}

// This is the single ordered registry for the artifact pipeline's cancellation
// boundaries. The enum, stable marker labels, and test matrix are all expanded
// from these entries, so a production callsite cannot drift to an ad-hoc string.
artifact_generation_seams! {
    ArtifactDirectorySetup => "artifact directory setup",
    DiffGeneration => "diff generation",
    StructuralSignalGeneration => "structural signal generation",
    SummaryMetadata => "summary metadata",
    PerCommitDiffs => "per-commit diffs",
    QualityArtifacts => "quality artifacts",
    PerFileDiffs => "per-file diffs",
    StaticContextArtifacts => "static context artifacts",
    ContextTools => "context tools",
    MergeGate => "merge gate",
    PrReview => "PR review",
    ReportJson => "report.json",
    ReviewHandoffSurfaces => "review handoff surfaces",
    Provenance => "provenance",
    RunJson => "RUN.json",
    Dashboard => "dashboard",
    ManifestJson => "MANIFEST.json",
    SanityChecks => "SANITY checks",
    SharedSnapshotCleanup => "shared snapshot cleanup",
    PackPublication => "pack publication",
    RunIndexPublication => "run index publication",
    LatestAdvertisement => "latest advertisement",
    IndexCommit => "run index commit",
}

const CANCELLED_GENERATION_SUCCESS_SURFACES: [&str; 12] = [
    "00_summary/MERGE_GATE.json",
    "00_summary/MERGE_GATE.md",
    "00_summary/RUN.json",
    "00_summary/MANIFEST.json",
    "00_summary/SANITY.json",
    "report.json",
    "dashboard.html",
    "review.html",
    "PR_REVIEW.md",
    "REVIEW_SUMMARY.md",
    "AI_INDEX.md",
    "artifacts.zip",
];

/// Cancellation turns the directory into typed incomplete evidence and removes
/// every success-shaped surface that may have been written before the seam.
fn ensure_generation_active(
    governor: &crate::governor::ResourceGovernor,
    out_dir: &Path,
    managed_root: bool,
    seam: ArtifactGenerationSeam,
) -> Result<()> {
    #[cfg(test)]
    generation_seam_test_hook::observe_and_maybe_cancel(seam, governor);

    if !governor.is_cancelled() {
        return Ok(());
    }

    mark_generation_cancelled(out_dir, managed_root, seam, governor.cancel_reason())?;
    Err(governor.cancellation_error())
}

/// `managed_root`: the directory is prview's own under its runs root (see
/// [`ClaimedOutputDir`]); only then does the marker record `artifacts_root`,
/// the identity retention requires before it moves an incomplete pack.
fn mark_generation_cancelled(
    out_dir: &Path,
    managed_root: bool,
    seam: ArtifactGenerationSeam,
    reason: Option<crate::governor::CancelReason>,
) -> Result<()> {
    for relative in CANCELLED_GENERATION_SUCCESS_SURFACES {
        let _ = fs::remove_file(out_dir.join(relative));
    }

    // Schema 1.0 is unchanged: `reason` is a string that already varied by
    // cause, and `deadline_secs` is an ADDITIVE field that only a deadline
    // carries. A reader that knows nothing about deadlines still finds a run
    // marked incomplete at a named stage.
    let mut marker = serde_json::json!({
        "schema_version": "1.0",
        "status": "incomplete",
        "reason": "cancelled",
        "stage": seam.label(),
    });
    if let Some(crate::governor::CancelReason::Deadline { budget }) = reason {
        marker["reason"] = serde_json::json!("deadline exceeded");
        marker["deadline_secs"] = serde_json::json!(budget.as_secs());
    }
    if managed_root {
        marker["artifacts_root"] = serde_json::json!(out_dir.display().to_string());
    }

    let summary_dir = out_dir.join("00_summary");
    fs::create_dir_all(&summary_dir)?;
    fs::write(
        summary_dir.join("INCOMPLETE.json"),
        serde_json::to_string_pretty(&marker)?,
    )?;
    Ok(())
}

fn preserve_primary_error_after_latest_rollback(
    primary: anyhow::Error,
    rollback: Result<()>,
) -> anyhow::Error {
    match rollback {
        Ok(()) => primary,
        Err(rollback_error) => primary.context(format!(
            "latest publication rollback also failed: {rollback_error:#}"
        )),
    }
}

fn publication_failure_after_rollback(
    publication_error: anyhow::Error,
    cancellation_before_rollback: bool,
    rollback: Result<()>,
    governor: &crate::governor::ResourceGovernor,
    out_dir: &Path,
    managed_root: bool,
) -> anyhow::Error {
    if cancellation_before_rollback || governor.is_cancelled() {
        let cancellation = if crate::governor::is_cancellation(&publication_error) {
            publication_error
        } else {
            governor.cancellation_error().context(format!(
                "run publication failed and cancellation was observed before rollback completion: {publication_error:#}"
            ))
        };
        let cancellation = preserve_primary_error_after_latest_rollback(cancellation, rollback);
        return match mark_generation_cancelled(
            out_dir,
            managed_root,
            ArtifactGenerationSeam::IndexCommit,
            governor.cancel_reason(),
        ) {
            Ok(()) => cancellation,
            Err(cleanup_error) => cancellation.context(format!(
                "failed to mark the cancelled pack incomplete: {cleanup_error:#}"
            )),
        };
    }

    match rollback {
        Ok(()) => publication_error.context(
            "run publication failed; generated files were not committed to discoverable history",
        ),
        Err(rollback_error) => anyhow::anyhow!(
            "run publication failed ({publication_error:#}) and its durable alias/index reconciliation also failed ({rollback_error:#})"
        ),
    }
}

/// Generate all artifacts
pub fn generate(input: GenerateInput<'_>) -> Result<PathBuf> {
    anyhow::ensure!(
        input.config.allow_project_execution || input.checks.is_empty(),
        "cannot publish executed or cached check results without invocation consent"
    );
    let ledger = input.ledger;
    // Quick reviews did not pass through the quality dispatcher. Preserve any
    // existing baseline rather than recertifying a caller after it changed.
    ledger.initialize_caller_guard_config_sync(input.config)?;
    let _output_scope = ledger.output_scope(None);
    ledger.verify_caller_sync("before-artifact-allocation", None)?;
    let mut owned_out_dir = None;
    let result = generate_guarded(input, &mut owned_out_dir);
    finish_caller_guarded_generation(ledger, owned_out_dir.as_deref(), result)
}

fn finish_caller_guarded_generation(
    ledger: &crate::ledger::TaskLedger,
    out_dir: Option<&Path>,
    result: Result<PathBuf>,
) -> Result<PathBuf> {
    let result = match result {
        Ok(path) => ledger.ensure_caller_valid().map(|()| path),
        error => error,
    };
    match result {
        Err(error) => {
            if ledger.ensure_caller_valid().is_err()
                && let Some(out_dir) = out_dir
            {
                let error = error.context(format!(
                    "caller drift; partial diagnostics retained at {}",
                    out_dir.display()
                ));
                let _cleanup_scope = ledger.output_scope(Some(out_dir.to_path_buf()));
                if let Err(cleanup) = mark_generation_caller_drift(out_dir) {
                    return Err(error.context(format!(
                        "caller-drift success-surface cleanup not confirmed: {cleanup:#}"
                    )));
                }
                return Err(error);
            }
            Err(error)
        }
        result => result,
    }
}

// Journal cleanup can reveal a foreign change after the durable index commit.
// Revoke only advertisements still matching our recorded postimages; retained
// predecessors may already have been pruned and must never be resurrected.
fn finish_committed_publication(
    publication: &crate::storage::RunPublicationLock,
    transaction: &LatestPublication,
    ledger: &TaskLedger,
    out_dir: &Path,
) -> Result<()> {
    let cleanup = finish_latest_publication(transaction);
    if let Err(error) = ledger.verify_caller_sync("after-publication-cleanup", None) {
        let index = crate::storage::revoke_committed_index_after_drift(publication, out_dir);
        let latest = revoke_committed_latest_after_drift(publication, transaction, out_dir);
        let failures: Vec<_> = [index, latest]
            .into_iter()
            .filter_map(Result::err)
            .map(|e| format!("{e:#}"))
            .collect();
        if failures.is_empty() {
            return Err(error.context(
                "late caller drift; own committed advertisements revoked; foreign state preserved",
            ));
        }
        return Err(error.context(format!(
            "late caller drift; revocation unconfirmed: {}; foreign state retained",
            failures.join("; ")
        )));
    }
    if let Err(error) = cleanup {
        eprintln!("prview: publication committed; durable journal cleanup deferred: {error:#}");
    }
    Ok(())
}

/// The caller-drift marker records no `artifacts_root`: the pack is kept as
/// diagnostics of a caller that changed under the run, written through the
/// abort path where ownership of the output namespace is no longer proven, so
/// retention never selects it and it stays until removed by hand.
fn mark_generation_caller_drift(out_dir: &Path) -> Result<()> {
    let mut failures = Vec::new();
    for relative in CANCELLED_GENERATION_SUCCESS_SURFACES {
        if let Err(error) = crate::owned_output::remove_owned_after_abort(&out_dir.join(relative))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            failures.push(format!("{relative}: {error}"));
        }
    }
    let summary = out_dir.join("00_summary");
    fs::create_dir_all(&summary)?;
    crate::owned_output::write_incomplete_after_abort(
        &summary.join("INCOMPLETE.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": "1.0", "status": "incomplete", "reason": "caller drift", "stage": "caller boundary",
            "partial_output_dir": out_dir,
            "raw_context_diagnostics": "30_context/.context-cmd-*.{stdout,stderr}.tmp; partial raw bytes, not completed gates"
        }))?.as_slice(),
    )?;
    anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
    Ok(())
}

fn generate_guarded(
    input: GenerateInput<'_>,
    owned_out_dir: &mut Option<PathBuf>,
) -> Result<PathBuf> {
    let GenerateInput {
        config,
        ledger,
        scope,
        diffs,
        checks,
        heuristics,
        resolved_target,
        resolved_bases,
        run_start,
        skipped_checks,
        worktree_clean,
        worktree_status_digest,
        worktree_dirty_paths,
        worktree_head_sha,
        governor,
    } = input;
    let t_total = Instant::now();
    let mut stage_timings = Vec::new();
    // Compute wall-clock start time by subtracting elapsed since App::new()
    let run_started_at = (chrono::Local::now()
        - chrono::Duration::from_std(run_start.elapsed()).unwrap_or_default())
    .to_rfc3339();

    // Build extended checks list including synthetic heuristics check
    let heuristics_check =
        build_heuristics_check_with_reason(heuristics, config, ledger.heuristics_failure());
    let mut skipped_checks = skipped_checks;
    if !config.allow_project_execution {
        for check in crate::checks::get_checks_for_profile(config) {
            if !ledger.entries().iter().any(|entry| {
                entry.kind == crate::ledger::TaskKind::Check
                    && entry.key.tool == crate::check_id::check_id_from_name(check.name())
            }) {
                ledger.record(crate::ledger::TaskEntry {
                    key: crate::ledger::TaskKey::new(
                        check.name(),
                        ledger.resolved_substrate().unwrap_or_default(),
                    ),
                    kind: crate::ledger::TaskKind::Check,
                    state: crate::ledger::TaskState::Skipped {
                        reason: crate::checks::PROJECT_EXECUTION_NOT_AUTHORIZED.to_owned(),
                    },
                    queued_at: None,
                    started_at: None,
                });
            }
            if let Some(row) = skipped_checks
                .iter_mut()
                .find(|row| row.name == check.name())
            {
                row.reason = crate::checks::PROJECT_EXECUTION_NOT_AUTHORIZED.to_owned();
            } else {
                skipped_checks.push(crate::checks::SkippedCheck {
                    id: crate::check_id::check_id_from_name(check.name()),
                    name: check.name().to_owned(),
                    reason: crate::checks::PROJECT_EXECUTION_NOT_AUTHORIZED.to_owned(),
                });
            }
        }
    }
    let mut all_checks: Vec<CheckResult> = checks.to_vec();
    all_checks.push(heuristics_check);
    // The reviewed tree, not the local one: in a `--pr` run the checks judged a
    // snapshot of the PR's commit, and the 30_context artifacts must be planned
    // and produced from the same bytes or the pack describes two revisions at
    // once (`PRV-CONTEXT-SNAPSHOT-PROVENANCE`). `share_target_snapshot` therefore
    // materialises one whenever the target is off-`HEAD`, whether or not a gate
    // needed it, so the fallback below is reached only for a local review (target
    // == `HEAD`, where the repo root IS the reviewed tree) or for a run whose
    // operator `HEAD` could not be read at all. The guard right below refuses to
    // publish anything else.
    let snapshot_root = ledger.scan_dir();
    let context_scan_root = snapshot_root
        .clone()
        .unwrap_or_else(|| config.repo_root.clone());
    // Every source consumer needs materialized bytes, including inert static
    // analysis. Raw Git snapshots remain usable for raw Git operations only.
    crate::git::WorktreeSnapshot::ensure_checkout_complete(&context_scan_root)?;
    // Freeze this run-wide observation before context commands can write more files.
    let snapshot_integrity = match ledger.current_snapshot_observation() {
        Some(observation) => {
            // Re-resolving a moving ref before snapshot creation must not combine
            // checks of one commit with a diff and metadata for another commit.
            anyhow::ensure!(
                observation.expected_target_sha == resolved_target.commit_id,
                "shared snapshot target mismatch: reviewed target {}, snapshot created from {}; rerun the review against a stable target",
                resolved_target.commit_id,
                observation.expected_target_sha,
            );
            Some(signal::SnapshotIntegrity::from_observations(
                observation,
                ledger.snapshot_observations(),
            ))
        }
        None => {
            // The integrity question cannot be answered by asking the ledger
            // whether it has anything to say: a run that reaches this point
            // reviewing a commit other than the operator's own checkout never
            // materialised the reviewed tree, so the stages below would read the
            // operator's files while the pack claims the target. That is the
            // `PRV-CONTEXT-SNAPSHOT-PROVENANCE` failure itself, and no missing
            // observation may license it.
            // An unknown checkout is not a known-good one. `--quick`/`--watch`
            // publish with an empty ledger, and a HEAD that moved during capture
            // (or an unborn one) leaves the operator identity `None` by design —
            // the capture discards a raced reading rather than certify it. With
            // no snapshot and no identity, nothing proves the local tree is the
            // target, so the same refusal applies.
            let Some(head) = worktree_head_sha.as_deref() else {
                anyhow::bail!(
                    "shared snapshot missing for a review with an unknown operator checkout: reviewed target {}; the checkout identity could not be captured and the reviewed tree was never materialised, so nothing proves this pack describes the target",
                    resolved_target.commit_id,
                );
            };
            anyhow::ensure!(
                head == resolved_target.commit_id,
                "shared snapshot missing for an off-HEAD review: reviewed target {}, operator checkout {}; the reviewed tree was never materialised, so no pack describes the target",
                resolved_target.commit_id,
                head,
            );
            None
        }
    };
    let mut context_artifacts =
        plan_context_artifacts(config, &context_scan_root, diffs, &all_checks, ledger);

    let emit_human_stdout = !config.json && !config.quiet;
    let out_dir = config.allocate_artifacts_dir_for_commit(&resolved_target.commit_id)?;
    // Whether prview owns this directory under its runs root (it allocated it,
    // or MCP reserved it), so an incomplete pack may name itself for
    // retention. An operator's explicit `--output-dir` never is.
    let managed_root = if config.output_dir.is_some() {
        if let Some(parent) = out_dir.parent() {
            fs::create_dir_all(parent)?;
        }
        claim_explicit_output_dir(&out_dir)? == ClaimedOutputDir::McpReservation
    } else {
        // The default allocator already claimed a unique directory; this is
        // idempotent only for that internally owned path.
        fs::create_dir_all(&out_dir)?;
        true
    };

    *owned_out_dir = Some(out_dir.clone());
    let _pack_scope = ledger.output_scope(Some(out_dir.clone()));

    // Open repository once for all generators
    let repo = Repository::open(&config.repo_root)?;

    // Numbered directory layout
    let summary_dir = out_dir.join("00_summary");
    let diff_dir = out_dir.join("10_diff");
    let quality_dir = out_dir.join("20_quality");
    let context_dir = out_dir.join("30_context");
    let per_commit_dir = diff_dir.join("per-commit-diffs");

    fs::create_dir_all(&summary_dir)?;
    fs::create_dir_all(&diff_dir)?;
    fs::create_dir_all(&quality_dir)?;
    fs::create_dir_all(&context_dir)?;
    fs::create_dir_all(&per_commit_dir)?;
    if let Some(integrity) = &snapshot_integrity {
        integrity.write(&quality_dir)?;
    }
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::ArtifactDirectorySetup,
    )?;

    // Artifact Pack version marker
    fs::write(summary_dir.join("ARTIFACT_VERSION.txt"), "1.0\n")?;

    if emit_human_stdout {
        use colored::Colorize;
        println!("\n{}", "Generating artifacts...".cyan());
    }

    // 10_diff/ — full patch (cache text for breaking_changes reuse and heuristical checkings)
    let t = Instant::now();
    let patch_texts = generate_full_patch(&diff_dir, &repo, diffs)?;
    stage_timings.push(finish_timing(emit_human_stdout, "full.patch", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::DiffGeneration,
    )?;

    // Rust API truth is either an explicit fast-preset unknown or the output of
    // one bounded private child covering all exact revision pairs. The parent
    // never enters the repo-backed snapshot engine. The same delta feeds both
    // artifact views and every verdict projection.
    let has_rust_scope = config.profile.has_cargo
        || diffs
            .iter()
            .flat_map(|diff| diff.files.iter())
            // A removed manifest can leave the target profile generic while
            // the base still contains a Rust API that must be compared.
            .any(|file| {
                file.path.ends_with(".rs")
                    || file.path == "Cargo.toml"
                    || file.path.ends_with("/Cargo.toml")
            });
    let rust_api_delta = if has_rust_scope {
        let fast_preset = config.is_fast_remote_only_standard();
        let phase = if fast_preset {
            "rust-api.fast-preset-unknown"
        } else {
            "rust-api.isolated-worker"
        };
        if emit_human_stdout {
            if fast_preset {
                println!("  · {phase}");
            } else {
                println!("  · {phase} (active; 30s total)");
            }
        }
        let started = Instant::now();
        let delta =
            api_delta::compare_rust_api_revisions_isolated(fast_preset, repo.path(), diffs)?;
        stage_timings.push(StageTiming {
            label: phase.to_owned(),
            duration_secs: started.elapsed().as_secs_f32(),
        });
        delta
    } else {
        None
    };
    let rust_breaking_view = rust_api_delta
        .as_ref()
        .map(api_delta::breaking_changes_view);
    let rust_public_api_view = rust_api_delta.as_ref().map(api_delta::public_api_diff_view);
    let js_ts_public_api = signal::analyze_js_ts_public_api_diff(&patch_texts);
    if let Some(api) = signal::write_public_api_diff(
        &quality_dir,
        js_ts_public_api,
        rust_public_api_view.as_ref(),
    )? {
        all_checks.push(api);
    }
    if let Some(uns) = signal::generate_unsafe_audit(&context_dir, diffs, &repo)? {
        all_checks.push(uns);
    }
    // The ghost audit judges the reviewed tree, like every other 30_context
    // artifact: the ambient checkout may carry untracked noise that belongs to
    // no PR, and may still hold a file this PR deletes.
    if let Some(ghr) = signal::generate_ghost_refs(&context_dir, diffs, &context_scan_root)? {
        all_checks.push(ghr);
    }
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::StructuralSignalGeneration,
    )?;

    // 00_summary/
    let t = Instant::now();
    generate_metadata(&summary_dir, config, diffs, &all_checks, resolved_target)?;
    generate_commit_list(&summary_dir, diffs)?;
    generate_file_status(&summary_dir, diffs)?;
    generate_system_meta(&summary_dir, config.allow_project_execution)?;
    if let Some((caller_root, execution_repo)) = ledger.execution_roots() {
        fs::write(
            summary_dir.join("EXECUTION_ROOTS.json"),
            serde_json::to_vec_pretty(&execution_roots_metadata(
                &caller_root,
                &execution_repo,
                ledger.scan_dir().as_deref(),
                &out_dir,
            ))?,
        )?;
    }
    generate_git_meta(&summary_dir, config, resolved_target, resolved_bases)?;
    stage_timings.push(finish_timing(emit_human_stdout, "00_summary", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::SummaryMetadata,
    )?;

    let t = Instant::now();
    generate_per_commit_diffs(&repo, &per_commit_dir, diffs, emit_human_stdout)?;
    stage_timings.push(finish_timing(emit_human_stdout, "per-commit-diffs", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::PerCommitDiffs,
    )?;

    // 20_quality/ — per-gate result.json + .log, then aggregate logs
    let t = Instant::now();
    generate_gate_results_with_partial(&quality_dir, &all_checks, &|name| {
        ledger.partial_output(name)
    })?;
    generate_heuristics_gate_result(&quality_dir, heuristics)?;
    generate_checks_log(&quality_dir, &all_checks)?;
    signal::generate_checks_errors_log(&quality_dir, &all_checks)?;
    // Compute breaking changes once, reuse for file-write + dashboard
    let mut breaking_findings = signal::analyze_js_ts_breaking_changes(&patch_texts);
    let env_patches = signal::production_env_patches(&patch_texts, |path| {
        repo.file_at_commit(&resolved_target.commit_id, path).ok()
    });
    breaking_findings.extend(signal::analyze_rust_env_requirements(&env_patches));
    breaking_findings.extend(signal::analyze_non_js_non_rust_env_requirements(
        &patch_texts,
    ));
    signal::deduplicate_env_requirements(&mut breaking_findings);
    // A variable is a new requirement only if no base of the review already
    // required it: read each changed file whole at every base, and keep a
    // variable unless all of them did.
    if breaking_findings
        .iter()
        .any(|finding| matches!(finding.kind, signal::BreakingKind::NewEnvRequirement { .. }))
    {
        let mut required_at_every_base: Option<signal::BaseEnvRequirements> = None;
        for diff in diffs {
            let base_files: Vec<(String, String)> = diff
                .files
                .iter()
                .filter(|file| file.status != crate::git::FileStatus::Added)
                .filter_map(|file| {
                    repo.file_at_commit(&diff.base_commit_id, &file.path)
                        .ok()
                        .map(|content| (file.path.clone(), content))
                })
                .collect();
            let required = signal::env_requirements_required_at_base(
                base_files
                    .iter()
                    .map(|(path, content)| (path.as_str(), content.as_str())),
            );
            required_at_every_base = Some(match required_at_every_base {
                None => required,
                Some(previous) => previous.intersect(&required),
            });
        }
        if let Some(required) = required_at_every_base {
            signal::drop_env_requirements_required_at_base(
                &mut breaking_findings,
                &env_patches,
                &required,
            );
        }
    }
    drop(env_patches);
    signal::write_breaking_changes_with_api(
        &quality_dir,
        rust_breaking_view.as_ref(),
        &breaking_findings,
    )?;
    // Compute coverage signal ONCE — all consumers (text, gate, dashboard, report)
    // use this same result to guarantee consistency. Pass pre-built patch_texts so
    // Rust inline-test recovery only counts added inline test hunks.
    let coverage_signal = signal::compute_coverage_signal_with_patches(
        diffs,
        Some(&config.repo_root),
        Some(&repo),
        &patch_texts,
    );
    let coverage_delta = signal::CoverageDelta::from_signal(&coverage_signal);
    signal::generate_coverage_delta(&quality_dir, &coverage_signal)?;
    stage_timings.push(finish_timing(emit_human_stdout, "20_quality", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::QualityArtifacts,
    )?;

    // 10_diff/ — per-file diffs for hotspots
    let t = Instant::now();
    signal::generate_per_file_diffs(&diff_dir, &repo, diffs)?;
    stage_timings.push(finish_timing(emit_human_stdout, "per-file-diffs", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::PerFileDiffs,
    )?;

    // Log signal generator status for human output
    if emit_human_stdout {
        use colored::Colorize;
        let has = |name: &str| quality_dir.join(name).exists() || diff_dir.join(name).exists();
        if !has("checks-errors.log") {
            println!(
                "  {} checks-errors.log: not generated (no errors/warnings)",
                "ℹ".blue()
            );
        }
        if !has("BREAKING_CHANGES.md") {
            println!(
                "  {} BREAKING_CHANGES.md: not generated (no breaking changes detected)",
                "ℹ".blue()
            );
        }
        if !diff_dir.join("per-file-diffs").exists() {
            println!(
                "  {} per-file-diffs: not generated (no changed files)",
                "ℹ".blue()
            );
        }
    }

    // 30_context/
    let t = Instant::now();
    generate_changed_tests(diffs, &context_dir)?;
    let _deps_delta = signal::generate_deps_delta(&context_dir, diffs, &repo).ok();
    let cargo_root = config
        .profile
        .cargo_root
        .as_deref()
        .unwrap_or(config.repo_root.as_path());
    let inline_summary = generate_inline_findings_with_execution(
        config.allow_project_execution,
        &context_dir,
        &all_checks,
        diffs,
        Some(&repo),
        Some(cargo_root),
    )?;
    signal::generate_pattern_scan(&context_dir, diffs, &repo)?;

    let tauri_dir = tauri_dir_in_context_tree(config, &context_scan_root);
    if is_tauri_project(&context_scan_root) && tauri_dir.exists() {
        // Diff paths are repository-relative. When `tauri_dir` belongs to the
        // shared off-HEAD worktree, the Repository path must name that same
        // tree or `strip_prefix(tauri_dir)` inside the signal generator cannot
        // map changed files back onto the scanned command set. The worktree's
        // repository shares the object database, so base revisions remain
        // available without consulting working-tree bytes from the checkout.
        let result = if context_scan_root == config.repo_root {
            signal::generate_tauri_commands(&context_dir, diffs, &repo, &tauri_dir)
        } else {
            Repository::open(&context_scan_root).and_then(|context_repo| {
                signal::generate_tauri_commands(&context_dir, diffs, &context_repo, &tauri_dir)
            })
        };
        if let Err(e) = result {
            eprintln!("Warning: failed scanning tauri commands: {}", e);
        }
    }
    stage_timings.push(finish_timing(emit_human_stdout, "30_context", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::StaticContextArtifacts,
    )?;

    // External context tools finish before any verdict/report surface. A
    // cancellation here therefore cannot leave a final-shaped pack behind.
    let t = Instant::now();
    let context_command_timings = generate_context_artifacts(
        config,
        &context_scan_root,
        ledger,
        &context_dir,
        emit_human_stdout,
        &context_artifacts,
        governor,
    )?;
    reconcile_context_artifacts(&mut context_artifacts, &context_command_timings, &out_dir);
    stage_timings.push(finish_timing(emit_human_stdout, "context-tools", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::ContextTools,
    )?;

    // 00_summary/ — merge gate + failures summary
    let t = Instant::now();
    // Whether out-of-diff findings may be trusted as pre-existing. Computed once
    // and shared by the merge gate and the dashboard context so both verdict
    // surfaces gate the pre-existing downgrade identically (R2-9).
    // The checks' cargo processes inherit this process's environment.
    let inherited_cargo_home = std::env::var_os("CARGO_HOME");
    let operator_home = crate::checks::cargo_operator_home();
    let clean_comparison = CleanComparison::resolve(
        config,
        resolved_target,
        resolved_bases,
        worktree_clean,
        LockEvidence {
            dirty_before_checks: worktree_dirty_paths.as_ref(),
            snapshot_integrity: snapshot_integrity.as_ref(),
            snapshot_root: snapshot_root.as_deref(),
            cargo_home: inherited_cargo_home.as_deref(),
            operator_home: operator_home.as_deref(),
        },
        worktree_head_sha.as_deref(),
        diffs,
    );

    // Does the pack tell ONE story about the tree it read? PROVENANCE.json
    // states the substrate twice — once for the run, once per check — and until
    // this cross-check the two could disagree inside the same file with nothing
    // noticing. Derived once here from the run's own inputs and published by
    // PROVENANCE.json, CONSISTENCY_CHECK.json and the merge gate, which derives
    // the identical list from the identical inputs through the same function.
    let provenance_consistency = detect_provenance_contradictions(
        RunProvenance {
            target_sha: &resolved_target.commit_id,
            operator_worktree_clean: worktree_clean,
        },
        &all_checks,
    );

    generate_merge_gate(MergeGateInput {
        dir: &summary_dir,
        config,
        ledger,
        scope,
        checks: &all_checks,
        heuristics,
        inline: &inline_summary,
        breaking: &breaking_findings,
        rust_api_delta: rust_breaking_view.as_ref(),
        coverage: &coverage_delta,
        diffs,
        skipped_checks: &skipped_checks,
        resolved_target,
        resolved_bases,
        clean_comparison: clean_comparison.clone(),
        snapshot_integrity: snapshot_integrity.as_ref(),
    })?;
    generate_failures_summary_with_skips(&summary_dir, &all_checks, &skipped_checks)?;
    stage_timings.push(finish_timing(
        emit_human_stdout,
        "MERGE_GATE + FAILURES_SUMMARY",
        t,
    ));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::MergeGate,
    )?;

    let review_range = ReviewRange::assess(
        config,
        ledger.explicit_bases(),
        resolved_target,
        resolved_bases,
        diffs,
    );
    // Root-level content generators
    let t = Instant::now();
    generate_checks_status_json(&out_dir, config, &all_checks, &skipped_checks)?;
    let prev_coverage = load_previous_coverage(&out_dir);
    generate_pr_review(
        &out_dir,
        config,
        diffs,
        &all_checks,
        &skipped_checks,
        &coverage_delta,
        heuristics,
    )?;
    pr_review::append_api_evidence(
        &out_dir,
        &breaking_evidence(
            &breaking_findings,
            rust_breaking_view.as_ref(),
            !diffs.is_empty(),
        ),
    )?;
    stage_timings.push(finish_timing(emit_human_stdout, "PR_REVIEW", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::PrReview,
    )?;

    // Build regression context and compute regression report
    let mut loop_evidence = regression::perf::LoopEvidence::default();
    let regression_report = {
        let all_files: Vec<_> = diffs.iter().flat_map(|d| &d.files).collect();
        let file_stats: Vec<(String, char, usize, usize)> = all_files
            .iter()
            .map(|f| {
                let status_char = match f.status {
                    crate::git::FileStatus::Added => 'A',
                    crate::git::FileStatus::Modified => 'M',
                    crate::git::FileStatus::Deleted => 'D',
                    crate::git::FileStatus::Renamed => 'R',
                    crate::git::FileStatus::Copied => 'C',
                };
                (f.path.clone(), status_char, f.additions, f.deletions)
            })
            .collect();

        let (base_cycles, base_dead_exports, base_unused_symbols) =
            if let Some(reg) = heuristics.and_then(|h| h.regression.as_ref()) {
                (
                    Some(reg.base_circular_imports),
                    Some(reg.base_dead_exports),
                    Some(reg.base_unused_symbols()),
                )
            } else {
                (None, None, None)
            };

        let (cycles, dead_exports, unused_symbols, top_cycles, top_unused) =
            if let Some(h) = heuristics {
                let loctree = h.loctree.as_ref();
                (
                    h.summary.circular_imports,
                    h.summary.dead_exports,
                    h.summary.dead_parrots,
                    loctree
                        .map(|l| {
                            l.cycles
                                .iter()
                                .take(20)
                                .map(|c| c.files.join(" -> "))
                                .collect()
                        })
                        .unwrap_or_default(),
                    loctree
                        .map(|l| {
                            l.twins
                                .dead_parrots
                                .iter()
                                .take(20)
                                .map(|p| format!("{}:{}", p.file, p.symbol))
                                .collect()
                        })
                        .unwrap_or_default(),
                )
            } else {
                (0, 0, 0, vec![], vec![])
            };

        let patch_text = build_regression_patch_text(&patch_texts);

        let reg_ctx = regression::RegressionContext {
            files_changed: all_files.len(),
            insertions: all_files.iter().map(|f| f.additions).sum(),
            deletions: all_files.iter().map(|f| f.deletions).sum(),
            file_stats,
            coverage_ratio: if coverage_delta.total_source > 0 {
                Some(coverage_delta.covered_count as f64 / coverage_delta.total_source as f64)
            } else {
                None
            },
            base_coverage_ratio: prev_coverage.ratio,
            untested_critical_files: coverage_delta
                .uncovered
                .iter()
                .map(|f| f.path.clone())
                .collect(),
            precomputed_rust_inline_test_files: Some(
                coverage_signal
                    .covered_files
                    .iter()
                    .filter(|(_, test, _)| test == signal::INLINE_TEST_MARKER)
                    .map(|(src, _, _)| src.clone())
                    .collect(),
            ),
            precomputed_rust_inline_tests_checked: Some(coverage_signal.inline_tests_checked),
            base_untested_critical_count: prev_coverage.untested_count,
            base_metric_fingerprint: prev_coverage.metric_fingerprint.clone(),
            repo_identity: config.gh_repo.clone(),
            base_repo_identity: prev_coverage.repo_identity.clone(),
            cycles,
            dead_exports,
            unused_symbols,
            deps_availability: regression::deps::current_evidence(
                config.run_heuristics,
                heuristics,
            ),
            deps_base_availability: regression::deps::baseline_evidence(
                heuristics.and_then(|h| h.regression.as_ref()),
            ),
            base_cycles,
            base_dead_exports,
            base_unused_symbols,
            top_cycles,
            top_unused,
            patch_text,
        };

        regression::compute_regression_with_evidence(&reg_ctx, Some(&mut loop_evidence))
    };

    let file_paths: Vec<String> = diffs
        .iter()
        .flat_map(|d| d.files.iter().map(|f| f.path.clone()))
        .collect();
    let ownership_map =
        build_ownership_map_at_revision(&repo, &resolved_target.commit_id, &file_paths);
    let inline_effective_class = gate_class_to_str(effective_inline_gate_class(
        &inline_summary,
        &clean_comparison,
    ));
    let dash_ctx = build_dashboard_context(DashboardContextInput {
        review_range: &review_range,
        config,
        checks: &all_checks,
        heuristics,
        inline: &inline_summary,
        breaking: breaking_findings,
        rust_api_delta: rust_breaking_view,
        coverage: coverage_delta.clone(),
        diff_dir: &diff_dir,
        // Cloned: PROVENANCE.json records the same skips further down, and the
        // two surfaces must describe one list.
        skipped_checks: skipped_checks.clone(),
        out_dir: &out_dir,
        diffs,
        ownership_map,
        clean_comparison,
        snapshot_integrity: snapshot_integrity.as_ref(),
        provenance: &provenance_consistency,
        scope,
    });

    let report_input = report::ReportInput {
        dir: &out_dir,
        config,
        diffs,
        checks: &all_checks,
        resolved_target,
        resolved_bases,
        ctx: &dash_ctx,
        inline_status: &inline_summary.status,
        inline_effective_class,
        run_started_at: &run_started_at,
        heuristics,
        regression: Some((&regression_report, &loop_evidence)),
        coverage_history: Some(&prev_coverage),
        provenance: &provenance_consistency,
        scope,
    };
    // The previous-run notice needs the computed comparison status, so the
    // review-range caveats and that notice are written once the regression
    // report exists. The header replacement does not depend on what the
    // narrative generators appended before it.
    let mut range_notices = review_range.review_caveats();
    range_notices.push(prev_coverage.description(&regression_report.tests));
    let heatmap = signal::compute_risk_heatmap(diffs, &dash_ctx.risk_scores);
    let assessment = report::assess_risk(&report_input, heatmap.risk_level);
    let headline = format!(
        "PR: {}\n\nRisk: {}",
        pr_display(config.pr_number, config.pr_url.as_deref()),
        assessment.summary
    );
    range_notices.push(headline.clone());
    {
        let path = out_dir.join("PR_REVIEW.md");
        let mut narrative = fs::read_to_string(&path)?;
        pr_review::append_loop_hits(&mut narrative, &loop_evidence)?;
        let notice = format!("# PR Review\n\n{}\n", range_notices.join("\n\n"));
        fs::write(path, narrative.replacen("# PR Review\n", &notice, 1))?;
    }

    // Render REVIEW_SUMMARY.md before report.json and CONSISTENCY_CHECK.json so
    // both consistency surfaces can independently audit narrative coverage claims
    // in both PR_REVIEW.md and REVIEW_SUMMARY.md during the live pack run.
    let t = Instant::now();
    review_html::generate_review_summary_with_data(
        &out_dir,
        &context_command_timings,
        &headline,
        pr_review::review_commit_count(diffs),
        &regression_report.diff,
    )?;
    // Root-level report.json (generated first so dashboard can embed it)
    report::generate_for_range(&report_input, &review_range)?;
    generate_consistency_check(&summary_dir, &out_dir, diffs, &provenance_consistency)?;
    stage_timings.push(finish_timing(emit_human_stdout, "report.json", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::ReportJson,
    )?;

    // One browser entry: dashboard by default, static review only when the
    // dashboard is explicitly disabled. Both consume the same review evidence.
    let t = Instant::now();
    generate_ai_index(&out_dir, config, diffs, &all_checks, &coverage_delta)?;
    if !config.create_dashboard {
        generate_standard_review_html(&out_dir)?;
    }
    stage_timings.push(finish_timing(emit_human_stdout, "review handoff", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::ReviewHandoffSurfaces,
    )?;

    // 00_summary/PROVENANCE.json — pack-level substrate record. Written before
    // RUN.json/MANIFEST so the manifest hashes it like any other pack file.
    let t = Instant::now();
    generate_provenance_json(ProvenanceJsonInput {
        review_range: &review_range,
        dir: &summary_dir,
        checks: &all_checks,
        skipped_checks: &skipped_checks,
        diffs,
        resolved_target,
        resolved_bases,
        worktree_clean,
        // The ledger owns the actual execution checkout and target snapshot.
        // A remote name can point at the local HEAD. Likewise, an optional
        // heuristic root says nothing about where the context stage read.
        used_for_analysis: if ledger.execution_roots().is_some() || snapshot_root.is_some() {
            Some(false)
        } else {
            // The context guard above verified the captured HEAD before local reads.
            (worktree_head_sha.as_deref() == Some(resolved_target.commit_id.as_str()))
                .then_some(true)
        },
        worktree_status_digest: worktree_status_digest.as_deref(),
        worktree_head_sha: worktree_head_sha.as_deref(),
        contradictions: &provenance_consistency,
    })?;
    stage_timings.push(finish_timing(emit_human_stdout, "PROVENANCE.json", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::Provenance,
    )?;

    // 00_summary/RUN.json — completed evidence stages; dashboard/publication follow
    let t = Instant::now();
    generate_run_json(RunJsonInput {
        dir: &summary_dir,
        artifacts_root: &out_dir,
        config,
        checks: &all_checks,
        skipped_checks: &skipped_checks,
        heuristics,
        resolved_target,
        resolved_bases,
        review_range: Some(&review_range),
        run_started_at: &run_started_at,
        total_duration_secs: run_start.elapsed().as_secs_f32(),
        stage_timings: &stage_timings,
        context_artifacts: &context_artifacts,
        context_command_timings: &context_command_timings,
        ledger,
        scope,
        regression: Some((&regression_report, &loop_evidence)),
        coverage_history: Some(&prev_coverage),
    })?;
    stage_timings.push(finish_timing(emit_human_stdout, "RUN.json", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::RunJson,
    )?;

    // Render only after the evidence it embeds is finalized, including the
    // provenance and execution record. Manifest/sanity remain downloadable
    // originals because embedding their own HTML hash would be self-referential.
    if config.create_dashboard {
        dashboard::generate(
            &out_dir,
            config,
            diffs,
            &all_checks,
            heuristics,
            &dash_ctx,
            Some(&regression_report),
        )?;
    }
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::Dashboard,
    )?;

    // 00_summary/MANIFEST.json — runs LAST (hashes all files)
    let t = Instant::now();
    generate_manifest(&out_dir)?;
    stage_timings.push(finish_timing(emit_human_stdout, "MANIFEST.json", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::ManifestJson,
    )?;

    // Sanity checks — verify pack integrity after manifest
    let t = Instant::now();
    let sanity = run_sanity_checks(&out_dir)?;
    stage_timings.push(finish_timing(emit_human_stdout, "SANITY checks", t));
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::SanityChecks,
    )?;
    if emit_human_stdout {
        use colored::Colorize;
        if sanity.valid {
            println!(
                "  {} Artifact pack integrity: {}/{} checks passed",
                "✓".green(),
                sanity.checks_passed,
                sanity.checks_run,
            );
        } else {
            println!(
                "  {} Artifact pack integrity: INVALID ({}/{} passed)",
                "✗".red(),
                sanity.checks_passed,
                sanity.checks_run,
            );
            for f in &sanity.failures {
                println!("    - {}", f.yellow());
            }
        }
    }
    ensure_sanity_valid(&sanity)?;

    // Create ZIP LAST, after RUN.json + MANIFEST + SANITY have all been written
    // to disk. The shipped pack is a portable copy of the run, so it must carry
    // the source of truth (RUN.json), the integrity manifest (MANIFEST.json) and
    // the sanity verdict (SANITY.json). Zipping earlier produced a pack a
    // consumer could not validate on its own (P1: shipped pack was incomplete
    // by-design). create_zip self-verifies the archive contains this metadata.
    if config.create_zip {
        let t = Instant::now();
        create_zip(&out_dir, emit_human_stdout)?;
        stage_timings.push(finish_timing(emit_human_stdout, "artifacts.zip", t));
    }

    // The shared snapshot is required through the last context/pack read, but it
    // must be gone before this run becomes discoverable as completed. Cleanup
    // owns a cancellable `git worktree remove` child plus its path-exact
    // in-process rollback; publishing first would let Ctrl-C return 130 after
    // `latest` and the index already exposed a verdict. Drop is only the
    // early-return backstop.
    if let Err(error) = ledger.cleanup_shared_snapshot() {
        if governor.is_cancelled() {
            ensure_generation_active(
                governor,
                &out_dir,
                managed_root,
                ArtifactGenerationSeam::SharedSnapshotCleanup,
            )?;
            unreachable!("a cancelled governor fails the snapshot cleanup seam");
        }
        return Err(error.context("failed to clean the shared review snapshot before publication"));
    }
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::SharedSnapshotCleanup,
    )?;
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::PackPublication,
    )?;
    ledger.verify_caller_sync("before-pack-publication", None)?;

    // Latest + run-index are one publication transaction. Check cancellation
    // before assembling its index row, then hold the shared publication lock
    // across the durable latest journal, alias swap, index append, and prune.
    // This gives concurrent successful runs one total order and gives the next
    // publisher enough durable intent to reconcile a hard crash between the two
    // filesystem advertisements.
    ensure_generation_active(
        governor,
        &out_dir,
        managed_root,
        ArtifactGenerationSeam::RunIndexPublication,
    )?;

    // Register run in index and prune old runs
    {
        use crate::storage;
        let checks_passed = all_checks
            .iter()
            .filter(|c| c.status == crate::checks::CheckStatus::Passed)
            .count();
        let checks_failed = all_checks
            .iter()
            .filter(|c| {
                matches!(
                    c.status,
                    crate::checks::CheckStatus::Failed | crate::checks::CheckStatus::Error
                )
            })
            .count();
        let merge_status = match dash_ctx.merge_recommendation {
            crate::policy::engine::MergeRecommendation::Approve => "ALLOW",
            crate::policy::engine::MergeRecommendation::ReviewRequired => "HOLD",
            crate::policy::engine::MergeRecommendation::Block => "BLOCK",
        };
        let entry = storage::RunEntry {
            id: out_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string(),
            repo: config.repo_name(),
            branch: config.safe_target_name(),
            commit: crate::git::short_sha(&resolved_target.commit_id).to_string(),
            path: out_dir.clone(),
            created_at: run_started_at.clone(),
            quality_pass: dash_ctx.quality_pass,
            merge_status: merge_status.to_string(),
            policy_mode: dash_ctx.policy_mode.to_string(),
            checks_passed,
            checks_failed,
            files_changed: diffs
                .iter()
                .flat_map(|d| d.files.iter().map(|f| &f.path))
                .collect::<std::collections::HashSet<_>>()
                .len(),
            size_bytes: walkdir::WalkDir::new(&out_dir)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file())
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum(),
            has_dashboard: out_dir.join("dashboard.html").exists(),
        };

        let publication = match storage::acquire_publication_lock(|| governor.is_cancelled()) {
            Ok(publication) => publication,
            Err(error) if crate::governor::is_cancellation(&error) => {
                ensure_generation_active(
                    governor,
                    &out_dir,
                    managed_root,
                    ArtifactGenerationSeam::RunIndexPublication,
                )?;
                unreachable!("a cancelled governor fails the publication seam");
            }
            Err(error) => return Err(error),
        };
        // Acquiring the publication lock may wait behind another run.
        ledger.verify_caller_sync("publication-admitted", None)?;
        let latest_transaction = begin_latest_publication(&publication, &out_dir)?;
        if let Err(error) = ensure_generation_active(
            governor,
            &out_dir,
            managed_root,
            ArtifactGenerationSeam::LatestAdvertisement,
        ) {
            return Err(preserve_primary_error_after_latest_rollback(
                error,
                rollback_latest_publication(&latest_transaction),
            ));
        }

        if let Err(error) = ensure_generation_active(
            governor,
            &out_dir,
            managed_root,
            ArtifactGenerationSeam::IndexCommit,
        ) {
            return Err(preserve_primary_error_after_latest_rollback(
                error,
                rollback_latest_publication(&latest_transaction),
            ));
        }

        if let Err(error) = ledger.verify_caller_sync("before-index-commit", None) {
            return Err(preserve_primary_error_after_latest_rollback(
                error,
                rollback_latest_publication(&latest_transaction),
            ));
        }

        if let Err(e) = storage::register_and_prune_locked(
            &publication,
            &out_dir,
            entry,
            emit_human_stdout,
            || governor.is_cancelled(),
        ) {
            if storage::is_unconfirmed_publication_rollback(&e) {
                // The durable index may contain either side of the attempted
                // rollback. Keep the publication journal intact so the next
                // lock owner can reconcile `latest` from the persisted index.
                return Err(e.context(
                    "run publication failed with an unconfirmed index rollback; durable recovery journal retained",
                ));
            }
            let cancellation_before_rollback =
                governor.is_cancelled() || crate::governor::is_cancellation(&e);
            #[cfg(all(test, unix))]
            publication_rollback_test_hook::observe_and_maybe_cancel(governor);
            let rollback = rollback_latest_publication(&latest_transaction);
            return Err(publication_failure_after_rollback(
                e,
                cancellation_before_rollback,
                rollback,
                governor,
                &out_dir,
                managed_root,
            ));
        } else {
            finish_committed_publication(&publication, &latest_transaction, ledger, &out_dir)?;
        }
        #[cfg(test)]
        publication_commit_test_hook::observe_and_maybe_cancel(governor);
    }

    if emit_human_stdout {
        use colored::Colorize;
        println!(
            "  {} Artifacts generated in {:.1}s",
            "✓".green(),
            t_total.elapsed().as_secs_f32()
        );
    }

    Ok(out_dir)
}

/// Locate the Tauri crate in the same tree as the context stage.
///
/// The run profile describes its reviewed tree. Preserve its logical path for
/// a local review, but project an in-repository `.../src-tauri` cargo root onto
/// the run-wide target worktree for an exact review. An external
/// cargo root cannot exist in a snapshot of this repository, so the reviewed
/// tree's canonical `src-tauri` location is the only truthful fallback.
fn tauri_dir_in_context_tree(config: &Config, context_scan_root: &Path) -> PathBuf {
    let local_tauri_dir = config
        .profile
        .cargo_root
        .as_ref()
        .filter(|cargo_root| cargo_root.ends_with("src-tauri"))
        .cloned()
        .unwrap_or_else(|| config.repo_root.join("src-tauri"));
    if context_scan_root == config.repo_root {
        return local_tauri_dir;
    }

    let Some(cargo_root) = config
        .profile
        .cargo_root
        .as_deref()
        .filter(|cargo_root| cargo_root.ends_with("src-tauri"))
    else {
        return context_scan_root.join("src-tauri");
    };
    let relative = if cargo_root.is_relative() {
        cargo_root
    } else if let Ok(relative) = cargo_root.strip_prefix(&config.repo_root) {
        relative
    } else {
        return context_scan_root.join("src-tauri");
    };
    if !relative.components().all(|component| {
        matches!(
            component,
            std::path::Component::CurDir | std::path::Component::Normal(_)
        )
    }) {
        return context_scan_root.join("src-tauri");
    }
    relative
        .components()
        .filter(|component| !matches!(component, std::path::Component::CurDir))
        .fold(context_scan_root.to_path_buf(), |path, component| {
            path.join(component)
        })
}

/// Plant a one-shot reservation in the fresh directory exclusively allocated
/// by the MCP layer. A failed spawn leaves the directory reserved and visible
/// as a failed run; it is never silently recycled as another historical pack.
pub(crate) fn reserve_mcp_output_dir(out_dir: &Path, nonce: &str) -> Result<()> {
    use std::io::Write;

    let reservation = out_dir.join(MCP_OUTPUT_RESERVATION_FILE);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&reservation)
        .with_context(|| {
            format!(
                "failed to reserve MCP output directory {}",
                out_dir.display()
            )
        })?;
    file.write_all(nonce.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn caller_launcher_outputs(config: &Config) -> Result<Vec<PathBuf>> {
    let Some(nonce) = std::env::var_os(MCP_OUTPUT_RESERVATION_ENV) else {
        return Ok(Vec::new());
    };
    let nonce = nonce
        .into_string()
        .map_err(|_| anyhow::anyhow!("invalid MCP reservation encoding"))?;
    let out_dir = config
        .output_dir
        .as_deref()
        .context("MCP reservation requires an explicit output directory")?;
    validate_mcp_reservation(out_dir, &nonce)
}

fn validate_mcp_reservation(out_dir: &Path, nonce: &str) -> Result<Vec<PathBuf>> {
    let reservation = out_dir.join(MCP_OUTPUT_RESERVATION_FILE);
    let metadata = std::fs::symlink_metadata(&reservation)?;
    anyhow::ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink() && metadata.len() <= 8192,
        "invalid MCP reservation sentinel"
    );
    anyhow::ensure!(
        std::fs::read_to_string(&reservation)? == nonce,
        "MCP reservation nonce mismatch"
    );
    for entry in std::fs::read_dir(out_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let allowed = name == std::ffi::OsStr::new(MCP_OUTPUT_RESERVATION_FILE)
            || MCP_CONTROL_FILES
                .iter()
                .any(|value| name == std::ffi::OsStr::new(value));
        let metadata = std::fs::symlink_metadata(entry.path())?;
        anyhow::ensure!(
            allowed && metadata.is_file() && !metadata.file_type().is_symlink(),
            "MCP reservation contains an unowned entry: {:?}",
            name
        );
    }
    Ok(std::iter::once(MCP_OUTPUT_RESERVATION_FILE)
        .chain(MCP_CONTROL_FILES.iter().copied())
        .map(|name| out_dir.join(name))
        .collect())
}

/// Claim one explicit pack path. Existing directories are rejected unless the
/// current process holds the exact, unconsumed MCP reservation and the
/// directory contains only the launcher's known control files. Removing the
/// create-new sentinel is the single-use claim: a second consumer cannot adopt
/// the same directory even if it inherited the nonce.
/// How an explicit `--output-dir` was claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimedOutputDir {
    /// A new directory the operator named: never prview's to manage.
    Created,
    /// The directory MCP allocated under the runs root and reserved for this
    /// process; prview owns it like one it allocated itself.
    McpReservation,
}

fn claim_explicit_output_dir(out_dir: &Path) -> Result<ClaimedOutputDir> {
    let reservation = std::env::var(MCP_OUTPUT_RESERVATION_ENV).ok();
    claim_explicit_output_dir_with_reservation(out_dir, reservation.as_deref())
}

/// Refuse an explicit `--output-dir` that [`claim_explicit_output_dir`] would
/// refuse, without creating or consuming anything.
///
/// Run before any check starts. The claim itself happens only when the run
/// writes its pack — after the checks, which on a large repository is an hour
/// later — so a directory that can never be claimed (most often the one an
/// earlier run already filled, including with incomplete evidence) must fail
/// the run at once, not after all that work. The claim keeps its own check:
/// this is an early answer, not a reservation.
pub(crate) fn validate_explicit_output_dir(out_dir: &Path) -> Result<()> {
    let reservation = std::env::var(MCP_OUTPUT_RESERVATION_ENV).ok();
    validate_explicit_output_dir_with_reservation(out_dir, reservation.as_deref())
}

fn validate_explicit_output_dir_with_reservation(
    out_dir: &Path,
    expected_nonce: Option<&str>,
) -> Result<()> {
    match fs::symlink_metadata(out_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to inspect immutable --output-dir {}",
                out_dir.display()
            )
        }),
        Ok(_) => reserved_output_dir(out_dir, expected_nonce).map(|_| ()),
    }
}

fn claim_explicit_output_dir_with_reservation(
    out_dir: &Path,
    expected_nonce: Option<&str>,
) -> Result<ClaimedOutputDir> {
    match fs::create_dir(out_dir) {
        Ok(()) => return Ok(ClaimedOutputDir::Created),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to create immutable --output-dir {}",
                    out_dir.display()
                )
            });
        }
    }

    let reservation = reserved_output_dir(out_dir, expected_nonce)?;
    fs::remove_file(&reservation).with_context(|| {
        format!(
            "failed to consume MCP output reservation for {}",
            out_dir.display()
        )
    })?;
    Ok(ClaimedOutputDir::McpReservation)
}

/// The one way an existing `--output-dir` is acceptable: an MCP reservation
/// for this process, holding nothing but its control files. Returns the
/// reservation file the claim consumes.
fn reserved_output_dir(out_dir: &Path, expected_nonce: Option<&str>) -> Result<PathBuf> {
    let fail = || {
        anyhow::anyhow!(
            "--output-dir must name a new directory for one immutable pack: {}",
            out_dir.display()
        )
    };
    let expected_nonce = expected_nonce.ok_or_else(fail)?;
    let reservation = out_dir.join(MCP_OUTPUT_RESERVATION_FILE);
    let metadata = fs::symlink_metadata(&reservation).map_err(|_| fail())?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(fail());
    }
    let actual_nonce = fs::read_to_string(&reservation).map_err(|_| fail())?;
    if actual_nonce != expected_nonce {
        return Err(fail());
    }

    for entry in fs::read_dir(out_dir).map_err(|_| fail())? {
        let entry = entry.map_err(|_| fail())?;
        let name = entry.file_name();
        let allowed = name == std::ffi::OsStr::new(MCP_OUTPUT_RESERVATION_FILE)
            || MCP_CONTROL_FILES
                .iter()
                .any(|candidate| name == std::ffi::OsStr::new(candidate));
        if !allowed {
            return Err(fail());
        }
        let metadata = fs::symlink_metadata(entry.path()).map_err(|_| fail())?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(fail());
        }
    }
    Ok(reservation)
}

fn generate_consistency_check(
    summary_dir: &Path,
    out_dir: &Path,
    diffs: &[Diff],
    provenance: &ProvenanceConsistency,
) -> Result<()> {
    let commit_count: usize = diffs.iter().map(|diff| diff.commits.len()).sum();

    // Cross-check the IN-MEMORY truth (diffs, ctx) against the ALREADY-SERIALIZED
    // artifacts on disk. MERGE_GATE.json, INLINE_FINDINGS.sarif and report.json
    // are all written before this stage, so their serialized counters are the
    // independent side — a mismatch means serialization/computation diverged (the
    // b1697d4 class). Comparing a value to itself, as this checker used to, could
    // never detect anything. A pair with a missing disk source stays unchecked.
    let disk = signal::read_disk_artifact_counters(out_dir);
    let counters = signal::ArtifactCounters {
        files_changed_diff: Some(diffs.iter().flat_map(|diff| &diff.files).count()),
        files_changed_report: disk.files_changed_report,
        findings_count_sarif: disk.findings_count_sarif,
        findings_count_gate: disk.findings_count_gate,
        findings_count_report: disk.findings_count_report,
        // No independent serialized source is wired for these yet; leave them
        // unset rather than compare a value to itself (the old tautology).
        breaking_count_signal: None,
        breaking_count_report: None,
        executed_checks_gate: disk.executed_checks_gate,
        executed_checks_report: disk.executed_checks_report,
        skipped_checks_gate: disk.skipped_checks_gate,
        skipped_checks_report: disk.skipped_checks_report,
        commit_count_diff: Some(commit_count),
        commit_count_report: disk.commit_count_report,
        verdict_gate: disk.verdict_gate,
        verdict_report: disk.verdict_report,
        inline_status_gate: disk.inline_status_gate,
        inline_status_report: disk.inline_status_report,
        inline_effective_class_gate: disk.inline_effective_class_gate,
        inline_effective_class_report: disk.inline_effective_class_report,
        quality_pass_gate: disk.quality_pass_gate,
        quality_pass_report: disk.quality_pass_report,
        quality_status_gate: disk.quality_status_gate,
        quality_status_report: disk.quality_status_report,
    };
    let mut report = counters.check_consistency();
    // Semantics, not just counters: a pack whose run-level substrate and
    // per-check substrate disagree cannot be published as consistent, however
    // well its numbers line up.
    report.merge_provenance(provenance);
    // Claims, not just counters: the PR_REVIEW.md checklist is re-derived from
    // the check statuses report.json serialized.
    report.merge_pr_checklist(
        disk.pr_checklist.as_deref(),
        disk.pr_checklist_unreadable,
        disk.check_outcomes_report.as_deref(),
        disk.check_entries_unreadable,
        "report.json",
    );
    // Coverage consistency across coverage-delta.txt, report.json, PR_REVIEW.md,
    // and REVIEW_SUMMARY.md (when present on disk).
    report.merge_coverage_consistency(
        disk.coverage_delta_disk.as_ref(),
        disk.coverage_delta_unreadable,
        disk.coverage_report_disk.as_ref(),
        disk.coverage_report_malformed,
        disk.pr_review_coverage.as_ref(),
        disk.review_summary_coverage.as_ref(),
    );

    fs::write(
        summary_dir.join("CONSISTENCY_CHECK.json"),
        serde_json::to_string_pretty(&report)?,
    )?;

    let mut md = String::new();
    md.push_str("# Consistency Check\n\n");
    md.push_str(&format!(
        "- Checked fields: `{}`\n- Consistent: `{}`\n\n",
        report.checked_fields, report.consistent
    ));
    if report.warnings.is_empty() {
        md.push_str("No cross-artifact mismatches detected.\n");
    } else {
        md.push_str("Detected cross-artifact mismatches:\n");
        for warning in &report.warnings {
            md.push_str(&format!("- `{}`: {}\n", warning.field, warning.message));
        }
    }
    fs::write(summary_dir.join("CONSISTENCY_CHECK.md"), md)?;

    Ok(())
}

fn log_timing(emit: bool, label: &str, start: Instant) {
    if emit {
        use colored::Colorize;
        let elapsed = start.elapsed().as_secs_f32();
        if elapsed > 0.1 {
            println!("  {} {} ({:.1}s)", "·".dimmed(), label.dimmed(), elapsed);
        } else {
            println!("  {} {}", "·".dimmed(), label.dimmed());
        }
    }
}

fn finish_timing(emit: bool, label: &str, start: Instant) -> StageTiming {
    let elapsed = start.elapsed().as_secs_f32();
    log_timing(emit, label, start);
    StageTiming {
        label: label.to_string(),
        duration_secs: elapsed,
    }
}

fn ensure_sanity_valid(sanity: &SanityResult) -> Result<()> {
    if sanity.valid {
        return Ok(());
    }
    anyhow::bail!(
        "artifact pack sanity is invalid ({}/{} checks passed): {}",
        sanity.checks_passed,
        sanity.checks_run,
        sanity.failures.join("; ")
    )
}

fn generate_metadata(
    dir: &Path,
    config: &Config,
    diffs: &[Diff],
    checks: &[CheckResult],
    resolved_target: &ResolvedRef,
) -> Result<()> {
    let mut content = String::new();

    content.push_str(&format!(
        "PR_URL: {}\n\n",
        sanitize_pr_url(config.pr_url.as_deref())
            .map(str::to_owned)
            .unwrap_or_else(|| config.pr_number.map_or_else(
                || "not queried".to_string(),
                |n| format!("unavailable for PR #{n}")
            ))
    ));

    // Identity exists even when generate_diffs omitted every comparison.
    content.push_str(&format!(
        "HEAD: {} ({})\n",
        resolved_target.name, resolved_target.commit_id
    ));
    if let Some(diff) = diffs.first() {
        content.push_str(&format!("BASE: {}\n\n", diff.base));
    }

    content.push_str("CHECKS:\n");
    for check in checks {
        content.push_str(&format!("  - {}: {}\n", check.name, check.status.as_str()));
    }

    fs::write(dir.join("pr-metadata.txt"), content)?;
    Ok(())
}

fn generate_checks_log(dir: &Path, checks: &[CheckResult]) -> Result<()> {
    let mut content = String::new();

    for check in checks {
        content.push_str(&format!("=== {} ===\n", check.name));
        content.push_str(&format!("Status: {}\n", check.status.as_str()));
        content.push_str(&format!("Duration: {:.2}s\n", check.duration.as_secs_f32()));
        content.push_str(&format!("Cached: {}\n", check.cached));

        if let Some(ref prov) = check.provenance {
            content.push_str(&format!("Command: {}\n", prov.command));
            content.push_str(&format!("Exit code: {:?}\n", prov.exit_code));
            content.push_str(&format!("CWD: {}\n", prov.cwd));
            if let Some(ref sha) = prov.target_sha {
                content.push_str(&format!("Target SHA: {}\n", sha));
            }
            if let Some(state) = prov.tree_state {
                content.push_str(&format!("Tree state: {}\n", state.as_str()));
            }
            if !prov.hard_fail_signatures.is_empty() {
                content.push_str(&format!(
                    "Hard fail signatures: {}\n",
                    prov.hard_fail_signatures.join(", ")
                ));
            }
        }

        content.push('\n');
        content.push_str(&check.output);
        content.push_str("\n\n");
    }

    fs::write(dir.join("full-checks.log"), content)?;

    // Extract warnings-only log for build checks (cargo build, tsc, etc.)
    let mut warnings = String::new();
    for check in checks {
        let mut saw_warning_in_check = false;
        let check_warnings: Vec<&str> = check
            .output
            .lines()
            .filter(|line| {
                let t = line.trim();
                let is_warning = t.starts_with("warning")
                    || t.starts_with("Warning")
                    || t.starts_with("WARNING")
                    || t.contains("warning:")
                    || t.contains("Warning:");
                if is_warning {
                    saw_warning_in_check = true;
                }
                // Include location lines only after seeing a warning in THIS check
                is_warning || (t.starts_with("  --> ") && saw_warning_in_check)
            })
            .collect();

        if !check_warnings.is_empty() {
            let _ = writeln!(
                warnings,
                "=== {} ({} warnings) ===",
                check.name,
                check_warnings.len()
            );
            for w in &check_warnings {
                warnings.push_str(w);
                warnings.push('\n');
            }
            warnings.push('\n');
        }
    }
    if !warnings.is_empty() {
        fs::write(dir.join("warnings-only.log"), warnings)?;
    }

    Ok(())
}

/// Per-gate result.json + .log files (Artifact Pack v1)
#[cfg(test)]
fn generate_gate_results(dir: &Path, checks: &[CheckResult]) -> Result<()> {
    generate_gate_results_with_partial(dir, checks, &|_| None)
}

/// [`generate_gate_results`], appending to a timed-out check's log what its
/// command printed before the stop (`partial`, already rendered and labelled).
/// The output, status and reason are untouched: the partial text only follows
/// the timeout statement in the log, where nothing parses it.
fn generate_gate_results_with_partial(
    dir: &Path,
    checks: &[CheckResult],
    partial: &dyn Fn(&str) -> Option<String>,
) -> Result<()> {
    use serde_json::json;

    for check in checks {
        let gate_id = check_id_from_name(&check.name);

        // Skip synthetic heuristics check — handled by generate_heuristics_gate_result()
        // which writes a richer schema with dead_exports/circular_imports fields.
        if gate_id == "heuristics_loctree" {
            continue;
        }

        let class = gate_class_for_check(check.status);

        let mut result = json!({
            "gate": gate_id,
            "name": check.name,
            "status": check.status.as_str(),
            "class": gate_class_to_str(class),
            "duration_secs": check.duration.as_secs_f32(),
            "cached": check.cached,
        });

        if let Some(ref prov) = check.provenance {
            result["command"] = json!(prov.command);
            result["exit_code"] = json!(prov.exit_code);
            result["cwd"] = json!(prov.cwd);
            result["started_at"] = json!(prov.started_at);
            result["finished_at"] = json!(prov.finished_at);
            result["hard_fail_signatures"] = json!(prov.hard_fail_signatures);
            if let Some(ref sha) = prov.target_sha {
                result["target_sha"] = json!(sha);
            }
            if let Some(state) = prov.tree_state {
                result["tree_state"] = json!(state.as_str());
            }
            if let Some(ref ver) = prov.tool_version {
                result["tool_version"] = json!(ver);
            }
            if let Some(ref key) = prov.cache_key {
                result["cache_key"] = json!(key);
            }
        }
        // Additive: present only on a check whose command was stopped at its
        // time limit. `exit_code` stays null — there was no exit — and this
        // field says why.
        if let Some(secs) = crate::checks::timed_out_limit_secs(check) {
            result["timed_out_after_secs"] = json!(secs);
        }

        if gate_id == "cargo_test"
            && matches!(check.status, CheckStatus::Failed | CheckStatus::Error)
        {
            // Counted per test binary: the same name failing in two binaries
            // is two failures, and a binary's own `N failed` summary counts a
            // failure whose name the log does not carry.
            let failures = parsers::cargo_test::parse_cargo_test_failures(&check.output);
            if failures.count > 0 {
                let names: Vec<&str> = failures
                    .tests
                    .iter()
                    .map(|test| test.name.as_str())
                    .collect();
                result["failed_tests"] = json!(names);
                result["failed_test_count"] = json!(failures.count);
            }
        }

        fs::write(
            dir.join(format!("{}.result.json", gate_id)),
            serde_json::to_string_pretty(&result)?,
        )?;

        let mut log = check.output.clone();
        if (crate::checks::timed_out_limit_secs(check).is_some()
            || crate::checks::output_not_drained(check))
            && let Some(partial) = partial(&check.name)
        {
            log.push_str("\n\n");
            log.push_str(&partial);
        }
        fs::write(dir.join(format!("{}.log", gate_id)), log)?;
    }

    Ok(())
}

/// Per-gate result for heuristics (not a regular Check, so handled separately)
fn generate_heuristics_gate_result(
    dir: &Path,
    heuristics: Option<&HeuristicsResult>,
) -> Result<()> {
    use serde_json::json;

    let (status, class, dead, cycles, unused_symbols) = if let Some(h) = heuristics {
        let dead = h.summary.dead_exports;
        let cycles = h.summary.circular_imports;
        let unused_symbols = h.summary.dead_parrots;
        let check_status =
            heuristics_gate_status(h.summary.total_files, dead, cycles, h.regression.as_ref());
        let class = gate_class_to_str(gate_class_for_check(check_status));
        (check_status.as_str(), class, dead, cycles, unused_symbols)
    } else {
        ("skipped", "SKIP", 0, 0, 0)
    };

    let mut result = json!({
        "gate": "heuristics_loctree",
        "name": "Loctree Heuristics",
        "status": status,
        "class": class,
        "duration_secs": 0.0,
        "dead_exports": dead,
        "circular_imports": cycles,
        "unused_symbols": unused_symbols,
        "cached": false,
        "evidence_scope": loctree_evidence(heuristics),
        "diagnostic_note": loctree_comparison_note(heuristics),
    });

    if let Some(h) = heuristics {
        if let Some(ref root) = h.analysis_root {
            result["scanned_dir"] = json!(root);
        }
        if let Some(ref reg) = h.regression {
            result["regression"] = json!(reg);
        }
    }

    fs::write(
        dir.join("heuristics_loctree.result.json"),
        serde_json::to_string_pretty(&result)?,
    )?;

    // Log — write summary text
    let log = if let Some(h) = heuristics {
        let twins_count = h.loctree.as_ref().map_or(0, |l| l.twins.exact_twins.len());
        let mut text = format!(
            "Loctree Heuristics\nDead exports: {}\nUnused symbols: {}\nCircular imports: {}\nExact twins: {}\n",
            h.summary.dead_exports, h.summary.dead_parrots, h.summary.circular_imports, twins_count
        );
        if let Some(ref root) = h.analysis_root {
            text.push_str(&format!("Analysis root: {}\n", root));
        }
        if let Some(ref reg) = h.regression {
            text.push_str(&format!(
                "\nRegression (base {} → target {}):\n  Dead exports delta: {:+}\n  Cycles delta: {:+}\n  Unused symbols delta: {:+}\n  Regression: {} | Improvement: {}\n  Finding identities compared: no (net count comparison only)\n",
                &reg.base_sha[..7.min(reg.base_sha.len())],
                &reg.target_sha[..7.min(reg.target_sha.len())],
                reg.dead_exports_delta,
                reg.cycles_delta,
                reg.unused_symbols_delta(),
                if reg.regression_detected { "YES" } else { "no" },
                if reg.improvement_detected { "YES" } else { "no" },
            ));
            if !has_measured_baseline(reg) {
                text.push_str("  Baseline comparison: unavailable (baseline scan unmeasured)\n");
            }
        } else {
            text.push_str("Finding identities compared: no (baseline comparison unavailable)\n");
        }
        text
    } else {
        "Heuristics not run.\n".to_string()
    };

    fs::write(dir.join("heuristics_loctree.log"), log)?;
    Ok(())
}

struct ProvenanceJsonInput<'a> {
    review_range: &'a ReviewRange,
    dir: &'a Path,
    checks: &'a [CheckResult],
    /// Checks that were configured but never executed. They are gates too: a
    /// consumer must be able to tell "deliberately not run, for this reason"
    /// from "not part of this run at all", and an absent row says the latter.
    skipped_checks: &'a [crate::checks::SkippedCheck],
    /// The diffs the pack was built from — the authority on which commit the
    /// patch was actually computed against.
    diffs: &'a [Diff],
    resolved_target: &'a ResolvedRef,
    resolved_bases: &'a [ResolvedRef],
    worktree_clean: Option<bool>,
    used_for_analysis: Option<bool>,
    worktree_status_digest: Option<&'a str>,
    worktree_head_sha: Option<&'a str>,
    /// Disagreements between the run's substrate and the per-check rows below,
    /// resolved once for the whole pack (see [`detect_provenance_contradictions`]).
    contradictions: &'a ProvenanceConsistency,
}

/// Every requested baseline, including comparisons omitted by generate_diffs.
/// An omitted comparison has effective-base == target, even when the requested
/// tip is a descendant of target. Preserve that fact in mixed-base runs too.
fn provenance_bases<'a>(
    diffs: &'a [Diff],
    resolved_bases: &'a [ResolvedRef],
    target: &'a ResolvedRef,
) -> Vec<(&'a str, &'a str)> {
    let mut rows: Vec<_> = resolved_bases
        .iter()
        .map(|base| {
            let sha = diffs
                .iter()
                .find(|d| d.base == base.name)
                .map(|d| d.base_commit_id.as_str())
                .unwrap_or(&target.commit_id);
            (base.name.as_str(), sha)
        })
        .collect();
    // Preserve directly supplied diff evidence even when the caller's resolved
    // metadata is partial (e.g. artifact API fixtures).
    rows.extend(
        diffs
            .iter()
            .filter(|diff| !resolved_bases.iter().any(|base| base.name == diff.base))
            .map(|d| (d.base.as_str(), d.base_commit_id.as_str())),
    );
    rows
}

/// PROVENANCE.json — pack-level record of WHAT was analysed.
///
/// Per-check provenance already lives in `20_quality/<gate>.result.json` and
/// `RUN.json`, but a reviewer holding only the pack still had to reconstruct the
/// run's substrate from those rows. This file states it once: the commits
/// involved, the state of the local working tree at the moment the run started,
/// and one row per check naming the tree that check actually read.
///
/// Schema 2.0 names operator state explicitly and uses the pre-check capture.
fn generate_provenance_json(input: ProvenanceJsonInput<'_>) -> Result<()> {
    use serde_json::json;
    let ProvenanceJsonInput {
        review_range,
        dir,
        checks,
        skipped_checks,
        diffs,
        resolved_target,
        resolved_bases,
        worktree_clean,
        worktree_status_digest,
        used_for_analysis,
        worktree_head_sha,
        contradictions,
    } = input;

    let (check_counts, _) = summarize_checks(checks, skipped_checks);
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut check_rows: Vec<serde_json::Value> =
        Vec::with_capacity(checks.len() + skipped_checks.len());
    for c in checks {
        let id = check_id_from_name(&c.name);
        let skipped_reason = if c.status == crate::checks::CheckStatus::Skipped {
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            serde_json::Value::String(skip_reason_from_check(c))
        } else {
            seen_ids.insert(id.clone());
            serde_json::Value::Null
        };
        let prov = c.provenance.as_ref();
        check_rows.push(json!({
            "id": id,
            "cwd": prov.map(|p| p.cwd.as_str()),
            "target_sha": prov.and_then(|p| p.target_sha.as_deref()),
            "tree_state": prov.and_then(|p| p.tree_state).map(|s| s.as_str()),
            "started_at": prov.map(|p| p.started_at.as_str()),
            // A replayed cache hit carries the ORIGINAL execution's
            // provenance; this flag is what separates it from a fresh run.
            "cached": c.cached,
            // Present on every row so the two kinds are told apart by VALUE
            // rather than by a missing key: null means the check ran, while any
            // runtime-skipped check carries a guaranteed non-empty reason.
            "skipped": skipped_reason,
        }));
    }
    // A check ruled out before it ran read no tree, so every substrate field is
    // null — but it was configured, and silence about it is indistinguishable
    // from never having been scheduled. The reason is what makes the row worth
    // reading.
    for s in skipped_checks {
        let id = check_id_from_name(&s.name);
        if !seen_ids.insert(id.clone()) {
            continue;
        }
        check_rows.push(json!({
            "id": id,
            "cwd": serde_json::Value::Null,
            "target_sha": serde_json::Value::Null,
            "tree_state": serde_json::Value::Null,
            "started_at": serde_json::Value::Null,
            "cached": false,
            "skipped": normalize_skip_reason(&s.reason),
        }));
    }

    let bases = provenance_bases(diffs, resolved_bases, resolved_target);
    let base_rows: Vec<serde_json::Value> = bases
        .iter()
        .map(|(name, sha)| {
            let requested = resolved_bases
                .iter()
                .find(|base| base.name == *name)
                .map(|base| base.commit_id.as_str());
            json!({
                "name": name,
                "sha": sha,
                "effective_base_sha": sha,
                "requested_base_sha": requested,
            })
        })
        .collect();

    let provenance = json!({
        "schema_version": "2.0",
        "review_range": review_range,
        "generated_at": chrono::Local::now().to_rfc3339(),
        // Commit whose tree the pack judges.
        "target_sha": resolved_target.commit_id,
        // The commit the FIRST patch was really computed against — the merge
        // base when the branches diverged, not the base tip the operator named.
        // Kept for consumers that predate `bases[]`; it is that array's first
        // `sha` by construction, so the two cannot disagree.
        "base_sha": bases.first().map(|(_, sha)| *sha),
        // Explicit distinction between the requested base tip and the effective
        // diff baseline (`merge-base`), matching `review_range` and `RUN.json`.
        "requested_base_sha": resolved_bases.first().map(|base| base.commit_id.as_str()),
        "effective_base_sha": bases.first().map(|(_, sha)| *sha),
        // Every baseline, named: a multi-base run produces one patch per base,
        // and a reviewer holding the pack must be able to place each of them.
        "bases": base_rows,
        // Operator checkout captured before checks; not the review identity.
        "worktree_head_sha": worktree_head_sha,
        "operator_worktree": {
            // Frozen before checks ran and before any artifact was written
            // (R4-19), so tool output cannot flip a clean scan to "dirty".
            "clean": worktree_clean,
            "status_digest": worktree_status_digest,
            "used_for_analysis": used_for_analysis,
        },
        "checks": check_rows,
        "checks_summary": check_counts,
        // The file's own cross-check: every row above is held against the run
        // state above it, and a disagreement is named here rather than left for
        // a reader to spot. Empty means checked and agreed — `comparisons`
        // says how much was actually comparable, so "nothing to compare" stays
        // distinguishable from "compared and clean".
        "consistency": {
            "comparisons": contradictions.comparisons,
            "contradictions": contradictions.contradictions,
        },
    });

    fs::write(
        dir.join("PROVENANCE.json"),
        serde_json::to_string_pretty(&provenance)?,
    )?;
    Ok(())
}

/// Version of the `ledger` object in `RUN.json`, independent of the pack's
/// `schema_version`.
///
/// The ledger is an ADDITIVE view over work the pack already reports elsewhere
/// (`checks[].cached`, `context_artifacts[]`, `context_commands[]`), which stay
/// exactly as they were — a consumer that never looks at `ledger` cannot tell
/// this cut happened, which is precisely why `schema_version` does not move (the
/// precedent `CheckProvenance` set in `checks/mod.rs`). Its own counter is what
/// lets the view's shape evolve, and be recognised, without renegotiating the
/// pack contract.
const LEDGER_SCHEMA: u32 = 2;

/// The run's task ledger, as it appears in `RUN.json`.
///
/// One object per entry, stating WHAT tool the run considered, WHICH surface
/// asked (`check` / `context_artifact`), how it resolved, and on which tree.
/// `substrate` is serialized with the same `tree_state` strings as
/// `checks[].tree_state` — one vocabulary for "which tree", not two.
///
/// Each lifecycle carries only the evidence it actually has: a `run` its
/// duration, a `cached` the age of the entry it replayed and the substrate of
/// the ORIGINAL execution, a `reused` the substrate of the same-run gate, a
/// `skipped` / `not_applicable` its reason. Queue wait is emitted only when
/// both timestamps exist. Nothing is filled in with a plausible-looking value
/// where the run holds none.
fn ledger_view(ledger: &TaskLedger) -> serde_json::Value {
    use crate::ledger::TaskState;
    use serde_json::json;

    let substrate = |substrate: &crate::ledger::SubstrateKey| {
        json!({
            "target_sha": substrate.target_sha,
            "tree_state": substrate.tree_state.map(|state| state.as_str()),
        })
    };

    let entries: Vec<serde_json::Value> = ledger
        .entries()
        .iter()
        .map(|entry| {
            let mut row = json!({
                "tool": entry.key.tool,
                "kind": entry.kind.as_str(),
                "lifecycle": entry.state.lifecycle(),
                "substrate": substrate(&entry.key.substrate),
            });
            if let (Some(queued_at), Some(started_at)) = (entry.queued_at, entry.started_at) {
                row["queue_wait_secs"] = json!(
                    started_at
                        .saturating_duration_since(queued_at)
                        .as_secs_f32()
                );
            }
            match &entry.state {
                TaskState::Run { duration } => {
                    row["duration_secs"] = json!(duration.as_secs_f32());
                }
                TaskState::Cached {
                    cache_age_secs,
                    origin,
                } => {
                    row["cache_age_secs"] = json!(cache_age_secs);
                    row["origin"] = substrate(origin);
                }
                TaskState::Reused { origin } => {
                    row["origin"] = substrate(origin);
                }
                TaskState::Skipped { reason } | TaskState::NotApplicable { reason } => {
                    row["reason"] = json!(reason);
                }
            }
            row
        })
        .collect();

    json!({
        "schema": LEDGER_SCHEMA,
        "entries": entries,
    })
}

/// RUN.json — single source of truth (Artifact Pack v1)
fn generate_run_json(input: RunJsonInput<'_>) -> Result<()> {
    use serde_json::json;
    let RunJsonInput {
        dir,
        artifacts_root,
        config,
        checks,
        skipped_checks,
        heuristics,
        resolved_target,
        resolved_bases,
        review_range,
        run_started_at,
        total_duration_secs,
        stage_timings,
        context_artifacts,
        context_command_timings,
        ledger,
        scope,
        regression,
        coverage_history,
    } = input;

    let engine = crate::policy::engine::PolicyEngine::new(config);
    let (check_counts, normalized_skipped) = summarize_checks(checks, skipped_checks);
    let mut seen_run_ids = std::collections::BTreeSet::new();
    let check_results: Vec<serde_json::Value> = checks
        .iter()
        .filter_map(|c| {
            let id = check_id_from_name(&c.name);
            if c.status == crate::checks::CheckStatus::Skipped {
                if !seen_run_ids.insert(id) {
                    return None;
                }
            } else {
                seen_run_ids.insert(id);
            }
            let evaluation = engine.evaluate_run(c);
            let mut entry = json!({
                "gate": evaluation.check_id,
                "name": c.name,
                "status": evaluation.raw_status,
                "execution_state": evaluation.execution_state,
                "class": gate_class_to_str(evaluation.gate_class),
                "duration_secs": c.duration.as_secs_f32(),
                "cached": c.cached,
            });
            if c.status == crate::checks::CheckStatus::Skipped {
                entry["reason"] = json!(skip_reason_from_check(c));
            }
            if let Some(ref prov) = c.provenance {
                entry["exit_code"] = json!(prov.exit_code);
                entry["hard_fail_signatures"] = json!(prov.hard_fail_signatures);
                // Which tree this gate actually read: without it the run record
                // cannot prove the gate saw the reviewed commit rather than an
                // uncommitted local tree.
                if let Some(ref sha) = prov.target_sha {
                    entry["target_sha"] = json!(sha);
                }
                if let Some(state) = prov.tree_state {
                    entry["tree_state"] = json!(state.as_str());
                }
            }
            // Additive: how much of this check's suite the run decided it had
            // to execute, and why. Present only on the checks that own an
            // ecosystem's test scope.
            if let Some(report) = scope.and_then(|scope| scope.report_for_check(c)) {
                entry["scope"] = json!(report);
            }
            Some(entry)
        })
        .collect();

    let has_failures = checks.iter().any(|c| c.is_failure());

    let generated_at = chrono::Local::now().to_rfc3339();

    let effective_base_for = |name: &str, fallback_sha: &str| -> String {
        review_range
            .and_then(|range| range.comparisons.iter().find(|c| c.base == name))
            .map(|c| c.effective_base_sha.clone())
            .unwrap_or_else(|| fallback_sha.to_string())
    };
    let primary_requested_base_sha = resolved_bases.first().map(|b| b.commit_id.as_str());
    let primary_effective_base_sha = resolved_bases
        .first()
        .map(|b| effective_base_for(&b.name, &b.commit_id));

    let mut runner = serde_json::to_value(generator_identity::current())?;
    runner["tool"] = json!(env!("CARGO_PKG_NAME"));
    runner["version"] = json!(env!("CARGO_PKG_VERSION"));
    runner["os"] = json!(std::env::consts::OS);
    runner["arch"] = json!(std::env::consts::ARCH);

    let run = json!({
        "project_execution": {"allowed": config.allow_project_execution, "authority": "invocation", "host_write_confinement": false},
        "schema_version": "1.0",
        "review_range": review_range,
        "run_started_at": run_started_at,
        "run_finished_at": &generated_at,
        "total_duration_secs": total_duration_secs,
        "freshness": {
            "fresh": true,
            "target_sha": resolved_target.commit_id,
            "base_sha": resolved_bases.first().map(|b| b.commit_id.as_str()).unwrap_or(""),
            "requested_base_sha": primary_requested_base_sha,
            "effective_base_sha": primary_effective_base_sha,
            "merge_base_sha": primary_effective_base_sha,
            "generated_at": &generated_at,
        },
        "repo": {
            "root": config.repo_root.display().to_string(),
            "pr_url": sanitize_pr_url(config.pr_url.as_deref()).unwrap_or(""),
            "pr_number": config.pr_number,
            "gh_repo": config.gh_repo.as_deref().unwrap_or(""),
        },
        "artifacts_root": artifacts_root.display().to_string(),
        "refs": {
            "target": resolved_target.name,
            "target_sha": resolved_target.commit_id,
            "bases": resolved_bases.iter().map(|b| {
                let effective = effective_base_for(&b.name, &b.commit_id);
                json!({
                    "name": b.name,
                    "sha": b.commit_id,
                    "requested_base_sha": b.commit_id,
                    "effective_base_sha": effective,
                    "merge_base_sha": effective,
                })
            }).collect::<Vec<_>>(),
        },
        "profile": config.profile.kind.as_str(),
        "flags": {
            "mode": config.execution_mode.as_str(),
            "quick": matches!(config.execution_mode, crate::cli::ExecutionMode::Quick),
            "deep": matches!(config.execution_mode, crate::cli::ExecutionMode::Deep),
            "ci": matches!(config.execution_mode, crate::cli::ExecutionMode::Ci),
            "ai_only": matches!(config.execution_mode, crate::cli::ExecutionMode::AiOnly),
            "update": matches!(config.execution_mode, crate::cli::ExecutionMode::Update),
            "remote_only": config.remote_only,
            "remote_mode": config.remote_mode,
            "fast_remote_only_standard": config.is_fast_remote_only_standard(),
            "run_lint": config.run_lint,
            "run_tests": config.run_tests,
            "run_heuristics": config.run_heuristics,
            "dashboard": config.create_dashboard,
            "cached": config.use_cache,
        },
        "resources": {
            "requested_budget": config.resource_plan.requested.as_str(),
            "effective_budget": config.resource_plan.effective.as_str(),
            "logical_cores": config.resource_plan.logical_cores,
            "parent_permits": config.resource_plan.total_budget,
            "heavy_cost": config.resource_plan.heavy_cost,
            "child_worker_limit": config.resource_plan.worker_limit,
            "load_per_core": config.resource_plan.load_per_core,
            "backpressured": config.resource_plan.backpressured,
            "schedule": "cheap orientation/checks -> capped pools -> serialized uncapped tools -> artifacts",
        },
        "runner": runner,
        "checks": check_results,
        "checks_skipped": normalized_skipped,
        "checks_summary": check_counts,
        "analysis": {
            "mode": if !config.run_heuristics {
                "disabled"
            } else if heuristics.and_then(|h| h.analysis_root.as_ref()).is_some() {
                "snapshot"
            } else {
                "local"
            },
            "root": heuristics.and_then(|h| h.analysis_root.as_deref()),
        },
        "heuristics": heuristics.map(|h| {
            let mut obj = json!({
                "dead_exports": h.summary.dead_exports,
                "unused_symbols": h.summary.dead_parrots,
                "circular_imports": h.summary.circular_imports,
                "analysis_root": h.analysis_root,
            });
            if let Some(ref reg) = h.regression {
                obj["regression"] = json!(reg);
            }
            obj
        }),
        "outcome": {
            "has_failures": has_failures,
            "checks_run": check_counts.executed,
            "checks_executed": check_counts.executed,
            "checks_passed": check_counts.passed,
            "checks_failed": check_counts.failed,
            "checks_warned": check_counts.warned,
            "checks_skipped": check_counts.skipped,
            "checks_total": check_counts.total,
        },
        "regression": regression.map(|(r, loops)| regression_artifact(r, coverage_history, loops)),
        "security_scope": crate::checks::security_scope::recorded(config, checks, skipped_checks),
        "loctree_evidence": loctree_evidence(heuristics),
        "timings": stage_timings.iter().map(|stage| json!({
            "label": stage.label,
            "duration_secs": stage.duration_secs,
        })).collect::<Vec<_>>(),
        "context_artifacts": context_artifacts.iter().map(|artifact| json!({
            "key": artifact.key,
            "path": artifact.path,
            "generated": artifact.generated,
            "recommended": artifact.recommended,
            "reason": artifact.reason,
        })).collect::<Vec<_>>(),
        "context_commands": context_command_timings.iter().map(|command| json!({
            "label": command.label,
            "artifact": command.artifact,
            "status": command.status,
            "duration_secs": command.duration_secs,
            "reason": command.reason,
        })).collect::<Vec<_>>(),
        "ledger": ledger_view(ledger),
    });

    fs::write(dir.join("RUN.json"), serde_json::to_string_pretty(&run)?)?;
    Ok(())
}

/// system_meta.txt (Artifact Pack v1)
fn generate_system_meta(dir: &Path, allow_project_execution: bool) -> Result<()> {
    let mut content = String::new();

    content.push_str(&format!(
        "os: {} {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));

    let mut hostname = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("HOST"))
        .ok();
    if hostname.is_none() && allow_project_execution {
        hostname = governed_optional_output(Command::new("hostname"), "system metadata hostname")?
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    if let Some(hostname) = hostname {
        content.push_str(&format!("hostname: {}\n", hostname));
    }

    content.push_str(&format!("prview_version: {}\n", env!("CARGO_PKG_VERSION")));
    let generator = generator_identity::current();
    content.push_str(&format!("generator_git_sha: {}\n", generator.git_sha));
    if let Some(reason) = generator.git_sha_unavailable_reason {
        content.push_str(&format!("generator_git_sha_unavailable_reason: {reason}\n"));
    }
    content.push_str(&format!(
        "generator_binary_build_id: {}\ngenerator_binary_build_id_status: {}\ngenerator_binary_build_id_reason: {}\ngenerator_release_tag: {}\n",
        generator.binary_build_id.as_deref().unwrap_or("unavailable"),
        generator.binary_build_id_status,
        generator.binary_build_id_reason.as_deref().unwrap_or("none"),
        generator.release_tag.unwrap_or("unknown"),
    ));

    if !allow_project_execution {
        content.push_str(&format!(
            "tool_versions: {}\n",
            crate::checks::PROJECT_EXECUTION_NOT_AUTHORIZED
        ));
        fs::write(dir.join("system_meta.txt"), content)?;
        return Ok(());
    }
    let mut command = Command::new("rustc");
    command.arg("--version");
    if let Some(output) = governed_optional_output(command, "system metadata rustc version")? {
        content.push_str(&format!(
            "rustc: {}\n",
            String::from_utf8_lossy(&output.stdout).trim()
        ));
    }

    let mut command = Command::new("cargo");
    command.arg("--version");
    if let Some(output) = governed_optional_output(command, "system metadata cargo version")? {
        content.push_str(&format!(
            "cargo: {}\n",
            String::from_utf8_lossy(&output.stdout).trim()
        ));
    }

    let mut command = Command::new("node");
    command.arg("--version");
    if let Some(output) = governed_optional_output(command, "system metadata node version")? {
        content.push_str(&format!(
            "node: {}\n",
            String::from_utf8_lossy(&output.stdout).trim()
        ));
    }

    let mut command = Command::new("pnpm");
    command.arg("--version");
    if let Some(output) = governed_optional_output(command, "system metadata pnpm version")? {
        content.push_str(&format!(
            "pnpm: {}\n",
            String::from_utf8_lossy(&output.stdout).trim()
        ));
    }

    content.push_str(&format!(
        "generated_at: {}\n",
        chrono::Local::now().to_rfc3339()
    ));

    fs::write(dir.join("system_meta.txt"), content)?;
    Ok(())
}

/// git_meta.txt (Artifact Pack v1)
fn generate_git_meta(
    dir: &Path,
    config: &Config,
    resolved_target: &ResolvedRef,
    resolved_bases: &[ResolvedRef],
) -> Result<()> {
    let mut content = String::new();

    // Remote URL
    let mut command = git_cmd();
    command
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(&config.repo_root);
    if let Some(output) = governed_optional_output(command, "git metadata remote origin")? {
        content.push_str(&format!(
            "remote_url: {}\n",
            String::from_utf8_lossy(&output.stdout).trim()
        ));
    }

    content.push_str(&format!("target_ref: {}\n", resolved_target.name));
    content.push_str(&format!("target_sha: {}\n", resolved_target.commit_id));

    for base in resolved_bases {
        content.push_str(&format!("base_ref: {}\n", base.name));
        content.push_str(&format!("base_sha: {}\n", base.commit_id));
    }

    content.push_str(&format!("head_commit: {}\n", resolved_target.commit_id));

    if let Some(pr_url) = sanitize_pr_url(config.pr_url.as_deref()) {
        content.push_str(&format!("pr_url: {}\n", pr_url));
    }
    if let Some(ref gh_repo) = config.gh_repo {
        content.push_str(&format!("gh_repo: {}\n", gh_repo));
    }
    if let Some(pr_num) = config.pr_number {
        content.push_str(&format!("pr_number: {}\n", pr_num));
    }

    content.push_str(&format!(
        "generated_at: {}\n",
        chrono::Local::now().to_rfc3339()
    ));

    fs::write(dir.join("git_meta.txt"), content)?;
    Ok(())
}

fn governed_optional_output(command: Command, label: &str) -> Result<Option<std::process::Output>> {
    match crate::proc::output_governed_with_timeout(
        command,
        label,
        std::time::Duration::from_secs(10),
    ) {
        Ok(output) => Ok(Some(output)),
        Err(error) if crate::governor::is_cancellation(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

fn collect_quick_wins(config: &Config, checks: &[CheckResult]) -> Vec<String> {
    use std::collections::HashSet;

    let mut wins = Vec::new();

    if config.profile.has_cargo {
        let has_cargo_test = checks
            .iter()
            .any(|check| check.name.eq_ignore_ascii_case("cargo test"));
        let has_clippy = checks
            .iter()
            .any(|check| check.name.eq_ignore_ascii_case("clippy"));

        if !has_cargo_test {
            if config.run_tests {
                wins.push(
                    "Run `cargo test` for runtime validation; compile-only Rust signal is still incomplete."
                        .to_string(),
                );
            } else {
                wins.push(
                    "Enable `cargo test` for this run; Rust review quality is much stronger with test signal."
                        .to_string(),
                );
            }
        }

        if !has_clippy {
            if config.run_lint {
                wins.push(
                    "Run `cargo clippy -- -D warnings` to catch idiomatic Rust issues before review."
                        .to_string(),
                );
            } else {
                wins.push(
                    "Enable `cargo clippy` for this run; it catches common Rust correctness and cleanup issues."
                        .to_string(),
                );
            }
        }
    }

    if let Some(cargo_audit) = checks
        .iter()
        .find(|check| check.name.eq_ignore_ascii_case("cargo audit"))
    {
        let mut seen_packages = HashSet::new();
        for finding in parse_cargo_audit_findings(&cargo_audit.output) {
            if !seen_packages.insert(finding.package_name.clone()) {
                continue;
            }
            if let Some(patched) = &finding.patched_versions {
                wins.push(format!(
                    "Bump `{}` to `{}` to address `{}`.",
                    finding.package_name, patched, finding.advisory_id
                ));
            } else {
                wins.push(format!(
                    "Review `{}` (`{}`) and move to a patched release.",
                    finding.package_name, finding.advisory_id
                ));
            }
            if seen_packages.len() >= 3 {
                break;
            }
        }
    }

    wins
}

/// FAILURES_SUMMARY.md (Artifact Pack v1)
#[cfg(test)]
fn generate_failures_summary(dir: &Path, checks: &[CheckResult]) -> Result<()> {
    generate_failures_summary_with_skips(dir, checks, &[])
}

fn generate_failures_summary_with_skips(
    dir: &Path,
    checks: &[CheckResult],
    skipped_checks: &[crate::checks::SkippedCheck],
) -> Result<()> {
    let failures: Vec<&CheckResult> = checks.iter().filter(|c| c.is_failure()).collect();
    let (counts, normalized_skipped) = summarize_checks(checks, skipped_checks);

    let mut md = String::new();
    let cargo_tree = dir.parent().and_then(load_cargo_tree_index);
    md.push_str("# Failures Summary\n\n");

    if failures.is_empty() {
        if counts.executed == 0 && counts.skipped > 0 {
            md.push_str("No blocking check failures (no checks were executed).\n\n");
            md.push_str(&format!(
                "0 check(s) executed; {} check(s) skipped/not run ({} total).\n",
                counts.skipped, counts.total
            ));
        } else if counts.skipped > 0 {
            md.push_str("No blocking check failures.\n\n");
            md.push_str(&format!(
                "{} check(s) executed; {} check(s) skipped/not run ({} total).\n",
                counts.executed, counts.skipped, counts.total
            ));
        } else if counts.executed > 0 {
            md.push_str("No blocking check failures.\n\n");
            md.push_str(&format!("{} check(s) recorded.\n", counts.executed));
        } else {
            md.push_str("No blocking check failures.\n\n");
            md.push_str("0 check(s) executed; 0 check(s) skipped/not run (0 total).\n");
        }
        if !normalized_skipped.is_empty() {
            md.push_str("\n## Skipped / Not Run Checks\n\n");
            for item in &normalized_skipped {
                md.push_str(&format!("- **{}**: {}\n", item.name, item.reason));
            }
        }
        fs::write(dir.join("FAILURES_SUMMARY.md"), md)?;
        return Ok(());
    }

    md.push_str(&format!("{} check(s) failed:\n\n", failures.len()));

    for check in &failures {
        md.push_str(&format!("## {}\n\n", check.name));
        md.push_str(&format!("- **Status:** {}\n", check.status.as_str()));
        md.push_str(&format!(
            "- **Duration:** {:.2}s\n",
            check.duration.as_secs_f32()
        ));
        if check.cached {
            md.push_str("- **Source:** cached result\n");
        }

        if let Some(ref prov) = check.provenance {
            md.push_str(&format!("- **Command:** `{}`\n", prov.command));
            let exit_code = prov
                .exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "Not recorded".to_string());
            md.push_str(&format!("- **Exit code:** {exit_code}\n"));
            if !prov.hard_fail_signatures.is_empty() {
                md.push_str(&format!(
                    "- **Hard fail signatures:** {}\n",
                    prov.hard_fail_signatures.join(", ")
                ));
            }
        }

        md.push_str(&format!(
            "- **Log:** `20_quality/{}.log`\n",
            check_id_from_name(&check.name)
        ));

        // Diagnostic evidence does not by itself establish a root cause.
        if let Some(rc) = extract_root_cause(check) {
            md.push_str("\n### Failure details\n\n");
            md.push_str(&format!("- **Summary:** {}\n", rc.cause));
            if !rc.evidence.is_empty() {
                md.push_str(&format!("- **Evidence:** `{}`\n", rc.evidence));
            }
            md.push_str(&format!("- **Hint:** {}\n", rc.hint));
        }

        let cargo_audit_findings = if check.name.eq_ignore_ascii_case("cargo audit") {
            parse_cargo_audit_findings(&check.output)
        } else {
            Vec::new()
        };
        let cargo_test_failures = if check.name.eq_ignore_ascii_case("cargo test") {
            parsers::cargo_test::parse_cargo_test_failures(&check.output)
        } else {
            parsers::cargo_test::CargoTestFailures::default()
        };
        let failed_tests = &cargo_test_failures.tests;

        if !cargo_audit_findings.is_empty() {
            md.push_str("\n### Advisories\n\n");
            append_cargo_audit_findings(&mut md, &cargo_audit_findings, None, cargo_tree.as_ref());
        } else if !failed_tests.is_empty() {
            md.push_str("\n### Failed Tests\n\n");
            for failed_test in failed_tests {
                if let Some(file) = &failed_test.file {
                    let line = failed_test.line.unwrap_or_default();
                    match failed_test.column {
                        Some(column) => md.push_str(&format!(
                            "- `{}` ({}:{}:{})\n",
                            failed_test.name, file, line, column
                        )),
                        None => {
                            md.push_str(&format!("- `{}` ({}:{})\n", failed_test.name, file, line))
                        }
                    }
                } else {
                    md.push_str(&format!("- `{}`\n", failed_test.name));
                }
            }
            let unnamed = cargo_test_failures.count.saturating_sub(failed_tests.len());
            if unnamed > 0 {
                md.push_str(&format!(
                    "- … and {unnamed} more failed test{} not named in the log\n",
                    if unnamed == 1 { "" } else { "s" }
                ));
            }
            md.push('\n');
        } else if !check.name.to_ascii_lowercase().contains("pytest") {
            // Use the same evidence as the dashboard and machine report;
            // startup and successful test progress are not failure details.
            // Pytest's structured evidence (or missing-diagnostic explanation)
            // is already included above, so it needs no second output preview.
            let preview = findings::check_failure_excerpt(check);
            if !preview.is_empty() {
                md.push_str("\n```\n");
                md.push_str(&preview);
                md.push_str("\n```\n");
            }
        }
        md.push('\n');
    }

    fs::write(dir.join("FAILURES_SUMMARY.md"), md)?;
    Ok(())
}

/// MANIFEST.json with SHA256 hashes (Artifact Pack v1, runs LAST)
/// OS packaging cruft that must never reach the shipped MANIFEST or ZIP.
fn is_packaging_junk(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some(".DS_Store") | Some("Thumbs.db")
    )
}

/// MCP liveness and launcher logs live beside the pack for operational
/// readback, but they are not immutable artifact payload. In particular,
/// stdout/stderr can still be appended after MANIFEST generation, so hashing or
/// zipping them would make an otherwise valid pack self-inconsistent.
fn is_mcp_control_file(relative: &Path) -> bool {
    relative
        .parent()
        .is_some_and(|parent| parent.as_os_str().is_empty())
        && relative.file_name().is_some_and(|name| {
            name == std::ffi::OsStr::new(MCP_OUTPUT_RESERVATION_FILE)
                || MCP_CONTROL_FILES
                    .iter()
                    .any(|candidate| name == std::ffi::OsStr::new(candidate))
        })
}

fn generate_manifest(out_dir: &Path) -> Result<()> {
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use walkdir::WalkDir;

    let mut files = Vec::new();

    for entry in WalkDir::new(out_dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
    {
        let path = entry.path();
        let rel = path.strip_prefix(out_dir).unwrap_or(path);
        let rel_str = rel.to_string_lossy().to_string();

        // Skip the manifest itself and the ZIP envelope (path-separator
        // agnostic), plus OS packaging junk and mutable MCP control files. The
        // manifest hashes every immutable shipped pack file except itself and
        // the archive that wraps them; SANITY.json is written after this step,
        // so it is not covered here.
        if rel.file_name() == Some(std::ffi::OsStr::new("MANIFEST.json"))
            || rel_str.ends_with(".zip")
            || is_packaging_junk(path)
            || is_mcp_control_file(rel)
        {
            continue;
        }

        let content = read_within(out_dir, path)?;
        let mut hasher = Sha256::new();
        hasher.update(&content);
        let hash = format!("{:x}", hasher.finalize());

        files.push(json!({
            "path": rel_str,
            "sha256": hash,
            "size": content.len(),
        }));
    }

    files.sort_by(|a, b| {
        a["path"]
            .as_str()
            .unwrap_or("")
            .cmp(b["path"].as_str().unwrap_or(""))
    });

    let manifest = json!({
        "schema_version": "1.0",
        "generated_at": chrono::Local::now().to_rfc3339(),
        "file_count": files.len(),
        "files": files,
    });

    let summary_dir = out_dir.join("00_summary");
    fs::create_dir_all(&summary_dir)?;
    fs::write(
        summary_dir.join("MANIFEST.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;

    Ok(())
}

fn create_zip(dir: &Path, emit_human_stdout: bool) -> Result<()> {
    use colored::Colorize;
    use std::io::Write;
    use walkdir::WalkDir;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    let zip_rel_path = Path::new("artifacts.zip");
    let zip_path = dir.join(zip_rel_path);
    let entries = portable_zip_projection(dir)?;
    let file = crate::paths::create_file_within(dir, zip_rel_path)?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for entry in WalkDir::new(dir).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path();
        if path == zip_path || path.extension().map(|e| e == "zip").unwrap_or(false) {
            continue;
        }
        // Don't ship OS packaging junk to reviewers.
        if is_packaging_junk(path) {
            continue;
        }

        if path.is_file() {
            let name = path.strip_prefix(dir).unwrap_or(path);
            // Don't ship OS packaging junk to reviewers.
            if is_packaging_junk(name) || is_mcp_control_file(name) {
                continue;
            }
            let name = name.to_string_lossy().replace('\\', "/");
            zip.start_file(&name, options)?;
            if let Some(content) = entries.get(&name) {
                zip.write_all(content)?;
            } else {
                // Preserve the established one-file-at-a-time behavior for
                // evidence: only metadata projections are retained in memory.
                let content = read_within(dir, Path::new(&name))?;
                zip.write_all(&content)?;
            }
        }
    }

    let mut completed_zip = zip.finish()?;
    crate::owned_output::finish_producer(&zip_path, &mut completed_zip)?;

    // Verify the shipped archive actually carries the pack metadata a consumer
    // needs to validate it standalone. Zipping before these files existed used
    // to produce an archive that failed its own required-files sanity check.
    verify_zip_contains_metadata(&zip_path)?;

    let size = fs::metadata(&zip_path)?.len();
    let size_str = crate::output::format_file_size(size);

    if emit_human_stdout {
        println!(
            "  {} ZIP created: {} ({})",
            "✓".green(),
            zip_path.display(),
            size_str
        );
    }

    Ok(())
}

/// Build the small ZIP-only projection before streaming the rest of the pack.
/// Keeping this allowlist explicit prevents a large source patch or diagnostic
/// artifact from becoming resident solely because it is being archived.
fn portable_zip_projection(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut entries = BTreeMap::new();
    for name in [
        "00_summary/RUN.json",
        "00_summary/EXECUTION_ROOTS.json",
        "00_summary/PROVENANCE.json",
        "00_summary/MANIFEST.json",
        "report.json",
        "PR_REVIEW.md",
        "REVIEW_SUMMARY.md",
        "dashboard.html",
        "review.html",
    ] {
        let path = Path::new(name);
        if dir.join(path).is_file() {
            entries.insert(name.to_owned(), read_within(dir, path)?);
        }
    }
    let quality_dir = dir.join("20_quality");
    if quality_dir.is_dir() {
        for entry in walkdir::WalkDir::new(&quality_dir)
            .into_iter()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_file())
        {
            let path = entry.path();
            let relative = path.strip_prefix(dir).unwrap_or(path);
            let name = relative.to_string_lossy().replace('\\', "/");
            if name.ends_with(".result.json") {
                entries.insert(name, read_within(dir, relative)?);
            }
        }
    }
    redact_portable_zip_entries(&mut entries)?;
    Ok(entries)
}

/// Redact only metadata representations which describe this host. The live pack
/// remains the operational record used by history and storage; this projection
/// exists solely for a copied ZIP. Raw patches remain byte-identical.
/// Excerpts in the report are display copies and can contain host locators.
fn redact_portable_zip_entries(entries: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    let mut replacements = BTreeMap::new();

    if let Some(run) = portable_json_entry(entries, "00_summary/RUN.json")? {
        let mut run = run;
        replace_json_string(
            &mut run,
            "/repo/root",
            "reviewed-repository (local; not included)",
            &mut replacements,
        );
        replace_json_string(&mut run, "/artifacts_root", ".", &mut replacements);
        replace_json_string(
            &mut run,
            "/regression/tests/coverage_comparison/source/report_path",
            "local-registry previous-run report (not included)",
            &mut replacements,
        );
        put_portable_json_entry(entries, "00_summary/RUN.json", &run)?;
    }

    if let Some(roots) = portable_json_entry(entries, "00_summary/EXECUTION_ROOTS.json")? {
        let mut roots = roots;
        for (pointer, role) in [
            ("/caller_root", "caller-checkout (local; not included)"),
            (
                "/execution_repo",
                "execution-repository (local; not included)",
            ),
            ("/target_root", "review-snapshot (local; not included)"),
            ("/output_root", "."),
        ] {
            replace_json_string(&mut roots, pointer, role, &mut replacements);
        }
        if let Some(object) = roots.as_object_mut() {
            object.insert("path_encoding".into(), serde_json::json!("portable_roles"));
        }
        put_portable_json_entry(entries, "00_summary/EXECUTION_ROOTS.json", &roots)?;
    }

    for name in ["report.json", "00_summary/PROVENANCE.json"] {
        if let Some(json) = portable_json_entry(entries, name)? {
            let mut json = json;
            replace_json_string(
                &mut json,
                "/regression/tests/coverage_comparison/source/report_path",
                "local-registry previous-run report (not included)",
                &mut replacements,
            );
            redact_json_cwds(&mut json, &mut replacements);
            put_portable_json_entry(entries, name, &json)?;
        }
    }

    for (name, bytes) in entries.iter_mut() {
        if name.starts_with("20_quality/")
            && name.ends_with(".result.json")
            && let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(bytes)
        {
            redact_json_cwds(&mut json, &mut replacements);
            *bytes = serde_json::to_vec_pretty(&json)?;
        }
    }

    // These are projections of the metadata above. Restrict exact substitutions
    // to renderer-owned handoff surfaces. Keep the original patch unchanged.
    let mut ordered_replacements: Vec<_> = replacements.iter().collect();
    ordered_replacements.sort_by_key(|(absolute, _)| std::cmp::Reverse(absolute.len()));

    let json_variants = build_json_redaction_variants(&ordered_replacements);
    let mut projected_report = None;
    if !json_variants.is_empty() {
        for (name, bytes) in entries.iter_mut() {
            if name != "00_summary/MANIFEST.json"
                && name.ends_with(".json")
                && let Ok(text) = std::str::from_utf8(bytes)
            {
                let mut portable = apply_redaction_variants(text, &json_variants);
                if matches!(name.as_str(), "report.json" | "00_summary/RUN.json")
                    && portable != text
                    && text.contains("\"clone_collect_hits\"")
                    && let Some(marked) = mark_projected_loop_excerpts(text, &portable)?
                {
                    if name == "report.json" {
                        projected_report = Some(dashboard::escape_embedded_json(&marked));
                    }
                    portable = marked;
                }
                *bytes = portable.into_bytes();
            }
        }
    }

    let markdown_variants = build_markdown_redaction_variants(&ordered_replacements);
    for name in ["PR_REVIEW.md", "REVIEW_SUMMARY.md"] {
        if let Some(bytes) = entries.get_mut(name)
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            let portable = apply_redaction_variants(text, &markdown_variants);
            *bytes = portable.into_bytes();
        }
    }

    let html_variants = build_html_redaction_variants(&ordered_replacements);
    for name in ["dashboard.html", "review.html"] {
        if let Some(bytes) = entries.get_mut(name)
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            let mut portable = apply_redaction_variants(text, &html_variants);
            if name == "dashboard.html" {
                portable = redact_dashboard_coverage_summary(&portable);
                // Keep the embedded copy in sync with the standalone report.
                if let Some(report) = &projected_report
                    && let Some((before, body)) = portable.split_once(dashboard::REPORT_DATA_OPEN)
                    && let Some((_, rest)) = body.split_once("</script>")
                {
                    portable = format!(
                        "{before}{}{report}</script>{rest}",
                        dashboard::REPORT_DATA_OPEN
                    );
                }
            }
            *bytes = portable.into_bytes();
        }
    }

    rewrite_portable_manifest(entries)
}

/// Mark only excerpts actually changed by the portable path substitutions.
fn mark_projected_loop_excerpts(original: &str, portable: &str) -> Result<Option<String>> {
    let hits = "/regression/perf/clone_collect_hits";
    let before: serde_json::Value = serde_json::from_str(original)?;
    let mut after: serde_json::Value = serde_json::from_str(portable)?;
    let mut changed = false;
    if let Some(old) = before.pointer(hits).and_then(serde_json::Value::as_array)
        && let Some(new) = after
            .pointer_mut(hits)
            .and_then(serde_json::Value::as_array_mut)
    {
        for (src, dst) in old.iter().zip(new) {
            if src.get("snippet") != dst.get("snippet") && dst.is_object() {
                dst["snippet_redacted"] = serde_json::Value::Bool(true);
                changed = true;
            }
        }
    }
    Ok(if changed {
        Some(serde_json::to_string_pretty(&after)?)
    } else {
        None
    })
}

const COVERAGE_SUMMARY_MARKERS: [&str; 2] = [
    "Coverage trend: previous run ",
    "Coverage trend compares source/test-change matching with previous run ",
];

const REDACTED_PREVIOUS_REPORT_LOCATOR: &str =
    "(local-registry previous-run report (not included))";

fn next_coverage_summary_marker(text: &str) -> Option<(usize, &'static str)> {
    COVERAGE_SUMMARY_MARKERS
        .into_iter()
        .filter_map(|marker| text.find(marker).map(|start| (start, marker)))
        .min_by_key(|(start, _)| *start)
}

enum CoverageLocatorSpan {
    Closed {
        end: usize,
    },
    Truncated {
        locator_end: usize,
        end_after_ellipsis: usize,
    },
}

/// Locate the parenthesized coverage-report locator inside a single HTML text
/// node without ever crossing an element boundary.
fn find_coverage_locator_span(inside: &str) -> Option<CoverageLocatorSpan> {
    let mut depth = 1usize;
    let mut first_ellipsis = None;
    for (idx, ch) in inside.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return match first_ellipsis {
                        Some(ellipsis) => Some(CoverageLocatorSpan::Truncated {
                            locator_end: ellipsis,
                            end_after_ellipsis: ellipsis + '…'.len_utf8(),
                        }),
                        None => Some(CoverageLocatorSpan::Closed { end: idx }),
                    };
                }
            }
            '…' if first_ellipsis.is_none() => {
                first_ellipsis = Some(idx);
            }
            _ => {}
        }
    }
    first_ellipsis.map(|ellipsis| CoverageLocatorSpan::Truncated {
        locator_end: ellipsis,
        end_after_ellipsis: ellipsis + '…'.len_utf8(),
    })
}

fn is_host_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
}

fn is_absolute_host_locator(path: &str) -> bool {
    Path::new(path).is_absolute() || is_host_absolute_path(path)
}

fn escape_html_with_apos(s: &str, apos: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str(apos),
            _ => out.push(ch),
        }
    }
    out
}

fn json_escape_str(s: &str) -> String {
    let encoded = serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""));
    encoded
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(&encoded)
        .to_owned()
}

fn push_replacement_variant(
    variants: &mut BTreeMap<String, String>,
    needle: String,
    replacement: String,
) {
    if !needle.is_empty() && needle != replacement {
        variants.entry(needle).or_insert(replacement);
    }
}

fn sort_redaction_variants(variants: BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut ordered: Vec<(String, String)> = variants.into_iter().collect();
    ordered.sort_by(|(left, _), (right, _)| {
        right.len().cmp(&left.len()).then_with(|| left.cmp(right))
    });
    ordered
}

fn build_json_redaction_variants(
    ordered_replacements: &[(&String, &String)],
) -> Vec<(String, String)> {
    let mut variants = BTreeMap::new();
    for (absolute, role) in ordered_replacements {
        let json_once = json_escape_str(absolute);
        let role_once = json_escape_str(role);
        let json_twice = json_escape_str(&json_once);
        let role_twice = json_escape_str(&role_once);
        push_replacement_variant(&mut variants, json_twice, role_twice);
        push_replacement_variant(&mut variants, json_once, role_once);
    }
    sort_redaction_variants(variants)
}

fn build_markdown_redaction_variants(
    ordered_replacements: &[(&String, &String)],
) -> Vec<(String, String)> {
    let mut variants = BTreeMap::new();
    for (absolute, role) in ordered_replacements {
        let json_once = json_escape_str(absolute);
        let role_once = json_escape_str(role);
        push_replacement_variant(&mut variants, json_once, role_once);
        push_replacement_variant(&mut variants, (*absolute).clone(), (*role).clone());
    }
    sort_redaction_variants(variants)
}

fn build_html_redaction_variants(
    ordered_replacements: &[(&String, &String)],
) -> Vec<(String, String)> {
    let mut variants = BTreeMap::new();
    for (absolute, role) in ordered_replacements {
        let json_once = json_escape_str(absolute);
        let role_once = json_escape_str(role);
        let json_script = json_once.replace("</", "<\\/");
        let role_script = role_once.replace("</", "<\\/");
        let embedded = dashboard::escape_embedded_json(&json_once);
        let embedded_role = dashboard::escape_embedded_json(&role_once);
        let json_twice = json_escape_str(&json_once);
        let role_twice = json_escape_str(&role_once);

        for (src, dst) in [
            ((*absolute).clone(), (*role).clone()),
            (json_once, role_once),
            (json_script, role_script),
            (embedded, embedded_role),
            (json_twice, role_twice),
        ] {
            for apos in ["'", "&#39;", "&#x27;"] {
                push_replacement_variant(
                    &mut variants,
                    escape_html_with_apos(&src, apos),
                    escape_html_with_apos(&dst, apos),
                );
            }
            push_replacement_variant(&mut variants, src, dst);
        }
    }
    sort_redaction_variants(variants)
}

fn apply_redaction_variants(text: &str, variants: &[(String, String)]) -> String {
    let mut portable = text.to_owned();
    for (needle, replacement) in variants {
        portable = portable.replace(needle, replacement);
    }
    portable
}

/// Dashboard section summaries abbreviate the narrative after rendering. That
/// can split an otherwise known previous-run locator with an ellipsis, so the
/// exact replacement above cannot see it. Limit this second pass to that
/// renderer-owned history summary; never scan source, patches, or generic HTML.
fn redact_dashboard_coverage_summary(html: &str) -> String {
    let mut portable = String::with_capacity(html.len());
    let mut remaining = html;
    while let Some((start, marker)) = next_coverage_summary_marker(remaining) {
        let (before, matched) = remaining.split_at(start);
        portable.push_str(before);
        let after_marker = &matched[marker.len()..];
        let tag_end = after_marker.find('<').unwrap_or(after_marker.len());
        let next_marker_end =
            next_coverage_summary_marker(after_marker).map_or(after_marker.len(), |(pos, _)| pos);
        let text_node = &after_marker[..tag_end.min(next_marker_end)];

        let Some(open) = text_node.find('(') else {
            portable.push_str(marker);
            remaining = after_marker;
            continue;
        };
        let inside = &text_node[open + 1..];
        match find_coverage_locator_span(inside) {
            Some(CoverageLocatorSpan::Closed { end }) if is_host_absolute_path(&inside[..end]) => {
                portable.push_str(marker);
                portable.push_str(&text_node[..open]);
                portable.push_str(REDACTED_PREVIOUS_REPORT_LOCATOR);
                remaining = &after_marker[open + 1 + end + 1..];
            }
            Some(CoverageLocatorSpan::Truncated {
                locator_end,
                end_after_ellipsis,
            }) if is_host_absolute_path(&inside[..locator_end]) => {
                portable.push_str(marker);
                portable.push_str(&text_node[..open]);
                portable.push_str(REDACTED_PREVIOUS_REPORT_LOCATOR);
                portable.push('…');
                remaining = &after_marker[open + 1 + end_after_ellipsis..];
            }
            _ => {
                portable.push_str(marker);
                remaining = after_marker;
            }
        }
    }
    portable.push_str(remaining);
    portable
}

fn portable_json_entry(
    entries: &BTreeMap<String, Vec<u8>>,
    name: &str,
) -> Result<Option<serde_json::Value>> {
    entries
        .get(name)
        .map(|bytes| serde_json::from_slice(bytes).with_context(|| name.to_owned()))
        .transpose()
}

fn put_portable_json_entry(
    entries: &mut BTreeMap<String, Vec<u8>>,
    name: &str,
    json: &serde_json::Value,
) -> Result<()> {
    entries.insert(name.to_owned(), serde_json::to_vec_pretty(json)?);
    Ok(())
}

fn replace_json_string(
    json: &mut serde_json::Value,
    pointer: &str,
    replacement: &str,
    replacements: &mut BTreeMap<String, String>,
) {
    if let Some(value) = json.pointer_mut(pointer)
        && let Some(original) = value.as_str()
        && is_absolute_host_locator(original)
    {
        replacements.insert(original.to_owned(), replacement.to_owned());
        *value = serde_json::json!(replacement);
    }
}

fn redact_json_cwds(json: &mut serde_json::Value, replacements: &mut BTreeMap<String, String>) {
    match json {
        serde_json::Value::Object(object) => {
            for (key, value) in object.iter_mut() {
                if key == "cwd" {
                    if let Some(original) = value.as_str()
                        && is_absolute_host_locator(original)
                    {
                        replacements.insert(
                            original.to_owned(),
                            "reviewed-repository (local; not included)".to_owned(),
                        );
                        *value = serde_json::json!("reviewed-repository (local; not included)");
                    }
                } else {
                    redact_json_cwds(value, replacements);
                }
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                redact_json_cwds(value, replacements);
            }
        }
        _ => {}
    }
}

fn rewrite_portable_manifest(entries: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    use sha2::{Digest, Sha256};

    let Some(manifest_bytes) = entries.get("00_summary/MANIFEST.json") else {
        return Ok(());
    };
    let mut manifest: serde_json::Value =
        serde_json::from_slice(manifest_bytes).context("00_summary/MANIFEST.json")?;
    let Some(files) = manifest["files"].as_array_mut() else {
        return Ok(());
    };
    for file in files {
        let Some(path) = file["path"].as_str() else {
            continue;
        };
        let normalized = path.replace('\\', "/");
        if normalized != path {
            file["path"] = serde_json::json!(&normalized);
        }
        let Some(content) = entries.get(&normalized) else {
            continue;
        };
        let mut hasher = Sha256::new();
        hasher.update(content);
        file["sha256"] = serde_json::json!(format!("{:x}", hasher.finalize()));
        file["size"] = serde_json::json!(content.len());
    }
    put_portable_json_entry(entries, "00_summary/MANIFEST.json", &manifest)
}

/// Metadata files every shipped `artifacts.zip` must contain so a consumer can
/// validate the pack after extracting it: the source of truth, the integrity
/// manifest, and the sanity verdict.
const REQUIRED_ZIP_METADATA: [&str; 3] = [
    "00_summary/RUN.json",
    "00_summary/MANIFEST.json",
    "00_summary/SANITY.json",
];

/// Open a freshly written archive and confirm it carries the required pack
/// metadata. Fails loudly rather than shipping an incomplete pack.
fn verify_zip_contains_metadata(zip_path: &Path) -> Result<()> {
    let file = fs::File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file)?;

    let mut names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            names.insert(entry.name()?.replace('\\', "/"));
        }
    }

    let missing: Vec<&str> = REQUIRED_ZIP_METADATA
        .iter()
        .copied()
        .filter(|req| !names.contains(*req))
        .collect();

    if !missing.is_empty() {
        anyhow::bail!(
            "artifacts.zip is missing required pack metadata: {}",
            missing.join(", ")
        );
    }

    Ok(())
}

// ─────────────────────────────────────────────────────────────────

// ── checks-status.json ──────────────────────────────────────────────

fn generate_checks_status_json(
    dir: &Path,
    config: &Config,
    checks: &[CheckResult],
    skipped_checks: &[crate::checks::SkippedCheck],
) -> Result<()> {
    use serde_json::json;
    let mut status_map = serde_json::Map::new();
    let policy_summary =
        crate::policy::engine::PolicyEngine::new(config).evaluate_all(checks, skipped_checks);

    for evaluation in policy_summary.evaluations {
        let status = if evaluation.raw_status == crate::checks::CheckStatus::Skipped.as_str() {
            let reason = evaluation.reason.as_deref().unwrap_or("reason unavailable");
            let reason = if evaluation.check_id == "heuristics_loctree"
                && reason.starts_with("no files scanned;")
            {
                "no files scanned"
            } else {
                reason
            };
            format!("skipped ({})", reason)
        } else {
            evaluation.raw_status
        };
        status_map.insert(evaluation.check_id, json!(status));
    }

    fs::write(
        dir.join("checks-status.json"),
        serde_json::to_string_pretty(&serde_json::Value::Object(status_map))?,
    )?;
    Ok(())
}

#[cfg(test)]
mod generation_seam_test_hook {
    use super::ArtifactGenerationSeam;
    use crate::governor::ResourceGovernor;
    use std::cell::RefCell;

    struct ProbeState {
        cancel_at: Option<ArtifactGenerationSeam>,
        reason: crate::governor::CancelReason,
        observed: Vec<ArtifactGenerationSeam>,
    }

    thread_local! {
        static PROBE: RefCell<Option<ProbeState>> = const { RefCell::new(None) };
    }

    pub(super) struct ProbeGuard;

    impl ProbeGuard {
        pub(super) fn install(cancel_at: Option<ArtifactGenerationSeam>) -> Self {
            Self::install_with_reason(cancel_at, crate::governor::CancelReason::Operator)
        }

        /// The same injection, cancelling for a stated reason — the artifact
        /// stage has to publish WHICH cause made the pack incomplete.
        pub(super) fn install_with_reason(
            cancel_at: Option<ArtifactGenerationSeam>,
            reason: crate::governor::CancelReason,
        ) -> Self {
            PROBE.with(|probe| {
                let previous = probe.borrow_mut().replace(ProbeState {
                    cancel_at,
                    reason,
                    observed: Vec::new(),
                });
                assert!(previous.is_none(), "nested artifact seam probe");
            });
            Self
        }

        pub(super) fn observed(&self) -> Vec<ArtifactGenerationSeam> {
            PROBE.with(|probe| {
                probe
                    .borrow()
                    .as_ref()
                    .expect("artifact seam probe is installed")
                    .observed
                    .clone()
            })
        }
    }

    impl Drop for ProbeGuard {
        fn drop(&mut self) {
            PROBE.with(|probe| {
                probe.borrow_mut().take();
            });
        }
    }

    pub(super) fn observe_and_maybe_cancel(
        seam: ArtifactGenerationSeam,
        governor: &ResourceGovernor,
    ) {
        PROBE.with(|probe| {
            if let Some(state) = probe.borrow_mut().as_mut() {
                state.observed.push(seam);
                if state.cancel_at == Some(seam) {
                    governor.cancel_with(state.reason);
                }
            }
        });
    }
}

#[cfg(test)]
mod publication_commit_test_hook {
    use crate::governor::ResourceGovernor;
    use std::cell::Cell;

    thread_local! {
        static CANCEL_AFTER_COMMIT: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) struct CommitGuard;

    impl CommitGuard {
        pub(super) fn install() -> Self {
            CANCEL_AFTER_COMMIT.with(|enabled| {
                assert!(!enabled.replace(true), "nested publication commit probe");
            });
            Self
        }
    }

    impl Drop for CommitGuard {
        fn drop(&mut self) {
            CANCEL_AFTER_COMMIT.with(|enabled| enabled.set(false));
        }
    }

    pub(super) fn observe_and_maybe_cancel(governor: &ResourceGovernor) {
        CANCEL_AFTER_COMMIT.with(|enabled| {
            if enabled.get() {
                governor.cancel();
            }
        });
    }
}

#[cfg(all(test, unix))]
mod publication_rollback_test_hook {
    use crate::governor::ResourceGovernor;
    use std::cell::Cell;

    thread_local! {
        static CANCEL_BEFORE_ROLLBACK: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) struct RollbackGuard;

    impl RollbackGuard {
        pub(super) fn install() -> Self {
            CANCEL_BEFORE_ROLLBACK.with(|enabled| {
                assert!(!enabled.replace(true), "nested publication rollback probe");
            });
            Self
        }
    }

    impl Drop for RollbackGuard {
        fn drop(&mut self) {
            CANCEL_BEFORE_ROLLBACK.with(|enabled| enabled.set(false));
        }
    }

    pub(super) fn observe_and_maybe_cancel(governor: &ResourceGovernor) {
        CANCEL_BEFORE_ROLLBACK.with(|enabled| {
            if enabled.get() {
                governor.cancel();
            }
        });
    }
}
