//! DashboardContext and its sibling view types, plus build_dashboard_context().

use super::*;

/// Delta compared to a previous run (read from `latest/report.json`).
pub(crate) struct PreviousRunDelta {
    pub checks_passed_before: usize,
    pub checks_failed_before: usize,
    pub findings_before: usize,
    /// A count is comparable only when the previous API analysis was complete.
    pub breaking_before: Option<usize>,
    pub quality_pass_before: bool,
    pub quality_status_before: Option<QualityEvaluationStatus>,
}

impl PreviousRunDelta {
    /// Typed previous quality status, falling back to the legacy boolean
    /// `quality_pass_before` for older reports that predate `quality_status`.
    pub(crate) fn effective_quality_status_before(&self) -> QualityEvaluationStatus {
        self.quality_status_before
            .unwrap_or(if self.quality_pass_before {
                QualityEvaluationStatus::Passed
            } else {
                QualityEvaluationStatus::Failed
            })
    }
}

/// A single historical run extracted from a previous report.json.
pub(crate) struct HistoricalRun {
    pub timestamp: String,
    pub checks_passed: usize,
    pub checks_failed: usize,
    pub checks_warned: usize,
    pub quality_pass: bool,
    pub quality_status: Option<QualityEvaluationStatus>,
    pub findings_count: usize,
}

impl HistoricalRun {
    /// Typed historical quality status, falling back to the legacy boolean
    /// `quality_pass` for older reports that predate `quality_status`.
    pub(crate) fn effective_quality_status(&self) -> QualityEvaluationStatus {
        self.quality_status.unwrap_or(if self.quality_pass {
            QualityEvaluationStatus::Passed
        } else {
            QualityEvaluationStatus::Failed
        })
    }
}

/// PRV-204: Flaky score for a single check across historical runs.
///
/// A check is "flaky" if its status flips between pass/warn/fail across runs.
/// Flaky score = transitions / (runs - 1), as a fraction 0.0..1.0.
pub(crate) struct FlakyCheckScore {
    pub check_id: String,
    pub check_name: String,
    /// 0.0 = perfectly stable, 1.0 = flips every run
    pub flaky_score: f64,
    pub total_runs: usize,
    /// Number of status transitions across runs
    pub transitions: usize,
    /// Last N statuses for sparkline (newest first), e.g. ["PASS","FAIL","PASS"]
    pub last_statuses: Vec<String>,
    /// "low" (2-3 runs), "medium" (4-7 runs), "high" (8+ runs)
    pub confidence: &'static str,
}

/// PRV-205: Lint view over the canonical findings of a single lint check.
///
/// Every field here is a regrouping of rows the canonical model already
/// produced — the dashboard neither re-parses check output nor decides the
/// origin of a finding. `in_diff` is the canonical tri-state: `Some(true)` =
/// the tool reported the finding in a file this diff touches (a location
/// signal, not proof the PR introduced it), `Some(false)` = outside the changed
/// files, `None` = the canonical model left the origin unknown.
pub(crate) struct LintMetrics {
    pub check_name: String,
    /// Canonical check status, rendered 1:1 — a skipped or errored check is
    /// never folded into a "no findings" statement.
    pub status: crate::checks::CheckStatus,
    pub findings_in_changed_files: usize,
    pub findings_outside_changed_files: usize,
    pub findings_origin_unknown: usize,
    pub total_findings: usize,
    pub changed_files_with_findings: Vec<String>,
}

/// All extra data the dashboard needs beyond Config/Diff/CheckResult/Heuristics.
pub(crate) struct DashboardContext {
    pub verdict: &'static str,
    pub analysis_status: crate::policy::engine::AnalysisStatus,
    /// Evidence completeness before an adverse result lowers the gate's confidence.
    pub risk_inputs_complete: bool,
    pub merge_recommendation: crate::policy::engine::MergeRecommendation,
    pub allow_merge: bool,
    pub quality_status: QualityEvaluationStatus,
    pub quality_pass: bool,
    pub policy_allow_merge: bool,
    pub recommended_merge: bool,
    pub review_caveats: Vec<String>,
    pub quality_failures: Vec<String>,
    pub introduced_quality_failures: Vec<String>,
    pub preexisting_quality_failures: Vec<String>,
    pub mixed_quality_failures: Vec<String>,
    pub unclassified_quality_failures: Vec<String>,
    pub quality_failure_details: Vec<QualityFailureDetail>,
    pub policy_mode: &'static str,
    pub blocking_issues: Vec<String>,
    pub check_gates: Vec<CheckGateEntry>,
    /// At least one resolved revision comparison, including a valid empty diff.
    pub has_api_comparison: bool,
    pub breaking: Vec<BreakingFinding>,
    pub rust_api_delta: Option<api_delta::ApiArtifactView>,
    pub coverage: CoverageDelta,
    /// Operator findings only — the canonical rows that pass
    /// [`super::findings::is_operator_finding`], filtered exactly once when
    /// this context is built. Populate it with
    /// [`super::findings::operator_findings`]; that is also the set emitted as
    /// SARIF results, so the count cannot describe a file that carries
    /// something else.
    ///
    /// Informational notes (a Cargo audit baseline row, a Loctree repository
    /// summary) are evidence about the run, not diagnostics, and never enter
    /// this list. That matters because the same list feeds three comparable
    /// numbers: `report.json`'s `quality.sarif.findings_count`, the synthetic
    /// current row in the run history, and the previous-run delta. Counting a
    /// note in one of them and not in the others turned an unchanged run into
    /// a worsening trend. Consumers must count this list, never re-filter it
    /// and never fall back to the unfiltered
    /// `InlineFindingsSummary::dashboard_findings`.
    pub findings: Vec<DashboardFinding>,
    pub per_file_diff_files: Vec<String>,
    pub skipped_checks: Vec<crate::checks::SkippedCheck>,
    pub previous_run: Option<PreviousRunDelta>,
    pub run_history: Vec<HistoricalRun>,
    pub flaky_scores: Vec<FlakyCheckScore>,
    pub lint_metrics: Vec<LintMetrics>,
    pub ownership_map: Vec<(String, String)>,
    pub risk_scores: Vec<signal::FileRiskScore>,
    pub i18n_delta: Option<signal::I18nDelta>,
}

impl DashboardContext {
    /// Effective quality status, keeping legacy test fixtures that only flip
    /// `ctx.quality_pass = false` aligned with `Failed`.
    pub(crate) fn effective_quality_status(&self) -> QualityEvaluationStatus {
        if !self.quality_pass && self.quality_status == QualityEvaluationStatus::Passed {
            QualityEvaluationStatus::Failed
        } else {
            self.quality_status
        }
    }
}

pub(crate) fn build_dashboard_context(input: DashboardContextInput<'_>) -> DashboardContext {
    let DashboardContextInput {
        review_range,
        config,
        checks,
        heuristics,
        inline,
        breaking,
        rust_api_delta,
        coverage,
        diff_dir,
        skipped_checks,
        out_dir,
        diffs,
        ownership_map,
        clean_comparison,
        snapshot_integrity,
        provenance,
        scope,
    } = input;
    use crate::policy::engine::{AnalysisStatus, MergeRecommendation, PolicyEngine};

    let engine = PolicyEngine::new(config);
    let policy_summary = engine.evaluate_all(checks, &skipped_checks);

    // THREAD 5: derive the SAME pre-existing-aware effective outcome the merge
    // gate uses, from the SAME shared function, so the dashboard verdict can
    // never contradict MERGE_GATE.json. The classification of which failures are
    // purely pre-existing must be computed before the effective outcome, so it
    // is hoisted here (also reused for quality_pass below).
    let quality_failures =
        build_quality_failure_summary(checks, &inline.dashboard_findings, &clean_comparison);
    let preexisting_quality_failure_names: std::collections::BTreeSet<&str> = quality_failures
        .preexisting_quality_failures
        .iter()
        .map(String::as_str)
        .collect();
    let outcome = compute_effective_policy_outcome(
        &policy_summary.evaluations,
        &preexisting_quality_failure_names,
        inline.cargo_audit.as_ref(),
        clean_comparison.cargo_audit_lock_proof(),
    );

    let mut check_gates = Vec::new();
    let mut blocking_issues = outcome.blocking_issues.clone();
    let mut review_caveats = outcome.advisory_caveats.clone();
    explain_loctree_warnings(&mut review_caveats, heuristics);
    let mut worst_confidence = outcome.worst_confidence;
    let mut worst_merge = outcome.worst_merge;

    for (eval, effective_eval) in policy_summary
        .evaluations
        .iter()
        .zip(&outcome.effective_evals)
    {
        check_gates.push(CheckGateEntry {
            name: eval.name.clone(),
            id: eval.check_id.clone(),
            blocking: matches!(effective_eval.merge_impact, MergeRecommendation::Block),
            class: gate_class_to_str(eval.gate_class),
            severity: policy_severity_to_str(eval.severity),
        });
    }

    // Heuristics gate — only add if not already present via synthetic check in all_checks
    // or in skipped_checks (mirrors merge_gate.rs so both surfaces derive identical counts).
    let synthetic_heuristics = if !policy_summary
        .evaluations
        .iter()
        .any(|eval| eval.check_id == "heuristics_loctree")
    {
        let result = super::build_heuristics_check(heuristics, config);
        let evaluation = engine.evaluate_run(&result);
        let blocking = matches!(evaluation.merge_impact, MergeRecommendation::Block);
        if blocking {
            record_blocking_issue(
                &mut blocking_issues,
                &mut worst_merge,
                format!("Loctree heuristics ({})", result.output),
            );
        }
        check_gates.push(CheckGateEntry {
            name: evaluation.name,
            id: evaluation.check_id,
            blocking,
            class: gate_class_to_str(evaluation.gate_class),
            severity: policy_severity_to_str(evaluation.severity),
        });
        Some(result)
    } else {
        None
    };

    let check_confidence = worst_confidence;
    let effective_checks_storage;
    let effective_checks: &[CheckResult] = if let Some(ref synth) = synthetic_heuristics {
        let mut combined = checks.to_vec();
        combined.push(synth.clone());
        effective_checks_storage = combined;
        &effective_checks_storage
    } else {
        checks
    };
    let (check_counts, _) = summarize_checks(effective_checks, &skipped_checks);
    let non_heuristic_executed = non_heuristic_executed_from_checks(effective_checks);

    // Inline findings blocking — THREAD 7: gate on introduced/unclassified
    // findings, not the raw error count, so the dashboard agrees with the merge
    // gate and a pre-existing-only scan does not block.
    apply_inline_gate_outcome(
        config,
        inline,
        &clean_comparison,
        &mut blocking_issues,
        &mut worst_merge,
    );

    let policy_allow_merge = blocking_issues.is_empty();

    // quality_pass: only new/indeterminate failures or unevaluated/incomplete
    // check analysis keep quality from passing — pre-existing failures do not
    // fail the change, and skipped/not-run suites cannot claim PASS.
    let quality_status = evaluate_quality_status(
        &quality_failures,
        &check_counts,
        non_heuristic_executed,
        check_confidence,
    );
    let quality_pass = quality_status.is_pass();

    if !quality_pass && worst_merge == MergeRecommendation::Approve {
        worst_merge = MergeRecommendation::ReviewRequired;
    }
    if quality_status == QualityEvaluationStatus::NotEvaluated
        && worst_confidence == AnalysisStatus::Complete
    {
        worst_confidence = AnalysisStatus::Incomplete;
    }

    review_caveats.extend(build_review_caveats(
        &breaking,
        &coverage,
        inline.findings_count,
    ));
    review_caveats.extend(rust_quality_review_caveats(config, checks));
    review_caveats.extend(cargo_audit_review_caveats(checks));
    review_caveats.extend(cargo_audit_baseline_review_caveats(
        inline,
        clean_comparison.cargo_audit_lock_proof(),
    ));
    review_caveats.extend(semgrep_partial_parse_review_caveats(checks));
    // Advisory only, and from the same renderer MERGE_GATE.json reads: a suite
    // that did not run in full is a fact a reviewer needs on every surface, not
    // only in the artifact nobody opens by hand.
    review_caveats.extend(
        scope
            .map(|scope| scope.review_caveats(checks))
            .unwrap_or_default(),
    );
    review_caveats.extend(skipped_requested_security_review_caveats(
        config,
        checks,
        &skipped_checks,
    ));
    // Surface pre-existing failures as review caveats (informational, non-blocking)
    if !quality_failures.preexisting_quality_failures.is_empty() {
        let names = quality_failures.preexisting_quality_failures.join(", ");
        review_caveats.push(format!(
            "Pre-existing quality failures (not from this diff): {}",
            names
        ));
    }
    // Substrate contradictions, in the same trailing position and from the same
    // renderer the merge gate uses. This context is what report.json's
    // `gate.review_caveats`, the dashboard and the "Copy PR comment" projection
    // read, so without this line those three omit a signal MERGE_GATE.json
    // carries — the pack would name a contradiction in one artifact and hide it
    // in the three an operator actually reads.
    review_caveats.extend(provenance.review_caveats());

    // The single application of the operator predicate. Everything downstream
    // — report.json, the run-history row below, and the previous-run delta —
    // counts this list, so the three numbers stay comparable across runs.
    let findings = findings::operator_findings(&inline.dashboard_findings);
    // Discover per-file diff files
    let per_file_dir = diff_dir.join("per-file-diffs");
    let per_file_diff_files = if per_file_dir.exists() {
        fs::read_dir(&per_file_dir)
            .ok()
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().is_some_and(|ext| ext == "patch"))
                    .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // PRV-104: Load previous run delta from `latest/report.json` (defensive)
    let previous_run = load_previous_run_delta(out_dir);

    // PRV-201: Load historical run data for trends (defensive, up to 20 runs)
    let mut run_history = load_run_history(out_dir, 20);

    // A4 fix: Prepend synthetic current run (report.json doesn't exist yet)
    {
        let current_ts = out_dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let current_run = HistoricalRun {
            timestamp: current_ts.clone(),
            checks_passed: checks
                .iter()
                .filter(|c| c.status == crate::checks::CheckStatus::Passed)
                .count(),
            checks_failed: checks
                .iter()
                .filter(|c| {
                    matches!(
                        c.status,
                        crate::checks::CheckStatus::Failed | crate::checks::CheckStatus::Error
                    )
                })
                .count(),
            checks_warned: checks
                .iter()
                .filter(|c| c.status == crate::checks::CheckStatus::Warnings)
                .count(),
            quality_pass,
            quality_status: Some(quality_status),
            // Same list, same predicate as `quality.sarif.findings_count` in
            // report.json — which is what `load_run_history` reads back for
            // every earlier run.
            findings_count: findings.len(),
        };
        run_history.retain(|r| r.timestamp != current_ts);
        run_history.insert(0, current_run);
    }

    // PRV-204: Compute flaky scores from historical per-check data
    let flaky_scores = compute_flaky_scores(out_dir, 20);

    // PRV-205: Project the canonical findings onto the lint checks that
    // produced them. No counting or classification happens in this layer.
    let lint_metrics = project_lint_metrics(checks, &findings);

    // B4: Compute file risk scores
    let risk_scores = signal::compute_file_risk_scores_with_api(
        diffs,
        &coverage,
        &breaking,
        rust_api_delta.as_ref(),
        Some(&config.repo_root),
    );
    let risk_heatmap = signal::compute_risk_heatmap(diffs, &risk_scores);
    let high_risk = risk_heatmap.risk_level == "high" && !risk_heatmap.zones.is_empty();
    if high_risk {
        let top_zones = risk_heatmap
            .zones
            .iter()
            .take(3)
            .map(|zone| {
                format!(
                    "{} ({} files, churn {})",
                    zone.name, zone.files_touched, zone.total_churn
                )
            })
            .collect::<Vec<_>>()
            .join(" · ");
        review_caveats.push(format!("High-risk PR surface: {top_zones}"));
        if worst_merge == MergeRecommendation::Approve {
            worst_merge = MergeRecommendation::ReviewRequired;
        }
    }

    let semantic_findings = signal::detect_orphaned_resource_delete(diffs);
    if !semantic_findings.is_empty() {
        review_caveats.push(format!(
            "{} semantic finding{} require manual review",
            semantic_findings.len(),
            if semantic_findings.len() == 1 {
                ""
            } else {
                "s"
            }
        ));
        if worst_merge == MergeRecommendation::Approve {
            worst_merge = MergeRecommendation::ReviewRequired;
        }
    }

    // Breaking-change escalation (critic-1): a genuine breaking API change must
    // raise the verdict to at least CONDITIONAL. This mirrors the identical bump
    // in `generate_merge_gate` so report.json and MERGE_GATE.json can never
    // disagree on the verdict. Gated by the `breaking_escalation` knob; when off
    // the breaking findings stay visible as an informational caveat only.
    if let Some(reason) =
        apply_breaking_escalation(config.breaking_escalation, &breaking, &mut worst_merge)
    {
        review_caveats.push(reason);
    }
    apply_rust_api_delta_outcome(
        config.breaking_escalation,
        rust_api_delta.as_ref(),
        &mut worst_confidence,
        &mut worst_merge,
    );
    review_caveats.extend(rust_api_delta_review_caveats(rust_api_delta.as_ref()));

    if let Some(integrity) = snapshot_integrity {
        review_caveats.extend(integrity.apply_review(&mut worst_confidence, &mut worst_merge));
    }

    review_caveats.extend(review_range.apply_review(&mut worst_confidence, &mut worst_merge));

    // A real failure or a high score calls for review, even when the run
    // measured everything. Keep this distinction out of the merge policy.
    let risk_inputs_complete = worst_confidence == AnalysisStatus::Complete;
    if risk_inputs_complete && (high_risk || quality_status == QualityEvaluationStatus::Failed) {
        worst_confidence = AnalysisStatus::Degraded;
    }

    // B2: Compute i18n parity delta
    let i18n_delta = signal::compute_i18n_delta(diffs, &config.repo_root);
    // Derive the scalar decision fields from the FINAL axes (after every
    // review/risk bump above) through the single coherent source, so
    // `allow_merge` can never contradict the verdict (PV-03).
    let decision = derive_decision(worst_confidence, worst_merge, quality_pass);
    let recommended_merge = decision.recommended_merge;

    DashboardContext {
        verdict: decision.verdict,
        analysis_status: worst_confidence,
        risk_inputs_complete,
        merge_recommendation: worst_merge,
        allow_merge: decision.allow_merge,
        quality_status,
        quality_pass,
        policy_allow_merge,
        recommended_merge,
        review_caveats,
        quality_failures: quality_failures.quality_failures,
        introduced_quality_failures: quality_failures.introduced_quality_failures,
        preexisting_quality_failures: quality_failures.preexisting_quality_failures,
        mixed_quality_failures: quality_failures.mixed_quality_failures,
        unclassified_quality_failures: quality_failures.unclassified_quality_failures,
        quality_failure_details: quality_failures.details,
        policy_mode: config.policy.mode_str(),
        blocking_issues,
        check_gates,
        has_api_comparison: !diffs.is_empty(),
        breaking,
        rust_api_delta,
        coverage,
        findings,
        per_file_diff_files,
        skipped_checks,
        previous_run,
        run_history,
        flaky_scores,
        lint_metrics,
        ownership_map,
        risk_scores,
        i18n_delta,
    }
}

#[cfg(test)]
mod api_comparison_tests {
    use super::*;

    #[test]
    fn api_comparison_availability_distinguishes_no_range_from_empty_diff() {
        let config = crate::config::test_config();
        let dir = tempfile::tempdir().unwrap();
        let inline = InlineFindingsSummary {
            status: "passed".into(),
            findings_count: 0,
            dashboard_findings: vec![],
            cargo_audit: None,
        };
        let empty_diff = Diff {
            base: "base".into(),
            target: "target".into(),
            base_commit_id: "a".into(),
            target_commit_id: "b".into(),
            files: vec![],
            stats: crate::git::DiffStats::default(),
            commits: vec![],
        };
        for diffs in [&[][..], std::slice::from_ref(&empty_diff)] {
            let ctx = build_dashboard_context(DashboardContextInput {
                review_range: &ReviewRange::default(),
                config: &config,
                checks: &[],
                heuristics: None,
                inline: &inline,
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
                diff_dir: dir.path(),
                skipped_checks: vec![],
                out_dir: dir.path(),
                diffs,
                ownership_map: vec![],
                clean_comparison: CleanComparison::for_test(true, true),
                snapshot_integrity: None,
                provenance: &ProvenanceConsistency::default(),
                scope: None,
            });
            assert_eq!(ctx.has_api_comparison, !diffs.is_empty());
            let evidence = breaking_evidence(&ctx.breaking, None, ctx.has_api_comparison);
            assert_eq!(
                evidence.status,
                if diffs.is_empty() {
                    "NOT_RUN"
                } else {
                    "MEASURED"
                }
            );
            assert_eq!(evidence.analysis_complete, !diffs.is_empty());
        }
    }
}
