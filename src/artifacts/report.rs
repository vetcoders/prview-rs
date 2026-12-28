//! report.json v3 generator
//!
//! Single source of truth for the dashboard and external tooling.
//! All data the dashboard needs is serialized here; the HTML renderer
//! reads from embedded JSON rather than parsing multiple text files.

use super::api_delta;
use super::parsers::cargo_test::extract_failed_test_names;
use super::signal::BreakingKind;
use super::{
    DashboardContext, build_merge_decision_view, build_review_caveats, cargo_audit_review_caveats,
};
use crate::checks::{CheckResult, CheckStatus};
use crate::config::Config;
use crate::git::{Diff, FileStatus, ResolvedRef};
use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use super::signal::{
    ArtifactCounters, HOTSPOT_THRESHOLD, ProvenanceConsistency, ProvenanceContradiction,
    compute_risk_heatmap, detect_orphaned_resource_delete, find_per_file_patch,
    read_disk_artifact_counters,
};

const GENERATED_PATH_PREFIXES: &[&str] = &[
    "target/",
    "dist/",
    "build/",
    "coverage/",
    "node_modules/",
    ".next/",
    ".nuxt/",
    "__pycache__/",
    ".tox/",
    "vendor/",
    ".venv/",
    "venv/",
];

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Input bundle for report generation (avoids long parameter lists).
pub struct ReportInput<'a> {
    pub dir: &'a Path,
    pub config: &'a Config,
    pub diffs: &'a [Diff],
    pub checks: &'a [CheckResult],
    pub resolved_target: &'a ResolvedRef,
    pub resolved_bases: &'a [ResolvedRef],
    pub ctx: &'a DashboardContext,
    /// Inline scanner status (`passed` | `warnings` | `failed` | `not_run`)
    /// derived from `InlineFindingsSummary` independently of `MERGE_GATE.json`.
    pub inline_status: &'a str,
    /// Emitter-side inline gate class (`PASS` | `SKIP` | `INFO` | `FAIL`)
    /// derived from `InlineFindingsSummary` and `CleanComparison`.
    pub inline_effective_class: &'static str,
    pub run_started_at: &'a str,
    pub heuristics: Option<&'a crate::heuristics::HeuristicsResult>,
    pub regression: Option<(
        &'a crate::regression::RegressionReport,
        &'a crate::regression::perf::LoopEvidence,
    )>,
    pub coverage_history: Option<&'a super::PreviousCoverage>,
    /// The run's substrate cross-check, resolved ONCE for the whole pack and
    /// handed to every surface that publishes it (see
    /// [`super::signal::detect_provenance_contradictions`]).
    ///
    /// Passed rather than re-derived here because `report.json` has no access to
    /// the operator cleanliness frozen before the checks ran; taking the value
    /// itself is the strongest form of the same guarantee the merge gate gets by
    /// re-deriving it from identical inputs — `report.json`, `PROVENANCE.json`,
    /// `MERGE_GATE.json` and `CONSISTENCY_CHECK.json` cannot name different
    /// contradictions.
    pub provenance: &'a ProvenanceConsistency,
    /// The run's test-scope decision, published on the check rows it applies
    /// to. `None` when no checks ran. See [`crate::checks::scope`].
    pub scope: Option<&'a crate::checks::scope::ScopeDecisions>,
}

/// Generate `report.json` in the artifact root directory.
#[cfg(test)]
pub fn generate(input: &ReportInput<'_>) -> Result<()> {
    let report = build_report(input);
    let json = serde_json::to_string_pretty(&report)?;
    crate::owned_output::fs::write(input.dir.join("report.json"), json)?;
    Ok(())
}

pub(super) fn generate_for_range(
    input: &ReportInput<'_>,
    review_range: &super::review_range::ReviewRange,
) -> Result<()> {
    let report = build_report_for_range(input, Some(review_range));
    crate::owned_output::fs::write(
        input.dir.join("report.json"),
        serde_json::to_string_pretty(&report)?,
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Schema structures (Serialize-only — not deserialized in this crate)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct Report {
    review_range: super::review_range::ReviewRange,
    schema_version: &'static str,
    meta: Meta,
    gate: Gate,
    decision_readout: super::DecisionReadout,
    checks: Vec<CheckEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    checks_skipped: Vec<SkippedCheckEntry>,
    checks_summary: super::CheckCounts,
    diff: DiffSection,
    quality: Quality,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ownership: Vec<OwnershipMapEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    regression: Option<serde_json::Value>,
    security_scope: serde_json::Value,
    loctree_evidence: serde_json::Value,
    artifacts: Artifacts,
    #[serde(skip_serializing_if = "Option::is_none")]
    ui_hints: Option<UiHints>,
}

#[derive(Serialize)]
struct OwnershipMapEntry {
    path: String,
    owner: String,
}

#[derive(Serialize)]
struct SkippedCheckEntry {
    id: String,
    name: String,
    reason: String,
    execution_state: &'static str,
}

#[derive(Serialize)]
struct Meta {
    generated_at: String,
    tool: ToolMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<RepoMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pr: Option<PrMeta>,
    pr_display: String,
    pr_status: &'static str,
    range: RangeMeta,
}

#[derive(Serialize)]
struct ToolMeta {
    name: &'static str,
    version: String,
    #[serde(flatten)]
    generator: &'static super::generator_identity::GeneratorIdentity,
}

#[derive(Serialize)]
struct RepoMeta {
    full_name: String,
}

#[derive(Serialize)]
struct PrMeta {
    number: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

#[derive(Serialize)]
struct RangeMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_base_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effective_base_sha: Option<String>,
    head: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_base: Option<String>,
}

#[derive(Serialize)]
struct Gate {
    verdict: &'static str,
    analysis_status: crate::policy::engine::AnalysisStatus,
    merge_recommendation: crate::policy::engine::MergeRecommendation,
    allow_merge: bool,
    policy_allow_merge: bool,
    quality_status: &'static str,
    quality_pass: bool,
    recommended_merge: bool,
    recommended_label: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    quality_failures: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    introduced_quality_failures: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    preexisting_quality_failures: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    mixed_quality_failures: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unclassified_quality_failures: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    quality_failure_details: Vec<GateQualityFailureDetail>,
    policy_mode: String,
    status: &'static str,
    summary: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    review_caveats: Vec<String>,
    reasons: Vec<GateReason>,
    source: &'static str,
}

#[derive(Serialize)]
struct GateReason {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    check_id: Option<String>,
    blocking: bool,
    message: String,
}

/// One quality-summary entry, mirroring `MERGE_GATE.json`'s `decision`.
///
/// `origin` carries the same truth here as it does there, and for the same
/// reason: the entry arrays mix hard failures with warning-level baseline
/// signals, so a consumer reading `introduced_quality_failures: ["Rustfmt"]`
/// next to `quality_pass: true` sees a pack that contradicts itself unless the
/// detail says which status produced the entry. Emitting it in one artifact and
/// not the other left the two readers of the same run disagreeing about what
/// "failure" means.
#[derive(Serialize)]
struct GateQualityFailureDetail {
    name: String,
    classification: &'static str,
    origin: &'static str,
}

#[derive(Serialize)]
struct CheckEntry {
    id: String,
    name: String,
    status: &'static str,
    execution_state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<String>,
    blocking: bool,
    cached: bool,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    /// Commit whose tree this check read.
    #[serde(skip_serializing_if = "Option::is_none")]
    target_sha: Option<String>,
    /// `snapshot` | `local-clean` | `local-dirty` — whether the scanned tree is
    /// exactly `target_sha`.
    #[serde(skip_serializing_if = "Option::is_none")]
    tree_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_excerpt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signatures: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finding_stats: Option<FindingStats>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    failed_tests: Vec<String>,
    /// How much of this check's suite the run decided had to execute, and why
    /// (schema 3.1, additive). Present only on a check that owns an
    /// ecosystem's test scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<crate::checks::scope::ScopeReport>,
    artifacts: CheckArtifacts,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
struct FindingStats {
    total_findings: usize,
    real_findings: usize,
    generated_path_findings: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    generated_paths_matched: Vec<String>,
}

#[derive(Serialize)]
struct CheckArtifacts {
    #[serde(skip_serializing_if = "Option::is_none")]
    log_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result_json_path: Option<String>,
}

#[derive(Serialize)]
struct DiffSection {
    stats: ReportDiffStats,
    full_patch_path: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    directories: Vec<DirEntry>,
    files: Vec<FileEntry>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
struct DirEntry {
    path: String,
    files_changed: usize,
    insertions: usize,
    deletions: usize,
    churn: usize,
}

#[derive(Serialize)]
struct ReportDiffStats {
    files_changed: usize,
    insertions: usize,
    deletions: usize,
    commits: usize,
    renames: usize,
    added: usize,
    modified: usize,
    deleted: usize,
    copied: usize,
}

#[derive(Serialize)]
struct FileEntry {
    path: String,
    status: &'static str,
    additions: usize,
    deletions: usize,
    churn: usize,
    is_hotspot: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    patch_path: Option<String>,
}

fn aggregate_directory_entries(file_entries: &[FileEntry]) -> Vec<DirEntry> {
    let mut directories: BTreeMap<String, DirEntry> = BTreeMap::new();

    for file_entry in file_entries {
        let dir = file_entry
            .path
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .unwrap_or(".")
            .to_string();

        let entry = directories.entry(dir.clone()).or_insert_with(|| DirEntry {
            path: dir,
            files_changed: 0,
            insertions: 0,
            deletions: 0,
            churn: 0,
        });
        entry.files_changed += 1;
        entry.insertions += file_entry.additions;
        entry.deletions += file_entry.deletions;
        entry.churn += file_entry.churn;
    }

    let mut entries: Vec<DirEntry> = directories.into_values().collect();
    entries.sort_by(|a, b| b.churn.cmp(&a.churn).then_with(|| a.path.cmp(&b.path)));
    entries
}

fn finding_stats_from_output(output: &str) -> Option<FindingStats> {
    let mut total_findings = 0;
    let mut generated_path_findings = 0;
    let mut generated_paths_matched = BTreeSet::new();

    for line in output.lines() {
        let trimmed = line.trim();
        if !looks_like_finding_line(trimmed) {
            continue;
        }

        total_findings += 1;
        for prefix in GENERATED_PATH_PREFIXES {
            if trimmed.contains(prefix) {
                generated_path_findings += 1;
                generated_paths_matched.insert((*prefix).to_string());
                break;
            }
        }
    }

    if total_findings == 0 {
        None
    } else {
        Some(FindingStats {
            total_findings,
            real_findings: total_findings.saturating_sub(generated_path_findings),
            generated_path_findings,
            generated_paths_matched: {
                let mut v: Vec<String> = generated_paths_matched.into_iter().collect();
                v.sort();
                v
            },
        })
    }
}

/// Count the same located diagnostics that feed Pytest SARIF. Progress paths,
/// parameter values and an interrupted runner are not source findings.
fn pytest_finding_stats_from_output(output: &str) -> Option<FindingStats> {
    let findings = super::findings::parse_pytest_failures(output);
    if findings.is_empty() {
        return None;
    }
    let mut generated_paths_matched = BTreeSet::new();
    let generated_path_findings = findings
        .iter()
        .filter(|finding| {
            GENERATED_PATH_PREFIXES.iter().any(|prefix| {
                if finding.file.contains(prefix) {
                    generated_paths_matched.insert((*prefix).to_string());
                    true
                } else {
                    false
                }
            })
        })
        .count();
    Some(FindingStats {
        total_findings: findings.len(),
        real_findings: findings.len() - generated_path_findings,
        generated_path_findings,
        generated_paths_matched: generated_paths_matched.into_iter().collect(),
    })
}

/// Count structured Cargo audit vulnerability findings rather than scanning
/// stderr URLs or JSON fields with the generic `path:line` heuristic.
fn cargo_audit_finding_stats_from_output(output: &str) -> Option<FindingStats> {
    let findings = super::parse_cargo_audit_findings(output);
    if findings.is_empty() {
        return None;
    }
    Some(FindingStats {
        total_findings: findings.len(),
        real_findings: findings.len(),
        generated_path_findings: 0,
        generated_paths_matched: Vec::new(),
    })
}

/// Compute finding stats for the semgrep check directly from its JSON output.
///
/// The generic line-based [`finding_stats_from_output`] heuristic mis-counts
/// semgrep's single-line JSON: paths and `line`/`col` offsets embedded in the
/// blob trip the `path:line` detector, so `report.json` reported phantom
/// findings (`total_findings: 2`) even when the scan log clearly held
/// `results: []`. The authoritative count is the length of the JSON `results`
/// array, so parse it directly and let the report agree with the log it links
/// to. `errors[]` (PartialParsing) are surfaced via the check status, not here.
fn semgrep_finding_stats_from_output(output: &str) -> Option<FindingStats> {
    let start = output.find('{')?;
    // Callers hand us stdout+stderr combined, and semgrep prints its JSON to
    // stdout but diagnostics (deprecation notices, scan warnings) to stderr. A
    // trailing stderr line after the closing brace makes a plain `from_str`
    // reject the whole blob, silently dropping every finding. A streaming
    // deserializer reads the first complete JSON value and ignores whatever
    // non-JSON trails it (PR #12 review #19).
    let parsed = serde_json::Deserializer::from_str(&output[start..])
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    let results = parsed.get("results")?.as_array()?;
    if results.is_empty() {
        return None;
    }

    let mut generated_path_findings = 0;
    let mut generated_paths_matched = BTreeSet::new();
    for result in results {
        if let Some(path) = result.get("path").and_then(|p| p.as_str()) {
            for prefix in GENERATED_PATH_PREFIXES {
                if path.contains(prefix) {
                    generated_path_findings += 1;
                    generated_paths_matched.insert((*prefix).to_string());
                    break;
                }
            }
        }
    }

    let total_findings = results.len();
    Some(FindingStats {
        total_findings,
        real_findings: total_findings.saturating_sub(generated_path_findings),
        generated_path_findings,
        generated_paths_matched: {
            let mut v: Vec<String> = generated_paths_matched.into_iter().collect();
            v.sort();
            v
        },
    })
}

fn looks_like_finding_line(line: &str) -> bool {
    if line.is_empty()
        || line.starts_with('✓')
        || line.starts_with('─')
        || line.starts_with('=')
        || line.starts_with("note:")
    {
        return false;
    }

    let lower = line.to_ascii_lowercase();
    let noisy_prefixes = [
        "running ",
        "checking ",
        "compiling ",
        "finished ",
        "downloading ",
        "updating ",
        "warning: ",
        "error: could not compile ",
    ];
    if noisy_prefixes
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return false;
    }

    if !line.contains('/') {
        return false;
    }

    lower.contains(" warning ")
        || lower.contains(" error ")
        || lower.contains(" failed ")
        || lower.contains(" fail ")
        || lower.contains(" panic")
        || lower.contains(" panicked")
        || has_path_with_line_number(line)
        || lower.contains("line ") && lower.contains("col ")
}

fn has_path_with_line_number(line: &str) -> bool {
    line.match_indices(':').any(|(idx, _)| {
        line[idx + 1..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit())
    })
}

#[derive(Serialize)]
struct Quality {
    breaking_changes: BreakingSection,
    coverage: CoverageSection,
    sarif: SarifSection,
    heuristics: HeuristicsSection,
    risk_heatmap: RiskHeatmapSection,
    semantic_findings: SemanticSection,
    consistency: ConsistencySection,
}

#[derive(Serialize)]
struct HeuristicsSection {
    available: bool,
    /// `"measured"` only when loctree actually scanned at least one file.
    /// Mirrors the `heuristics_loctree` gate status so a zero-file scan can
    /// never be read as a clean scan (SKIP-AS-ZERO).
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<&'static str>,
    /// Files loctree actually scanned. `None` when heuristics never ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    total_files: Option<usize>,
    /// Counts are present only for a measured scan. `None` (field omitted)
    /// means "not measured" — never a zero that pretends to be a result.
    #[serde(skip_serializing_if = "Option::is_none")]
    dead_exports: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cycles: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    twins: Option<usize>,
    #[serde(rename = "unused_symbols")]
    #[serde(skip_serializing_if = "Option::is_none")]
    dead_parrots: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    log_path: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    analysis_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    regression: Option<crate::heuristics::HeuristicsRegression>,
}

#[derive(Serialize)]
struct BreakingSection {
    /// Whether known changes were detected; false does not establish completeness.
    has_breaking: bool,
    status: &'static str,
    analysis_complete: bool,
    rust_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    md_path: Option<&'static str>,
    removed_public_symbols_count: usize,
    signature_changes_count: usize,
    new_env_vars_count: usize,
    relocated_count: usize,
    visibility_changed_count: usize,
    unknown_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    rust_api_delta: Option<api_delta::ApiArtifactView>,
}

#[derive(Serialize)]
struct CoverageSection {
    #[serde(flatten)]
    evidence: serde_json::Value,
    /// `null` when there were no changed source files to evaluate. 0/0 is an
    /// absence of measurement, not a perfect ratio.
    heuristic_ratio: Option<f64>,
    measured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    not_measured_reason: Option<&'static str>,
    matched: usize,
    total: usize,
    txt_path: &'static str,
    changed_tests_path: &'static str,
}

#[derive(Serialize)]
pub(super) struct RiskAssessment {
    risk_level: &'static str,
    fully_assessed: bool,
    pub(super) summary: &'static str,
}

pub(super) fn assess_risk(input: &ReportInput<'_>, score_level: &'static str) -> RiskAssessment {
    use super::QualityEvaluationStatus;
    use crate::policy::engine::{AnalysisStatus, proved_empty_test_scope};
    let ctx = input.ctx;
    // Local reviews scan the selected tree only. Remote TUI reviews also
    // compare a base in standard mode, unlike headless snapshot reviews.
    let baseline_requested = (input.config.remote_mode || input.config.remote_only)
        && (input.config.tui_mode || crate::should_compute_snapshot_regression(input.config))
        && !input.resolved_bases.is_empty();
    let measured = input.config.run_heuristics
        && input.heuristics.is_some_and(|h| {
            h.summary.total_files > 0
                && h.loctree.as_ref().is_some_and(|l| l.available)
                && (!baseline_requested
                    || h.regression
                        .as_ref()
                        .is_some_and(super::has_measured_baseline))
        });
    // A profile mismatch and a proven empty selection leave no requested
    // work undone. A preflight skip cannot prove an empty test selection.
    let covered = input.checks.iter().all(|check| {
        if check.status != CheckStatus::Skipped {
            // Only Cargo test and Vitest apply the manual test filter.
            return input.config.tests_pattern.is_none()
                || !crate::checks::scope::owns_test_scope(&check.name);
        }
        let reason = check.output.to_lowercase();
        reason.starts_with("profile") || proved_empty_test_scope(check, &reason)
    }) && ctx
        .skipped_checks
        .iter()
        .all(|skip| skip.reason.to_lowercase().starts_with("profile"));
    let fully_assessed = measured
        && ctx.risk_inputs_complete
        && ctx.analysis_status != AnalysisStatus::Incomplete
        && input.provenance.is_empty()
        && ctx.has_api_comparison
        && !matches!(
            ctx.effective_quality_status(),
            QualityEvaluationStatus::Incomplete | QualityEvaluationStatus::NotEvaluated
        )
        && covered
        && input.inline_status != "not_run"
        && input.inline_effective_class != "SKIP";
    let (risk_level, summary) = match (fully_assessed, score_level) {
        (true, level) => (level, level),
        (false, "high") => ("high", "high, not fully assessed"),
        (false, "medium") => ("medium", "medium, not fully assessed"),
        (false, _) => ("not_fully_assessed", "not fully assessed"),
    };
    RiskAssessment {
        risk_level,
        fully_assessed,
        summary,
    }
}

#[derive(Serialize)]
struct RiskHeatmapSection {
    #[serde(flatten)]
    assessment: RiskAssessment,
    total_risk_score: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hot_zones: Vec<RiskZoneEntry>,
}

#[derive(Serialize)]
struct RiskZoneEntry {
    name: String,
    files_touched: usize,
    total_churn: usize,
    max_file_risk: u32,
}

#[derive(Serialize)]
struct SarifSection {
    status: String,
    effective_class: &'static str,
    findings_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    sarif_path: Option<&'static str>,
}

#[derive(Serialize)]
struct SemanticSection {
    findings_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    findings: Vec<SemanticFindingEntry>,
}

#[derive(Serialize)]
struct SemanticFindingEntry {
    rule_id: &'static str,
    severity: &'static str,
    confidence: &'static str,
    title: String,
    description: String,
    evidence_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    evidence: Vec<SemanticEvidenceEntry>,
}

#[derive(Serialize)]
struct SemanticEvidenceEntry {
    file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    role: &'static str,
    snippet: String,
}

#[derive(Serialize)]
struct ConsistencySection {
    consistent: bool,
    checked_fields: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<ConsistencyWarningEntry>,
    /// How many run/check substrate statements were comparable. Emitted even
    /// when nothing disagreed, so "checked and agreed" stays distinguishable
    /// from "nothing could be checked".
    provenance_comparisons: usize,
    /// The IDENTICAL rows `00_summary/PROVENANCE.json` publishes as
    /// `consistency.contradictions` and `00_summary/MERGE_GATE.json` as
    /// `provenance_contradictions`. Always emitted, empty included: a reader who
    /// only has `report.json` must be able to see that the substrate was
    /// cross-checked at all.
    provenance_contradictions: Vec<ProvenanceContradiction>,
}

#[derive(Serialize)]
struct ConsistencyWarningEntry {
    field: String,
    message: String,
    sources: Vec<ConsistencySourceEntry>,
}

#[derive(Serialize)]
struct ConsistencySourceEntry {
    artifact: String,
    value: String,
}

#[derive(Serialize)]
struct Artifacts {
    zip_path: &'static str,
    manifest_path: &'static str,
}

#[derive(Serialize)]
struct UiHints {
    default_hide_globs: Vec<&'static str>,
    default_sort: &'static str,
}

// ---------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------

#[cfg(test)]
fn build_report(input: &ReportInput<'_>) -> Report {
    build_report_for_range(input, None)
}

fn build_report_for_range(
    input: &ReportInput<'_>,
    review_range: Option<&super::review_range::ReviewRange>,
) -> Report {
    let ReportInput {
        config,
        diffs,
        checks,
        resolved_target,
        resolved_bases,
        ctx,
        run_started_at,
        ..
    } = input;

    // `ctx.findings` is already the operator-only list (see
    // `DashboardContext::findings`): informational notes retain general check
    // context but are not SARIF results. Counting it here — rather than
    // re-deriving the set — is what keeps this number comparable with the run
    // history and the previous-run delta, which count the same list.
    let sarif_findings_count = ctx.findings.len();

    let diff_merge_base = super::provenance_bases(diffs, resolved_bases, resolved_target)
        .first()
        .map(|(_, sha)| (*sha).to_owned());
    let requested_base_sha = resolved_bases.first().map(|b| b.commit_id.clone());
    let effective_quality_status = ctx.effective_quality_status();
    let (check_counts, normalized_skipped) = super::summarize_checks(checks, &ctx.skipped_checks);

    // -- meta --
    let meta = Meta {
        generated_at: run_started_at.to_string(),
        tool: ToolMeta {
            name: env!("CARGO_PKG_NAME"),
            version: env!("CARGO_PKG_VERSION").to_string(),
            generator: super::generator_identity::current(),
        },
        repo: config.gh_repo.as_ref().map(|r| RepoMeta {
            full_name: r.clone(),
        }),
        pr_display: super::pr_display(config.pr_number, config.pr_url.as_deref()),
        pr_status: super::pr_identity_status(config),
        pr: config.pr_number.map(|n| PrMeta {
            number: n,
            url: super::sanitize_pr_url(config.pr_url.as_deref()).map(str::to_owned),
        }),
        range: RangeMeta {
            base: resolved_bases.first().map(|b| b.name.clone()),
            requested_base_sha,
            effective_base_sha: diff_merge_base.clone(),
            head: resolved_target.name.clone(),
            head_sha: Some(resolved_target.commit_id.clone()),
            merge_base: diff_merge_base,
        },
    };

    // -- gate --
    let review_caveats = if ctx.review_caveats.is_empty() {
        let mut generated =
            build_review_caveats(&ctx.breaking, &ctx.coverage, sarif_findings_count);
        generated.extend(cargo_audit_review_caveats(input.checks));
        generated
    } else {
        ctx.review_caveats.clone()
    };
    let decision = build_merge_decision_view(
        crate::artifacts::verdict::DecisionAxes {
            policy_allow_merge: ctx.policy_allow_merge,
            quality_pass: ctx.quality_pass,
            recommended_merge: ctx.recommended_merge,
            analysis_status: ctx.analysis_status,
        },
        &ctx.quality_failures,
        &ctx.quality_failure_details,
        &ctx.blocking_issues,
        review_caveats.clone(),
    );
    // Permission is false for both CONDITIONAL and BLOCK; projecting it back
    // into a verdict loses the distinction already derived by the gate.
    let status = ctx.verdict;
    let summary = decision.reason.clone();

    let mut reasons: Vec<GateReason> = Vec::new();
    // A check's own advisory signal (`<name> returned <status>…`) is the same
    // fact as its CHECK_* row. It becomes that row's message instead of a
    // second, unlinked REVIEW_SIGNAL entry.
    let mut merged_caveats: HashSet<usize> = HashSet::new();
    for entry in &ctx.check_gates {
        if entry.class == "FAIL" || entry.class == "INFO" {
            let kind = if entry.class == "FAIL" {
                "CHECK_FAIL"
            } else {
                "CHECK_WARN"
            };
            let own_signal = format!("{} returned ", entry.name);
            let caveat = decision
                .review_caveats
                .iter()
                .enumerate()
                .find(|(idx, caveat)| {
                    !merged_caveats.contains(idx) && caveat.starts_with(&own_signal)
                });
            let message = match caveat {
                Some((idx, caveat)) => {
                    merged_caveats.insert(idx);
                    format!("{caveat} ({})", entry.class)
                }
                None => format!("{} ({})", entry.name, entry.class),
            };
            reasons.push(GateReason {
                kind,
                check_id: Some(entry.id.clone()),
                blocking: entry.blocking,
                message,
            });
        }
    }
    for (idx, caveat) in decision.review_caveats.iter().enumerate() {
        if merged_caveats.contains(&idx) {
            continue;
        }
        reasons.push(GateReason {
            kind: "REVIEW_SIGNAL",
            check_id: None,
            blocking: false,
            message: caveat.clone(),
        });
    }

    let gate = Gate {
        verdict: ctx.verdict,
        analysis_status: ctx.analysis_status,
        merge_recommendation: ctx.merge_recommendation,
        allow_merge: ctx.allow_merge,
        policy_allow_merge: ctx.policy_allow_merge,
        quality_status: effective_quality_status.as_str(),
        quality_pass: ctx.quality_pass,
        recommended_merge: ctx.recommended_merge,
        recommended_label: decision.state.gate_label().to_string(),
        quality_failures: ctx.quality_failures.clone(),
        introduced_quality_failures: ctx.introduced_quality_failures.clone(),
        preexisting_quality_failures: ctx.preexisting_quality_failures.clone(),
        mixed_quality_failures: ctx.mixed_quality_failures.clone(),
        unclassified_quality_failures: ctx.unclassified_quality_failures.clone(),
        quality_failure_details: ctx
            .quality_failure_details
            .iter()
            .map(|detail| GateQualityFailureDetail {
                name: detail.name.clone(),
                classification: detail.classification.as_str(),
                origin: detail.origin.as_str(),
            })
            .collect(),
        policy_mode: ctx.policy_mode.to_string(),
        status,
        summary,
        review_caveats,
        reasons,
        source: "00_summary/MERGE_GATE.json",
    };

    // -- checks --
    let mut seen_report_ids = std::collections::BTreeSet::new();
    let check_entries: Vec<CheckEntry> = checks
        .iter()
        .filter_map(|c| {
            let gate_entry = ctx.check_gates.iter().find(|g| g.name == c.name);
            let id = gate_entry
                .map(|g| g.id.clone())
                .unwrap_or_else(|| crate::check_id::check_id_from_name(&c.name));
            if c.status == CheckStatus::Skipped {
                if !seen_report_ids.insert(id.clone()) {
                    return None;
                }
            } else {
                seen_report_ids.insert(id.clone());
            }
            let blocking = gate_entry.map(|g| g.blocking).unwrap_or(false);

            let status_str = match c.status {
                CheckStatus::Passed => "PASS",
                CheckStatus::Failed => "FAIL",
                CheckStatus::Error => "ERROR",
                CheckStatus::Skipped => "SKIP",
                CheckStatus::Warnings => "WARN",
            };

            let (execution_state, skip_reason) = if c.status == CheckStatus::Skipped {
                let reason = super::skip_reason_from_check(c);
                let reason_lower = reason.to_lowercase();
                let empty_scope = crate::policy::engine::proved_empty_test_scope(c, &reason_lower);
                let state = crate::policy::engine::classify_skip_execution_state(
                    &reason_lower,
                    empty_scope,
                )
                .as_str();
                (state, Some(reason))
            } else {
                ("executed", None)
            };

            let error_excerpt = if matches!(c.status, CheckStatus::Failed | CheckStatus::Error) {
                let excerpt = super::findings::check_failure_excerpt(c);
                (!excerpt.is_empty()).then_some(excerpt)
            } else {
                None
            };

            let (command, cwd, target_sha, tree_state, signatures) =
                if let Some(ref prov) = c.provenance {
                    (
                        Some(prov.command.clone()),
                        Some(prov.cwd.clone()),
                        prov.target_sha.clone(),
                        prov.tree_state.map(|state| state.as_str()),
                        if prov.hard_fail_signatures.is_empty() {
                            None
                        } else {
                            Some(prov.hard_fail_signatures.clone())
                        },
                    )
                } else {
                    (None, None, None, None, None)
                };

            let failed_tests = if id == "cargo_test"
                && matches!(c.status, CheckStatus::Failed | CheckStatus::Error)
            {
                extract_failed_test_names(&c.output)
            } else {
                Vec::new()
            };

            Some(CheckEntry {
                id: id.clone(),
                name: c.name.clone(),
                status: status_str,
                execution_state,
                skip_reason,
                blocking,
                cached: c.cached,
                duration_ms: c.duration.as_millis() as u64,
                command,
                cwd,
                target_sha,
                tree_state,
                error_excerpt,
                signatures,
                finding_stats: if id == "semgrep_scan" {
                    // Semgrep emits JSON; count the `results` array directly so
                    // report.json cannot disagree with the scan log it links to.
                    semgrep_finding_stats_from_output(&c.output)
                } else if id == "pytest" {
                    pytest_finding_stats_from_output(&c.output)
                } else if id == "cargo_audit" {
                    cargo_audit_finding_stats_from_output(&c.output)
                } else {
                    finding_stats_from_output(&c.output)
                },
                failed_tests,
                scope: input.scope.and_then(|scope| scope.report_for_check(c)),
                artifacts: CheckArtifacts {
                    log_path: Some(format!("20_quality/{}.log", id)),
                    result_json_path: Some(format!("20_quality/{}.result.json", id)),
                },
            })
        })
        .collect();

    // -- diff --
    let all_files: Vec<_> = diffs.iter().flat_map(|d| &d.files).collect();
    let total_commits: usize = diffs.iter().map(|d| d.commits.len()).sum();
    let total_adds: usize = all_files.iter().map(|f| f.additions).sum();
    let total_dels: usize = all_files.iter().map(|f| f.deletions).sum();
    let count_renames = all_files
        .iter()
        .filter(|f| f.status == FileStatus::Renamed)
        .count();
    let count_added = all_files
        .iter()
        .filter(|f| f.status == FileStatus::Added)
        .count();
    let count_modified = all_files
        .iter()
        .filter(|f| f.status == FileStatus::Modified)
        .count();
    let count_deleted = all_files
        .iter()
        .filter(|f| f.status == FileStatus::Deleted)
        .count();
    let count_copied = all_files
        .iter()
        .filter(|f| f.status == FileStatus::Copied)
        .count();

    let file_entries: Vec<FileEntry> = all_files
        .iter()
        .map(|f| {
            let churn = f.additions + f.deletions;
            let is_hotspot = churn >= HOTSPOT_THRESHOLD;
            let matched_patch = find_per_file_patch(&f.path, &ctx.per_file_diff_files);

            FileEntry {
                path: f.path.clone(),
                status: match f.status {
                    FileStatus::Added => "A",
                    FileStatus::Modified => "M",
                    FileStatus::Deleted => "D",
                    FileStatus::Renamed => "R",
                    FileStatus::Copied => "C",
                },
                additions: f.additions,
                deletions: f.deletions,
                churn,
                is_hotspot,
                patch_path: matched_patch.map(|name| format!("10_diff/per-file-diffs/{name}")),
            }
        })
        .collect();

    let diff_section = DiffSection {
        stats: ReportDiffStats {
            files_changed: all_files.len(),
            insertions: total_adds,
            deletions: total_dels,
            commits: total_commits,
            renames: count_renames,
            added: count_added,
            modified: count_modified,
            deleted: count_deleted,
            copied: count_copied,
        },
        full_patch_path: "10_diff/full.patch",
        directories: aggregate_directory_entries(&file_entries),
        files: file_entries,
    };

    // -- quality --
    let removed_symbols = ctx
        .breaking
        .iter()
        .filter(|b| matches!(b.kind, BreakingKind::RemovedSymbol { .. }))
        .count();
    let new_env_vars = ctx
        .breaking
        .iter()
        .filter(|b| matches!(b.kind, BreakingKind::NewEnvRequirement { .. }))
        .count();
    let signature_changes = ctx
        .breaking
        .iter()
        .filter(|b| matches!(b.kind, BreakingKind::ChangedSignature { .. }))
        .count();

    // A disabled run is not a broken scanner. `heuristics::run_all`
    // short-circuits to a DEFAULT result when `run_heuristics` is off, and the
    // caller still passes it, so `Some(..)` alone cannot tell "loctree failed"
    // from "loctree was never asked to run". Only the config knows.
    let heuristics_input = input
        .config
        .run_heuristics
        .then_some(input.heuristics)
        .flatten();

    let heuristics_section = match heuristics_input {
        Some(h) => {
            let loctree = h.loctree.as_ref();
            let available = loctree.map(|l| l.available).unwrap_or(false);
            // Loctree can report success while having scanned nothing. Zero
            // counts from a zero-file scan are "not measured", not "clean" —
            // the same rule build_heuristics_gate_check applies to the gate.
            let measured = available && h.summary.total_files > 0;
            HeuristicsSection {
                available,
                status: if measured { "measured" } else { "skipped" },
                skip_reason: if measured {
                    None
                } else if available {
                    Some("loctree scanned no files")
                } else {
                    Some("loctree analysis unavailable")
                },
                total_files: Some(h.summary.total_files),
                dead_exports: measured.then(|| loctree.map_or(0, |l| l.dead_exports.len())),
                cycles: measured.then(|| loctree.map_or(0, |l| l.cycles.len())),
                twins: measured.then(|| loctree.map_or(0, |l| l.twins.exact_twins.len())),
                dead_parrots: measured.then(|| loctree.map_or(0, |l| l.twins.dead_parrots.len())),
                log_path: Some("20_quality/heuristics_loctree.log"),
                analysis_root: h.analysis_root.clone(),
                regression: h.regression.clone(),
            }
        }
        None => HeuristicsSection {
            available: false,
            status: "skipped",
            skip_reason: Some("heuristics not run"),
            total_files: None,
            dead_exports: None,
            cycles: None,
            twins: None,
            dead_parrots: None,
            log_path: None,
            analysis_root: None,
            regression: None,
        },
    };

    let evidence = super::breaking_evidence(
        &ctx.breaking,
        ctx.rust_api_delta.as_ref(),
        ctx.has_api_comparison,
    );
    let rust_counts = ctx.rust_api_delta.as_ref().map(|view| &view.counts);

    let quality = Quality {
        breaking_changes: BreakingSection {
            has_breaking: evidence.known_count > 0,
            status: evidence.status,
            analysis_complete: evidence.analysis_complete,
            rust_status: evidence.rust_status,
            summary: Some(evidence.summary),
            // A Rust API report can exist without a breaking finding. Link the
            // emitted artifact, rather than inferring its presence from severity.
            md_path: input
                .dir
                .join("20_quality/BREAKING_CHANGES.md")
                .is_file()
                .then_some("20_quality/BREAKING_CHANGES.md"),
            removed_public_symbols_count: removed_symbols
                + rust_counts.map_or(0, |counts| counts.removed),
            signature_changes_count: signature_changes
                + rust_counts.map_or(0, |counts| counts.changed),
            new_env_vars_count: new_env_vars,
            relocated_count: ctx
                .breaking
                .iter()
                .filter(|finding| matches!(finding.kind, BreakingKind::RelocatedSymbol { .. }))
                .count()
                + rust_counts.map_or(0, |counts| counts.relocated),
            visibility_changed_count: rust_counts.map_or(0, |counts| counts.visibility_changed),
            unknown_count: rust_counts.map_or(0, |counts| counts.unknown),
            rust_api_delta: ctx.rust_api_delta.clone(),
        },
        coverage: CoverageSection {
            evidence: super::coverage_evidence(&ctx.coverage),
            // 0/0 must serialize as null + measured:false, never as a 1.0 that
            // downstream renders as "100% coverage".
            heuristic_ratio: (ctx.coverage.total_source > 0)
                .then(|| ctx.coverage.covered_count as f64 / ctx.coverage.total_source as f64),
            measured: ctx.coverage.total_source > 0,
            not_measured_reason: (ctx.coverage.total_source == 0)
                .then_some("no changed source files to evaluate"),
            matched: ctx.coverage.covered_count,
            total: ctx.coverage.total_source,
            txt_path: "20_quality/coverage-delta.txt",
            changed_tests_path: "30_context/changed-tests.txt",
        },
        sarif: SarifSection {
            status: input.inline_status.to_string(),
            effective_class: input.inline_effective_class,
            findings_count: sarif_findings_count,
            sarif_path: if sarif_findings_count == 0 {
                None
            } else {
                Some("30_context/INLINE_FINDINGS.sarif")
            },
        },
        heuristics: heuristics_section,
        risk_heatmap: {
            let heatmap = compute_risk_heatmap(diffs, &ctx.risk_scores);
            RiskHeatmapSection {
                assessment: assess_risk(input, heatmap.risk_level),
                total_risk_score: heatmap.total_risk_score,
                hot_zones: heatmap
                    .zones
                    .into_iter()
                    .map(|zone| RiskZoneEntry {
                        name: zone.name.to_string(),
                        files_touched: zone.files_touched,
                        total_churn: zone.total_churn,
                        max_file_risk: zone.max_file_risk,
                    })
                    .collect(),
            }
        },
        semantic_findings: {
            let findings = detect_orphaned_resource_delete(diffs);
            SemanticSection {
                findings_count: findings.len(),
                findings: findings
                    .into_iter()
                    .map(|finding| SemanticFindingEntry {
                        rule_id: finding.rule_id,
                        severity: finding.severity,
                        confidence: finding.confidence,
                        title: finding.title,
                        description: finding.description,
                        evidence_count: finding.evidence.len(),
                        evidence: finding
                            .evidence
                            .into_iter()
                            .map(|item| SemanticEvidenceEntry {
                                file: item.file,
                                line: item.line,
                                role: item.role,
                                snippet: item.snippet,
                            })
                            .collect(),
                    })
                    .collect(),
            }
        },
        consistency: {
            // report.json is not on disk yet (it is being built here), but
            // MERGE_GATE.json and INLINE_FINDINGS.sarif already are. Compare the
            // serialized gate/SARIF counters against the in-memory values this
            // report is about to write — a mismatch means MERGE_GATE diverged
            // from the report (the b1697d4 class). Pairing a value with itself,
            // as before, could never catch a mismatch.
            let disk = read_disk_artifact_counters(input.dir);
            let mut consistency = ArtifactCounters {
                // `report.json` is not on disk yet, so leave diff-vs-report
                // file/commit counts unset here rather than self-comparing
                // `all_files.len()` / `total_commits` against `diff_section.stats`
                // built from the same slice; `CONSISTENCY_CHECK.json` runs right
                // after `report.json` is written and independently checks both
                // against the serialized file on disk.
                files_changed_diff: None,
                files_changed_report: None,
                findings_count_sarif: disk.findings_count_sarif,
                findings_count_gate: disk.findings_count_gate,
                findings_count_report: Some(sarif_findings_count),
                breaking_count_signal: None,
                breaking_count_report: None,
                executed_checks_gate: disk.executed_checks_gate,
                executed_checks_report: Some(check_counts.executed),
                skipped_checks_gate: disk.skipped_checks_gate,
                skipped_checks_report: Some(check_counts.skipped),
                commit_count_diff: None,
                commit_count_report: None,
                verdict_gate: disk.verdict_gate,
                verdict_report: Some(ctx.verdict.to_string()),
                inline_status_gate: disk.inline_status_gate,
                inline_status_report: Some(input.inline_status.to_string()),
                inline_effective_class_gate: disk.inline_effective_class_gate,
                inline_effective_class_report: Some(input.inline_effective_class.to_string()),
                quality_pass_gate: disk.quality_pass_gate,
                quality_pass_report: Some(ctx.quality_pass),
                quality_status_gate: disk.quality_status_gate,
                quality_status_report: Some(effective_quality_status.as_str().to_string()),
            }
            .check_consistency();
            // Semantics, not just counters — and the SAME fold
            // `CONSISTENCY_CHECK.json` applies. Counter parity cannot see a pack
            // whose run-level substrate and per-check substrate describe
            // different trees, so before this, `report.json` could publish
            // `consistent: true` for the very run `CONSISTENCY_CHECK.json`
            // called inconsistent: one fact, two values.
            consistency.merge_provenance(input.provenance);
            // The same checklist fold `CONSISTENCY_CHECK.json` applies, against
            // the in-memory statuses this report is about to serialize (every
            // one readable, hence no unreadable entries).
            let check_outcomes: Vec<_> = input
                .checks
                .iter()
                .map(|c| {
                    (
                        c.name.clone(),
                        crate::artifacts::ChecklistCheckOutcome::from_status(c.status, c.cached),
                    )
                })
                .collect();
            consistency.merge_pr_checklist(
                disk.pr_checklist.as_deref(),
                disk.pr_checklist_unreadable,
                Some(&check_outcomes),
                0,
                "report.json",
            );
            let in_memory_coverage_report =
                crate::artifacts::signal::DiskCoverageReport {
                    matched: ctx.coverage.covered_count,
                    total: ctx.coverage.total_source,
                    measured: Some(ctx.coverage.total_source > 0),
                    heuristic_ratio: Some((ctx.coverage.total_source > 0).then(|| {
                        ctx.coverage.covered_count as f64 / ctx.coverage.total_source as f64
                    })),
                    ratio_or_measured_malformed: false,
                    pct: ctx.coverage.pct,
                    untested_code_count: input.regression.map(|(r, _)| r.tests.untested_code_count),
                };
            consistency.merge_coverage_consistency(
                disk.coverage_delta_disk.as_ref(),
                disk.coverage_delta_unreadable,
                Some(&in_memory_coverage_report),
                false,
                disk.pr_review_coverage.as_ref(),
                disk.review_summary_coverage.as_ref(),
            );

            ConsistencySection {
                consistent: consistency.consistent,
                checked_fields: consistency.checked_fields,
                provenance_comparisons: input.provenance.comparisons,
                provenance_contradictions: input.provenance.contradictions.clone(),
                warnings: consistency
                    .warnings
                    .into_iter()
                    .map(|warning| ConsistencyWarningEntry {
                        field: warning.field,
                        message: warning.message,
                        sources: warning
                            .sources
                            .into_iter()
                            .map(|source| ConsistencySourceEntry {
                                artifact: source.artifact,
                                value: source.value,
                            })
                            .collect(),
                    })
                    .collect(),
            }
        },
    };

    // -- artifacts --
    let artifacts = Artifacts {
        zip_path: "artifacts.zip",
        manifest_path: "00_summary/MANIFEST.json",
    };

    // -- ui_hints --
    let ui_hints = Some(UiHints {
        default_hide_globs: vec![
            "**/Cargo.lock",
            "**/package-lock.json",
            "**/yarn.lock",
            "**/pnpm-lock.yaml",
        ],
        default_sort: "CHURN_DESC",
    });

    let checks_skipped: Vec<SkippedCheckEntry> = normalized_skipped
        .into_iter()
        .map(|s| SkippedCheckEntry {
            id: s.id,
            name: s.name,
            reason: s.reason,
            execution_state: s.execution_state,
        })
        .collect();

    let ownership: Vec<OwnershipMapEntry> = ctx
        .ownership_map
        .iter()
        .map(|(path, owner)| OwnershipMapEntry {
            path: path.clone(),
            owner: owner.clone(),
        })
        .collect();

    Report {
        review_range: review_range.cloned().unwrap_or_else(|| {
            super::review_range::ReviewRange::assess(
                config,
                false,
                resolved_target,
                resolved_bases,
                diffs,
            )
        }),
        // 3.0: `quality.breaking_changes.md_path` is nullable and
        // `gate.status` carries the canonical
        // PASS/CONDITIONAL/BLOCK verdict. Readers must migrate from 2.0.
        // 3.1: check rows may carry the additive `scope` object — how much of
        // that check's suite the run decided had to execute, and why. Additive
        // only; a 3.0 reader loses the field and nothing else.
        // 3.2: additive evidence kind/security scope and previous-run provenance.
        schema_version: "3.2",
        meta,
        gate,
        decision_readout: super::build_decision_readout(
            ctx.allow_merge,
            &ctx.quality_failures,
            &ctx.quality_failure_details,
        ),
        checks: check_entries,
        checks_skipped,
        checks_summary: check_counts,
        diff: diff_section,
        quality,
        ownership,
        regression: input
            .regression
            .map(|(r, loops)| super::regression_artifact(r, input.coverage_history, loops)),
        security_scope: crate::checks::security_scope::recorded(
            config,
            checks,
            &ctx.skipped_checks,
        ),
        loctree_evidence: super::loctree_evidence(heuristics_input),
        artifacts,
        ui_hints,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::signal::{BreakingFinding, BreakingKind, BreakingRisk};

    fn file_entry(path: &str, additions: usize, deletions: usize) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            status: "M",
            additions,
            deletions,
            churn: additions + deletions,
            is_hotspot: additions + deletions >= HOTSPOT_THRESHOLD,
            patch_path: None,
        }
    }

    #[test]
    fn aggregates_diff_stats_per_directory_and_sorts_by_churn() {
        let entries = vec![
            file_entry("src/services/audio/chunker.rs", 10, 3),
            file_entry("src/services/audio/pipeline.rs", 4, 2),
            file_entry("src/ui/mod.rs", 6, 1),
            file_entry("Cargo.toml", 2, 0),
        ];

        let directories = aggregate_directory_entries(&entries);

        assert_eq!(
            directories,
            vec![
                DirEntry {
                    path: "src/services/audio".to_string(),
                    files_changed: 2,
                    insertions: 14,
                    deletions: 5,
                    churn: 19,
                },
                DirEntry {
                    path: "src/ui".to_string(),
                    files_changed: 1,
                    insertions: 6,
                    deletions: 1,
                    churn: 7,
                },
                DirEntry {
                    path: ".".to_string(),
                    files_changed: 1,
                    insertions: 2,
                    deletions: 0,
                    churn: 2,
                },
            ]
        );
    }

    #[test]
    fn annotates_generated_path_findings_without_filtering_real_ones() {
        let output = "\
src/lib.rs:10:5 warning real finding\n\
target/debug/build/foo.rs:1:1 warning generated\n\
dist/app.js:3:1 error bundled\n\
Compiling prview v0.1.0\n";

        let stats = finding_stats_from_output(output).expect("expected finding stats");

        assert_eq!(
            stats,
            FindingStats {
                total_findings: 3,
                real_findings: 1,
                generated_path_findings: 2,
                generated_paths_matched: vec!["dist/".to_string(), "target/".to_string()],
            }
        );
    }

    #[test]
    fn pytest_stats_count_diagnostics_instead_of_progress_paths() {
        let progress = "===== test session starts =====\n\
            tests/test_parser.py::test_failed_setup_is_reported PASSED [ 25%]\n\
            tests/test_parser.py::test_error[2026-02-30T00:00:00Z] PASSED [ 25%]\n";
        assert_eq!(pytest_finding_stats_from_output(progress), None);

        let failures = format!(
            "{progress}===== FAILURES =====\n\
            _____ test_real_failure _____\n\
            E   AssertionError: incorrect value\n\
            tests/test_parser.py:42: AssertionError\n\
            ===== short test summary info =====\n\
            FAILED tests/test_parser.py::test_real_failure\n"
        );
        let stats = pytest_finding_stats_from_output(&failures).expect("one diagnostic");
        assert_eq!(stats.total_findings, 1);
        assert_eq!(stats.real_findings, 1);
        assert_eq!(stats.generated_path_findings, 0);
    }

    #[test]
    fn semgrep_stats_count_results_array_not_json_noise() {
        // results:[] with PartialParsing errors must report ZERO findings, not
        // phantom counts scraped from `line`/`col` offsets in the error spans.
        let output = r#"{"version":"1.135.0","results":[],"errors":[{"code":3,"level":"warn","type":["PartialParsing",[{"path":"app/x.rs","start":{"line":394,"col":19,"offset":0}}]],"message":"Syntax error"}]}
"#;
        assert_eq!(semgrep_finding_stats_from_output(output), None);
        // The generic heuristic over-counts the same blob, proving the bug the
        // dedicated parser fixes.
        assert!(finding_stats_from_output(output).is_some());
    }

    #[test]
    fn semgrep_stats_count_real_results() {
        let output = r#"{"results":[{"check_id":"r1","path":"src/a.rs"},{"check_id":"r2","path":"target/gen.rs"}],"errors":[]}"#;
        let stats = semgrep_finding_stats_from_output(output).expect("expected stats");
        assert_eq!(stats.total_findings, 2);
        assert_eq!(stats.real_findings, 1);
        assert_eq!(stats.generated_path_findings, 1);
    }

    #[test]
    fn semgrep_stats_survive_trailing_stderr_after_json() {
        // PR #12 review #19: stdout JSON followed by a stderr warning (the two
        // streams are concatenated before we see them) must not drop findings.
        // A plain from_str over the whole blob would reject the trailing line
        // and silently report zero.
        let output = "{\"results\":[{\"check_id\":\"r1\",\"path\":\"src/a.rs\"}],\"errors\":[]}\n\
A new version of Semgrep is available. See https://semgrep.dev for details.\n";
        let stats = semgrep_finding_stats_from_output(output).expect("expected stats");
        assert_eq!(stats.total_findings, 1);
        assert_eq!(stats.real_findings, 1);
    }

    #[test]
    fn skips_annotation_when_output_has_no_path_like_findings() {
        let output = "\
Running cargo check\n\
Finished dev [unoptimized + debuginfo] target(s) in 0.34s\n";

        assert_eq!(finding_stats_from_output(output), None);
    }

    #[test]
    fn ignores_path_lines_without_finding_signal() {
        let output = "\
cwd: /Users/dev/Git/myapp\n\
log file: /tmp/eslint.log\n";

        assert_eq!(finding_stats_from_output(output), None);
    }

    #[test]
    fn a_checks_own_signal_is_its_gate_reason_not_a_second_entry() {
        use crate::artifacts::signal::CoverageDelta;
        use crate::artifacts::{CheckGateEntry, DashboardContext};
        use crate::checks::CheckResult;
        use crate::cli::ExecutionMode;
        use crate::config::test_config;
        use crate::git::ResolvedRef;
        use std::time::Duration;

        let mut config = test_config();
        config.execution_mode = ExecutionMode::Standard;

        let checks = vec![CheckResult {
            name: "Cargo test".to_string(),
            status: CheckStatus::Failed,
            duration: Duration::from_secs(1),
            output: "\
thread 'tests::bad' panicked at src/lib.rs:42:5:
assertion failed
test tests::bad ... FAILED

failures:

---- tests::bad stdout ----

failures:
    tests::bad

test result: FAILED. 0 passed; 1 failed
"
            .to_string(),
            cached: false,
            provenance: None,
        }];

        let ctx = DashboardContext {
            has_api_comparison: true,
            risk_inputs_complete: true,
            verdict: "BLOCK",
            analysis_status: crate::policy::engine::AnalysisStatus::Complete,
            merge_recommendation: crate::policy::engine::MergeRecommendation::Block,
            allow_merge: false,
            quality_status: crate::artifacts::QualityEvaluationStatus::Failed,
            quality_pass: false,
            policy_allow_merge: true,
            recommended_merge: false,
            review_caveats: vec![
                "Cargo test returned failed".to_string(),
                "heuristics_loctree returned warnings (whole-repository structural signal)"
                    .to_string(),
                "3 inline findings".to_string(),
            ],
            quality_failures: vec!["Cargo test".to_string()],
            introduced_quality_failures: vec![],
            preexisting_quality_failures: vec![],
            mixed_quality_failures: vec![],
            unclassified_quality_failures: vec![],
            quality_failure_details: vec![],
            policy_mode: "warn",
            blocking_issues: vec![],
            check_gates: vec![
                CheckGateEntry {
                    name: "Cargo test".to_string(),
                    id: "cargo_test".to_string(),
                    blocking: false,
                    class: "FAIL",
                    severity: "warn",
                },
                CheckGateEntry {
                    name: "heuristics_loctree".to_string(),
                    id: "heuristics_loctree".to_string(),
                    blocking: false,
                    class: "INFO",
                    severity: "warn",
                },
            ],
            breaking: vec![],
            rust_api_delta: None,
            coverage: CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            findings: vec![],
            per_file_diff_files: vec![],
            skipped_checks: vec![],
            previous_run: None,
            run_history: vec![],
            flaky_scores: vec![],
            lint_metrics: vec![],
            ownership_map: vec![],
            risk_scores: vec![],
            i18n_delta: None,
        };
        let target = ResolvedRef {
            name: "feature/report".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: false,
        };
        let base = ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        };
        let bases = vec![base];

        let tmp = tempfile::tempdir().expect("tempdir");
        let input = ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &checks,
            resolved_target: &target,
            resolved_bases: &bases,
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-03-09T00:00:00Z",
            heuristics: None,
            regression: None,
            coverage_history: None,
            scope: None,
            provenance: &ProvenanceConsistency::default(),
        };

        let report = build_report(&input);
        let json = serde_json::to_value(&report).expect("serialize report");
        let reasons: Vec<(String, String)> = json["gate"]["reasons"]
            .as_array()
            .expect("reasons")
            .iter()
            .map(|reason| {
                (
                    reason["kind"].as_str().unwrap().to_string(),
                    reason["message"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            reasons,
            vec![
                (
                    "CHECK_FAIL".to_string(),
                    "Cargo test returned failed (FAIL)".to_string()
                ),
                (
                    "CHECK_WARN".to_string(),
                    "heuristics_loctree returned warnings (whole-repository structural signal) (INFO)"
                        .to_string()
                ),
                ("REVIEW_SIGNAL".to_string(), "3 inline findings".to_string()),
            ]
        );
        // The decision keeps every caveat; only the reason list is deduplicated.
        assert_eq!(
            json["gate"]["review_caveats"].as_array().map(Vec::len),
            Some(3)
        );
    }

    #[test]
    fn report_includes_failed_tests_for_cargo_test_entries() {
        use crate::artifacts::signal::CoverageDelta;
        use crate::artifacts::{CheckGateEntry, DashboardContext};
        use crate::checks::CheckResult;
        use crate::cli::ExecutionMode;
        use crate::config::test_config;
        use crate::git::ResolvedRef;
        use std::time::Duration;

        let mut config = test_config();
        config.execution_mode = ExecutionMode::Standard;

        config.pr_number = Some(42);
        config.pr_url = None;

        let checks = vec![CheckResult {
            name: "Cargo test".to_string(),
            status: CheckStatus::Failed,
            duration: Duration::from_secs(1),
            output: "\
thread 'tests::bad' panicked at src/lib.rs:42:5:
assertion failed
test tests::bad ... FAILED

failures:

---- tests::bad stdout ----

failures:
    tests::bad

test result: FAILED. 0 passed; 1 failed
"
            .to_string(),
            cached: false,
            provenance: None,
        }];

        let ctx = DashboardContext {
            has_api_comparison: true,
            risk_inputs_complete: true,
            verdict: "BLOCK",
            analysis_status: crate::policy::engine::AnalysisStatus::Complete,
            merge_recommendation: crate::policy::engine::MergeRecommendation::Block,
            allow_merge: false,
            quality_status: crate::artifacts::QualityEvaluationStatus::Failed,
            quality_pass: false,
            policy_allow_merge: true,
            recommended_merge: false,
            review_caveats: vec![],
            quality_failures: vec!["Cargo test".to_string()],
            introduced_quality_failures: vec![],
            preexisting_quality_failures: vec![],
            mixed_quality_failures: vec![],
            unclassified_quality_failures: vec![],
            quality_failure_details: vec![],
            policy_mode: "warn",
            blocking_issues: vec![],
            check_gates: vec![CheckGateEntry {
                name: "Cargo test".to_string(),
                id: "cargo_test".to_string(),
                blocking: false,
                class: "FAIL",
                severity: "warn",
            }],
            breaking: vec![],
            rust_api_delta: None,
            coverage: CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            findings: vec![],
            per_file_diff_files: vec![],
            skipped_checks: vec![],
            previous_run: None,
            run_history: vec![],
            flaky_scores: vec![],
            lint_metrics: vec![],
            ownership_map: vec![],
            risk_scores: vec![],
            i18n_delta: None,
        };
        let target = ResolvedRef {
            name: "feature/report".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: false,
        };
        let base = ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        };
        let bases = vec![base];

        let tmp = tempfile::tempdir().expect("tempdir");
        let input = ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &checks,
            resolved_target: &target,
            resolved_bases: &bases,
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-03-09T00:00:00Z",
            heuristics: None,
            regression: None,
            coverage_history: None,
            scope: None,
            provenance: &ProvenanceConsistency::default(),
        };

        let report = build_report(&input);
        let json = serde_json::to_value(&report).expect("serialize report");
        assert_eq!(json["meta"]["pr_status"], "provided_number");
        assert_eq!(json["meta"]["pr_display"], "42");
        assert_eq!(json["meta"]["pr"]["number"], 42);
        assert_eq!(
            assess_risk(&input, "high").summary,
            "high, not fully assessed"
        );
        let entry = json["checks"]
            .as_array()
            .and_then(|checks| checks.first())
            .expect("first check");

        assert_eq!(
            entry["failed_tests"].as_array(),
            Some(&vec![serde_json::Value::String("tests::bad".to_string())])
        );

        // Exercise the serialized report path as well as the parser. A
        // progress-only process failure has no source findings, while a real
        // assertion retains its evidence and location after startup noise.
        for (output, has_diagnostic) in [
            (
                "===== test session starts =====\n\
                 tests/test_parser.py::test_failed_setup_is_reported PASSED [ 25%]\n\
                 tests/test_parser.py::test_error[2026-02-30T00:00:00Z] PASSED [ 25%]\n",
                false,
            ),
            (
                "===== test session starts =====\n\
                 tests/test_parser.py::test_failed_setup_is_reported PASSED\n\
                 ===== FAILURES =====\n\
                 _____ test_real_failure _____\n\
                 E   AssertionError: incorrect value\n\
                 tests/test_parser.py:42: AssertionError\n",
                true,
            ),
        ] {
            let pytest_checks = [CheckResult {
                name: "Pytest".to_string(),
                status: CheckStatus::Failed,
                duration: Duration::ZERO,
                output: output.to_string(),
                cached: false,
                provenance: None,
            }];
            let pytest_input = ReportInput {
                checks: &pytest_checks,
                ..input
            };
            let payload = serde_json::to_value(build_report(&pytest_input)).expect("report JSON");
            let entry = &payload["checks"][0];
            assert_eq!(entry["status"], "FAIL");
            let excerpt = entry["error_excerpt"].as_str().expect("failure context");
            assert!(!excerpt.contains("PASSED"));
            assert!(!excerpt.contains("test session starts"));
            if has_diagnostic {
                assert!(excerpt.contains("tests/test_parser.py:42"));
                assert!(excerpt.contains("AssertionError: incorrect value"));
                assert_eq!(entry["finding_stats"]["real_findings"], 1);
            } else {
                assert!(excerpt.contains("cause is unknown"));
                assert!(entry.get("finding_stats").is_none());
            }
        }
    }

    /// Schema 3.1: a check row that owns an ecosystem's test scope publishes
    /// how much of that suite the run decided had to execute, and why. A check
    /// with no test suite to narrow carries nothing — an empty scope object on
    /// Clippy would invite a reader to think a scope decision applied to it.
    #[test]
    fn report_publishes_the_test_scope_on_the_checks_that_own_one() {
        use crate::artifacts::DashboardContext;
        use crate::artifacts::signal::CoverageDelta;
        use crate::checks::CheckResult;
        use crate::checks::scope::{ScopeDecision, ScopeDecisions};
        use crate::cli::ExecutionMode;
        use crate::config::test_config;
        use crate::git::ResolvedRef;
        use std::time::Duration;

        let mut config = test_config();
        config.execution_mode = ExecutionMode::Standard;

        let checks = ["Cargo test", "Clippy"].map(|name| CheckResult {
            name: name.to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: None,
        });
        let ctx = DashboardContext {
            has_api_comparison: true,
            risk_inputs_complete: true,
            verdict: "PASS",
            analysis_status: crate::policy::engine::AnalysisStatus::Complete,
            merge_recommendation: crate::policy::engine::MergeRecommendation::Approve,
            allow_merge: true,
            quality_status: crate::artifacts::QualityEvaluationStatus::Passed,
            quality_pass: true,
            policy_allow_merge: true,
            recommended_merge: true,
            review_caveats: vec![],
            quality_failures: vec![],
            introduced_quality_failures: vec![],
            preexisting_quality_failures: vec![],
            mixed_quality_failures: vec![],
            unclassified_quality_failures: vec![],
            quality_failure_details: vec![],
            policy_mode: "warn",
            blocking_issues: vec![],
            check_gates: vec![],
            breaking: vec![],
            rust_api_delta: None,
            coverage: CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            findings: vec![],
            per_file_diff_files: vec![],
            skipped_checks: vec![],
            previous_run: None,
            run_history: vec![],
            flaky_scores: vec![],
            lint_metrics: vec![],
            ownership_map: vec![],
            risk_scores: vec![],
            i18n_delta: None,
        };
        let target = ResolvedRef {
            name: "feature/scope".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: false,
        };
        let bases = vec![ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        }];
        let scope = ScopeDecisions {
            cargo: ScopeDecision::Full {
                reason: "manifest or lockfile changed: Cargo.lock".to_string(),
                inputs: Some(3),
            },
            vitest: ScopeDecision::Full {
                reason: "no JavaScript or TypeScript source detected".to_string(),
                inputs: Some(3),
            },
            non_participating: vec![crate::checks::scope::NonParticipatingPath {
                path: "CHANGELOG.md".to_string(),
                rule: "root-changelog".to_string(),
            }],
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let report = build_report(&ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &checks,
            resolved_target: &target,
            resolved_bases: &bases,
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-09-15T00:00:00Z",
            heuristics: None,
            regression: None,
            coverage_history: None,
            scope: Some(&scope),
            provenance: &ProvenanceConsistency::default(),
        });
        let json = serde_json::to_value(&report).expect("serialize report");

        assert_eq!(json["schema_version"], "3.2");
        let rows = json["checks"].as_array().expect("check rows");
        let cargo_test = rows
            .iter()
            .find(|row| row["name"] == "Cargo test")
            .expect("cargo test row");
        assert_eq!(cargo_test["scope"]["mode"], "full");
        assert_eq!(
            cargo_test["scope"]["reason"],
            "manifest or lockfile changed: Cargo.lock"
        );
        assert_eq!(
            cargo_test["scope"]["non_participating"][0]["path"],
            "CHANGELOG.md"
        );
        assert_eq!(
            cargo_test["scope"]["non_participating"][0]["rule"],
            "root-changelog"
        );
        let clippy = rows
            .iter()
            .find(|row| row["name"] == "Clippy")
            .expect("clippy row");
        assert!(
            clippy.get("scope").is_none(),
            "a check with no test suite to scope must not claim a scope"
        );
    }

    #[test]
    fn report_gate_serializes_preexisting_quality_failures() {
        use crate::artifacts::signal::CoverageDelta;
        use crate::artifacts::{
            CheckGateEntry, DashboardContext, QualityFailureClass, QualityFailureDetail,
            QualityFailureOrigin,
        };
        use crate::cli::ExecutionMode;
        use crate::config::test_config;
        use crate::git::ResolvedRef;

        let mut config = test_config();
        config.execution_mode = ExecutionMode::Standard;

        // Pre-existing-only failures: quality_pass=true because no new issues
        let ctx = DashboardContext {
            has_api_comparison: true,
            risk_inputs_complete: true,
            verdict: "PASS",
            analysis_status: crate::policy::engine::AnalysisStatus::Complete,
            merge_recommendation: crate::policy::engine::MergeRecommendation::Approve,
            allow_merge: true,
            quality_status: crate::artifacts::QualityEvaluationStatus::Passed,
            quality_pass: true,
            policy_allow_merge: true,
            recommended_merge: true,
            review_caveats: vec![
                "Pre-existing quality failures (not from this diff): ESLint".to_string(),
            ],
            quality_failures: vec!["ESLint".to_string()],
            introduced_quality_failures: vec![],
            preexisting_quality_failures: vec!["ESLint".to_string()],
            mixed_quality_failures: vec![],
            unclassified_quality_failures: vec![],
            quality_failure_details: vec![QualityFailureDetail {
                name: "ESLint".to_string(),
                classification: QualityFailureClass::Preexisting,
                origin: QualityFailureOrigin::Failure,
            }],
            policy_mode: "warn",
            blocking_issues: vec![],
            check_gates: vec![CheckGateEntry {
                name: "ESLint".to_string(),
                id: "eslint".to_string(),
                blocking: false,
                class: "FAIL",
                severity: "warn",
            }],
            breaking: vec![],
            rust_api_delta: None,
            coverage: CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            findings: vec![],
            per_file_diff_files: vec![],
            skipped_checks: vec![],
            previous_run: None,
            run_history: vec![],
            flaky_scores: vec![],
            lint_metrics: vec![],
            ownership_map: vec![],
            risk_scores: vec![],
            i18n_delta: None,
        };
        let target = ResolvedRef {
            name: "feature/report".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: false,
        };
        let base = ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        };
        let bases = vec![base];

        let tmp = tempfile::tempdir().expect("tempdir");
        let input = ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &[],
            resolved_target: &target,
            resolved_bases: &bases,
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-03-09T00:00:00Z",
            heuristics: None,
            regression: None,
            coverage_history: None,
            scope: None,
            provenance: &ProvenanceConsistency::default(),
        };

        let report = build_report(&input);
        let json = serde_json::to_value(&report).expect("serialize report");

        assert_eq!(
            json["gate"]["preexisting_quality_failures"],
            serde_json::json!(["ESLint"])
        );
        assert_eq!(
            json["gate"]["quality_failure_details"][0]["classification"].as_str(),
            Some("pre-existing")
        );
        // quality_pass is true (pre-existing failures don't block)
        assert_eq!(json["gate"]["quality_pass"].as_bool(), Some(true));
        // Summary mentions pre-existing classification
        assert!(
            json["gate"]["summary"]
                .as_str()
                .is_some_and(|summary| summary.contains("1 pre-existing"))
        );
    }

    #[test]
    fn report_gate_names_the_origin_of_every_quality_failure_detail() {
        // Without the origin, `introduced_quality_failures: ["Rustfmt"]` next to
        // `quality_pass: true` reads as a contradiction: the array says the
        // check failed, the flag says it never gated. `MERGE_GATE.json` has
        // named the producing status since schema 2.2; `report.json` carried the
        // same array without it, so the two artifacts of ONE run disagreed about
        // what "failure" meant.
        use crate::artifacts::signal::CoverageDelta;
        use crate::artifacts::{
            CheckGateEntry, DashboardContext, QualityFailureClass, QualityFailureDetail,
            QualityFailureOrigin,
        };
        use crate::cli::ExecutionMode;
        use crate::config::test_config;
        use crate::git::ResolvedRef;

        let mut config = test_config();
        config.execution_mode = ExecutionMode::Standard;

        let ctx = DashboardContext {
            has_api_comparison: true,
            risk_inputs_complete: true,
            verdict: "CONDITIONAL",
            analysis_status: crate::policy::engine::AnalysisStatus::Complete,
            merge_recommendation: crate::policy::engine::MergeRecommendation::ReviewRequired,
            allow_merge: true,
            // A warning-origin entry never fails the quality gate.
            quality_status: crate::artifacts::QualityEvaluationStatus::Passed,
            quality_pass: true,
            policy_allow_merge: true,
            recommended_merge: true,
            review_caveats: vec![],
            quality_failures: vec!["Rustfmt".to_string()],
            introduced_quality_failures: vec!["Rustfmt".to_string()],
            preexisting_quality_failures: vec![],
            mixed_quality_failures: vec![],
            unclassified_quality_failures: vec![],
            quality_failure_details: vec![QualityFailureDetail {
                name: "Rustfmt".to_string(),
                classification: QualityFailureClass::Introduced,
                origin: QualityFailureOrigin::Warning,
            }],
            policy_mode: "warn",
            blocking_issues: vec![],
            check_gates: vec![CheckGateEntry {
                name: "Rustfmt".to_string(),
                id: "rustfmt".to_string(),
                blocking: false,
                class: "WARN",
                severity: "warn",
            }],
            breaking: vec![],
            rust_api_delta: None,
            coverage: CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            findings: vec![],
            per_file_diff_files: vec![],
            skipped_checks: vec![],
            previous_run: None,
            run_history: vec![],
            flaky_scores: vec![],
            lint_metrics: vec![],
            ownership_map: vec![],
            risk_scores: vec![],
            i18n_delta: None,
        };
        let target = ResolvedRef {
            name: "feature/report".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: false,
        };
        let bases = vec![ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        }];

        let tmp = tempfile::tempdir().expect("tempdir");
        let input = ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &[],
            resolved_target: &target,
            resolved_bases: &bases,
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-03-09T00:00:00Z",
            heuristics: None,
            regression: None,
            coverage_history: None,
            scope: None,
            provenance: &ProvenanceConsistency::default(),
        };

        let report = build_report(&input);
        let json = serde_json::to_value(&report).expect("serialize report");

        let detail = &json["gate"]["quality_failure_details"][0];
        assert_eq!(detail["name"].as_str(), Some("Rustfmt"));
        assert_eq!(detail["classification"].as_str(), Some("introduced"));
        assert_eq!(
            detail["origin"].as_str(),
            Some("warning"),
            "report.json must name the status that produced the entry, got: {}",
            json["gate"]["quality_failure_details"]
        );
        assert_eq!(json["gate"]["quality_pass"].as_bool(), Some(true));
        assert_eq!(json["decision_readout"]["introduced_failures"], 0);
        assert!(json["decision_readout"].get("advisory_warnings").is_none());
    }

    #[test]
    fn report_tracks_signature_changes_in_breaking_summary_and_counts() {
        use crate::artifacts::signal::CoverageDelta;
        use crate::artifacts::{CheckGateEntry, DashboardContext};
        use crate::cli::ExecutionMode;
        use crate::config::test_config;
        use crate::git::ResolvedRef;

        let mut config = test_config();
        config.execution_mode = ExecutionMode::Standard;

        let ctx = DashboardContext {
            has_api_comparison: true,
            risk_inputs_complete: true,
            verdict: "BLOCK",
            analysis_status: crate::policy::engine::AnalysisStatus::Complete,
            merge_recommendation: crate::policy::engine::MergeRecommendation::Block,
            allow_merge: false,
            quality_status: crate::artifacts::QualityEvaluationStatus::Failed,
            quality_pass: false,
            policy_allow_merge: true,
            recommended_merge: false,
            review_caveats: vec![],
            quality_failures: vec![],
            introduced_quality_failures: vec![],
            preexisting_quality_failures: vec![],
            mixed_quality_failures: vec![],
            unclassified_quality_failures: vec![],
            quality_failure_details: vec![],
            policy_mode: "warn",
            blocking_issues: vec![],
            check_gates: vec![CheckGateEntry {
                name: "cargo test".to_string(),
                id: "cargo_test".to_string(),
                blocking: false,
                class: "PASS",
                severity: "warn",
            }],
            rust_api_delta: None,
            breaking: vec![
                BreakingFinding {
                    file: "src/lib.rs".to_string(),
                    kind: BreakingKind::RemovedSymbol {
                        symbol_type: "function".to_string(),
                    },
                    line: "- pub fn old_api()".to_string(),
                    risk_level: BreakingRisk::High,
                },
                BreakingFinding {
                    file: "src/lib.rs".to_string(),
                    kind: BreakingKind::ChangedSignature {
                        before: "fn parse(input: &str)".to_string(),
                        after: "fn parse(input: &str, strict: bool)".to_string(),
                    },
                    line: "- fn parse(input: &str)".to_string(),
                    risk_level: BreakingRisk::High,
                },
                BreakingFinding {
                    file: ".env.example".to_string(),
                    kind: BreakingKind::NewEnvRequirement {
                        variable: "NEW_TOKEN".to_string(),
                    },
                    line: "+ NEW_TOKEN=".to_string(),
                    risk_level: BreakingRisk::Medium,
                },
            ],
            coverage: CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            findings: vec![],
            per_file_diff_files: vec![],
            skipped_checks: vec![],
            previous_run: None,
            run_history: vec![],
            flaky_scores: vec![],
            lint_metrics: vec![],
            ownership_map: vec![],
            risk_scores: vec![],
            i18n_delta: None,
        };
        let target = ResolvedRef {
            name: "feature/report".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: false,
        };
        let base = ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        };
        let bases = vec![base];
        let tmp = tempfile::tempdir().expect("tempdir");
        let input = ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &[],
            resolved_target: &target,
            resolved_bases: &bases,
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-03-12T00:00:00Z",
            heuristics: None,
            regression: None,
            coverage_history: None,
            scope: None,
            provenance: &ProvenanceConsistency::default(),
        };

        let report = build_report(&input);
        let json = serde_json::to_value(&report).expect("serialize report");
        let breaking = &json["quality"]["breaking_changes"];

        assert_eq!(breaking["removed_public_symbols_count"].as_u64(), Some(1));
        assert_eq!(breaking["signature_changes_count"].as_u64(), Some(1));
        assert_eq!(breaking["new_env_vars_count"].as_u64(), Some(1));
        let summary = breaking["summary"].as_str().expect("breaking summary");
        assert!(
            summary.contains("1 removed public symbol, 1 signature change, 1 new env requirement")
        );
        assert!(summary.contains("analysis: MEASURED"));
    }

    #[test]
    fn report_uses_unused_symbols_key_for_heuristics_summary() {
        use crate::artifacts::{CheckGateEntry, DashboardContext};
        use crate::cli::ExecutionMode;
        use crate::config::test_config;
        use crate::git::ResolvedRef;
        use crate::heuristics::{
            DeadParrot, HeuristicsResult, HeuristicsSummary, LoctreeAnalysis, TwinsAnalysis,
        };

        let mut config = test_config();
        config.execution_mode = ExecutionMode::Standard;
        // The fixture below is a loctree run that measured 10 files, so the
        // config must be one that actually asked for heuristics.
        config.run_heuristics = true;

        let ctx = DashboardContext {
            has_api_comparison: true,
            risk_inputs_complete: true,
            verdict: "PASS",
            analysis_status: crate::policy::engine::AnalysisStatus::Complete,
            merge_recommendation: crate::policy::engine::MergeRecommendation::Approve,
            allow_merge: true,
            quality_status: crate::artifacts::QualityEvaluationStatus::Passed,
            quality_pass: true,
            policy_allow_merge: true,
            recommended_merge: true,
            review_caveats: vec![],
            quality_failures: vec![],
            introduced_quality_failures: vec![],
            preexisting_quality_failures: vec![],
            mixed_quality_failures: vec![],
            unclassified_quality_failures: vec![],
            quality_failure_details: vec![],
            policy_mode: "warn",
            blocking_issues: vec![],
            check_gates: vec![CheckGateEntry {
                name: "cargo check".to_string(),
                id: "cargo_check".to_string(),
                blocking: false,
                class: "PASS",
                severity: "warn",
            }],
            breaking: vec![],
            rust_api_delta: None,
            coverage: crate::artifacts::signal::CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            findings: vec![],
            per_file_diff_files: vec![],
            skipped_checks: vec![],
            previous_run: None,
            run_history: vec![],
            flaky_scores: vec![],
            lint_metrics: vec![],
            ownership_map: vec![],
            risk_scores: vec![],
            i18n_delta: None,
        };
        let heuristics = HeuristicsResult {
            loctree: Some(LoctreeAnalysis {
                available: true,
                twins: TwinsAnalysis {
                    dead_parrots: vec![
                        DeadParrot {
                            file: "src/lib.rs".to_string(),
                            symbol: "unused_one".to_string(),
                            kind: "function".to_string(),
                            line: 10,
                        },
                        DeadParrot {
                            file: "src/lib.rs".to_string(),
                            symbol: "unused_two".to_string(),
                            kind: "function".to_string(),
                            line: 20,
                        },
                        DeadParrot {
                            file: "src/lib.rs".to_string(),
                            symbol: "unused_three".to_string(),
                            kind: "function".to_string(),
                            line: 30,
                        },
                    ],
                    exact_twins: vec![],
                    total_symbols: 3,
                },
                ..Default::default()
            }),
            summary: HeuristicsSummary {
                dead_exports: 2,
                circular_imports: 1,
                dead_parrots: 3,
                exact_twins: 4,
                total_files: 10,
                total_loc: 100,
            },
            ..Default::default()
        };
        let target = ResolvedRef {
            name: "feature/report".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: false,
        };
        let base = ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        };
        let bases = vec![base];
        let tmp = tempfile::tempdir().expect("tempdir");
        let input = ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &[],
            resolved_target: &target,
            resolved_bases: &bases,
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-03-12T00:00:00Z",
            heuristics: Some(&heuristics),
            regression: None,
            coverage_history: None,
            scope: None,
            provenance: &ProvenanceConsistency::default(),
        };

        let report = build_report(&input);
        let json = serde_json::to_value(&report).expect("serialize report");
        let heuristics_json = &json["quality"]["heuristics"];

        assert_eq!(heuristics_json["unused_symbols"].as_u64(), Some(3));
        assert!(heuristics_json.get("dead_parrots").is_none());
        assert_eq!(heuristics_json["status"].as_str(), Some("measured"));
        assert_eq!(heuristics_json["total_files"].as_u64(), Some(10));
        assert!(heuristics_json.get("skip_reason").is_none());
    }

    // ── SKIP-AS-ZERO regression guards (report.json) ─────────────────────

    /// Minimal DashboardContext for report.json shape assertions.
    fn skip_as_zero_ctx(
        coverage: crate::artifacts::signal::CoverageDelta,
    ) -> crate::artifacts::DashboardContext {
        crate::artifacts::DashboardContext {
            has_api_comparison: true,
            risk_inputs_complete: true,
            verdict: "PASS",
            analysis_status: crate::policy::engine::AnalysisStatus::Complete,
            merge_recommendation: crate::policy::engine::MergeRecommendation::Approve,
            allow_merge: true,
            quality_status: crate::artifacts::QualityEvaluationStatus::Passed,
            quality_pass: true,
            policy_allow_merge: true,
            recommended_merge: true,
            review_caveats: vec![],
            quality_failures: vec![],
            introduced_quality_failures: vec![],
            preexisting_quality_failures: vec![],
            mixed_quality_failures: vec![],
            unclassified_quality_failures: vec![],
            quality_failure_details: vec![],
            policy_mode: "warn",
            blocking_issues: vec![],
            check_gates: vec![],
            rust_api_delta: None,
            breaking: vec![],
            coverage,
            findings: vec![],
            per_file_diff_files: vec![],
            skipped_checks: vec![],
            previous_run: None,
            run_history: vec![],
            flaky_scores: vec![],
            lint_metrics: vec![],
            ownership_map: vec![],
            risk_scores: vec![],
            i18n_delta: None,
        }
    }

    /// `run_heuristics` is the config flag, not a property of `heuristics`:
    /// a disabled run still hands the report a default result, and telling the
    /// two apart is the whole point of the heuristics section's skip reason.
    fn skip_as_zero_report(
        ctx: &crate::artifacts::DashboardContext,
        heuristics: Option<&crate::heuristics::HeuristicsResult>,
        run_heuristics: bool,
    ) -> serde_json::Value {
        let tmp = tempfile::tempdir().expect("tempdir");
        report_with_artifact_dir(ctx, heuristics, run_heuristics, tmp.path())
    }

    fn report_with_artifact_dir(
        ctx: &crate::artifacts::DashboardContext,
        heuristics: Option<&crate::heuristics::HeuristicsResult>,
        run_heuristics: bool,
        dir: &Path,
    ) -> serde_json::Value {
        use crate::cli::ExecutionMode;
        use crate::config::test_config;
        use crate::git::ResolvedRef;

        let mut config = test_config();
        config.execution_mode = ExecutionMode::Standard;
        config.run_heuristics = run_heuristics;
        let target = ResolvedRef {
            name: "feature/skip-as-zero".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: false,
        };
        let bases = vec![ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        }];
        let input = ReportInput {
            dir,
            config: &config,
            diffs: &[],
            checks: &[],
            resolved_target: &target,
            resolved_bases: &bases,
            ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-03-12T00:00:00Z",
            heuristics,
            regression: None,
            coverage_history: None,
            scope: None,
            provenance: &ProvenanceConsistency::default(),
        };
        serde_json::to_value(build_report(&input)).expect("serialize report")
    }

    fn coverage_delta(
        total_source: usize,
        covered_count: usize,
        pct: Option<u32>,
    ) -> crate::artifacts::signal::CoverageDelta {
        crate::artifacts::signal::CoverageDelta {
            total_source,
            covered_count,
            pct,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        }
    }

    fn report_with_general_notes(include_located_failure: bool) -> serde_json::Value {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context_dir = tmp.path().join("30_context");
        let summary_dir = tmp.path().join("00_summary");
        std::fs::create_dir_all(&context_dir).unwrap();
        std::fs::create_dir_all(&summary_dir).unwrap();
        let mut checks = vec![CheckResult {
            name: "heuristics_loctree".into(),
            status: CheckStatus::Warnings,
            duration: std::time::Duration::ZERO,
            output: "9 dead exports; 8 unused symbols".into(),
            cached: false,
            provenance: None,
        }];
        if include_located_failure {
            checks.push(CheckResult {
                name: "Pytest".into(),
                status: CheckStatus::Failed,
                duration: std::time::Duration::ZERO,
                output: "===== FAILURES =====\n_____ test_parser _____\nE   AssertionError: unexpected input\ntests/test_parser.py:42: AssertionError\n".into(),
                cached: false,
                provenance: None,
            });
        }
        let inline = crate::artifacts::findings::generate_inline_findings(
            &context_dir,
            &checks,
            &[],
            None,
            None,
        )
        .expect("generate findings");
        std::fs::write(
            summary_dir.join("MERGE_GATE.json"),
            serde_json::to_string(&serde_json::json!({
                "inline_findings": {"findings_count": inline.findings_count}
            }))
            .unwrap(),
        )
        .unwrap();
        let mut ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        // Build the context the way `build_dashboard_context` does: the
        // operator-finding list, not the raw summary. Copying the unfiltered
        // rows here would make the fixture report a number no production run
        // can produce.
        ctx.findings = crate::artifacts::findings::operator_findings(&inline.dashboard_findings);
        let config = crate::config::test_config();
        let target = ResolvedRef {
            name: "feature/findings".into(),
            commit_id: "deadbeef".into(),
            is_remote: false,
        };
        let report = build_report(&ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &checks,
            resolved_target: &target,
            resolved_bases: &[],
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-09-09T00:00:00Z",
            heuristics: None,
            regression: None,
            coverage_history: None,
            scope: None,
            provenance: &ProvenanceConsistency::default(),
        });
        let report = serde_json::to_value(report).expect("serialize report");

        // `quality.sarif.findings_count` describes the SARIF artifact, so it has
        // to equal the number of results that file actually carries. Notes are
        // canonical evidence about the run, not SARIF results, so they are
        // absent from both sides of this equality.
        let sarif_path = context_dir.join("INLINE_FINDINGS.sarif");
        let emitted: usize = if sarif_path.exists() {
            let sarif: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&sarif_path).expect("read sarif"))
                    .expect("parse sarif");
            sarif["runs"]
                .as_array()
                .map(|runs| {
                    runs.iter()
                        .map(|run| run["results"].as_array().map_or(0, |r| r.len()))
                        .sum()
                })
                .unwrap_or(0)
        } else {
            0
        };
        assert_eq!(
            report["quality"]["sarif"]["findings_count"].as_u64(),
            Some(emitted as u64),
            "the reported count must match the results the SARIF file carries"
        );

        report
    }

    #[test]
    fn report_sarif_note_only_has_no_results_or_missing_artifact_link() {
        let report = report_with_general_notes(false);
        assert_eq!(report["quality"]["sarif"]["findings_count"], 0);
        assert!(report["quality"]["sarif"]["sarif_path"].is_null());
        assert_eq!(report["quality"]["consistency"]["consistent"], true);
        let caveats = report["gate"]["review_caveats"].to_string();
        assert!(!caveats.contains("inline"));
    }

    #[test]
    fn report_sarif_mixed_notes_and_failures_count_only_emitted_results() {
        let report = report_with_general_notes(true);
        assert_eq!(report["quality"]["sarif"]["findings_count"], 1);
        assert_eq!(
            report["quality"]["sarif"]["sarif_path"],
            "30_context/INLINE_FINDINGS.sarif"
        );
        assert_eq!(report["quality"]["consistency"]["consistent"], true);
    }

    #[test]
    fn report_coverage_zero_of_zero_is_null_not_full_ratio() {
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let json = skip_as_zero_report(&ctx, None, false);
        let cov = &json["quality"]["coverage"];

        assert!(
            cov["heuristic_ratio"].is_null(),
            "0/0 must serialize as null, got {:?}",
            cov["heuristic_ratio"]
        );
        assert_eq!(cov["measured"].as_bool(), Some(false));
        assert!(cov["not_measured_reason"].as_str().is_some());
        // Schema compatibility: the counters stay present for existing readers.
        assert_eq!(cov["matched"].as_u64(), Some(0));
        assert_eq!(cov["total"].as_u64(), Some(0));
    }

    #[test]
    fn report_gate_status_preserves_the_canonical_three_state_verdict() {
        for verdict in ["PASS", "CONDITIONAL", "BLOCK"] {
            let mut ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
            ctx.verdict = verdict;
            ctx.allow_merge = verdict == "PASS";
            let report = skip_as_zero_report(&ctx, None, false);
            assert_eq!(report["gate"]["status"], verdict);
            assert_eq!(report["gate"]["status"], report["gate"]["verdict"]);
            assert_eq!(report["gate"]["allow_merge"], verdict == "PASS");
        }
    }

    #[test]
    fn report_schema_version_states_the_nullable_shape() {
        // The unmeasured cut changed `heuristic_ratio` from a plain number to a
        // nullable one, and made the loctree counters omittable. Schema 3.0 also
        // makes the breaking-report path nullable. These are shape
        // changes a strict 1.0 decoder cannot survive, so leaving the stamp at
        // "1.0" makes report.json misdescribe itself — the same class of lie the
        // cut was fixing one level down. MINOR would promise old decoders keep
        // working, which is exactly what stopped being true, so this is a MAJOR.
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let json = skip_as_zero_report(&ctx, None, false);

        assert!(
            json["quality"]["coverage"]["heuristic_ratio"].is_null(),
            "precondition: the nullable shape is what the version must describe"
        );
        assert_eq!(
            json["schema_version"].as_str(),
            Some("3.2"),
            "a nullable field and omittable counters are not an additive change; \
             3.2 adds evidence-scope and previous-run provenance on top of that shape"
        );
        assert!(json["quality"]["breaking_changes"]["md_path"].is_null());
    }

    #[test]
    fn report_links_an_existing_breaking_artifact_without_breaking_findings() {
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("20_quality/BREAKING_CHANGES.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "# Breaking Changes\n\nNo breaking changes.\n").unwrap();
        let json = report_with_artifact_dir(&ctx, None, false, tmp.path());
        assert_eq!(json["quality"]["breaking_changes"]["has_breaking"], false);
        assert_eq!(
            json["quality"]["breaking_changes"]["md_path"],
            "20_quality/BREAKING_CHANGES.md"
        );
    }

    #[test]
    fn report_does_not_link_a_directory_named_like_the_breaking_artifact() {
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("20_quality/BREAKING_CHANGES.md")).unwrap();
        let json = report_with_artifact_dir(&ctx, None, false, tmp.path());
        assert!(json["quality"]["breaking_changes"]["md_path"].is_null());
    }

    #[test]
    fn report_coverage_zero_of_n_stays_a_real_zero_ratio() {
        // 0/3 IS a measurement — it must not be downgraded to "not measured".
        let ctx = skip_as_zero_ctx(coverage_delta(3, 0, Some(0)));
        let json = skip_as_zero_report(&ctx, None, false);
        let cov = &json["quality"]["coverage"];

        assert_eq!(cov["heuristic_ratio"].as_f64(), Some(0.0));
        assert_eq!(cov["measured"].as_bool(), Some(true));
        assert!(cov.get("not_measured_reason").is_none());
        assert_eq!(cov["total"].as_u64(), Some(3));
    }

    #[test]
    fn dogfood_report_names_heuristic_without_claiming_execution_coverage() {
        use crate::artifacts::signal::{CoverageMatchTier, CoveragePair};
        let mut ctx = skip_as_zero_ctx(coverage_delta(3, 2, Some(66)));
        ctx.coverage.covered = vec![CoveragePair {
            src_status: 'M',
            src_path: "src/a.py".into(),
            test_status: 'M',
            test_path: "tests/test_a.py".into(),
            tier: CoverageMatchTier::Low,
        }];
        let json = skip_as_zero_report(&ctx, None, false);
        let cov = &json["quality"]["coverage"];
        assert_eq!(cov["kind"], "source_test_change_match");
        assert_eq!(cov["execution_coverage_measured"], false);
        assert_eq!(cov["weak_match_count"], 1);
        assert_eq!(cov["measured_field_meaning"], "heuristic_evaluated");
        assert_eq!(cov["measured"], true);
        assert_eq!(cov["heuristic_ratio"], 2.0 / 3.0);
        let empty = skip_as_zero_report(&skip_as_zero_ctx(coverage_delta(0, 0, None)), None, false);
        assert_eq!(empty["quality"]["coverage"]["measured"], false);
        assert!(empty["quality"]["coverage"]["heuristic_ratio"].is_null());
        assert_eq!(
            empty["quality"]["coverage"]["execution_coverage_measured"],
            false
        );
    }

    #[test]
    fn report_heuristics_zero_file_scan_is_marked_skipped_without_zero_counts() {
        use crate::heuristics::{HeuristicsResult, HeuristicsSummary, LoctreeAnalysis};

        // Loctree "succeeded" but scanned nothing: the gate already calls this
        // SKIP, so report.json must not emit dead_exports/cycles/twins = 0.
        let heuristics = HeuristicsResult {
            loctree: Some(LoctreeAnalysis {
                available: true,
                ..Default::default()
            }),
            summary: HeuristicsSummary {
                total_files: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let json = skip_as_zero_report(&ctx, Some(&heuristics), true);
        let h = &json["quality"]["heuristics"];

        assert_eq!(h["status"].as_str(), Some("skipped"));
        assert_eq!(h["skip_reason"].as_str(), Some("loctree scanned no files"));
        assert_eq!(h["total_files"].as_u64(), Some(0));
        for key in ["dead_exports", "cycles", "twins", "unused_symbols"] {
            assert!(
                h.get(key).is_none(),
                "{key} must be absent for a zero-file scan, got {:?}",
                h.get(key)
            );
        }
    }

    #[test]
    fn report_risk_requires_complete_analysis_for_low() {
        use crate::heuristics::{HeuristicsResult, HeuristicsSummary, LoctreeAnalysis};
        let measured = HeuristicsResult {
            loctree: Some(LoctreeAnalysis {
                available: true,
                ..Default::default()
            }),
            summary: HeuristicsSummary {
                total_files: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ctx = skip_as_zero_ctx(coverage_delta(1, 1, None));
        let full = skip_as_zero_report(&ctx, Some(&measured), true);
        assert_eq!(full["quality"]["risk_heatmap"]["risk_level"], "low");
        let disabled = skip_as_zero_report(&ctx, Some(&measured), false);
        ctx.analysis_status = crate::policy::engine::AnalysisStatus::Incomplete;
        let partial = skip_as_zero_report(&ctx, Some(&measured), true);
        ctx.analysis_status = crate::policy::engine::AnalysisStatus::Complete;
        ctx.skipped_checks.push(crate::checks::SkippedCheck {
            id: "cargo_test".into(),
            name: "Cargo test".into(),
            reason: "tests disabled".into(),
        });
        let skipped = skip_as_zero_report(&ctx, Some(&measured), true);
        for report in [disabled, partial, skipped] {
            let risk = &report["quality"]["risk_heatmap"];
            assert_eq!(risk["risk_level"], "not_fully_assessed");
            assert_eq!(risk["summary"], "not fully assessed");
            assert_eq!(risk["fully_assessed"], false);
            assert_eq!(risk["total_risk_score"], 0);
        }
    }

    #[test]
    fn report_risk_distinguishes_evidence_gaps_from_adverse_results() {
        use crate::heuristics::{HeuristicsResult, HeuristicsSummary, LoctreeAnalysis};
        use crate::policy::engine::AnalysisStatus;
        let measured = HeuristicsResult {
            loctree: Some(LoctreeAnalysis {
                available: true,
                ..Default::default()
            }),
            summary: HeuristicsSummary {
                total_files: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ctx = skip_as_zero_ctx(coverage_delta(1, 1, None));
        ctx.skipped_checks.push(crate::checks::SkippedCheck {
            id: "pytest".into(),
            name: "Pytest".into(),
            reason: "profile rust".into(),
        });
        let profile = skip_as_zero_report(&ctx, Some(&measured), true);
        assert_eq!(profile["quality"]["risk_heatmap"]["fully_assessed"], true);
        ctx.skipped_checks.clear();
        ctx.analysis_status = AnalysisStatus::Degraded;
        ctx.quality_pass = false;
        ctx.quality_status = crate::artifacts::QualityEvaluationStatus::Failed;
        let failed = skip_as_zero_report(&ctx, Some(&measured), true);
        assert_eq!(failed["quality"]["risk_heatmap"]["fully_assessed"], true);
    }

    #[test]
    fn report_heuristics_disabled_is_not_reported_as_an_unavailable_scanner() {
        use crate::heuristics::HeuristicsResult;

        // What a `--quick` / `--no-heuristics` run actually produces:
        // `heuristics::run_all` short-circuits to a default result and `App::run`
        // still passes it, so the report saw `Some(..)` with no loctree and
        // called the scanner unavailable — a tool failure that never happened.
        // A consumer cannot tell an intentional skip from a broken scanner, and
        // the log path it was handed points at a zero-filled stub.
        let heuristics = HeuristicsResult::default();
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let json = skip_as_zero_report(&ctx, Some(&heuristics), false);
        let h = &json["quality"]["heuristics"];

        assert_eq!(h["available"].as_bool(), Some(false));
        assert_eq!(h["status"].as_str(), Some("skipped"));
        assert_eq!(h["skip_reason"].as_str(), Some("heuristics not run"));
        assert!(
            h.get("log_path").is_none(),
            "a run that never invoked loctree has no loctree log, got {:?}",
            h.get("log_path")
        );
        assert!(
            h.get("total_files").is_none(),
            "a disabled scan measured nothing, got {:?}",
            h.get("total_files")
        );
    }

    #[test]
    fn report_heuristics_not_run_is_marked_skipped() {
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let json = skip_as_zero_report(&ctx, None, false);
        let h = &json["quality"]["heuristics"];

        assert_eq!(h["available"].as_bool(), Some(false));
        assert_eq!(h["status"].as_str(), Some("skipped"));
        assert_eq!(h["skip_reason"].as_str(), Some("heuristics not run"));
        assert!(h.get("total_files").is_none());
        assert!(h.get("dead_exports").is_none());
    }

    #[test]
    fn report_includes_cargo_audit_informational_caveat_when_context_has_none() {
        use crate::artifacts::{CheckGateEntry, DashboardContext};
        use crate::cli::ExecutionMode;
        use crate::config::test_config;
        use crate::git::ResolvedRef;
        use std::time::Duration;

        let mut config = test_config();
        config.execution_mode = ExecutionMode::Standard;

        let checks = vec![CheckResult {
            name: "Cargo audit".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: r#"{"vulnerabilities":{"found":false,"count":0,"list":[]},"warnings":{"unmaintained":[{"kind":"unmaintained","package":{"name":"paste","version":"1.0.15"},"advisory":{"id":"RUSTSEC-2024-0436"}}]}}"#.to_string(),
            cached: false,
            provenance: None,
        }];

        let ctx = DashboardContext {
            has_api_comparison: true,
            risk_inputs_complete: true,
            verdict: "PASS",
            analysis_status: crate::policy::engine::AnalysisStatus::Complete,
            merge_recommendation: crate::policy::engine::MergeRecommendation::Approve,
            allow_merge: true,
            quality_status: crate::artifacts::QualityEvaluationStatus::Passed,
            quality_pass: true,
            policy_allow_merge: true,
            recommended_merge: true,
            review_caveats: vec![],
            quality_failures: vec![],
            introduced_quality_failures: vec![],
            preexisting_quality_failures: vec![],
            mixed_quality_failures: vec![],
            unclassified_quality_failures: vec![],
            quality_failure_details: vec![],
            policy_mode: "warn",
            blocking_issues: vec![],
            check_gates: vec![CheckGateEntry {
                name: "cargo audit".to_string(),
                id: "cargo_audit".to_string(),
                blocking: false,
                class: "PASS",
                severity: "warn",
            }],
            breaking: vec![],
            rust_api_delta: None,
            coverage: crate::artifacts::signal::CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            findings: vec![],
            per_file_diff_files: vec![],
            skipped_checks: vec![],
            previous_run: None,
            run_history: vec![],
            flaky_scores: vec![],
            lint_metrics: vec![],
            ownership_map: vec![],
            risk_scores: vec![],
            i18n_delta: None,
        };
        let target = ResolvedRef {
            name: "feature/report".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: false,
        };
        let base = ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        };
        let bases = vec![base];
        let tmp = tempfile::tempdir().expect("tempdir");
        let input = ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &checks,
            resolved_target: &target,
            resolved_bases: &bases,
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-03-12T00:00:00Z",
            heuristics: None,
            regression: None,
            coverage_history: None,
            scope: None,
            provenance: &ProvenanceConsistency::default(),
        };

        let report = build_report(&input);
        let json = serde_json::to_value(&report).expect("serialize report");
        let caveats = json["gate"]["review_caveats"]
            .as_array()
            .expect("review caveats");

        assert!(caveats.iter().any(|value| {
            value
                .as_str()
                .is_some_and(|text| text.contains("Cargo audit note: 1 informational advisory"))
        }));
        assert!(caveats.iter().any(|value| {
            value
                .as_str()
                .is_some_and(|text| text.contains("paste (unmaintained)"))
        }));
    }
    /// report.json must not call a run consistent that CONSISTENCY_CHECK.json
    /// calls inconsistent. Its counter comparison is narrower than the summary
    /// checker's, so the substrate contradictions have to be folded in here too
    /// — from the SAME value PROVENANCE.json and the gate publish.
    #[test]
    fn report_consistency_publishes_the_pack_provenance_contradictions() {
        use crate::artifacts::signal::detect_provenance_contradictions;
        use crate::checks::{CheckProvenance, TreeState};
        use crate::config::test_config;
        use crate::git::ResolvedRef;
        use std::time::Duration;

        let target_sha = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let checks = vec![CheckResult {
            name: "Cargo clippy".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: Some(CheckProvenance {
                command: "cargo clippy".to_string(),
                tool_version: None,
                cwd: "/repo".to_string(),
                target_sha: Some(target_sha.to_string()),
                // The run froze the operator tree clean below; this row says the
                // opposite about that same tree.
                tree_state: Some(TreeState::LocalDirty),
                exit_code: Some(0),
                started_at: "2026-09-11T10:00:00+02:00".to_string(),
                finished_at: "2026-09-11T10:00:01+02:00".to_string(),
                hard_fail_signatures: Vec::new(),
                cache_key: None,
                executed_scope: None,
            }),
        }];
        let provenance = detect_provenance_contradictions(
            crate::artifacts::signal::RunProvenance {
                target_sha,
                operator_worktree_clean: Some(true),
            },
            &checks,
        );
        assert_eq!(
            provenance.contradictions.len(),
            1,
            "fixture must produce exactly one contradiction"
        );

        let mut config = test_config();
        config.execution_mode = crate::cli::ExecutionMode::Standard;
        config.run_heuristics = true;
        let measured = crate::heuristics::HeuristicsResult {
            loctree: Some(crate::heuristics::LoctreeAnalysis {
                available: true,
                ..Default::default()
            }),
            summary: crate::heuristics::HeuristicsSummary {
                total_files: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let target = ResolvedRef {
            name: "feature/provenance".to_string(),
            commit_id: target_sha.to_string(),
            is_remote: false,
        };
        let bases = vec![ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        }];
        let tmp = tempfile::tempdir().expect("tempdir");
        let input = ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &checks,
            resolved_target: &target,
            resolved_bases: &bases,
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-09-11T00:00:00Z",
            heuristics: Some(&measured),
            regression: None,
            coverage_history: None,
            scope: None,
            provenance: &provenance,
        };

        assert!(!assess_risk(&input, "low").fully_assessed);
        let trusted = ReportInput {
            provenance: &ProvenanceConsistency::default(),
            ..input
        };
        assert!(assess_risk(&trusted, "high").fully_assessed);
        assert_eq!(assess_risk(&trusted, "high").summary, "high");
        let mut filtered = config.clone();
        filtered.tests_pattern = Some("selected".into());
        let filtered_input = ReportInput {
            config: &filtered,
            ..trusted
        };
        assert!(assess_risk(&filtered_input, "low").fully_assessed);
        for (name, expected) in [("Cargo test", false), ("Vitest", false), ("Pytest", true)] {
            let mut rows = checks.clone();
            rows[0].name = name.to_string();
            let scoped = ReportInput {
                checks: &rows,
                ..filtered_input
            };
            assert_eq!(
                assess_risk(&scoped, "low").fully_assessed,
                expected,
                "{name}"
            );
        }
        use crate::cli::ExecutionMode::{Ci, Deep, Standard};
        for (mode, remote, remote_only, tui, expected) in [
            (Deep, false, false, false, true),
            (Ci, false, false, false, true),
            (Deep, true, false, false, false),
            (Ci, false, true, false, false),
            (Standard, true, false, false, true),
            (Standard, true, false, true, false),
            (Standard, false, false, true, true),
        ] {
            let mut cfg = config.clone();
            cfg.execution_mode = mode;
            cfg.remote_mode = remote;
            cfg.remote_only = remote_only;
            cfg.tui_mode = tui;
            let without_baseline = ReportInput {
                config: &cfg,
                ..trusted
            };
            assert_eq!(
                assess_risk(&without_baseline, "low").fully_assessed,
                expected,
                "{mode:?} remote={remote} remote_only={remote_only} tui={tui}"
            );
        }

        let json = serde_json::to_value(build_report(&input)).expect("serialize report");
        let consistency = &json["quality"]["consistency"];

        assert_eq!(
            consistency["consistent"].as_bool(),
            Some(false),
            "a contradicted substrate cannot be published as consistent: {consistency}"
        );
        assert_eq!(
            consistency["provenance_contradictions"],
            serde_json::to_value(&provenance.contradictions).expect("serialize contradictions"),
            "report.json must carry the pack's rows verbatim, not a summary of them"
        );
        assert_eq!(
            consistency["provenance_comparisons"].as_u64(),
            Some(provenance.comparisons as u64)
        );
        assert!(
            consistency["warnings"]
                .as_array()
                .expect("warnings array")
                .iter()
                .any(|warning| warning["message"]
                    .as_str()
                    .is_some_and(|text| text.contains("PROVENANCE_CONTRADICTION"))),
            "the contradiction is also a consistency warning: {consistency}"
        );
    }

    /// The other half of the invariant: a run with nothing to contradict still
    /// SAYS so, rather than omitting the field and leaving "checked and agreed"
    /// indistinguishable from "never checked".
    #[test]
    fn report_consistency_states_an_empty_provenance_cross_check() {
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let json = skip_as_zero_report(&ctx, None, false);
        let consistency = &json["quality"]["consistency"];

        assert_eq!(consistency["consistent"].as_bool(), Some(true));
        assert_eq!(
            consistency["provenance_contradictions"]
                .as_array()
                .expect("contradictions must always be an array")
                .len(),
            0
        );
        assert_eq!(consistency["provenance_comparisons"].as_u64(), Some(0));
    }

    #[test]
    fn review80_report_relocation_count_matches_known_evidence_axis() {
        for rust_relocated in [0, 2] {
            let mut ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
            ctx.breaking.push(super::super::signal::BreakingFinding {
                file: "api.ts".into(),
                kind: BreakingKind::RelocatedSymbol {
                    symbol_type: "function".into(),
                },
                line: "export function moved()".into(),
                risk_level: super::super::signal::BreakingRisk::High,
            });
            ctx.rust_api_delta = Some(api_delta::ApiArtifactView {
                view: api_delta::ApiArtifactViewKind::BreakingChanges,
                analysis_source: "fixture",
                base_revision: "base".into(),
                target_revision: "target".into(),
                counts: api_delta::ApiDeltaCounts {
                    added: 0,
                    removed: 0,
                    changed: 0,
                    relocated: rust_relocated,
                    visibility_changed: 0,
                    unknown: 0,
                },
                findings: vec![],
                diagnostics: vec![],
            });
            let report = skip_as_zero_report(&ctx, None, false);
            let api = &report["quality"]["breaking_changes"];
            assert_eq!(api["relocated_count"], 1 + rust_relocated);
            let total: u64 = [
                "removed_public_symbols_count",
                "signature_changes_count",
                "new_env_vars_count",
                "relocated_count",
                "visibility_changed_count",
            ]
            .into_iter()
            .map(|key| api[key].as_u64().unwrap())
            .sum();
            let evidence = super::super::breaking_evidence(
                &ctx.breaking,
                ctx.rust_api_delta.as_ref(),
                ctx.has_api_comparison,
            );
            assert_eq!(total as usize, evidence.known_count);
        }
    }

    #[test]
    fn report_api_unknown_preserves_known_counts_and_completeness() {
        for (added, removed, unknown) in [(0, 0, 1), (0, 1, 1), (0, 0, 0), (1, 0, 0)] {
            let mut ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
            ctx.rust_api_delta = Some(api_delta::ApiArtifactView {
                view: api_delta::ApiArtifactViewKind::BreakingChanges,
                analysis_source: "fixture",
                base_revision: "base".into(),
                target_revision: "target".into(),
                counts: api_delta::ApiDeltaCounts {
                    added,
                    removed,
                    changed: 0,
                    relocated: 0,
                    visibility_changed: 0,
                    unknown,
                },
                findings: vec![],
                diagnostics: vec![],
            });
            let report = skip_as_zero_report(&ctx, None, false);
            let evidence = &report["quality"]["breaking_changes"];
            assert_eq!(evidence["removed_public_symbols_count"], removed);
            assert_eq!(evidence["unknown_count"], unknown);
            assert_eq!(evidence["has_breaking"], removed > 0);
            assert_eq!(evidence["analysis_complete"], unknown == 0);
            assert_eq!(
                evidence["status"],
                if unknown == 0 { "MEASURED" } else { "UNKNOWN" }
            );
            let summary = evidence["summary"].as_str().unwrap();
            assert!(summary.contains("Structural compatibility-impact observations:"));
            assert!(!summary.contains("Public API structural changes: 0"));
            assert!(summary.contains("unresolved"));
            assert_eq!(evidence["rust_api_delta"]["counts"]["added"], added);
        }
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let report = skip_as_zero_report(&ctx, None, false);
        assert_eq!(
            report["quality"]["breaking_changes"]["rust_status"],
            "NOT_APPLICABLE"
        );
        assert_eq!(report["quality"]["breaking_changes"]["status"], "MEASURED");
    }

    #[test]
    fn report_api_without_comparison_is_not_run_and_preserves_known_counts() {
        let mut ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        ctx.has_api_comparison = false;
        let report = skip_as_zero_report(&ctx, None, false);
        let api = &report["quality"]["breaking_changes"];
        assert_eq!(api["status"], "NOT_RUN");
        assert_eq!(api["analysis_complete"], false);
        assert_eq!(api["rust_status"], "NOT_RUN");
        assert_eq!(api["has_breaking"], false);
        ctx.breaking.push(super::super::signal::BreakingFinding {
            file: "src/api.ts".into(),
            kind: BreakingKind::RemovedSymbol {
                symbol_type: "function".into(),
            },
            line: "export function removed()".into(),
            risk_level: super::super::signal::BreakingRisk::High,
        });
        let report = skip_as_zero_report(&ctx, None, false);
        let api = &report["quality"]["breaking_changes"];
        assert_eq!(api["status"], "NOT_RUN");
        assert_eq!(api["removed_public_symbols_count"], 1);
        assert_eq!(api["has_breaking"], true);
    }

    #[test]
    fn report_change_scoped_empty_test_scope_emits_skipped_and_preserves_guards() {
        use crate::checks::CheckProvenance;
        use crate::checks::scope::{ExecutedScope, NO_TESTS_RELATED_TO_THE_CHANGE};
        use crate::config::test_config;
        use crate::git::ResolvedRef;
        use std::time::Duration;

        let prov = |executed_scope| {
            Some(CheckProvenance {
                command: "cargo test -p core".to_string(),
                tool_version: None,
                cwd: ".".to_string(),
                target_sha: None,
                tree_state: None,
                exit_code: Some(0),
                executed_scope: Some(executed_scope),
                started_at: "2026-12-20T00:00:00Z".to_string(),
                finished_at: "2026-12-20T00:00:01Z".to_string(),
                hard_fail_signatures: vec![],
                cache_key: None,
            })
        };

        let checks = vec![
            CheckResult {
                name: "Cargo test".to_string(),
                status: CheckStatus::Skipped,
                duration: Duration::ZERO,
                output: format!("{NO_TESTS_RELATED_TO_THE_CHANGE} (0 matched)"),
                cached: false,
                provenance: prov(ExecutedScope::ChangeScoped {
                    selected: 0,
                    selector: "-p core".to_string(),
                }),
            },
            CheckResult {
                name: "Clippy".to_string(),
                status: CheckStatus::Skipped,
                duration: Duration::ZERO,
                output: NO_TESTS_RELATED_TO_THE_CHANGE.to_string(),
                cached: false,
                provenance: prov(ExecutedScope::NothingSelected),
            },
        ];

        let config = test_config();
        let ctx = skip_as_zero_ctx(coverage_delta(0, 0, None));
        let target = ResolvedRef {
            name: "feature/scope".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: false,
        };
        let bases = vec![ResolvedRef {
            name: "main".to_string(),
            commit_id: "cafebabe".to_string(),
            is_remote: false,
        }];
        let tmp = tempfile::tempdir().expect("tempdir");

        generate(&ReportInput {
            dir: tmp.path(),
            config: &config,
            diffs: &[],
            checks: &checks,
            resolved_target: &target,
            resolved_bases: &bases,
            ctx: &ctx,
            inline_status: "passed",
            inline_effective_class: "PASS",
            run_started_at: "2026-12-20T00:00:00Z",
            heuristics: None,
            regression: None,
            coverage_history: None,
            provenance: &ProvenanceConsistency::default(),
            scope: None,
        })
        .expect("generate report.json");

        let report: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("report.json")).expect("read report.json"),
        )
        .expect("parse report.json");

        let check_rows = report["checks"].as_array().expect("checks array");
        assert_eq!(check_rows[0]["id"], "cargo_test");
        assert_eq!(check_rows[0]["execution_state"], "skipped");
        assert_eq!(check_rows[1]["id"], "clippy");
        assert_eq!(check_rows[1]["execution_state"], "unknown");

        let skipped_rows = report["checks_skipped"]
            .as_array()
            .expect("checks_skipped array");
        assert_eq!(skipped_rows[0]["id"], "cargo_test");
        assert_eq!(skipped_rows[0]["execution_state"], "skipped");
        assert_eq!(skipped_rows[1]["id"], "clippy");
        assert_eq!(skipped_rows[1]["execution_state"], "unknown");
    }
}
