//! Additive descriptions of evidence. No policy axes are computed here.

use super::*;
use serde_json::{Value, json};

pub(crate) fn coverage_evidence(coverage: &CoverageDelta) -> Value {
    json!({
        "kind": "source_test_change_match",
        "execution_coverage_measured": false,
        "measured_field_meaning": "heuristic_evaluated",
        "weak_match_count": coverage.covered.iter().filter(|pair| pair.tier == signal::CoverageMatchTier::Low).count(),
    })
}

/// True only when the baseline Loctree scan actually measured at least one file,
/// matching `crate::regression::deps::baseline_evidence` (`EvidenceStatus::Measured`).
pub(crate) fn has_measured_baseline(reg: &crate::heuristics::HeuristicsRegression) -> bool {
    reg.base_scanned_files.is_some_and(|n| n > 0)
}

pub(crate) fn loctree_evidence(heuristics: Option<&HeuristicsResult>) -> Value {
    let comparison = heuristics
        .and_then(|h| h.regression.as_ref())
        .filter(|reg| has_measured_baseline(reg));
    json!({
        "scope": "whole_repository",
        "comparison_kind": if comparison.is_some() { "net_count_delta" } else { "not_available" },
        "finding_identities_compared": false,
        "net_counts_unchanged": comparison.map(|reg| reg.dead_exports_delta == 0 && reg.cycles_delta == 0 && reg.unused_symbols_delta() == 0),
        "count_deltas": comparison.map(|reg| json!({ "dead_exports": reg.dead_exports_delta, "cycles": reg.cycles_delta, "unused_symbols": reg.unused_symbols_delta() })),
        "base_sha": comparison.map(|reg| &reg.base_sha),
        "target_sha": comparison.map(|reg| &reg.target_sha),
    })
}

/// Explicit non-blocking diagnostic explaining how Loctree compared revisions
/// without comparing individual finding identities.
pub(crate) fn loctree_comparison_note(heuristics: Option<&HeuristicsResult>) -> String {
    let Some(h) = heuristics else {
        return "Loctree scan skipped or unavailable; finding identities were not compared."
            .to_string();
    };
    if h.summary.total_files == 0 {
        return "Loctree scanned zero files; finding identities were not compared.".to_string();
    }
    match h
        .regression
        .as_ref()
        .filter(|reg| has_measured_baseline(reg))
    {
        Some(reg) if reg.regression_detected => format!(
            "Whole-repository net count delta detected a structural regression (dead exports {:+}, cycles {:+}, unused symbols {:+}); finding identities were not compared.",
            reg.dead_exports_delta,
            reg.cycles_delta,
            reg.unused_symbols_delta(),
        ),
        Some(reg) if reg.improvement_detected => format!(
            "Whole-repository net count delta shows structural improvement with no regression (dead exports {:+}, cycles {:+}, unused symbols {:+}); finding identities were not compared.",
            reg.dead_exports_delta,
            reg.cycles_delta,
            reg.unused_symbols_delta(),
        ),
        Some(reg) => format!(
            "Whole-repository net count delta shows no count regression (dead exports {:+}, cycles {:+}, unused symbols {:+}); finding identities were not compared.",
            reg.dead_exports_delta,
            reg.cycles_delta,
            reg.unused_symbols_delta(),
        ),
        None => {
            "Baseline count comparison unavailable; whole-repository counts only; finding identities were not compared."
                .to_string()
        }
    }
}

pub(crate) fn loctree_warning_context(heuristics: Option<&HeuristicsResult>) -> String {
    let detail = match heuristics
        .and_then(|h| h.regression.as_ref())
        .filter(|reg| has_measured_baseline(reg))
    {
        Some(reg) => format!(
            "net count deltas: dead exports {:+}, cycles {:+}, unused symbols {:+}; finding identities not compared",
            reg.dead_exports_delta,
            reg.cycles_delta,
            reg.unused_symbols_delta()
        ),
        None => "baseline count comparison unavailable; finding identities not compared".into(),
    };
    format!("whole-repository structural signal; {detail}")
}

/// Enrich any emitted `heuristics_loctree` warning caveat with whole-repository
/// scope and measured baseline delta context without adding a new decision
/// signal or claiming that individual finding identities were compared.
pub(crate) fn explain_loctree_warnings(
    caveats: &mut [String],
    heuristics: Option<&HeuristicsResult>,
) {
    for caveat in caveats {
        if caveat == "heuristics_loctree returned warnings" {
            *caveat = format!("{caveat} ({})", loctree_warning_context(heuristics));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measured_heuristics(total_files: usize) -> HeuristicsResult {
        HeuristicsResult {
            loctree: Some(crate::heuristics::LoctreeAnalysis {
                available: true,
                ..Default::default()
            }),
            summary: crate::heuristics::HeuristicsSummary {
                total_files,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn has_measured_baseline_matches_deps_baseline_evidence() {
        use crate::heuristics::HeuristicsRegression;
        use crate::regression::deps::{EvidenceStatus, baseline_evidence};

        for files in [None, Some(0), Some(1), Some(42)] {
            let reg = HeuristicsRegression {
                base_scanned_files: files,
                ..Default::default()
            };
            let expected = baseline_evidence(Some(&reg)).status == EvidenceStatus::Measured;
            assert_eq!(has_measured_baseline(&reg), expected, "files={files:?}");
        }
    }

    #[test]
    fn dogfood_loctree_equal_counts_do_not_claim_identical_findings() {
        let mut h = measured_heuristics(10);
        let base = measured_heuristics(10);
        h.regression = Some(crate::heuristics::compute_delta(
            &base, &h, "base", "target",
        ));
        let mut caveats = vec![
            "heuristics_loctree returned warnings".into(),
            "other warning".into(),
        ];
        explain_loctree_warnings(&mut caveats, Some(&h));
        assert_eq!(caveats.len(), 2);
        assert!(caveats[0].contains("whole-repository"));
        assert!(caveats[0].contains("finding identities not compared"));
        assert_eq!(caveats[1], "other warning");
        assert_eq!(
            loctree_evidence(Some(&h))["comparison_kind"],
            "net_count_delta"
        );
        assert_eq!(loctree_evidence(Some(&h))["net_counts_unchanged"], true);
        assert_eq!(
            loctree_evidence(Some(&h))["finding_identities_compared"],
            false
        );
        assert_eq!(loctree_evidence(None)["comparison_kind"], "not_available");
        assert!(loctree_evidence(None)["net_counts_unchanged"].is_null());
        assert!(loctree_warning_context(None).contains("unavailable"));
        h.regression.as_mut().unwrap().dead_exports_delta = 1;
        assert_eq!(loctree_evidence(Some(&h))["net_counts_unchanged"], false);
        assert!(loctree_warning_context(Some(&h)).contains("dead exports +1"));
    }

    #[test]
    fn unmeasured_baseline_reports_not_available_without_misleading_deltas() {
        use crate::heuristics::HeuristicsRegression;

        for base_scanned_files in [Some(0), None] {
            let mut h = measured_heuristics(20);
            h.summary.dead_exports = 5;
            h.regression = Some(HeuristicsRegression {
                base_scanned_files,
                base_sha: "1111111".to_string(),
                target_sha: "2222222".to_string(),
                dead_exports_delta: -2,
                cycles_delta: 0,
                dead_parrots_delta: -1,
                regression_detected: false,
                improvement_detected: true,
                ..Default::default()
            });

            let evidence = loctree_evidence(Some(&h));
            assert_eq!(
                evidence["comparison_kind"], "not_available",
                "base_scanned_files={base_scanned_files:?}"
            );
            assert_eq!(evidence["finding_identities_compared"], false);
            assert!(evidence["net_counts_unchanged"].is_null());
            assert!(evidence["count_deltas"].is_null());
            assert!(evidence["base_sha"].is_null());
            assert!(evidence["target_sha"].is_null());

            let note = loctree_comparison_note(Some(&h));
            assert!(
                note.contains("Baseline count comparison unavailable"),
                "base_scanned_files={base_scanned_files:?}: {note}"
            );
            assert!(note.contains("finding identities were not compared"));

            let context = loctree_warning_context(Some(&h));
            assert!(
                context.contains("baseline count comparison unavailable"),
                "base_scanned_files={base_scanned_files:?}: {context}"
            );
            assert!(
                !context.contains("net count deltas"),
                "base_scanned_files={base_scanned_files:?}: {context}"
            );
        }
    }
}
