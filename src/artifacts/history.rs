//! Previous-run deltas, run history and flaky-check scoring.

use super::*;

/// Previous-run source-to-test matching, not coverage at the PR base commit.
#[derive(Debug, Clone, Default)]
pub(crate) struct PreviousCoverage {
    pub ratio: Option<f64>,
    pub untested_count: Option<usize>,
    /// `regression.tests.metric_fingerprint` of the previous run; `None` for
    /// runs recorded before fingerprints existed (not comparable).
    pub metric_fingerprint: Option<String>,
    /// `meta.repo.full_name` of the previous run; `None` when that run did not
    /// record a repository identity (not comparable).
    pub repo_identity: Option<String>,
    source: Option<CoverageHistorySource>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct CoverageHistorySource {
    report_path: String,
    run_id: Option<String>,
    metric_path: Option<&'static str>,
    untested_count_path: Option<&'static str>,
    metric_fingerprint: Option<String>,
    repo_identity: Option<String>,
    review_range: Option<serde_json::Value>,
    run_freshness: Option<serde_json::Value>,
}

impl PreviousCoverage {
    /// Narrative for `PR_REVIEW.md`. Takes the computed regression so the
    /// sentence states whether the previous run was actually compared; a
    /// found-but-not-comparable run must not read as a trend.
    pub(crate) fn description(&self, tests: &regression::tests::TestRegression) -> String {
        use regression::tests::CoverageComparisonStatus;
        let Some(source) = self.source.as_ref() else {
            return "Coverage trend: no previous-run metric available; this is not a PR-base coverage comparison.".into();
        };
        let run = source.run_id.as_deref().unwrap_or("unknown");
        match tests.comparison_status {
            CoverageComparisonStatus::Comparable => format!(
                "Coverage trend compares source/test-change matching with previous run `{run}` (`{}`), not with the PR base commit. Historical revision metadata is in report.json regression.tests.coverage_comparison.",
                source.report_path
            ),
            CoverageComparisonStatus::NotComparable | CoverageComparisonStatus::Unavailable => {
                format!(
                    "Coverage trend: previous run `{run}` (`{}`) was found but is not comparable ({}); no trend or historical regression is derived. Coverage trends compare source/test-change matching with a previous run, not with the PR base commit. Details: report.json regression.tests.coverage_comparison.",
                    source.report_path,
                    tests
                        .comparison_reason
                        .as_deref()
                        .unwrap_or("no reason recorded")
                )
            }
        }
    }
}

pub(crate) fn load_previous_coverage(out_dir: &Path) -> PreviousCoverage {
    let Some(parent) = out_dir.parent() else {
        return PreviousCoverage::default();
    };
    let Some((path, json)) = find_previous_report(parent, out_dir) else {
        return PreviousCoverage::default();
    };
    let paths = [
        "/regression/tests/coverage_ratio",
        "/quality/coverage/heuristic_ratio",
    ];
    let metric = paths.into_iter().find_map(|path| {
        json.pointer(path)
            .and_then(|v| v.as_f64())
            .map(|ratio| (path, ratio))
    });
    let count = [
        "/regression/tests/untested_code_count",
        "/regression/tests/untested_critical_count",
    ]
    .into_iter()
    .find_map(|path| {
        json.pointer(path)
            .and_then(|v| v.as_u64())
            .map(|count| (path, count as usize))
    });
    if metric.is_none() && count.is_none() {
        return PreviousCoverage::default();
    }
    let metric_fingerprint = json
        .pointer("/regression/tests/metric_fingerprint")
        .and_then(|v| v.as_str())
        .filter(|fingerprint| !fingerprint.is_empty())
        .map(str::to_owned);
    let repo_identity = json
        .pointer("/meta/repo/full_name")
        .and_then(|v| v.as_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    // Preserve the actual record, including unknown/missing revision metadata.
    // A branch label must never be promoted into an inferred commit SHA.
    let run = fs::read_to_string(path.parent().unwrap().join("00_summary/RUN.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    PreviousCoverage {
        ratio: metric.map(|(_, ratio)| ratio),
        untested_count: count.map(|(_, count)| count),
        metric_fingerprint: metric_fingerprint.clone(),
        repo_identity: repo_identity.clone(),
        source: Some(CoverageHistorySource {
            report_path: path.display().to_string(),
            run_id: path
                .parent()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned()),
            metric_path: metric.map(|(path, _)| path),
            untested_count_path: count.map(|(path, _)| path),
            metric_fingerprint,
            repo_identity,
            review_range: json.get("review_range").cloned(),
            run_freshness: run.and_then(|run| run.get("freshness").cloned()),
        }),
    }
}

/// Keep the public regression structs and all legacy wire fields intact.
/// Artifact-only provenance is additive and shared by RUN.json/report.json.
pub(crate) fn regression_with_coverage_history(
    report: &regression::RegressionReport,
    history: Option<&PreviousCoverage>,
) -> serde_json::Value {
    let mut value = serde_json::json!(report);
    value["tests"]["coverage_comparison"] = serde_json::json!({
        "kind": "previous_run",
        "metric_kind": "source_test_change_match",
        "pr_base_comparison": false,
        "current_metric_fingerprint": regression::tests::COVERAGE_METRIC_FINGERPRINT,
        "comparison_status": report.tests.comparison_status,
        "source_status": match history { Some(h) if h.source.is_some() => "recorded", Some(_) => "unavailable", None => "not_recorded" },
        "source": history.and_then(|h| h.source.as_ref()),
    });
    value
}

/// Both pack surfaces carry the same extra evidence without changing the
/// public Rust types used to compute a regression score.
pub(crate) fn regression_artifact(
    report: &regression::RegressionReport,
    history: Option<&PreviousCoverage>,
    evidence: &regression::perf::LoopEvidence,
) -> serde_json::Value {
    let mut value = regression_with_coverage_history(report, history);
    let perf = &mut value["perf"];
    perf["clone_collect_hits"] = serde_json::json!(evidence.clone_collect_hits);
    perf["production_files_with_clone_collect"] =
        evidence.production_files_with_clone_collect.into();
    perf["test_files_with_clone_collect"] = evidence.test_files_with_clone_collect.into();
    if evidence.proximity_fallback_hunks > 0 {
        perf["proximity_fallback_hunks"] = evidence.proximity_fallback_hunks.into();
        perf["proximity_fallback_files"] = serde_json::json!(evidence.proximity_fallback_files);
    }
    value
}

/// Find and parse report.json from the previous run.
///
/// Strategy:
/// 1. Follow `latest` symlink — if it doesn't point to current run, use it
/// 2. Otherwise, sort sibling timestamp dirs and pick the one before current
pub(crate) fn find_previous_report(
    branch_dir: &Path,
    current_dir: &Path,
) -> Option<(PathBuf, serde_json::Value)> {
    let latest = branch_dir.join("latest");

    // Try latest symlink first (fallthrough on any error to sort-based fallback)
    if latest.is_symlink()
        && let Ok(resolved) = fs::read_link(&latest)
    {
        let resolved_full = if resolved.is_relative() {
            branch_dir.join(&resolved)
        } else {
            resolved
        };
        if resolved_full != *current_dir
            && let Ok(content) = fs::read_to_string(resolved_full.join("report.json"))
            && let Ok(json) = serde_json::from_str(&content)
        {
            return Some((resolved_full.join("report.json"), json));
        }
    }

    // Fallback: sort sibling timestamp dirs, pick the one before current
    let current_name = current_dir.file_name()?.to_str()?;
    let mut dirs: Vec<String> = fs::read_dir(branch_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            e.path().is_dir() && name != "latest" && name != current_name
        })
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();

    dirs.sort();

    // Find the largest timestamp that is less than current
    let prev_name = dirs.iter().rev().find(|d| d.as_str() < current_name)?;
    let prev_dir = branch_dir.join(prev_name);
    let content = fs::read_to_string(prev_dir.join("report.json")).ok()?;
    serde_json::from_str(&content)
        .ok()
        .map(|json| (prev_dir.join("report.json"), json))
}

/// Load delta from a previous run's report.json via the `latest` symlink.
/// Returns `None` on any error — completely defensive.
pub(crate) fn load_previous_run_delta(out_dir: &Path) -> Option<PreviousRunDelta> {
    // out_dir is e.g. ~/.prview/runs/<repo>/<branch>/20260301-120000/
    // latest symlink lives in the parent: ~/.prview/runs/<repo>/<branch>/latest
    let parent = out_dir.parent()?;
    let latest = parent.join("latest");

    // Only follow existing symlinks (not the current run dir)
    if !latest.is_symlink() {
        return None;
    }

    // Resolve the symlink target and ensure it's not pointing to current out_dir
    let resolved = fs::read_link(&latest).ok()?;
    let resolved_full = if resolved.is_relative() {
        parent.join(&resolved)
    } else {
        resolved
    };
    if resolved_full == *out_dir {
        return None;
    }

    let report_path = resolved_full.join("report.json");
    let content = fs::read_to_string(&report_path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&content).ok()?;

    // Extract fields defensively
    let gate = json.get("gate")?;
    let quality_pass_before = gate.get("quality_pass")?.as_bool()?;
    let quality_status_before = gate
        .get("quality_status")
        .and_then(|v| v.as_str())
        .and_then(QualityEvaluationStatus::from_str_opt);

    let checks_arr = json.get("checks")?.as_array()?;
    let checks_passed_before = checks_arr
        .iter()
        .filter(|c| c.get("status").and_then(|s| s.as_str()) == Some("PASS"))
        .count();
    let checks_failed_before = checks_arr
        .iter()
        .filter(|c| {
            let s = c.get("status").and_then(|s| s.as_str()).unwrap_or("");
            s == "FAIL" || s == "ERROR"
        })
        .count();

    let findings_before = json
        .get("quality")
        .and_then(|q| q.get("sarif"))
        .and_then(|s| s.get("findings_count"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;

    // Only complete, measured API evidence establishes a historical count.
    // Legacy/missing/unresolved evidence is unavailable, not a measured zero.
    let breaking_section = json.get("quality").and_then(|q| q.get("breaking_changes"));
    let breaking_before = breaking_section
        .filter(|section| {
            section["status"].as_str() == Some("MEASURED")
                && section["analysis_complete"].as_bool() == Some(true)
        })
        .and_then(|section| {
            [
                "removed_public_symbols_count",
                "signature_changes_count",
                "new_env_vars_count",
                "relocated_count",
                "visibility_changed_count",
            ]
            .into_iter()
            .try_fold(0_u64, |sum, key| sum.checked_add(section[key].as_u64()?))
        })
        .and_then(|count| usize::try_from(count).ok());

    Some(PreviousRunDelta {
        checks_passed_before,
        checks_failed_before,
        findings_before,
        breaking_before,
        quality_pass_before,
        quality_status_before,
    })
}

/// Load historical run data from sibling timestamp directories.
///
/// `out_dir` is e.g. `~/.prview/runs/<repo>/<branch>/20260302-143022/`.
/// We scan the parent (`~/.prview/runs/<repo>/<branch>/`) for all timestamped
/// subdirectories, read each `report.json`, and extract summary metrics.
/// Returns newest-first, capped at `max_runs`. Completely defensive:
/// any parse error or missing file causes that run to be skipped silently.
pub(crate) fn load_run_history(out_dir: &Path, max_runs: usize) -> Vec<HistoricalRun> {
    let parent = match out_dir.parent() {
        Some(p) => p,
        None => return Vec::new(),
    };

    // List all subdirectories (excluding `latest` symlink and current run)
    let entries = match fs::read_dir(parent) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut dirs: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let name_str = name.to_string_lossy();
            // Skip `latest` symlink and non-directories
            name_str != "latest"
                && e.path().is_dir()
                // Must look like a timestamp (starts with digit)
                && name_str.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
        })
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();

    // Sort lexicographically (timestamps sort chronologically) and take last N
    dirs.sort();
    if dirs.len() > max_runs {
        dirs = dirs.split_off(dirs.len() - max_runs);
    }

    // Parse each report.json, skip on any error
    let mut history: Vec<HistoricalRun> = dirs
        .iter()
        .filter_map(|dir_name| {
            let report_path = parent.join(dir_name).join("report.json");
            let content = fs::read_to_string(&report_path).ok()?;
            let json: serde_json::Value = serde_json::from_str(&content).ok()?;

            let gate = json.get("gate")?;
            let quality_pass = gate.get("quality_pass")?.as_bool()?;
            let quality_status = gate
                .get("quality_status")
                .and_then(|v| v.as_str())
                .and_then(QualityEvaluationStatus::from_str_opt);

            let checks_arr = json.get("checks")?.as_array()?;
            let checks_passed = checks_arr
                .iter()
                .filter(|c| c.get("status").and_then(|s| s.as_str()) == Some("PASS"))
                .count();
            let checks_failed = checks_arr
                .iter()
                .filter(|c| {
                    let s = c.get("status").and_then(|s| s.as_str()).unwrap_or("");
                    s == "FAIL" || s == "ERROR"
                })
                .count();
            let checks_warned = checks_arr
                .iter()
                .filter(|c| c.get("status").and_then(|s| s.as_str()) == Some("WARN"))
                .count();

            let findings_count = json
                .get("quality")
                .and_then(|q| q.get("sarif"))
                .and_then(|s| s.get("findings_count"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;

            Some(HistoricalRun {
                timestamp: dir_name.clone(),
                checks_passed,
                checks_failed,
                checks_warned,
                quality_pass,
                quality_status,
                findings_count,
            })
        })
        .collect();

    // Reverse to newest-first
    history.reverse();
    history
}

/// PRV-204: Compute per-check flaky scores from historical report.json files.
///
/// Reads the `checks` array from each historical run's report.json and tracks
/// status transitions per check ID across runs. A check is "flaky" if its
/// status flips between runs. Returns only checks with flaky_score > 0,
/// sorted by flaky_score descending.
///
/// Completely defensive: parse errors or missing fields cause individual runs
/// to be skipped. Requires at least 2 historical runs to produce any output.
pub(crate) fn compute_flaky_scores(out_dir: &Path, max_runs: usize) -> Vec<FlakyCheckScore> {
    let parent = match out_dir.parent() {
        Some(p) => p,
        None => return Vec::new(),
    };

    let entries = match fs::read_dir(parent) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut dirs: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let name_str = name.to_string_lossy();
            name_str != "latest"
                && e.path().is_dir()
                && name_str
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
        })
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();

    dirs.sort();
    if dirs.len() > max_runs {
        dirs = dirs.split_off(dirs.len() - max_runs);
    }

    if dirs.len() < 2 {
        return Vec::new();
    }

    // Collect per-check statuses across runs (oldest first = chronological order)
    // Key: check_id, Value: Vec<(check_name, status_str)>
    let mut check_history: std::collections::BTreeMap<String, Vec<(String, String)>> =
        std::collections::BTreeMap::new();

    for dir_name in &dirs {
        let report_path = parent.join(dir_name).join("report.json");
        let content = match fs::read_to_string(&report_path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let json: serde_json::Value = match serde_json::from_str(&content) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let checks_arr = match json.get("checks").and_then(|c| c.as_array()) {
            Some(arr) => arr,
            None => continue,
        };

        for check in checks_arr {
            let id = match check.get("id").and_then(|v| v.as_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };
            let status = match check.get("status").and_then(|v| v.as_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };
            let name = check
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&id)
                .to_string();

            check_history.entry(id).or_default().push((name, status));
        }
    }

    // Compute flaky scores
    let mut scores: Vec<FlakyCheckScore> = check_history
        .into_iter()
        .filter_map(|(check_id, entries)| {
            let total_runs = entries.len();
            if total_runs < 2 {
                return None;
            }

            // Count transitions
            let statuses: Vec<&str> = entries.iter().map(|(_, s)| s.as_str()).collect();
            let transitions = statuses.windows(2).filter(|w| w[0] != w[1]).count();

            if transitions == 0 {
                return None;
            }

            let flaky_score = transitions as f64 / (total_runs - 1) as f64;

            // Last statuses for sparkline (newest first)
            let last_statuses: Vec<String> = entries
                .iter()
                .rev()
                .take(10)
                .map(|(_, s)| s.clone())
                .collect();

            // Use the most recent name for the check
            let check_name = entries.last().map(|(n, _)| n.clone()).unwrap_or_default();

            let confidence = match total_runs {
                0..=3 => "low",
                4..=7 => "medium",
                _ => "high",
            };

            Some(FlakyCheckScore {
                check_id,
                check_name,
                flaky_score,
                total_runs,
                transitions,
                last_statuses,
                confidence,
            })
        })
        .collect();

    // Sort by flaky_score descending (most flaky first)
    scores.sort_by(|a, b| {
        b.flaky_score
            .partial_cmp(&a.flaky_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    scores
}

#[cfg(test)]
mod dogfood_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dogfood_previous_coverage_carries_actual_source_without_claiming_pr_base() {
        let temp = tempfile::tempdir().unwrap();
        let previous = temp.path().join("20261015-225515-old");
        let current = temp.path().join("20261018-053545-new");
        fs::create_dir_all(previous.join("00_summary")).unwrap();
        fs::create_dir_all(&current).unwrap();
        let range =
            json!({"comparisons":[{"target_sha":"old-target", "effective_base_sha":"old-base"}]});
        fs::write(previous.join("report.json"), json!({"meta":{"repo":{"full_name":"acme/widgets"}},"review_range":range,"regression":{"tests":{"coverage_ratio":0.25,"untested_code_count":null,"untested_critical_count":3,"metric_fingerprint":regression::tests::COVERAGE_METRIC_FINGERPRINT}}}).to_string()).unwrap();
        fs::write(
            previous.join("00_summary/RUN.json"),
            json!({"freshness":{"target_sha":"old-target","base_sha":"old-base"}}).to_string(),
        )
        .unwrap();
        let history = load_previous_coverage(&current);
        assert_eq!(history.ratio, Some(0.25));
        assert_eq!(history.untested_count, Some(3));
        assert_eq!(
            history.metric_fingerprint.as_deref(),
            Some(regression::tests::COVERAGE_METRIC_FINGERPRINT)
        );
        assert_eq!(history.repo_identity.as_deref(), Some("acme/widgets"));
        let not_compared = history.description(&regression::tests::TestRegression::default());
        assert!(not_compared.contains("is not comparable"), "{not_compared}");
        assert!(
            not_compared.contains("20261015-225515-old"),
            "{not_compared}"
        );
        let compared = history.description(&regression::tests::TestRegression {
            comparison_status: regression::tests::CoverageComparisonStatus::Comparable,
            ..Default::default()
        });
        assert!(
            compared.contains(
                "compares source/test-change matching with previous run `20261015-225515-old`"
            ),
            "{compared}"
        );
        assert!(
            compared.contains("not with the PR base commit"),
            "{compared}"
        );
        let report = regression::RegressionReport::default();
        let mut emitted = regression_with_coverage_history(&report, Some(&history));
        let metadata = emitted["tests"]
            .as_object_mut()
            .unwrap()
            .remove("coverage_comparison")
            .unwrap();
        assert_eq!(metadata["kind"], "previous_run");
        assert_eq!(metadata["pr_base_comparison"], false);
        assert_eq!(
            metadata["current_metric_fingerprint"],
            regression::tests::COVERAGE_METRIC_FINGERPRINT
        );
        assert_eq!(metadata["comparison_status"], "unavailable"); // default report has no comparison
        assert_eq!(
            metadata["source"]["metric_fingerprint"],
            regression::tests::COVERAGE_METRIC_FINGERPRINT
        );
        assert_eq!(metadata["source"]["repo_identity"], "acme/widgets");
        assert_eq!(metadata["source"]["run_id"], "20261015-225515-old");
        assert_eq!(metadata["source"]["review_range"], range);
        assert_eq!(metadata["source"]["run_freshness"]["base_sha"], "old-base");
        assert_eq!(
            emitted,
            json!(report),
            "all legacy fields remain byte-value compatible"
        );
    }

    #[test]
    fn dogfood_count_only_previous_coverage_retains_the_consumed_source() {
        for field in ["untested_code_count", "untested_critical_count"] {
            let temp = tempfile::tempdir().unwrap();
            let previous = temp.path().join("20261017-empty");
            let current = temp.path().join("20261018-current");
            fs::create_dir_all(&previous).unwrap();
            fs::create_dir_all(&current).unwrap();
            fs::write(
                previous.join("report.json"),
                json!({"regression":{"tests":{"coverage_ratio":null,field:0}}}).to_string(),
            )
            .unwrap();
            let history = load_previous_coverage(&current);
            assert_eq!(history.ratio, None);
            assert_eq!(history.untested_count, Some(0));
            assert!(
                history
                    .description(&regression::tests::TestRegression::default())
                    .contains("20261017-empty")
            );
            let value = regression_with_coverage_history(
                &regression::RegressionReport::default(),
                Some(&history),
            );
            let comparison = &value["tests"]["coverage_comparison"];
            assert_eq!(comparison["source_status"], "recorded");
            assert!(comparison["source"]["metric_path"].is_null());
            assert_eq!(
                comparison["source"]["untested_count_path"],
                format!("/regression/tests/{field}")
            );
        }
    }

    #[test]
    fn dogfood_previous_coverage_missing_source_and_legacy_revisions_stay_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("20261018-current");
        fs::create_dir_all(&current).unwrap();
        let empty = load_previous_coverage(&current);
        assert_eq!(empty.ratio, None);
        let report = regression::RegressionReport::default();
        assert_eq!(
            regression_with_coverage_history(&report, Some(&empty))["tests"]["coverage_comparison"]
                ["source_status"],
            "unavailable"
        );
        let previous = temp.path().join("20261017-legacy");
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("report.json"), json!({"meta":{"range":{"head":"branch-label"}},"quality":{"coverage":{"heuristic_ratio":0.5}}}).to_string()).unwrap();
        let old = load_previous_coverage(&current);
        let emitted = regression_with_coverage_history(&report, Some(&old));
        assert_eq!(old.ratio, Some(0.5));
        assert_eq!(
            emitted["tests"]["coverage_comparison"]["source"]["metric_path"],
            "/quality/coverage/heuristic_ratio"
        );
        assert!(emitted["tests"]["coverage_comparison"]["source"]["review_range"].is_null());
        assert!(emitted["tests"]["coverage_comparison"]["source"]["run_freshness"].is_null());
    }

    #[test]
    fn previous_run_without_fingerprint_keeps_provenance_but_is_not_comparable() {
        let temp = tempfile::tempdir().unwrap();
        let previous = temp.path().join("20261015-225515-old");
        let current = temp.path().join("20261018-053545-new");
        fs::create_dir_all(previous.join("00_summary")).unwrap();
        fs::create_dir_all(&current).unwrap();
        fs::write(
            previous.join("report.json"),
            json!({"regression":{"tests":{"coverage_ratio":0.8,"untested_code_count":1}}})
                .to_string(),
        )
        .unwrap();
        let history = load_previous_coverage(&current);
        assert_eq!(history.ratio, Some(0.8));
        assert_eq!(history.metric_fingerprint, None);
        assert_eq!(history.repo_identity, None);

        let ctx = regression::RegressionContext {
            coverage_ratio: Some(0.2),
            base_coverage_ratio: history.ratio,
            base_untested_critical_count: history.untested_count,
            base_metric_fingerprint: history.metric_fingerprint.clone(),
            repo_identity: Some("acme/widgets".into()),
            base_repo_identity: history.repo_identity.clone(),
            untested_critical_files: vec!["src/a.rs".into(), "src/b.rs".into()],
            ..Default::default()
        };
        let report = regression::compute_regression(&ctx);
        assert_eq!(
            report.tests.comparison_status,
            regression::tests::CoverageComparisonStatus::NotComparable
        );
        assert!(!report.tests.coverage_regression_detected);
        assert_eq!(report.tests.base_coverage_ratio, Some(0.8));
        let emitted = regression_with_coverage_history(&report, Some(&history));
        assert_eq!(
            emitted["tests"]["coverage_comparison"]["comparison_status"],
            "not_comparable"
        );
        assert_eq!(
            emitted["tests"]["coverage_comparison"]["source_status"],
            "recorded"
        );
        assert!(emitted["tests"]["coverage_comparison"]["source"]["metric_fingerprint"].is_null());
        assert!(emitted["tests"]["coverage_comparison"]["source"]["repo_identity"].is_null());
    }

    fn previous_run_dir(temp: &Path, name: &str, report: serde_json::Value) -> PathBuf {
        let previous = temp.join(name);
        fs::create_dir_all(previous.join("00_summary")).unwrap();
        fs::write(previous.join("report.json"), report.to_string()).unwrap();
        previous
    }

    fn analyze_against(
        history: &PreviousCoverage,
        current_repo: &str,
        ratio: Option<f64>,
        untested: &[&str],
    ) -> regression::tests::TestRegression {
        let ctx = regression::RegressionContext {
            coverage_ratio: ratio,
            base_coverage_ratio: history.ratio,
            base_untested_critical_count: history.untested_count,
            base_metric_fingerprint: history.metric_fingerprint.clone(),
            repo_identity: Some(current_repo.to_string()),
            base_repo_identity: history.repo_identity.clone(),
            untested_critical_files: untested.iter().map(|path| path.to_string()).collect(),
            file_stats: untested
                .iter()
                .map(|path| (path.to_string(), 'M', 10, 5))
                .collect(),
            ..Default::default()
        };
        regression::compute_regression(&ctx).tests
    }

    /// A docs-only previous run (ratio null, count 0) with the current
    /// fingerprint measured nothing: through the real loader it must not turn
    /// one untested source file into a historical regression.
    #[test]
    fn count_only_previous_run_is_loaded_as_provenance_but_not_compared() {
        let temp = tempfile::tempdir().unwrap();
        previous_run_dir(
            temp.path(),
            "20261015-225515-old",
            json!({
                "meta": {"repo": {"full_name": "acme/widgets"}},
                "regression": {"tests": {"coverage_ratio": null, "untested_code_count": 0,
                    "metric_fingerprint": regression::tests::COVERAGE_METRIC_FINGERPRINT}}
            }),
        );
        let current = temp.path().join("20261018-053545-new");
        fs::create_dir_all(&current).unwrap();
        let history = load_previous_coverage(&current);
        assert_eq!(history.ratio, None);
        assert_eq!(history.untested_count, Some(0));
        assert!(
            history.source.is_some(),
            "count-only record still supplies provenance"
        );

        let tests = analyze_against(&history, "acme/widgets", Some(0.0), &["src/a.rs"]);
        assert_eq!(
            tests.comparison_status,
            regression::tests::CoverageComparisonStatus::NotComparable
        );
        assert!(
            tests
                .comparison_reason
                .as_deref()
                .unwrap()
                .contains("count-only")
        );
        assert!(!tests.coverage_regression_detected);
        assert!(tests.low_test_match_detected);
    }

    /// A measured previous ratio does not make a current run without changed
    /// source files comparable.
    #[test]
    fn unmeasured_current_run_is_not_compared_with_a_measured_previous_run() {
        let temp = tempfile::tempdir().unwrap();
        previous_run_dir(
            temp.path(),
            "20261015-225515-old",
            json!({
                "meta": {"repo": {"full_name": "acme/widgets"}},
                "regression": {"tests": {"coverage_ratio": 0.9, "untested_code_count": 1,
                    "metric_fingerprint": regression::tests::COVERAGE_METRIC_FINGERPRINT}}
            }),
        );
        let current = temp.path().join("20261018-053545-new");
        fs::create_dir_all(&current).unwrap();
        let history = load_previous_coverage(&current);
        assert_eq!(history.ratio, Some(0.9));

        let tests = analyze_against(&history, "acme/widgets", None, &[]);
        assert_eq!(
            tests.comparison_status,
            regression::tests::CoverageComparisonStatus::NotComparable
        );
        assert_eq!(tests.coverage_delta, None);
        assert!(!tests.coverage_regression_detected);
    }

    /// Two repositories writing into one explicit output directory: the loader
    /// finds the other project's run, the comparison refuses it by identity.
    #[test]
    fn previous_run_of_another_repository_is_not_compared() {
        let temp = tempfile::tempdir().unwrap();
        previous_run_dir(
            temp.path(),
            "20261015-225515-old",
            json!({
                "meta": {"repo": {"full_name": "acme/widgets"}},
                "regression": {"tests": {"coverage_ratio": 0.9, "untested_code_count": 1,
                    "metric_fingerprint": regression::tests::COVERAGE_METRIC_FINGERPRINT}}
            }),
        );
        let current = temp.path().join("20261018-053545-new");
        fs::create_dir_all(&current).unwrap();
        let history = load_previous_coverage(&current);
        assert_eq!(history.repo_identity.as_deref(), Some("acme/widgets"));

        let tests = analyze_against(&history, "acme/gadgets", Some(0.1), &["src/a.rs"]);
        assert_eq!(
            tests.comparison_status,
            regression::tests::CoverageComparisonStatus::NotComparable
        );
        assert!(
            tests
                .comparison_reason
                .as_deref()
                .unwrap()
                .contains("acme/widgets")
        );
        assert!(!tests.coverage_regression_detected);

        // Same repository, same fingerprint, measured both sides, another
        // review range: comparable, and the decline is detected.
        let tests = analyze_against(&history, "acme/widgets", Some(0.1), &["src/a.rs"]);
        assert_eq!(
            tests.comparison_status,
            regression::tests::CoverageComparisonStatus::Comparable
        );
        assert!(tests.coverage_regression_detected);
        assert!(
            tests
                .coverage_delta
                .is_some_and(|delta| (delta + 0.8).abs() < 1e-9)
        );
    }

    #[cfg(unix)]
    #[test]
    fn historical_loaders_preserve_quality_status_with_legacy_bool_fallback() {
        let temp = tempfile::tempdir().unwrap();
        previous_run_dir(
            temp.path(),
            "20261220-090000",
            json!({
                "gate": {"quality_pass": false},
                "checks": []
            }),
        );
        previous_run_dir(
            temp.path(),
            "20261220-100000",
            json!({
                "gate": {"quality_pass": false, "quality_status": "not_evaluated"},
                "checks": []
            }),
        );
        previous_run_dir(
            temp.path(),
            "20261220-110000",
            json!({
                "gate": {"quality_pass": false, "quality_status": "incomplete"},
                "checks": []
            }),
        );
        let current = temp.path().join("20261220-120000");
        fs::create_dir_all(&current).unwrap();
        std::os::unix::fs::symlink("20261220-110000", temp.path().join("latest")).unwrap();

        let delta = load_previous_run_delta(&current).expect("delta");
        assert!(!delta.quality_pass_before);
        assert_eq!(
            delta.quality_status_before,
            Some(QualityEvaluationStatus::Incomplete)
        );
        assert_eq!(
            delta.effective_quality_status_before(),
            QualityEvaluationStatus::Incomplete
        );

        let history = load_run_history(&current, 10);
        assert_eq!(history.len(), 3);
        // Newest first: incomplete, not_evaluated, legacy false (no quality_status).
        assert_eq!(
            history[0].quality_status,
            Some(QualityEvaluationStatus::Incomplete)
        );
        assert_eq!(
            history[0].effective_quality_status(),
            QualityEvaluationStatus::Incomplete
        );
        assert_eq!(
            history[1].quality_status,
            Some(QualityEvaluationStatus::NotEvaluated)
        );
        assert_eq!(
            history[1].effective_quality_status(),
            QualityEvaluationStatus::NotEvaluated
        );
        assert_eq!(history[2].quality_status, None);
        assert_eq!(
            history[2].effective_quality_status(),
            QualityEvaluationStatus::Failed
        );
    }
}
