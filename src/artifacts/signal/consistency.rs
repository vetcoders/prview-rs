//! Cross-artifact consistency checker.
//!
//! Compares key counters between MERGE_GATE, report.json, coverage, breaking
//! changes, and inline findings to detect mismatches that would erode trust.
//! Also re-derives the PR_REVIEW.md checklist claims from the serialized check
//! statuses, so a ticked claim the checks do not earn is a caught mismatch.

use crate::artifacts::{ChecklistCheckOutcome, PrChecklistItem, derive_pr_checklist};
use serde::Serialize;
use std::path::Path;

/// Counters recovered from the ALREADY-SERIALIZED artifacts on disk.
///
/// This is the independent side of the cross-check. MERGE_GATE.json computes its
/// verdict via `derive_decision(...)` and report.json serializes the dashboard
/// context's verdict — both from the same inputs, so a mismatch means a real
/// divergence (the b1697d4 vocabulary-drift class the old self-comparing checker
/// could never see). A missing or unparseable artifact yields `None` for that
/// source, so the pair is simply not checked — never faked into a green result.
#[derive(Debug, Default)]
pub struct DiskArtifactCounters {
    pub verdict_gate: Option<String>,
    pub quality_pass_gate: Option<bool>,
    pub quality_status_gate: Option<String>,
    pub executed_checks_gate: Option<usize>,
    pub skipped_checks_gate: Option<usize>,
    pub findings_count_gate: Option<usize>,
    pub inline_status_gate: Option<String>,
    pub inline_effective_class_gate: Option<String>,
    pub findings_count_sarif: Option<usize>,
    pub verdict_report: Option<String>,
    pub quality_pass_report: Option<bool>,
    pub quality_status_report: Option<String>,
    pub executed_checks_report: Option<usize>,
    pub skipped_checks_report: Option<usize>,
    pub files_changed_report: Option<usize>,
    pub findings_count_report: Option<usize>,
    pub inline_status_report: Option<String>,
    pub inline_effective_class_report: Option<String>,
    pub commit_count_report: Option<usize>,
    /// Checklist marks rendered in `PR_REVIEW.md` (pack root); `None` only when
    /// the file itself is absent or unreadable.
    pub pr_checklist: Option<Vec<(PrChecklistItem, Option<bool>)>>,
    /// The file exists but cannot be read as UTF-8 (including a broken link).
    pub pr_checklist_unreadable: bool,
    /// `(name, outcome)` per readable check serialized in report.json `/checks`.
    pub check_outcomes_report: Option<Vec<(String, ChecklistCheckOutcome)>>,
    /// How much of report.json `/checks` could not be read: one per entry
    /// without a string `name`, matching canonical `id`, valid `status`, and
    /// boolean `cached`, or not matched by an executed row in MERGE_GATE.json;
    /// also counts gate rows missing from report.json, or a `/checks` that is
    /// missing or not an array.
    /// `report.json` always serializes all four, so a
    /// nonzero count is a damaged artifact, never a quiet subset.
    pub check_entries_unreadable: usize,
    /// Coverage counters parsed independently from `20_quality/coverage-delta.txt`.
    pub coverage_delta_disk: Option<DiskCoverageDelta>,
    /// `20_quality/coverage-delta.txt` exists on disk (including a broken symlink)
    /// but cannot be read as UTF-8, lacks a valid `Summary:` line, or carries
    /// conflicting duplicate sections/summaries.
    pub coverage_delta_unreadable: bool,
    /// Coverage counters parsed independently from `report.json` (`/quality/coverage` + `/regression/tests`).
    pub coverage_report_disk: Option<DiskCoverageReport>,
    /// `report.json` exists with a `/quality/coverage` section whose required
    /// `matched`/`total` counters are missing or have an invalid JSON type
    /// (or `/regression/tests/untested_code_count` is present with an invalid
    /// non-integer, non-null type).
    pub coverage_report_malformed: bool,
    /// Coverage narrative claims parsed from `PR_REVIEW.md` (and `REVIEW_SUMMARY.md` when present).
    pub pr_review_coverage: Option<NarrativeCoverageClaims>,
    pub review_summary_coverage: Option<NarrativeCoverageClaims>,
}

/// Independent coverage counters recovered from `20_quality/coverage-delta.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskCoverageDelta {
    pub matched: usize,
    pub total: usize,
    pub pct: Option<u32>,
    pub uncovered_count: usize,
}

/// Independent coverage counters recovered from `report.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct DiskCoverageReport {
    pub matched: usize,
    pub total: usize,
    /// Published `/quality/coverage/measured`, when present.
    pub measured: Option<bool>,
    /// Published `/quality/coverage/heuristic_ratio`:
    /// `Some(Some(r))` = finite number, `Some(None)` = explicit JSON `null`, `None` = absent.
    pub heuristic_ratio: Option<Option<f64>>,
    /// True when `/quality/coverage/measured` or `/quality/coverage/heuristic_ratio`
    /// is present with a non-matching JSON type or non-finite number.
    pub ratio_or_measured_malformed: bool,
    pub pct: Option<u32>,
    pub untested_code_count: Option<usize>,
}

/// Coverage warnings parsed from rendered narrative markdown (`PR_REVIEW.md` / `REVIEW_SUMMARY.md`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NarrativeCoverageClaims {
    /// Distinct `(pct, matched, total)` entries parsed from
    /// `Test-change matching: P% (M/T changed code files...)`.
    pub matching_lines: Vec<(u32, usize, usize)>,
    /// Distinct counts N parsed from
    /// `Coverage alert: N code files changed without test changes`.
    pub zero_test_alert_counts: Vec<usize>,
}

fn parse_coverage_delta_txt(text: &str) -> Option<DiskCoverageDelta> {
    let mut seen_uncovered_section = false;
    let mut in_uncovered = false;
    let mut uncovered_count = 0usize;
    let mut summary: Option<(usize, usize, Option<u32>)> = None;

    for line in text.lines() {
        if line.starts_with("MODIFIED_NO_TEST_CHANGE") {
            if seen_uncovered_section {
                return None;
            }
            seen_uncovered_section = true;
            in_uncovered = true;
            continue;
        }
        if in_uncovered {
            if line.trim().is_empty() || line.starts_with("Note:") || !line.starts_with("  ") {
                in_uncovered = false;
            } else {
                uncovered_count += 1;
                continue;
            }
        }
        if let Some(rest) = line.strip_prefix("Summary: ") {
            let (ratio_part, tail) = rest.split_once(' ')?;
            let (m_str, t_str) = ratio_part.split_once('/')?;
            let matched = m_str.parse::<usize>().ok()?;
            let total = t_str.parse::<usize>().ok()?;
            let (_, paren) = tail.rsplit_once('(')?;
            let inner = paren.strip_suffix(')')?;
            let pct = if inner == crate::artifacts::signal::COVERAGE_NOT_MEASURED {
                None
            } else {
                let digits = inner.strip_suffix('%')?;
                Some(digits.parse::<u32>().ok()?)
            };
            // Duplicate `Summary:` lines (especially conflicting ones) fail closed.
            if summary.is_some() {
                return None;
            }
            summary = Some((matched, total, pct));
        }
    }

    let (matched, total, pct) = summary?;
    Some(DiskCoverageDelta {
        matched,
        total,
        pct,
        uncovered_count,
    })
}

fn parse_narrative_coverage_claims(markdown: &str) -> NarrativeCoverageClaims {
    let mut claims = NarrativeCoverageClaims::default();
    for line in markdown.lines() {
        let trimmed = line.trim().trim_start_matches("- ").trim();
        if let Some(rest) = trimmed.strip_prefix("Test-change matching: ")
            && let Some((pct_str, after_pct)) = rest.split_once("% (")
            && let Some((ratio, _)) = after_pct.split_once(' ')
            && let Some((m_str, t_str)) = ratio.split_once('/')
            && let (Ok(pct), Ok(matched), Ok(total)) = (
                pct_str.parse::<u32>(),
                m_str.parse::<usize>(),
                t_str.parse::<usize>(),
            )
        {
            let entry = (pct, matched, total);
            if !claims.matching_lines.contains(&entry) {
                claims.matching_lines.push(entry);
            }
        }
        if let Some(rest) = trimmed.strip_prefix("Coverage alert: ")
            && let Some((count_str, after)) = rest.split_once(' ')
            && after.contains("without test changes")
            && let Ok(count) = count_str.parse::<usize>()
            && !claims.zero_test_alert_counts.contains(&count)
        {
            claims.zero_test_alert_counts.push(count);
        }
    }
    claims
}

/// Read the serialized cross-artifact counters under `pack_root` (the pack
/// out_dir): MERGE_GATE.json (`00_summary/`), INLINE_FINDINGS.sarif
/// (`30_context/`, absent when there are zero findings), and report.json (pack
/// root, absent while it is still being built). Absent/unparseable → `None`.
pub fn read_disk_artifact_counters(pack_root: &Path) -> DiskArtifactCounters {
    fn load_json(path: std::path::PathBuf) -> Option<serde_json::Value> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }
    fn usize_at(value: &serde_json::Value, pointer: &str) -> Option<usize> {
        value
            .pointer(pointer)
            .and_then(serde_json::Value::as_u64)
            .map(|n| n as usize)
    }
    fn string_at(value: &serde_json::Value, pointer: &str) -> Option<String> {
        value
            .pointer(pointer)
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }
    fn bool_at(value: &serde_json::Value, pointer: &str) -> Option<bool> {
        value.pointer(pointer).and_then(serde_json::Value::as_bool)
    }
    fn report_status_from_gate(raw: &str) -> Option<&'static str> {
        Some(match raw {
            "passed" => "PASS",
            "failed" => "FAIL",
            "error" => "ERROR",
            "skipped" => "SKIP",
            "warnings" => "WARN",
            _ => return None,
        })
    }

    let mut out = DiskArtifactCounters::default();

    let gate = load_json(pack_root.join("00_summary").join("MERGE_GATE.json"));
    if let Some(gate) = gate.as_ref() {
        out.verdict_gate = string_at(gate, "/decision/verdict");
        out.quality_pass_gate = bool_at(gate, "/decision/quality_pass");
        out.quality_status_gate = string_at(gate, "/decision/quality_status");
        out.executed_checks_gate = usize_at(gate, "/checks_summary/executed").or_else(|| {
            gate.pointer("/checks")
                .and_then(serde_json::Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter(|row| row["status"].as_str() != Some("skipped"))
                        .count()
                })
        });
        out.skipped_checks_gate = usize_at(gate, "/checks_summary/skipped").or_else(|| {
            gate.pointer("/checks")
                .and_then(serde_json::Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter(|row| row["status"].as_str() == Some("skipped"))
                        .count()
                })
        });
        out.findings_count_gate = usize_at(gate, "/inline_findings/findings_count");
        out.inline_status_gate = string_at(gate, "/inline_findings/status");
        out.inline_effective_class_gate = string_at(gate, "/inline_findings/effective_class");
    }
    // The gate independently serializes every evaluated check. Compare the
    // complete set of executed rows, including name, status and cache state:
    // id normalization alone is not injective ("Cargo check" and "cargo"
    // both map to "cargo"), and a missing failed row could hide a veto.
    let mut gate_checks = gate
        .as_ref()
        .and_then(|gate| gate.get("checks"))
        .map(|checks| {
            checks.as_array().and_then(|checks| {
                checks
                    .iter()
                    .map(|check| {
                        let cached = check.get("cached")?;
                        if cached.is_null() {
                            return Some(None);
                        }
                        Some(Some((
                            check.get("id")?.as_str()?,
                            check.get("name")?.as_str()?,
                            report_status_from_gate(check.get("status")?.as_str()?)?,
                            cached.as_bool()?,
                        )))
                    })
                    .collect::<Option<Vec<_>>>()
                    .map(|rows| rows.into_iter().flatten().collect::<Vec<_>>())
            })
        });

    if let Some(sarif) = load_json(pack_root.join("30_context").join("INLINE_FINDINGS.sarif")) {
        out.findings_count_sarif = sarif
            .pointer("/runs/0/results")
            .and_then(|r| r.as_array())
            .map(Vec::len);
    }

    let report_path = pack_root.join("report.json");
    let (report, unreadable_report) = match std::fs::read(&report_path) {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(report) => (Some(report), false),
            Err(_) => (None, true),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A broken symlink is present even though following it yields ENOENT.
            let absent = matches!(
                std::fs::symlink_metadata(&report_path),
                Err(metadata_error) if metadata_error.kind() == std::io::ErrorKind::NotFound
            );
            (None, !absent)
        }
        Err(_) => (None, true),
    };
    if let Some(report) = report {
        out.verdict_report = string_at(&report, "/gate/verdict");
        out.quality_pass_report = bool_at(&report, "/gate/quality_pass");
        out.quality_status_report = string_at(&report, "/gate/quality_status");
        out.executed_checks_report = usize_at(&report, "/checks_summary/executed").or_else(|| {
            report
                .pointer("/checks")
                .and_then(serde_json::Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter(|row| row["status"].as_str() != Some("SKIP"))
                        .count()
                })
        });
        out.skipped_checks_report = usize_at(&report, "/checks_summary/skipped").or_else(|| {
            let mut ids = std::collections::BTreeSet::new();
            if let Some(rows) = report
                .pointer("/checks")
                .and_then(serde_json::Value::as_array)
            {
                for row in rows {
                    if row["status"].as_str() == Some("SKIP")
                        && let Some(id) = row["id"].as_str()
                    {
                        ids.insert(id.to_string());
                    }
                }
            }
            if let Some(rows) = report
                .pointer("/checks_skipped")
                .and_then(serde_json::Value::as_array)
            {
                for row in rows {
                    if let Some(id) = row["id"].as_str() {
                        ids.insert(id.to_string());
                    }
                }
            }
            Some(ids.len())
        });
        out.files_changed_report = usize_at(&report, "/diff/stats/files_changed");
        out.findings_count_report = usize_at(&report, "/quality/sarif/findings_count");
        out.inline_status_report = string_at(&report, "/quality/sarif/status");
        out.inline_effective_class_report = string_at(&report, "/quality/sarif/effective_class");
        out.commit_count_report = usize_at(&report, "/diff/stats/commits");
        if let Some(coverage_section) = report.pointer("/quality/coverage") {
            let parsed_matched = coverage_section
                .get("matched")
                .and_then(serde_json::Value::as_u64)
                .map(|n| n as usize);
            let parsed_total = coverage_section
                .get("total")
                .and_then(serde_json::Value::as_u64)
                .map(|n| n as usize);
            if let (Some(matched), Some(total)) = (parsed_matched, parsed_total) {
                let mut ratio_or_measured_malformed = false;
                let measured = match coverage_section.get("measured") {
                    Some(v) => match v.as_bool() {
                        Some(b) => Some(b),
                        None => {
                            ratio_or_measured_malformed = true;
                            None
                        }
                    },
                    None => None,
                };
                let heuristic_ratio = match coverage_section.get("heuristic_ratio") {
                    Some(serde_json::Value::Null) => Some(None),
                    Some(v) => match v.as_f64().filter(|r| r.is_finite()) {
                        Some(r) => Some(Some(r)),
                        None => {
                            ratio_or_measured_malformed = true;
                            None
                        }
                    },
                    None => None,
                };
                let pct = if measured == Some(false) {
                    None
                } else if let Some(published_ratio) = heuristic_ratio {
                    published_ratio.map(|r| (r * 100.0) as u32)
                } else {
                    (total > 0).then(|| (matched as f64 / total as f64 * 100.0) as u32)
                };
                let untested_code_count =
                    match report.pointer("/regression/tests/untested_code_count") {
                        Some(serde_json::Value::Null) | None => None,
                        Some(v) => match v.as_u64() {
                            Some(n) => Some(n as usize),
                            None => {
                                out.coverage_report_malformed = true;
                                None
                            }
                        },
                    };
                out.coverage_report_disk = Some(DiskCoverageReport {
                    matched,
                    total,
                    measured,
                    heuristic_ratio,
                    ratio_or_measured_malformed,
                    pct,
                    untested_code_count,
                });
            } else {
                out.coverage_report_malformed = true;
            }
        }
        let mut outcomes = Vec::new();
        match report.pointer("/checks").and_then(|c| c.as_array()) {
            Some(checks) => {
                for check in checks {
                    let name = check.get("name").and_then(|v| v.as_str());
                    let id = check.get("id").and_then(|v| v.as_str());
                    let outcome = check
                        .get("status")
                        .and_then(|v| v.as_str())
                        .and_then(|status| {
                            check
                                .get("cached")
                                .and_then(|v| v.as_bool())
                                .and_then(|cached| {
                                    ChecklistCheckOutcome::from_report_status(status, cached)
                                })
                        });
                    let status = check.get("status").and_then(|v| v.as_str());
                    let cached = check.get("cached").and_then(|v| v.as_bool());
                    let matches_gate = match (&mut gate_checks, name, id, status, cached) {
                        (
                            Some(Some(gate_checks)),
                            Some(name),
                            Some(id),
                            Some(status),
                            Some(cached),
                        ) => {
                            if let Some(index) = gate_checks
                                .iter()
                                .position(|gate_row| *gate_row == (id, name, status, cached))
                            {
                                gate_checks.remove(index);
                                true
                            } else {
                                false
                            }
                        }
                        (None, _, _, _, _) => true,
                        _ => false,
                    };
                    match (name, id, outcome, matches_gate) {
                        (Some(name), Some(id), Some(outcome), true)
                            if id == crate::check_id::check_id_from_name(name).as_str() =>
                        {
                            outcomes.push((name.to_string(), outcome));
                        }
                        _ => out.check_entries_unreadable += 1,
                    }
                }
                match gate_checks {
                    Some(Some(rows)) => out.check_entries_unreadable += rows.len(),
                    Some(None) | None if out.check_entries_unreadable == 0 => {
                        // A report without a readable gate has no independent
                        // identity evidence, even when every row is locally
                        // well formed and the rendered marks happen to agree.
                        out.check_entries_unreadable = 1;
                    }
                    _ => {}
                }
            }
            None => out.check_entries_unreadable += 1,
        }
        out.check_outcomes_report = Some(outcomes);
    } else if unreadable_report {
        // An absent report is expected while the pack is being built. A report
        // that exists but cannot be read or decoded has lost its check evidence.
        out.check_entries_unreadable = 1;
        out.check_outcomes_report = Some(Vec::new());
    }

    let delta_path = pack_root.join("20_quality").join("coverage-delta.txt");
    match std::fs::read_to_string(&delta_path) {
        Ok(delta_text) => match parse_coverage_delta_txt(&delta_text) {
            Some(parsed) => out.coverage_delta_disk = Some(parsed),
            None => out.coverage_delta_unreadable = true,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A broken symlink is present even though following it yields ENOENT.
            out.coverage_delta_unreadable = !matches!(
                std::fs::symlink_metadata(&delta_path),
                Err(metadata_error) if metadata_error.kind() == std::io::ErrorKind::NotFound
            );
        }
        Err(_) => out.coverage_delta_unreadable = true,
    }

    let checklist_path = pack_root.join("PR_REVIEW.md");
    match std::fs::read_to_string(&checklist_path) {
        Ok(text) => {
            out.pr_checklist = Some(crate::artifacts::parse_pr_checklist(&text));
            out.pr_review_coverage = Some(parse_narrative_coverage_claims(&text));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A broken symlink has an entry even though following it yields ENOENT.
            out.pr_checklist_unreadable = !matches!(
                std::fs::symlink_metadata(&checklist_path),
                Err(metadata_error) if metadata_error.kind() == std::io::ErrorKind::NotFound
            );
        }
        Err(_) => out.pr_checklist_unreadable = true,
    }

    if let Ok(summary_text) = std::fs::read_to_string(pack_root.join("REVIEW_SUMMARY.md")) {
        out.review_summary_coverage = Some(parse_narrative_coverage_claims(&summary_text));
    }

    out
}

#[derive(Debug, Clone, Serialize)]
pub struct ConsistencyWarning {
    pub field: String,
    pub sources: Vec<ConsistencySource>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConsistencySource {
    pub artifact: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConsistencyReport {
    pub warnings: Vec<ConsistencyWarning>,
    pub checked_fields: usize,
    pub consistent: bool,
}

impl ConsistencyReport {
    /// Fold the provenance cross-check into this report.
    ///
    /// A contradiction between what the run says about its substrate and what a
    /// check says about the tree it read is a consistency failure like any
    /// counter mismatch: the pack cannot be published as `consistent` while two
    /// of its own statements describe different trees.
    pub fn merge_provenance(&mut self, provenance: &ProvenanceConsistency) {
        self.checked_fields += provenance.comparisons;
        for contradiction in &provenance.contradictions {
            self.warnings.push(ConsistencyWarning {
                field: contradiction.field.to_string(),
                sources: vec![
                    ConsistencySource {
                        artifact: "PROVENANCE.json (run)".to_string(),
                        value: contradiction.run_value.clone(),
                    },
                    ConsistencySource {
                        artifact: format!("PROVENANCE.json (check {})", contradiction.check_id),
                        value: contradiction.check_value.clone(),
                    },
                ],
                message: format!("{}: {}", contradiction.code, contradiction.explanation),
            });
        }
        self.consistent = self.warnings.is_empty();
    }

    /// Fold the PR checklist cross-check into this report.
    ///
    /// Each rendered checklist mark in `PR_REVIEW.md` is compared with the claim
    /// `derive_pr_checklist` makes from `checks` (the statuses serialized in, or
    /// about to be serialized into, `checks_artifact`). A ticked universal claim
    /// ("No lint errors") next to a failed check of that category is the vbl-190
    /// class; a claim left unticked that the checks earn is the same divergence
    /// in the other direction.
    ///
    /// Fail-closed on unreadable evidence: an item whose line is missing or
    /// carries an unknown mark is compared and reported, and `unreadable_checks`
    /// entries in `checks_artifact` or an unreadable `PR_REVIEW.md` withhold the
    /// comparison behind one warning rather than using incomplete evidence. Only an absent
    /// side — no `PR_REVIEW.md`, or no serialized checks — is not compared.
    pub fn merge_pr_checklist(
        &mut self,
        rendered: Option<&[(PrChecklistItem, Option<bool>)]>,
        unreadable_rendered: bool,
        checks: Option<&[(String, ChecklistCheckOutcome)]>,
        unreadable_checks: usize,
        checks_artifact: &str,
    ) {
        if unreadable_rendered {
            self.checked_fields += 1;
            self.warnings.push(ConsistencyWarning {
                field: "pr_checklist".to_string(),
                sources: vec![ConsistencySource {
                    artifact: "PR_REVIEW.md".to_string(),
                    value: "unreadable file".to_string(),
                }],
                message:
                    "PR checklist not verifiable: PR_REVIEW.md exists but cannot be read as UTF-8"
                        .to_string(),
            });
            self.consistent = self.warnings.is_empty();
            return;
        }
        let (Some(rendered), Some(checks)) = (rendered, checks) else {
            return;
        };
        if unreadable_checks > 0 {
            self.checked_fields += 1;
            self.warnings.push(ConsistencyWarning {
                field: "pr_checklist".to_string(),
                sources: vec![ConsistencySource {
                    artifact: checks_artifact.to_string(),
                    value: format!("unreadable `/checks` entries: {unreadable_checks}"),
                }],
                message: format!(
                    "PR checklist not verifiable: {checks_artifact} has `/checks` entries without a matching name/id, readable status and cached flag, or rows disagreeing with MERGE_GATE.json ({unreadable_checks}), so the PR_REVIEW.md claims cannot be re-derived from it"
                ),
            });
            self.consistent = self.warnings.is_empty();
            return;
        }
        let outcomes: Vec<_> = checks
            .iter()
            .map(|(name, outcome)| (name.as_str(), *outcome))
            .collect();
        let mark = |ticked: bool| if ticked { "[x]" } else { "[ ]" };
        for claim in derive_pr_checklist(&outcomes) {
            self.checked_fields += 1;
            let earned = claim.ticked();
            let why = if !claim.not_passed.is_empty() {
                format!("not passed: {}", claim.not_passed.join(", "))
            } else if claim.executed.is_empty() {
                "no check of this category executed".to_string()
            } else {
                format!("every executed check passed: {}", claim.executed.join(", "))
            };
            let rendered_mark = rendered
                .iter()
                .find(|(item, _)| *item == claim.item)
                .and_then(|(_, line_mark)| *line_mark);
            let (rendered_value, message) = match rendered_mark {
                Some(rendered_mark) if rendered_mark == earned => continue,
                Some(rendered_mark) => (
                    mark(rendered_mark).to_string(),
                    format!(
                        "PR checklist mismatch: PR_REVIEW.md renders {} '{}', but the {} check statuses earn {} ({why})",
                        mark(rendered_mark),
                        claim.item.label(),
                        checks_artifact,
                        mark(earned),
                    ),
                ),
                None => (
                    "no readable line".to_string(),
                    format!(
                        "PR checklist line unreadable: PR_REVIEW.md has no single readable '{}' line in the PR Template's `## Checklist`, where the {} check statuses earn {} ({why})",
                        claim.item.label(),
                        checks_artifact,
                        mark(earned),
                    ),
                ),
            };
            self.warnings.push(ConsistencyWarning {
                field: format!("pr_checklist.{}", claim.item.key()),
                sources: vec![
                    ConsistencySource {
                        artifact: "PR_REVIEW.md".to_string(),
                        value: rendered_value,
                    },
                    ConsistencySource {
                        artifact: checks_artifact.to_string(),
                        value: format!("{} ({why})", mark(earned)),
                    },
                ],
                message,
            });
        }
        self.consistent = self.warnings.is_empty();
    }

    /// Fold cross-artifact coverage consistency into this report.
    ///
    /// Verifies that `20_quality/coverage-delta.txt`, `report.json`
    /// (`/quality/coverage` and `/regression/tests/untested_code_count`),
    /// `PR_REVIEW.md`, and `REVIEW_SUMMARY.md` agree after inline-test recovery
    /// — catching divergences such as text warnings claiming "without test changes"
    /// while JSON reports 0 untested files.
    pub fn merge_coverage_consistency(
        &mut self,
        delta: Option<&DiskCoverageDelta>,
        delta_unreadable: bool,
        report: Option<&DiskCoverageReport>,
        report_malformed: bool,
        pr_review: Option<&NarrativeCoverageClaims>,
        review_summary: Option<&NarrativeCoverageClaims>,
    ) {
        if delta_unreadable {
            self.checked_fields += 1;
            self.warnings.push(ConsistencyWarning {
                field: "coverage_delta".to_string(),
                sources: vec![ConsistencySource {
                    artifact: "20_quality/coverage-delta.txt".to_string(),
                    value: "unreadable or invalid Summary".to_string(),
                }],
                message: "Coverage delta not verifiable: 20_quality/coverage-delta.txt exists but cannot be parsed or has duplicate Summary/section entries".to_string(),
            });
        }

        if report_malformed {
            self.checked_fields += 1;
            self.warnings.push(ConsistencyWarning {
                field: "coverage_report".to_string(),
                sources: vec![ConsistencySource {
                    artifact: "report.json (/quality/coverage)".to_string(),
                    value: "malformed or missing matched/total counters".to_string(),
                }],
                message: "Coverage report malformed: report.json /quality/coverage is present but matched, total, or untested_code_count is missing or has an invalid type".to_string(),
            });
        }

        if let Some(report) = report {
            if report.ratio_or_measured_malformed {
                self.checked_fields += 1;
                self.warnings.push(ConsistencyWarning {
                    field: "coverage_ratio".to_string(),
                    sources: vec![ConsistencySource {
                        artifact: "report.json (/quality/coverage)".to_string(),
                        value: "malformed measured/heuristic_ratio".to_string(),
                    }],
                    message: "Coverage metadata malformed: report.json /quality/coverage/measured or heuristic_ratio has an invalid type or non-finite value".to_string(),
                });
            }
            if let Some(measured) = report.measured {
                let expected_measured = report.total > 0;
                self.checked_fields += check_pair(
                    &mut self.warnings,
                    "coverage_measured",
                    Some(measured),
                    "report.json (/quality/coverage/measured)",
                    Some(expected_measured),
                    "report.json (total > 0)",
                );
            }
            if let Some(published_ratio) = report.heuristic_ratio {
                self.checked_fields += 1;
                let expected_ratio =
                    (report.total > 0).then(|| report.matched as f64 / report.total as f64);
                let ratio_matches = match (published_ratio, expected_ratio) {
                    (Some(published), Some(expected)) => (published - expected).abs() <= 1e-6,
                    (None, None) => true,
                    _ => false,
                };
                if !ratio_matches {
                    let fmt_ratio = |r: Option<f64>| {
                        r.map(|v| format!("{v:.6}"))
                            .unwrap_or_else(|| "null".to_string())
                    };
                    self.warnings.push(ConsistencyWarning {
                        field: "coverage_ratio".to_string(),
                        sources: vec![
                            ConsistencySource {
                                artifact: "report.json (/quality/coverage/heuristic_ratio)"
                                    .to_string(),
                                value: fmt_ratio(published_ratio),
                            },
                            ConsistencySource {
                                artifact: "report.json (matched/total)".to_string(),
                                value: format!(
                                    "{} ({}/{})",
                                    fmt_ratio(expected_ratio),
                                    report.matched,
                                    report.total
                                ),
                            },
                        ],
                        message: format!(
                            "Coverage ratio mismatch: report.json publishes heuristic_ratio={}, while matched/total is {}/{} ({})",
                            fmt_ratio(published_ratio),
                            report.matched,
                            report.total,
                            fmt_ratio(expected_ratio)
                        ),
                    });
                }
            }
        }

        if let (Some(delta), Some(report)) = (delta, report) {
            self.checked_fields += check_pair(
                &mut self.warnings,
                "coverage_matched",
                Some(delta.matched),
                "coverage-delta.txt",
                Some(report.matched),
                "report.json",
            );
            self.checked_fields += check_pair(
                &mut self.warnings,
                "coverage_total",
                Some(delta.total),
                "coverage-delta.txt",
                Some(report.total),
                "report.json",
            );
            if delta.pct.is_some() || report.pct.is_some() {
                let fmt_pct = |p: Option<u32>| {
                    p.map(|v| format!("{v}%"))
                        .unwrap_or_else(|| "not measured".to_string())
                };
                self.checked_fields += check_pair(
                    &mut self.warnings,
                    "coverage_pct",
                    Some(fmt_pct(delta.pct)),
                    "coverage-delta.txt",
                    Some(fmt_pct(report.pct)),
                    "report.json",
                );
            }
            self.checked_fields += check_pair(
                &mut self.warnings,
                "coverage_uncovered",
                Some(delta.uncovered_count),
                "coverage-delta.txt",
                Some(report.total.saturating_sub(report.matched)),
                "report.json (/quality/coverage)",
            );
            if let Some(untested_reg) = report.untested_code_count {
                self.checked_fields += check_pair(
                    &mut self.warnings,
                    "coverage_untested_regression",
                    Some(delta.uncovered_count),
                    "coverage-delta.txt",
                    Some(untested_reg),
                    "report.json (/regression/tests)",
                );
            }
        } else if let Some(report) = report
            && let Some(untested_reg) = report.untested_code_count
        {
            self.checked_fields += check_pair(
                &mut self.warnings,
                "coverage_untested_regression",
                Some(report.total.saturating_sub(report.matched)),
                "report.json (/quality/coverage)",
                Some(untested_reg),
                "report.json (/regression/tests)",
            );
        }

        for (artifact_name, claims) in [
            ("PR_REVIEW.md", pr_review),
            ("REVIEW_SUMMARY.md", review_summary),
        ] {
            let Some(claims) = claims else {
                continue;
            };
            if claims.matching_lines.len() > 1 {
                self.checked_fields += 1;
                let values: Vec<String> = claims
                    .matching_lines
                    .iter()
                    .map(|(pct, m, t)| format!("{pct}% ({m}/{t})"))
                    .collect();
                self.warnings.push(ConsistencyWarning {
                    field: "coverage_narrative".to_string(),
                    sources: vec![ConsistencySource {
                        artifact: artifact_name.to_string(),
                        value: values.join(" vs "),
                    }],
                    message: format!(
                        "Conflicting coverage narrative claims in {artifact_name}: {}",
                        values.join(" vs ")
                    ),
                });
            }
            if claims.zero_test_alert_counts.len() > 1 {
                self.checked_fields += 1;
                let values: Vec<String> = claims
                    .zero_test_alert_counts
                    .iter()
                    .map(|n| format!("{n} code files"))
                    .collect();
                self.warnings.push(ConsistencyWarning {
                    field: "coverage_narrative".to_string(),
                    sources: vec![ConsistencySource {
                        artifact: artifact_name.to_string(),
                        value: values.join(" vs "),
                    }],
                    message: format!(
                        "Conflicting coverage alert claims in {artifact_name}: {}",
                        values.join(" vs ")
                    ),
                });
            }
        }

        let reference = report
            .map(|r| {
                (
                    r.matched,
                    r.total,
                    r.pct,
                    r.untested_code_count,
                    "report.json",
                )
            })
            .or_else(|| {
                delta.map(|d| {
                    (
                        d.matched,
                        d.total,
                        d.pct,
                        Some(d.uncovered_count),
                        "coverage-delta.txt",
                    )
                })
            });

        if let Some((ref_matched, ref_total, ref_pct, ref_untested, ref_source)) = reference {
            for (artifact_name, claims) in [
                ("PR_REVIEW.md", pr_review),
                ("REVIEW_SUMMARY.md", review_summary),
            ] {
                let Some(claims) = claims else {
                    continue;
                };
                for &(pct, matched, total) in &claims.matching_lines {
                    self.checked_fields += 1;
                    let expected = (ref_pct, ref_matched, ref_total);
                    if (Some(pct), matched, total) != expected {
                        self.warnings.push(ConsistencyWarning {
                            field: "coverage_narrative".to_string(),
                            sources: vec![
                                ConsistencySource {
                                    artifact: artifact_name.to_string(),
                                    value: format!("{pct}% ({matched}/{total})"),
                                },
                                ConsistencySource {
                                    artifact: ref_source.to_string(),
                                    value: format!(
                                        "{} ({ref_matched}/{ref_total})",
                                        ref_pct
                                            .map(|v| format!("{v}%"))
                                            .unwrap_or_else(|| "not measured".to_string())
                                    ),
                                },
                            ],
                            message: format!(
                                "Coverage narrative mismatch: {artifact_name} reports {pct}% ({matched}/{total}), while {ref_source} reports {ref_matched}/{ref_total}"
                            ),
                        });
                    }
                }
                for &alert_count in &claims.zero_test_alert_counts {
                    self.checked_fields += 1;
                    let contradicts_reference = ref_matched > 0
                        || ref_untested.is_some_and(|u| u == 0 || alert_count != u)
                        || (ref_untested.is_none() && (ref_total == 0 || alert_count != ref_total));
                    if contradicts_reference {
                        self.warnings.push(ConsistencyWarning {
                            field: "coverage_narrative".to_string(),
                            sources: vec![
                                ConsistencySource {
                                    artifact: artifact_name.to_string(),
                                    value: format!(
                                        "Coverage alert: {alert_count} code files changed without test changes"
                                    ),
                                },
                                ConsistencySource {
                                    artifact: ref_source.to_string(),
                                    value: format!(
                                        "matched={ref_matched}/{ref_total}, untested={}",
                                        ref_untested
                                            .map(|u| u.to_string())
                                            .unwrap_or_else(|| "n/a".to_string())
                                    ),
                                },
                            ],
                            message: format!(
                                "Coverage narrative contradiction: {artifact_name} warns '{alert_count} code files changed without test changes', while {ref_source} reports {ref_matched}/{ref_total} matched (untested={})",
                                ref_untested
                                    .map(|u| u.to_string())
                                    .unwrap_or_else(|| "n/a".to_string())
                            ),
                        });
                    }
                }
            }
        }

        self.consistent = self.warnings.is_empty();
    }
}

/// Snapshot of key counters collected from different artifact surfaces.
#[derive(Debug, Default)]
pub struct ArtifactCounters {
    pub files_changed_diff: Option<usize>,
    pub files_changed_report: Option<usize>,
    pub findings_count_sarif: Option<usize>,
    pub findings_count_gate: Option<usize>,
    pub findings_count_report: Option<usize>,
    pub breaking_count_signal: Option<usize>,
    pub breaking_count_report: Option<usize>,
    pub executed_checks_gate: Option<usize>,
    pub executed_checks_report: Option<usize>,
    pub skipped_checks_gate: Option<usize>,
    pub skipped_checks_report: Option<usize>,
    pub commit_count_diff: Option<usize>,
    pub commit_count_report: Option<usize>,
    pub verdict_gate: Option<String>,
    pub verdict_report: Option<String>,
    pub inline_status_gate: Option<String>,
    pub inline_status_report: Option<String>,
    pub inline_effective_class_gate: Option<String>,
    pub inline_effective_class_report: Option<String>,
    pub quality_pass_gate: Option<bool>,
    pub quality_pass_report: Option<bool>,
    pub quality_status_gate: Option<String>,
    pub quality_status_report: Option<String>,
}

impl ArtifactCounters {
    pub fn check_consistency(&self) -> ConsistencyReport {
        let mut warnings = Vec::new();
        let mut checked = 0usize;

        checked += check_pair(
            &mut warnings,
            "files_changed",
            self.files_changed_diff,
            "diff",
            self.files_changed_report,
            "report.json",
        );

        // INLINE_FINDINGS.sarif is omitted entirely for zero-finding runs, so an
        // absent SARIF count is a legitimate 0 — but only trust that once the
        // counterpart artifact exists (i.e. the run got far enough to serialize
        // it). Defaulting the SARIF side to 0 in that case turns a "gate/report
        // reports N findings while SARIF is absent" state into a caught mismatch
        // instead of a silently skipped pair (strengthens the b1697d4 guard).
        let sarif_when = |counterpart: Option<usize>| {
            counterpart.map(|_| self.findings_count_sarif.unwrap_or(0))
        };

        checked += check_pair(
            &mut warnings,
            "findings_count",
            sarif_when(self.findings_count_gate),
            "SARIF",
            self.findings_count_gate,
            "MERGE_GATE",
        );

        checked += check_pair(
            &mut warnings,
            "findings_count",
            sarif_when(self.findings_count_report),
            "SARIF",
            self.findings_count_report,
            "report.json",
        );

        checked += check_pair(
            &mut warnings,
            "breaking_changes",
            self.breaking_count_signal,
            "signal",
            self.breaking_count_report,
            "report.json",
        );

        checked += check_pair(
            &mut warnings,
            "executed_checks",
            self.executed_checks_gate,
            "MERGE_GATE",
            self.executed_checks_report,
            "report.json",
        );

        checked += check_pair(
            &mut warnings,
            "skipped_checks",
            self.skipped_checks_gate,
            "MERGE_GATE",
            self.skipped_checks_report,
            "report.json",
        );

        checked += check_pair(
            &mut warnings,
            "quality_pass",
            self.quality_pass_gate,
            "MERGE_GATE",
            self.quality_pass_report,
            "report.json",
        );

        checked += check_pair(
            &mut warnings,
            "quality_status",
            self.quality_status_gate.as_deref(),
            "MERGE_GATE",
            self.quality_status_report.as_deref(),
            "report.json",
        );

        checked += check_pair(
            &mut warnings,
            "commit_count",
            self.commit_count_diff,
            "diff",
            self.commit_count_report,
            "report.json",
        );

        if let (Some(a), Some(b)) = (&self.verdict_gate, &self.verdict_report) {
            checked += 1;
            if a != b {
                warnings.push(ConsistencyWarning {
                    field: "verdict".to_string(),
                    sources: vec![
                        ConsistencySource {
                            artifact: "MERGE_GATE".to_string(),
                            value: a.clone(),
                        },
                        ConsistencySource {
                            artifact: "report.json".to_string(),
                            value: b.clone(),
                        },
                    ],
                    message: format!(
                        "Verdict mismatch: MERGE_GATE says '{}', report.json says '{}'",
                        a, b
                    ),
                });
            }
        }

        checked += check_pair(
            &mut warnings,
            "inline_findings.status",
            self.inline_status_gate.as_deref(),
            "MERGE_GATE",
            self.inline_status_report.as_deref(),
            "report.json",
        );

        checked += check_pair(
            &mut warnings,
            "inline_findings.effective_class",
            self.inline_effective_class_gate.as_deref(),
            "MERGE_GATE",
            self.inline_effective_class_report.as_deref(),
            "report.json",
        );

        let consistent = warnings.is_empty();
        ConsistencyReport {
            warnings,
            checked_fields: checked,
            consistent,
        }
    }
}

fn check_pair<T: PartialEq + std::fmt::Display>(
    warnings: &mut Vec<ConsistencyWarning>,
    field: &str,
    a_val: Option<T>,
    a_name: &str,
    b_val: Option<T>,
    b_name: &str,
) -> usize {
    match (a_val, b_val) {
        (Some(a), Some(b)) => {
            if a != b {
                warnings.push(ConsistencyWarning {
                    field: field.to_string(),
                    sources: vec![
                        ConsistencySource {
                            artifact: a_name.to_string(),
                            value: a.to_string(),
                        },
                        ConsistencySource {
                            artifact: b_name.to_string(),
                            value: b.to_string(),
                        },
                    ],
                    message: format!(
                        "{} mismatch: {} reports {}, {} reports {}",
                        field, a_name, a, b_name, b
                    ),
                });
            }
            1
        }
        _ => 0,
    }
}

/// The code every provenance contradiction carries, so a reader greps one
/// token across PROVENANCE.json, CONSISTENCY_CHECK.json and MERGE_GATE.json.
pub const PROVENANCE_CONTRADICTION_CODE: &str = "PROVENANCE_CONTRADICTION";

/// Which pair of statements disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProvenanceContradictionKind {
    /// The run froze the operator working tree as clean (or dirty) before the
    /// checks ran, and a check that read THAT SAME tree recorded the opposite.
    OperatorWorktreeState,
    /// A check scanned a commit that is not the commit the pack judges.
    CheckTargetSha,
    /// A check ran in a checkout that is not this repository at all, so its
    /// evidence belongs to a substrate the pack never declared.
    ForeignSubstrate,
}

/// One named disagreement between the run's substrate and a check's substrate.
///
/// Both sides are carried verbatim: a reader must be able to see WHICH two
/// statements cannot both be true without re-deriving them from the pack.
#[derive(Debug, Clone, Serialize)]
pub struct ProvenanceContradiction {
    pub code: &'static str,
    pub kind: ProvenanceContradictionKind,
    pub check_id: String,
    /// The run-level field the check row contradicts.
    pub field: &'static str,
    pub run_value: String,
    pub check_value: String,
    pub explanation: String,
}

/// Outcome of the provenance cross-check: what was compared, and what did not
/// add up. `comparisons` is reported even when nothing is wrong — "checked and
/// agreed" and "never checked" are different results (class 19).
#[derive(Debug, Clone, Default, Serialize)]
pub struct ProvenanceConsistency {
    pub comparisons: usize,
    pub contradictions: Vec<ProvenanceContradiction>,
}

impl ProvenanceConsistency {
    pub fn is_empty(&self) -> bool {
        self.contradictions.is_empty()
    }

    /// The review signals these contradictions contribute, rendered ONCE here.
    ///
    /// Every surface that publishes review caveats reads this list:
    /// `MERGE_GATE.json`'s `decision.review_caveats`, `report.json`'s
    /// `gate.review_caveats`, and — through the dashboard context both the
    /// dashboard HTML and its "Copy PR comment" projection sit on — the
    /// operator-facing summary. The format is the contract
    /// (`docs/contracts/merge_gate.md`): `<code>: <explanation>`, one entry per
    /// row, which `tools/validate_merge_gate.py` matches against the typed rows
    /// as a multiset.
    ///
    /// It is a method rather than a copied `format!` at each consumer because
    /// that copy is exactly how the surfaces drifted: the gate named a
    /// contradiction that report.json and the PR comment did not.
    pub fn review_caveats(&self) -> Vec<String> {
        self.contradictions
            .iter()
            .map(|contradiction| format!("{}: {}", contradiction.code, contradiction.explanation))
            .collect()
    }
}

/// The run-level substrate every check row is held against.
#[derive(Debug, Clone, Copy)]
pub struct RunProvenance<'a> {
    /// The commit whose tree the pack judges (`PROVENANCE.json.target_sha`).
    pub target_sha: &'a str,
    /// Operator working-tree cleanliness frozen before the checks ran
    /// (`PROVENANCE.json.operator_worktree.clean`). `None` is unknown and is
    /// never compared — an absent observation contradicts nothing.
    pub operator_worktree_clean: Option<bool>,
}

/// Two commit ids name the same commit when one abbreviates the other.
///
/// Provenance rows are written by different producers (a `git2` object id, a
/// recorded analysis sha, a resolved ref), and an abbreviation is not a
/// disagreement. Seven hex characters is git's own floor for an abbreviated id,
/// so anything shorter is treated as no evidence rather than a match.
fn commit_ids_agree(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() || b.is_empty() {
        return true;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if short.len() < 7 {
        return true;
    }
    long.get(..short.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(short))
}

/// Cross-check every check's recorded substrate against the run's own.
///
/// PROVENANCE.json states the substrate twice — once for the pack, once per
/// check — and before this checker the two could disagree in the same file
/// without anything noticing (class 10/11). Three disagreements are provable
/// from the rows alone, and each one means the evidence may not describe the
/// reviewed commit:
///
/// 1. the operator tree is frozen clean while a check that read that live tree
///    recorded `local-dirty` (or the reverse);
/// 2. a check scanned a commit other than the reviewed target;
/// 3. a check ran in a checkout that is not this repository.
///
/// Rows replayed from cache are excluded from all three: their provenance
/// describes the ORIGINAL execution's tree, so holding it against THIS run's
/// substrate would claim a contradiction where there is only a cache hit
/// (`CheckResult::cached` is what marks it, and stale replays are already named
/// by the gate's stale-cache caveats). A check with no provenance at all is not
/// compared either — silence is not a contradiction, it is an evidence gap the
/// PROVENANCE rows already show as nulls.
pub fn detect_provenance_contradictions(
    run: RunProvenance<'_>,
    checks: &[crate::checks::CheckResult],
) -> ProvenanceConsistency {
    use crate::checks::TreeState;

    let mut out = ProvenanceConsistency::default();

    for check in checks {
        if check.cached {
            continue;
        }
        let Some(prov) = check.provenance.as_ref() else {
            continue;
        };
        let check_id = crate::check_id::check_id_from_name(&check.name);

        // A foreign tree's HEAD belongs to another project, so its `target_sha`
        // mismatch is the same single fact as its identity — reported once.
        if prov.tree_state == Some(TreeState::Foreign) {
            out.comparisons += 1;
            out.contradictions.push(ProvenanceContradiction {
                code: PROVENANCE_CONTRADICTION_CODE,
                kind: ProvenanceContradictionKind::ForeignSubstrate,
                check_id: check_id.clone(),
                field: "checks[].cwd",
                run_value: format!("this repository at {}", run.target_sha),
                check_value: prov.cwd.clone(),
                explanation: format!(
                    "Check `{check_id}` ran in `{}`, a checkout that is not this repository, so its \
                     evidence cannot be attributed to the declared substrate of {}.",
                    prov.cwd, run.target_sha
                ),
            });
            continue;
        }

        if let (Some(run_clean), Some(state)) = (run.operator_worktree_clean, prov.tree_state) {
            let check_local_clean = match state {
                TreeState::LocalClean => Some(true),
                TreeState::LocalDirty => Some(false),
                // Every snapshot state — exact, dirty, borrowed-deps or
                // unproven-deps — describes an ephemeral worktree, not the
                // operator's checkout, so none of them can contradict its
                // cleanliness. `snapshot-unproven-deps` in particular says
                // nothing about the operator tree: its uncertainty is about
                // which dependency bytes a tool executed.
                _ => None,
            };
            if let Some(check_clean) = check_local_clean {
                out.comparisons += 1;
                if check_clean != run_clean {
                    out.contradictions.push(ProvenanceContradiction {
                        code: PROVENANCE_CONTRADICTION_CODE,
                        kind: ProvenanceContradictionKind::OperatorWorktreeState,
                        check_id: check_id.clone(),
                        field: "operator_worktree.clean",
                        run_value: if run_clean {
                            "clean".to_string()
                        } else {
                            "dirty".to_string()
                        },
                        check_value: state.as_str().to_string(),
                        explanation: format!(
                            "The run froze the operator working tree as {}, but check `{check_id}` \
                             recorded `{}` for that same tree, so the pack states two different \
                             states for one substrate.",
                            if run_clean { "clean" } else { "dirty" },
                            state.as_str()
                        ),
                    });
                }
            }
        }

        if let Some(check_sha) = prov.target_sha.as_deref() {
            out.comparisons += 1;
            if !commit_ids_agree(check_sha, run.target_sha) {
                out.contradictions.push(ProvenanceContradiction {
                    code: PROVENANCE_CONTRADICTION_CODE,
                    kind: ProvenanceContradictionKind::CheckTargetSha,
                    check_id: check_id.clone(),
                    field: "target_sha",
                    run_value: run.target_sha.to_string(),
                    check_value: check_sha.to_string(),
                    explanation: format!(
                        "Check `{check_id}` scanned commit {check_sha}, which is not the reviewed \
                         target {}, so its result does not describe the tree this pack judges.",
                        run.target_sha
                    ),
                });
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The PR Template tail of the vbl-190 incident pack
    /// (run 20260918-180535-08716c4), with its generated separator.
    const INCIDENT_PR_TEMPLATE: &str = "---\n\n## PR Template\n\n\
_Copy below for GitHub PR description:_\n\n```markdown\n## Description\n\
<!-- Describe your changes -->\n## Type of Change\n- [ ] Bug fix\n- [ ] New feature\n\
- [ ] Breaking change\n- [ ] Refactoring\n## Checklist\n- [x] Compiles / type-checks\n\
- [x] Tests pass\n- [x] No lint errors\n- [ ] Manually tested\n```\n";

    /// The incident's serialized check statuses (report.json `/checks`).
    fn incident_report_json(eslint_status: &str) -> String {
        let checks: Vec<_> = [
            ("TypeScript", "PASS"),
            ("ESLint", eslint_status),
            ("Stylelint", "PASS"),
            ("Vitest", "PASS"),
            ("Cargo check", "PASS"),
            ("Clippy", "PASS"),
            ("Rustfmt", "PASS"),
            ("Cargo test", "PASS"),
            ("Cargo audit", "FAIL"),
        ]
        .into_iter()
        .map(|(name, status)| {
            serde_json::json!({
                "id": crate::check_id::check_id_from_name(name),
                "name": name,
                "status": status,
                "cached": false
            })
        })
        .collect();
        serde_json::json!({ "checks": checks }).to_string()
    }

    fn checklist_report(root: &Path) -> ConsistencyReport {
        // Older focused checklist fixtures supply only report.json. Give them
        // an independently readable gate with their current rows for this
        // invocation; production always writes the real gate first. Tests
        // that supply an explicit gate retain it for adversarial comparisons.
        let gate_path = root.join("00_summary/MERGE_GATE.json");
        let synthetic_gate = (!gate_path.exists())
            .then(|| root.join("report.json"))
            .and_then(|report_path| {
                std::fs::read(report_path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                    .and_then(|report| report.get("checks").and_then(|v| v.as_array()).cloned())
            });
        if let Some(rows) = synthetic_gate.as_ref() {
            let gate_rows = rows
                .iter()
                .cloned()
                .map(|mut row| {
                    if let Some(raw) =
                        row.get("status")
                            .and_then(|v| v.as_str())
                            .and_then(|v| match v {
                                "PASS" => Some("passed"),
                                "FAIL" => Some("failed"),
                                "ERROR" => Some("error"),
                                "SKIP" => Some("skipped"),
                                "WARN" => Some("warnings"),
                                _ => None,
                            })
                    {
                        row["status"] = raw.into();
                    }
                    row
                })
                .collect::<Vec<_>>();
            std::fs::create_dir_all(root.join("00_summary")).unwrap();
            std::fs::write(
                &gate_path,
                serde_json::json!({"checks":gate_rows}).to_string(),
            )
            .unwrap();
        }
        let disk = read_disk_artifact_counters(root);
        if synthetic_gate.is_some() {
            std::fs::remove_file(gate_path).unwrap();
        }
        let mut report = ArtifactCounters::default().check_consistency();
        report.merge_pr_checklist(
            disk.pr_checklist.as_deref(),
            disk.pr_checklist_unreadable,
            disk.check_outcomes_report.as_deref(),
            disk.check_entries_unreadable,
            "report.json",
        );
        report
    }

    #[test]
    fn incident_checklist_contradicting_serialized_statuses_is_caught_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("PR_REVIEW.md"),
            format!("# PR Review\n\n{INCIDENT_PR_TEMPLATE}"),
        )
        .unwrap();
        std::fs::write(root.join("report.json"), incident_report_json("FAIL")).unwrap();

        let report = checklist_report(root);
        assert!(!report.consistent, "{report:?}");
        assert_eq!(report.checked_fields, 3, "{report:?}");
        assert_eq!(report.warnings.len(), 1, "{report:?}");
        let warning = &report.warnings[0];
        assert_eq!(warning.field, "pr_checklist.no_lint_errors");
        assert_eq!(warning.sources[0].value, "[x]");
        assert_eq!(warning.sources[1].value, "[ ] (not passed: ESLint)");
        assert!(
            warning.message.contains("'No lint errors'"),
            "{}",
            warning.message
        );

        // Healthy counterpart: the same rendered checklist over statuses that
        // earn every tick is consistent, and all three items were compared.
        std::fs::write(root.join("report.json"), incident_report_json("PASS")).unwrap();
        let report = checklist_report(root);
        assert!(report.consistent, "{report:?}");
        assert_eq!(report.checked_fields, 3);
    }

    #[test]
    fn an_unticked_claim_the_checks_earn_is_also_a_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let unticked = INCIDENT_PR_TEMPLATE.replace("- [x] Tests pass", "- [ ] Tests pass");
        std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{unticked}")).unwrap();
        std::fs::write(root.join("report.json"), incident_report_json("PASS")).unwrap();
        let report = checklist_report(root);
        assert!(!report.consistent);
        assert_eq!(report.warnings.len(), 1, "{report:?}");
        assert_eq!(report.warnings[0].field, "pr_checklist.tests_pass");
        assert!(
            report.warnings[0].sources[1]
                .value
                .contains("every executed check passed: Vitest, Cargo test"),
            "{report:?}"
        );
    }

    #[test]
    fn checklist_is_not_compared_without_both_serialized_sides() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Neither artifact: nothing compared, nothing faked.
        let report = checklist_report(root);
        assert!(report.consistent);
        assert_eq!(report.checked_fields, 0);

        // PR_REVIEW.md without report.json: still unchecked.
        std::fs::write(
            root.join("PR_REVIEW.md"),
            format!("# R\n\n{INCIDENT_PR_TEMPLATE}"),
        )
        .unwrap();
        let report = checklist_report(root);
        assert_eq!(report.checked_fields, 0);

        // report.json without PR_REVIEW.md: still unchecked.
        std::fs::remove_file(root.join("PR_REVIEW.md")).unwrap();
        std::fs::write(root.join("report.json"), incident_report_json("FAIL")).unwrap();
        let report = checklist_report(root);
        assert_eq!(report.checked_fields, 0);
        assert!(report.consistent);
    }

    fn warning_fields(report: &ConsistencyReport) -> Vec<&str> {
        report.warnings.iter().map(|w| w.field.as_str()).collect()
    }

    /// Both artifacts present but a line gone: the item is compared and
    /// reported, so `checked_fields` never depends on what happened to render.
    #[test]
    fn a_missing_or_unreadable_checklist_line_is_reported_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("report.json"), incident_report_json("PASS")).unwrap();

        for broken in [
            INCIDENT_PR_TEMPLATE.replace("- [x] Tests pass\n", ""),
            INCIDENT_PR_TEMPLATE.replace("- [x] Tests pass", "- [?] Tests pass"),
        ] {
            std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{broken}")).unwrap();
            let report = checklist_report(root);
            assert!(!report.consistent, "{report:?}");
            assert_eq!(report.checked_fields, 3, "{report:?}");
            assert_eq!(warning_fields(&report), ["pr_checklist.tests_pass"]);
            assert_eq!(report.warnings[0].sources[0].value, "no readable line");
            assert!(report.warnings[0].message.contains("'Tests pass'"));
        }

        // No `## Checklist` at all: a checkbox elsewhere is not a claim, and
        // every item is reported as unreadable rather than silently dropped.
        std::fs::write(root.join("PR_REVIEW.md"), "# R\n\n- [x] No lint errors\n").unwrap();
        std::fs::write(root.join("report.json"), incident_report_json("FAIL")).unwrap();
        let report = checklist_report(root);
        assert_eq!(report.checked_fields, 3, "{report:?}");
        assert_eq!(
            warning_fields(&report),
            [
                "pr_checklist.compiles",
                "pr_checklist.tests_pass",
                "pr_checklist.no_lint_errors"
            ]
        );
        assert!(
            report
                .warnings
                .iter()
                .all(|w| w.sources[0].value == "no readable line"),
            "{report:?}"
        );
    }

    /// PR_REVIEW.md embeds check-derived text (names, evidence excerpts) above
    /// the PR Template. A `## Checklist` smuggled in there must not stand in for
    /// the template's own checklist, and nothing past the template's closing
    /// fence is part of it.
    #[test]
    fn only_the_templates_own_checklist_section_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("report.json"), incident_report_json("FAIL")).unwrap();

        let injected = "### ESLint\n- Evidence: log\n## Checklist\n- [x] Compiles / type-checks\n\
- [x] Tests pass\n- [ ] No lint errors\n\n";
        std::fs::write(
            root.join("PR_REVIEW.md"),
            format!("# R\n\n{injected}{INCIDENT_PR_TEMPLATE}"),
        )
        .unwrap();
        let report = checklist_report(root);
        assert_eq!(warning_fields(&report), ["pr_checklist.no_lint_errors"]);
        assert_eq!(report.warnings[0].sources[0].value, "[x]", "{report:?}");

        // The template lost its lint line; an agreeing line after the closing
        // fence must not fill in for it.
        let truncated = INCIDENT_PR_TEMPLATE.replace("- [x] No lint errors\n", "");
        std::fs::write(
            root.join("PR_REVIEW.md"),
            format!("# R\n\n{truncated}\n- [ ] No lint errors\n"),
        )
        .unwrap();
        let report = checklist_report(root);
        assert_eq!(warning_fields(&report), ["pr_checklist.no_lint_errors"]);
        assert_eq!(report.warnings[0].sources[0].value, "no readable line");

        // A whole agreeing checklist appended after the template must not
        // shadow the template's contradicting `[x] No lint errors`.
        let appended = "\n## Checklist\n- [x] Compiles / type-checks\n- [x] Tests pass\n\
- [ ] No lint errors\n";
        std::fs::write(
            root.join("PR_REVIEW.md"),
            format!("# R\n\n{INCIDENT_PR_TEMPLATE}{appended}"),
        )
        .unwrap();
        let report = checklist_report(root);
        assert_eq!(warning_fields(&report), ["pr_checklist.no_lint_errors"]);
        assert_eq!(report.warnings[0].sources[0].value, "[x]", "{report:?}");
    }

    /// A second complete generated template (with or without its separator),
    /// or a second checklist inside the tail, remains ambiguous.
    #[test]
    fn an_ambiguous_pr_template_checklist_is_unreadable_not_guessed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("report.json"), incident_report_json("FAIL")).unwrap();
        let honest = INCIDENT_PR_TEMPLATE.replace("- [x] No lint errors", "- [ ] No lint errors");
        let doubled_section = INCIDENT_PR_TEMPLATE.replace(
            "- [ ] Manually tested\n",
            "- [ ] Manually tested\n## Checklist\n- [ ] No lint errors\n",
        );
        for pr_review in [
            format!("# R\n\n{INCIDENT_PR_TEMPLATE}\n{honest}"),
            format!("# R\n\n{honest}\n{INCIDENT_PR_TEMPLATE}"),
            format!(
                "# R\n\n{INCIDENT_PR_TEMPLATE}\n{}",
                honest.trim_start_matches("---\n\n")
            ),
            format!("# R\n\n{doubled_section}"),
        ] {
            std::fs::write(root.join("PR_REVIEW.md"), &pr_review).unwrap();
            let report = checklist_report(root);
            assert_eq!(report.checked_fields, 3, "{pr_review}");
            assert_eq!(
                warning_fields(&report),
                [
                    "pr_checklist.compiles",
                    "pr_checklist.tests_pass",
                    "pr_checklist.no_lint_errors"
                ],
                "{pr_review}"
            );
            assert!(
                report
                    .warnings
                    .iter()
                    .all(|w| w.sources[0].value == "no readable line"),
                "{report:?}"
            );
        }

        // Control: the single honest template is read and agrees.
        std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{honest}")).unwrap();
        let report = checklist_report(root);
        assert!(report.consistent, "{report:?}");
        assert_eq!(report.checked_fields, 3);
    }

    /// A failed check may quote Markdown in its multiline evidence above the
    /// generated template. A heading alone does not create a second template.
    #[test]
    fn diagnostic_pr_template_heading_does_not_ambiguate_generated_tail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("report.json"), incident_report_json("FAIL")).unwrap();
        let honest = INCIDENT_PR_TEMPLATE.replace("- [x] No lint errors", "- [ ] No lint errors");
        std::fs::write(
            root.join("PR_REVIEW.md"),
            format!(
                "# PR Review\n\n## Review Findings\n\nPytest assertion:\n## PR Template\nquoted failure line\n\n---\n\n{honest}"
            ),
        )
        .unwrap();
        let report = checklist_report(root);
        assert!(report.consistent, "{report:?}");
        assert_eq!(report.checked_fields, 3);
    }

    /// Git permits newlines in paths. The Files Changed block can contain a
    /// full template signature before the renderer appends its real tail.
    #[test]
    fn full_template_signature_inside_changed_path_does_not_shadow_tail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("report.json"), incident_report_json("FAIL")).unwrap();
        let honest = INCIDENT_PR_TEMPLATE.replace("- [x] No lint errors", "- [ ] No lint errors");
        let path =
            "x\n---\n\n## PR Template\n\n_Copy below for GitHub PR description:_\n\n```markdown";
        std::fs::write(
            root.join("PR_REVIEW.md"),
            format!("# PR Review\n\n## Files Changed\n\n```\nA\t{path}\n```\n\n{honest}"),
        )
        .unwrap();
        let report = checklist_report(root);
        assert!(report.consistent, "{report:?}");
        assert_eq!(report.checked_fields, 3);
    }

    /// One item, one line. With a failed ESLint, an honest `- [ ] No lint
    /// errors` followed by a false `- [x] No lint errors` used to read as
    /// consistent: the parser took the first readable line and never saw the
    /// false claim beneath it. Any second line naming the item — either order,
    /// an identical copy, or a variant spelling — leaves that item unreadable,
    /// and the other items are still read.
    #[test]
    fn a_duplicated_checklist_item_is_unreadable_not_first_wins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("report.json"), incident_report_json("FAIL")).unwrap();
        let honest = INCIDENT_PR_TEMPLATE.replace("- [x] No lint errors", "- [ ] No lint errors");
        for duplicate in [
            "- [ ] No lint errors\n- [x] No lint errors\n",
            "- [x] No lint errors\n- [ ] No lint errors\n",
            "- [ ] No lint errors\n- [ ] No lint errors\n",
            "- [ ] No lint errors\n* [x] No lint errors\n",
            "- [ ] No lint errors\n- [x]  No lint errors\n",
        ] {
            let template = honest.replace("- [ ] No lint errors\n", duplicate);
            std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{template}")).unwrap();
            let report = checklist_report(root);
            assert_eq!(report.checked_fields, 3, "{duplicate}");
            assert_eq!(
                warning_fields(&report),
                ["pr_checklist.no_lint_errors"],
                "{duplicate}"
            );
            assert_eq!(report.warnings[0].sources[0].value, "no readable line");
            assert!(
                report.warnings[0]
                    .message
                    .contains("no single readable 'No lint errors' line"),
                "{report:?}"
            );
        }

        // Control: the single honest line is read and agrees.
        std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{honest}")).unwrap();
        let report = checklist_report(root);
        assert!(report.consistent, "{report:?}");
        assert_eq!(report.checked_fields, 3);
    }

    /// An empty `/checks` is evidence, not absence: nothing executed, so
    /// nothing is earned. This is what catches the old renderer that ticked
    /// "Compiles / type-checks" for a run with no checks at all.
    #[test]
    fn an_empty_checks_list_earns_no_claim_and_is_still_compared() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("report.json"), r#"{"checks": []}"#).unwrap();
        let old_renderer = INCIDENT_PR_TEMPLATE
            .replace("- [x] Tests pass", "- [ ] Tests pass")
            .replace("- [x] No lint errors", "- [ ] No lint errors");
        std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{old_renderer}")).unwrap();
        let report = checklist_report(root);
        assert_eq!(report.checked_fields, 3, "{report:?}");
        assert_eq!(warning_fields(&report), ["pr_checklist.compiles"]);
        assert!(
            report.warnings[0].sources[1]
                .value
                .contains("no check of this category executed"),
            "{report:?}"
        );

        let honest = old_renderer.replace("- [x] Compiles", "- [ ] Compiles");
        std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{honest}")).unwrap();
        let report = checklist_report(root);
        assert!(report.consistent, "{report:?}");
        assert_eq!(report.checked_fields, 3);
    }

    #[test]
    fn cached_pass_does_not_earn_a_serialized_checklist_claim() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let unticked = INCIDENT_PR_TEMPLATE
            .replace("- [x] Compiles", "- [ ] Compiles")
            .replace("- [x] Tests pass", "- [ ] Tests pass")
            .replace("- [x] No lint errors", "- [ ] No lint errors");
        std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{unticked}")).unwrap();
        std::fs::write(
            root.join("report.json"),
            r#"{"checks":[{"id":"clippy","name":"Clippy","status":"PASS","cached":true}]}"#,
        )
        .unwrap();
        let report = checklist_report(root);
        assert!(report.consistent, "{report:?}");
        assert_eq!(report.checked_fields, 3);

        // A rendered tick or a missing cached flag cannot silently turn this
        // replay into an executed check in the independent serialized view.
        let ticked = unticked.replace("- [ ] No lint errors", "- [x] No lint errors");
        std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{ticked}")).unwrap();
        let report = checklist_report(root);
        assert_eq!(warning_fields(&report), ["pr_checklist.no_lint_errors"]);
        std::fs::write(
            root.join("report.json"),
            r#"{"checks":[{"id":"clippy","name":"Clippy","status":"PASS"}]}"#,
        )
        .unwrap();
        let report = checklist_report(root);
        assert_eq!(warning_fields(&report), ["pr_checklist"]);
    }

    /// Names are extensible, but report.json serializes a stable id from each
    /// name. Damage to one side of that pair cannot silently change a check's
    /// checklist category while preserving the same unticked mark.
    #[test]
    fn serialized_check_identity_must_match_its_stable_id() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let unticked = INCIDENT_PR_TEMPLATE
            .replace("- [x] Compiles", "- [ ] Compiles")
            .replace("- [x] Tests pass", "- [ ] Tests pass")
            .replace("- [x] No lint errors", "- [ ] No lint errors");
        std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{unticked}")).unwrap();
        std::fs::write(
            root.join("report.json"),
            r#"{"checks":[{"id":"eslint","name":"ESL1nt","status":"FAIL","cached":false}]}"#,
        )
        .unwrap();
        let report = checklist_report(root);
        assert!(!report.consistent, "{report:?}");
        assert_eq!(warning_fields(&report), ["pr_checklist"]);

        // An arbitrary check name is valid when its id follows the same
        // canonical normalization as the report generator.
        std::fs::write(
            root.join("report.json"),
            r#"{"checks":[{"id":"custom_lint","name":"Custom lint","status":"FAIL","cached":false}]}"#,
        )
        .unwrap();
        let report = checklist_report(root);
        assert!(report.consistent, "{report:?}");
        assert_eq!(report.checked_fields, 3);
    }

    /// The gate is an independent serialization of the executed check set.
    /// Alias collisions, changed outcomes, and omitted failures must not make
    /// the checklist appear consistent; arbitrary custom checks remain valid.
    #[test]
    fn serialized_check_set_must_match_gate_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let unticked = INCIDENT_PR_TEMPLATE
            .replace("- [x] Compiles", "- [ ] Compiles")
            .replace("- [x] Tests pass", "- [ ] Tests pass")
            .replace("- [x] No lint errors", "- [ ] No lint errors");
        std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{unticked}")).unwrap();
        std::fs::create_dir_all(root.join("00_summary")).unwrap();
        let gate_rows = serde_json::json!([
            {"id":"cargo", "name":"Cargo check", "status":"failed", "cached":false},
            {"id":"tsc", "name":"TypeScript", "status":"failed", "cached":false},
            {"id":"tests", "name":"Vitest", "status":"failed", "cached":false},
            {"id":"custom_lint", "name":"Custom lint", "status":"failed", "cached":false},
            {"id":"pytest", "name":"Pytest", "status":"skipped", "cached":null}
        ]);
        std::fs::write(
            root.join("00_summary/MERGE_GATE.json"),
            serde_json::json!({"checks":gate_rows.clone()}).to_string(),
        )
        .unwrap();
        let original = serde_json::json!([
            {"id":"cargo", "name":"Cargo check", "status":"FAIL", "cached":false},
            {"id":"tsc", "name":"TypeScript", "status":"FAIL", "cached":false},
            {"id":"tests", "name":"Vitest", "status":"FAIL", "cached":false},
            {"id":"custom_lint", "name":"Custom lint", "status":"FAIL", "cached":false}
        ]);
        let verify = |rows: serde_json::Value| {
            std::fs::write(
                root.join("report.json"),
                serde_json::json!({"checks":rows}).to_string(),
            )
            .unwrap();
            checklist_report(root)
        };

        assert!(verify(original.clone()).consistent);
        let mut alias = original.clone();
        alias[0]["name"] = "cargo".into();
        assert_eq!(warning_fields(&verify(alias)), ["pr_checklist"]);
        let mut alias = original.clone();
        alias[1]["name"] = "tsc".into();
        assert_eq!(warning_fields(&verify(alias)), ["pr_checklist"]);
        let mut alias = original.clone();
        alias[2]["name"] = "tests".into();
        assert_eq!(warning_fields(&verify(alias)), ["pr_checklist"]);
        let mut alias = original.clone();
        alias[3]["name"] = "Custom-lint".into();
        assert_eq!(warning_fields(&verify(alias)), ["pr_checklist"]);
        let mut changed_status = original.clone();
        changed_status[0]["status"] = "PASS".into();
        assert_eq!(warning_fields(&verify(changed_status)), ["pr_checklist"]);
        let mut changed_cache = original.clone();
        changed_cache[0]["cached"] = true.into();
        assert_eq!(warning_fields(&verify(changed_cache)), ["pr_checklist"]);
        let mut missing_failure = original.clone();
        missing_failure.as_array_mut().unwrap().remove(0);
        assert_eq!(warning_fields(&verify(missing_failure)), ["pr_checklist"]);
        let mut duplicate = original.clone();
        duplicate.as_array_mut().unwrap().push(original[3].clone());
        assert_eq!(warning_fields(&verify(duplicate)), ["pr_checklist"]);

        let mut malformed_gate = gate_rows;
        malformed_gate[0]["status"] = "FAIL".into();
        std::fs::write(
            root.join("00_summary/MERGE_GATE.json"),
            serde_json::json!({"checks":malformed_gate}).to_string(),
        )
        .unwrap();
        assert_eq!(warning_fields(&verify(original)), ["pr_checklist"]);
    }

    #[test]
    fn missing_or_unreadable_gate_cannot_certify_report_checklist() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let unticked = INCIDENT_PR_TEMPLATE
            .replace("- [x] Compiles", "- [ ] Compiles")
            .replace("- [x] Tests pass", "- [ ] Tests pass")
            .replace("- [x] No lint errors", "- [ ] No lint errors");
        std::fs::write(root.join("PR_REVIEW.md"), format!("# R\n\n{unticked}")).unwrap();
        std::fs::write(
            root.join("report.json"),
            r#"{"checks":[{"id":"cargo","name":"Cargo check","status":"FAIL","cached":false}]}"#,
        )
        .unwrap();
        let raw_report = || {
            let disk = read_disk_artifact_counters(root);
            let mut report = ArtifactCounters::default().check_consistency();
            report.merge_pr_checklist(
                disk.pr_checklist.as_deref(),
                disk.pr_checklist_unreadable,
                disk.check_outcomes_report.as_deref(),
                disk.check_entries_unreadable,
                "report.json",
            );
            (disk.check_entries_unreadable, report)
        };
        for gate in [None, Some("not JSON"), Some(r#"{}"#)] {
            if let Some(gate) = gate {
                std::fs::create_dir_all(root.join("00_summary")).unwrap();
                std::fs::write(root.join("00_summary/MERGE_GATE.json"), gate).unwrap();
            }
            let (unreadable, report) = raw_report();
            assert_eq!(unreadable, 1, "gate {gate:?}");
            assert_eq!(warning_fields(&report), ["pr_checklist"], "gate {gate:?}");
        }
        std::fs::write(
            root.join("00_summary/MERGE_GATE.json"),
            r#"{"checks":[{"id":"cargo","name":"Cargo check","status":"failed","cached":false}]}"#,
        )
        .unwrap();
        let (unreadable, report) = raw_report();
        assert_eq!(unreadable, 0);
        assert!(report.consistent, "{report:?}");
    }

    /// report.json always serializes every check with a string name and a
    /// status from its closed vocabulary. A damaged `/checks` withholds the
    /// comparison behind one warning instead of re-deriving the claims from
    /// whatever rows survived.
    #[test]
    fn unreadable_serialized_checks_withhold_the_checklist_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("PR_REVIEW.md"),
            format!("# R\n\n{INCIDENT_PR_TEMPLATE}"),
        )
        .unwrap();
        for (report_json, unreadable) in [
            (
                r#"{"checks": [{"id": "clippy", "name": "Clippy", "status": "PASS", "cached": false}, {"name": "ESLint", "status": null}, {"status": "FAIL"}]}"#,
                2,
            ),
            (r#"{"checks": "damaged"}"#, 1),
            (r#"{"meta": {}}"#, 1),
            // Outside the serialized vocabulary: neither a pass nor a failure.
            (
                r#"{"checks": [{"name": "ESLint", "status": "PSS"}, {"name": "Clippy", "status": "pass"}]}"#,
                2,
            ),
        ] {
            std::fs::write(root.join("report.json"), report_json).unwrap();
            let disk = read_disk_artifact_counters(root);
            assert_eq!(disk.check_entries_unreadable, unreadable, "{report_json}");
            let report = checklist_report(root);
            assert!(!report.consistent, "{report_json}: {report:?}");
            assert_eq!(report.checked_fields, 1, "{report_json}");
            assert_eq!(warning_fields(&report), ["pr_checklist"], "{report_json}");
            assert!(
                report.warnings[0].message.contains("not verifiable"),
                "{report:?}"
            );
        }
    }

    /// The report file may exist but fail before `/checks` can be inspected.
    /// That loss of serialized evidence must fail closed just like a malformed
    /// check row; only an absent file is legitimately unchecked mid-build.
    #[test]
    fn unreadable_report_json_withholds_the_checklist_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("PR_REVIEW.md"),
            format!("# R\n\n{INCIDENT_PR_TEMPLATE}"),
        )
        .unwrap();
        for damaged in [b"{\"checks\":".as_slice(), b"\xff\xfe".as_slice()] {
            std::fs::write(root.join("report.json"), damaged).unwrap();
            let disk = read_disk_artifact_counters(root);
            assert_eq!(disk.check_entries_unreadable, 1);
            assert_eq!(disk.check_outcomes_report, Some(Vec::new()));
            let report = checklist_report(root);
            assert!(!report.consistent, "{report:?}");
            assert_eq!(report.checked_fields, 1);
            assert_eq!(warning_fields(&report), ["pr_checklist"]);
        }

        // Following this path yields ENOENT, but the report entry exists and
        // therefore cannot be mistaken for an absent mid-build artifact.
        #[cfg(unix)]
        {
            std::fs::remove_file(root.join("report.json")).unwrap();
            std::os::unix::fs::symlink("missing-report.json", root.join("report.json")).unwrap();
            let disk = read_disk_artifact_counters(root);
            assert_eq!(disk.check_entries_unreadable, 1);
            let report = checklist_report(root);
            assert_eq!(warning_fields(&report), ["pr_checklist"]);
        }
    }

    /// A damaged rendered side is not an absent mid-build artifact. Both the
    /// on-disk summary and report.json's in-memory fold use this same warning.
    #[test]
    fn unreadable_pr_review_withholds_the_checklist_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("report.json"), incident_report_json("FAIL")).unwrap();

        std::fs::write(root.join("PR_REVIEW.md"), b"\xff\xfe").unwrap();
        let disk = read_disk_artifact_counters(root);
        assert!(disk.pr_checklist.is_none());
        assert!(disk.pr_checklist_unreadable);
        let report = checklist_report(root);
        assert!(!report.consistent, "{report:?}");
        assert_eq!(report.checked_fields, 1);
        assert_eq!(warning_fields(&report), ["pr_checklist"]);
        assert_eq!(report.warnings[0].sources[0].artifact, "PR_REVIEW.md");

        #[cfg(unix)]
        {
            std::fs::remove_file(root.join("PR_REVIEW.md")).unwrap();
            std::os::unix::fs::symlink("missing-review.md", root.join("PR_REVIEW.md")).unwrap();
            let disk = read_disk_artifact_counters(root);
            assert!(disk.pr_checklist_unreadable);
            let report = checklist_report(root);
            assert!(!report.consistent, "{report:?}");
            assert_eq!(warning_fields(&report), ["pr_checklist"]);
        }
    }

    #[test]
    fn consistent_counters_produce_no_warnings() {
        let counters = ArtifactCounters {
            files_changed_diff: Some(5),
            files_changed_report: Some(5),
            findings_count_sarif: Some(3),
            findings_count_gate: Some(3),
            findings_count_report: Some(3),
            breaking_count_signal: Some(1),
            breaking_count_report: Some(1),
            ..Default::default()
        };
        let report = counters.check_consistency();
        assert!(report.consistent);
        assert!(report.warnings.is_empty());
        assert!(report.checked_fields >= 4);
    }

    #[test]
    fn mismatched_findings_count_produces_warning() {
        let counters = ArtifactCounters {
            findings_count_sarif: Some(5),
            findings_count_gate: Some(3),
            ..Default::default()
        };
        let report = counters.check_consistency();
        assert!(!report.consistent);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].message.contains("findings_count"));
        assert!(report.warnings[0].message.contains("5"));
        assert!(report.warnings[0].message.contains("3"));
    }

    #[test]
    fn absent_sarif_reads_as_zero_and_catches_nonzero_gate() {
        // Regression (PR #13): SARIF is omitted for zero-finding runs, so
        // findings_count_sarif is None. When the gate nonetheless reports
        // findings, the pair must be compared (SARIF=0 vs gate=N) and flagged,
        // not silently skipped.
        let counters = ArtifactCounters {
            findings_count_sarif: None,
            findings_count_gate: Some(2),
            ..Default::default()
        };
        let report = counters.check_consistency();
        assert!(!report.consistent);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.field == "findings_count" && w.message.contains('2')),
            "gate=2 with absent SARIF must be flagged, got: {:?}",
            report.warnings
        );
    }

    #[test]
    fn absent_sarif_with_zero_gate_stays_consistent() {
        // The other side of the same rule: absent SARIF genuinely means 0, so a
        // gate that also reports 0 must NOT produce a false mismatch.
        let counters = ArtifactCounters {
            findings_count_sarif: None,
            findings_count_gate: Some(0),
            findings_count_report: Some(0),
            ..Default::default()
        };
        let report = counters.check_consistency();
        assert!(report.consistent, "0 vs absent-SARIF is consistent");
        assert!(
            report.checked_fields >= 2,
            "the pairs must still be checked"
        );
    }

    #[test]
    fn absent_sarif_and_absent_counterpart_stays_unchecked() {
        // When neither side has data we must not fabricate a 0-vs-0 comparison.
        let counters = ArtifactCounters {
            findings_count_sarif: None,
            findings_count_gate: None,
            findings_count_report: None,
            ..Default::default()
        };
        let report = counters.check_consistency();
        assert!(report.consistent);
        assert_eq!(report.checked_fields, 0);
    }

    #[test]
    fn verdict_mismatch_detected() {
        let counters = ArtifactCounters {
            verdict_gate: Some("PASS".to_string()),
            verdict_report: Some("CONDITIONAL".to_string()),
            ..Default::default()
        };
        let report = counters.check_consistency();
        assert!(!report.consistent);
        assert!(report.warnings[0].field == "verdict");
    }

    #[test]
    fn missing_values_are_not_checked() {
        let counters = ArtifactCounters::default();
        let report = counters.check_consistency();
        assert!(report.consistent);
        assert_eq!(report.checked_fields, 0);
    }

    #[test]
    fn disk_counters_read_serialized_artifacts() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("00_summary")).unwrap();
        fs::create_dir_all(root.join("30_context")).unwrap();
        fs::write(
            root.join("00_summary/MERGE_GATE.json"),
            r#"{"decision":{"verdict":"BLOCK"},"inline_findings":{"findings_count":4}}"#,
        )
        .unwrap();
        fs::write(
            root.join("30_context/INLINE_FINDINGS.sarif"),
            r#"{"runs":[{"results":[{},{},{},{}]}]}"#,
        )
        .unwrap();
        fs::write(
            root.join("report.json"),
            r#"{"gate":{"verdict":"BLOCK"},"diff":{"stats":{"files_changed":7,"commits":3}},"quality":{"sarif":{"findings_count":4}}}"#,
        )
        .unwrap();

        let disk = read_disk_artifact_counters(root);
        assert_eq!(disk.verdict_gate.as_deref(), Some("BLOCK"));
        assert_eq!(disk.findings_count_gate, Some(4));
        assert_eq!(disk.findings_count_sarif, Some(4));
        assert_eq!(disk.verdict_report.as_deref(), Some("BLOCK"));
        assert_eq!(disk.files_changed_report, Some(7));
        assert_eq!(disk.commit_count_report, Some(3));
        assert_eq!(disk.findings_count_report, Some(4));
    }

    #[test]
    fn disk_counters_missing_artifacts_are_none_not_faked() {
        let dir = tempfile::tempdir().unwrap();
        let disk = read_disk_artifact_counters(dir.path());
        assert!(disk.verdict_gate.is_none());
        assert!(disk.findings_count_sarif.is_none());
        assert!(disk.verdict_report.is_none());
    }

    #[test]
    fn cross_artifact_verdict_divergence_is_caught_from_disk() {
        // Regression: the checker must catch a real divergence between the
        // SERIALIZED MERGE_GATE verdict and the SERIALIZED report verdict (the
        // b1697d4 class). The old checker compared ctx.verdict against itself and
        // could never see it — a tautology that was always "consistent".
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("00_summary")).unwrap();
        fs::write(
            root.join("00_summary/MERGE_GATE.json"),
            r#"{"decision":{"verdict":"BLOCK"}}"#,
        )
        .unwrap();
        fs::write(
            root.join("report.json"),
            r#"{"gate":{"verdict":"PASS"},"diff":{"stats":{"files_changed":1,"commits":1}}}"#,
        )
        .unwrap();

        let disk = read_disk_artifact_counters(root);
        let counters = ArtifactCounters {
            verdict_gate: disk.verdict_gate,
            verdict_report: disk.verdict_report,
            ..Default::default()
        };
        let report = counters.check_consistency();
        assert!(
            !report.consistent,
            "diverging serialized verdicts must produce a warning"
        );
        assert!(report.warnings.iter().any(|w| w.field == "verdict"));
    }

    #[test]
    fn multiple_mismatches_all_reported() {
        let counters = ArtifactCounters {
            files_changed_diff: Some(10),
            files_changed_report: Some(8),
            findings_count_sarif: Some(5),
            findings_count_gate: Some(5),
            findings_count_report: Some(3),
            ..Default::default()
        };
        let report = counters.check_consistency();
        assert!(!report.consistent);
        // files_changed mismatch + findings SARIF vs report mismatch
        assert!(report.warnings.len() >= 2);
    }

    // ── provenance contradictions (truth hardening, classes 10/11) ──

    const RUN_TARGET: &str = "abc1234abc1234abc1234abc1234abc1234ab12";

    fn checked_with(
        name: &str,
        cwd: &str,
        target_sha: Option<&str>,
        tree_state: Option<crate::checks::TreeState>,
    ) -> crate::checks::CheckResult {
        crate::checks::CheckResult {
            name: name.to_string(),
            status: crate::checks::CheckStatus::Passed,
            duration: std::time::Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: Some(crate::checks::CheckProvenance {
                command: format!("{name} --check"),
                tool_version: None,
                cwd: cwd.to_string(),
                target_sha: target_sha.map(str::to_string),
                tree_state,
                exit_code: Some(0),
                started_at: "2026-09-11T10:00:00+02:00".to_string(),
                finished_at: "2026-09-11T10:00:01+02:00".to_string(),
                hard_fail_signatures: Vec::new(),
                cache_key: None,
                executed_scope: None,
            }),
        }
    }

    fn run_at(clean: Option<bool>) -> RunProvenance<'static> {
        RunProvenance {
            target_sha: RUN_TARGET,
            operator_worktree_clean: clean,
        }
    }

    #[test]
    fn agreeing_provenance_reports_the_comparisons_and_no_contradiction() {
        use crate::checks::TreeState;
        let checks = [
            checked_with(
                "Cargo clippy",
                "/tmp/snapshot",
                Some(RUN_TARGET),
                Some(TreeState::Snapshot),
            ),
            // An abbreviated id is the same commit, not a second one.
            checked_with(
                "Cargo fmt",
                "/repo",
                Some(&RUN_TARGET[..12]),
                Some(TreeState::LocalClean),
            ),
        ];

        let result = detect_provenance_contradictions(run_at(Some(true)), &checks);

        assert!(result.is_empty(), "{:?}", result.contradictions);
        assert_eq!(
            result.comparisons, 3,
            "two target shas plus one local tree state were actually compared"
        );
    }

    #[test]
    fn a_clean_operator_tree_contradicts_a_check_that_read_it_dirty() {
        use crate::checks::TreeState;
        let checks = [checked_with(
            "Cargo clippy",
            "/repo",
            Some(RUN_TARGET),
            Some(TreeState::LocalDirty),
        )];

        let result = detect_provenance_contradictions(run_at(Some(true)), &checks);

        assert_eq!(result.contradictions.len(), 1);
        let contradiction = &result.contradictions[0];
        assert_eq!(contradiction.code, PROVENANCE_CONTRADICTION_CODE);
        assert_eq!(
            contradiction.kind,
            ProvenanceContradictionKind::OperatorWorktreeState
        );
        assert_eq!(contradiction.check_id, "cargo_clippy");
        assert_eq!(contradiction.run_value, "clean");
        assert_eq!(contradiction.check_value, "local-dirty");
        assert!(contradiction.explanation.contains("cargo_clippy"));
    }

    #[test]
    fn a_check_scanning_another_commit_contradicts_the_reviewed_target() {
        use crate::checks::TreeState;
        let other = "9999999999999999999999999999999999999999";
        let checks = [checked_with(
            "Cargo test",
            "/tmp/snapshot",
            Some(other),
            Some(TreeState::Snapshot),
        )];

        let result = detect_provenance_contradictions(run_at(Some(true)), &checks);

        assert_eq!(result.contradictions.len(), 1);
        let contradiction = &result.contradictions[0];
        assert_eq!(
            contradiction.kind,
            ProvenanceContradictionKind::CheckTargetSha
        );
        assert_eq!(contradiction.run_value, RUN_TARGET);
        assert_eq!(contradiction.check_value, other);
    }

    #[test]
    fn a_foreign_checkout_contradicts_the_declared_substrate_once() {
        use crate::checks::TreeState;
        let checks = [checked_with(
            "Cargo check",
            "/elsewhere/other-repo",
            // A foreign checkout's HEAD is another project's commit; the row
            // must be named once as a foreign substrate, not twice.
            Some("5555555555555555555555555555555555555555"),
            Some(TreeState::Foreign),
        )];

        let result = detect_provenance_contradictions(run_at(Some(true)), &checks);

        assert_eq!(result.contradictions.len(), 1);
        let contradiction = &result.contradictions[0];
        assert_eq!(
            contradiction.kind,
            ProvenanceContradictionKind::ForeignSubstrate
        );
        assert_eq!(contradiction.check_value, "/elsewhere/other-repo");
    }

    #[test]
    fn a_cache_replay_and_an_unknown_operator_state_are_not_contradictions() {
        use crate::checks::TreeState;
        let mut replayed = checked_with(
            "Cargo clippy",
            "/repo",
            Some("5555555555555555555555555555555555555555"),
            Some(TreeState::LocalDirty),
        );
        replayed.cached = true;
        let unknown_operator_state = checked_with(
            "Cargo fmt",
            "/repo",
            Some(RUN_TARGET),
            Some(TreeState::LocalDirty),
        );
        let no_provenance = crate::checks::CheckResult {
            provenance: None,
            ..checked_with("Cargo test", "/repo", None, None)
        };

        let result = detect_provenance_contradictions(
            run_at(None),
            &[replayed, unknown_operator_state, no_provenance],
        );

        assert!(result.is_empty(), "{:?}", result.contradictions);
        assert_eq!(
            result.comparisons, 1,
            "only the fresh row's target sha could be compared"
        );
    }

    #[test]
    fn a_contradiction_makes_the_consistency_report_inconsistent() {
        use crate::checks::TreeState;
        let checks = [checked_with(
            "Cargo clippy",
            "/repo",
            Some(RUN_TARGET),
            Some(TreeState::LocalDirty),
        )];
        let provenance = detect_provenance_contradictions(run_at(Some(true)), &checks);

        let mut report = ArtifactCounters {
            files_changed_diff: Some(3),
            files_changed_report: Some(3),
            ..Default::default()
        }
        .check_consistency();
        assert!(report.consistent);
        let counter_fields = report.checked_fields;

        report.merge_provenance(&provenance);

        assert!(!report.consistent);
        assert_eq!(
            report.checked_fields,
            counter_fields + provenance.comparisons
        );
        let warning = report
            .warnings
            .iter()
            .find(|warning| warning.field == "operator_worktree.clean")
            .expect("the contradiction must surface as a consistency warning");
        assert!(warning.message.starts_with(PROVENANCE_CONTRADICTION_CODE));
        assert_eq!(warning.sources.len(), 2);
    }

    #[test]
    fn disk_reader_detects_inline_status_and_effective_class_drift_between_gate_and_report() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("00_summary")).unwrap();
        std::fs::write(
            root.join("00_summary/MERGE_GATE.json"),
            r#"{"decision":{"verdict":"CONDITIONAL"},"inline_findings":{"status":"not_run","effective_class":"SKIP","findings_count":0}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("report.json"),
            r#"{"gate":{"verdict":"CONDITIONAL"},"diff":{"stats":{"files_changed":1,"commits":1}},"quality":{"sarif":{"status":"passed","effective_class":"PASS","findings_count":0}}}"#,
        )
        .unwrap();

        let disk = read_disk_artifact_counters(root);
        let counters = ArtifactCounters {
            verdict_gate: disk.verdict_gate,
            verdict_report: disk.verdict_report,
            inline_status_gate: disk.inline_status_gate,
            inline_status_report: disk.inline_status_report,
            inline_effective_class_gate: disk.inline_effective_class_gate,
            inline_effective_class_report: disk.inline_effective_class_report,
            ..Default::default()
        };
        let report = counters.check_consistency();
        assert!(
            !report.consistent,
            "diverging inline status/effective_class must fail consistency"
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.field == "inline_findings.status"),
            "missing inline_findings.status warning: {:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.field == "inline_findings.effective_class"),
            "missing inline_findings.effective_class warning: {:?}",
            report.warnings
        );

        // Now align report.json with MERGE_GATE.json -> must pass cleanly.
        std::fs::write(
            root.join("report.json"),
            r#"{"gate":{"verdict":"CONDITIONAL"},"diff":{"stats":{"files_changed":1,"commits":1}},"quality":{"sarif":{"status":"not_run","effective_class":"SKIP","findings_count":0}}}"#,
        )
        .unwrap();
        let aligned_disk = read_disk_artifact_counters(root);
        let aligned_report = ArtifactCounters {
            verdict_gate: aligned_disk.verdict_gate,
            verdict_report: aligned_disk.verdict_report,
            inline_status_gate: aligned_disk.inline_status_gate,
            inline_status_report: aligned_disk.inline_status_report,
            inline_effective_class_gate: aligned_disk.inline_effective_class_gate,
            inline_effective_class_report: aligned_disk.inline_effective_class_report,
            ..Default::default()
        }
        .check_consistency();
        assert!(
            aligned_report.consistent,
            "matching inline status/effective_class must be consistent: {:?}",
            aligned_report.warnings
        );
        assert_eq!(aligned_report.checked_fields, 3);
    }

    #[test]
    fn coverage_consistency_detects_text_json_and_narrative_contradictions() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("20_quality")).expect("quality dir");
        std::fs::write(
            dir.path().join("20_quality/coverage-delta.txt"),
            "# Coverage Delta (heuristic)\n# Confidence: high\n\n\
             MODIFIED_HAS_TEST_CHANGE (1 files):\n  src/lib.rs -> (inline #[cfg(test)]) [high]\n\n\
             Summary: 1/1 source files have matching test changes (100%)\n",
        )
        .expect("coverage delta");
        std::fs::write(
            dir.path().join("report.json"),
            r#"{"quality":{"coverage":{"matched":1,"total":1}},"regression":{"tests":{"untested_code_count":0}}}"#,
        )
        .expect("report json");
        // Narrative contradiction: PR_REVIEW.md warns "without test changes"
        // while coverage-delta.txt and report.json report 1/1 (100%) and 0 untested.
        std::fs::write(
            dir.path().join("PR_REVIEW.md"),
            "# PR Review\n\n## Warnings\n\n- Coverage alert: 1 code files changed without test changes\n",
        )
        .expect("pr review");

        let disk = read_disk_artifact_counters(dir.path());
        let mut report = ArtifactCounters::default().check_consistency();
        report.merge_coverage_consistency(
            disk.coverage_delta_disk.as_ref(),
            disk.coverage_delta_unreadable,
            disk.coverage_report_disk.as_ref(),
            disk.coverage_report_malformed,
            disk.pr_review_coverage.as_ref(),
            disk.review_summary_coverage.as_ref(),
        );
        assert!(
            !report.consistent,
            "narrative contradiction must fail consistency"
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.field == "coverage_narrative"
                    && w.sources.iter().any(|s| s.artifact == "PR_REVIEW.md")),
            "expected coverage_narrative warning, got {:?}",
            report.warnings
        );

        // Second contradiction: coverage-delta.txt says 6/15 (40%) while report.json says 12/15 (80%)
        std::fs::write(
            dir.path().join("20_quality/coverage-delta.txt"),
            "MODIFIED_NO_TEST_CHANGE (actionable):\n  a.rs\n  b.rs\n  c.rs\n  d.rs\n  e.rs\n  f.rs\n  g.rs\n  h.rs\n  i.rs\n\n\
             Summary: 6/15 source files have matching test changes (40%)\n",
        )
        .expect("delta mismatch");
        std::fs::write(
            dir.path().join("report.json"),
            r#"{"quality":{"coverage":{"matched":12,"total":15}},"regression":{"tests":{"untested_code_count":3}}}"#,
        )
        .expect("report mismatch");
        std::fs::write(dir.path().join("PR_REVIEW.md"), "# PR Review\n").expect("clean pr review");

        let disk2 = read_disk_artifact_counters(dir.path());
        let mut report2 = ArtifactCounters::default().check_consistency();
        report2.merge_coverage_consistency(
            disk2.coverage_delta_disk.as_ref(),
            disk2.coverage_delta_unreadable,
            disk2.coverage_report_disk.as_ref(),
            disk2.coverage_report_malformed,
            disk2.pr_review_coverage.as_ref(),
            disk2.review_summary_coverage.as_ref(),
        );
        assert!(!report2.consistent);
        assert!(
            report2
                .warnings
                .iter()
                .any(|w| w.field == "coverage_matched"),
            "expected coverage_matched warning, got {:?}",
            report2.warnings
        );
        assert!(
            report2.warnings.iter().any(|w| w.field == "coverage_pct"),
            "expected coverage_pct warning, got {:?}",
            report2.warnings
        );
    }

    #[test]
    fn coverage_consistency_catches_tampered_heuristic_ratio_and_measured() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("20_quality")).expect("quality dir");
        std::fs::write(
            dir.path().join("20_quality/coverage-delta.txt"),
            "Summary: 1/1 changed code files have matching test changes (100%)\n",
        )
        .expect("delta");
        // Tampered `heuristic_ratio: 0.25` despite `matched: 1, total: 1`.
        std::fs::write(
            dir.path().join("report.json"),
            r#"{"quality":{"coverage":{"matched":1,"total":1,"measured":true,"heuristic_ratio":0.25}},"regression":{"tests":{"untested_code_count":0}}}"#,
        )
        .expect("report json");

        let disk = read_disk_artifact_counters(dir.path());
        let mut report = ArtifactCounters::default().check_consistency();
        report.merge_coverage_consistency(
            disk.coverage_delta_disk.as_ref(),
            disk.coverage_delta_unreadable,
            disk.coverage_report_disk.as_ref(),
            disk.coverage_report_malformed,
            disk.pr_review_coverage.as_ref(),
            disk.review_summary_coverage.as_ref(),
        );
        assert!(!report.consistent, "tampered heuristic_ratio must fail");
        assert!(
            report.warnings.iter().any(|w| w.field == "coverage_ratio"),
            "expected coverage_ratio warning, got {:?}",
            report.warnings
        );
        assert!(
            report.warnings.iter().any(|w| w.field == "coverage_pct"),
            "expected coverage_pct warning from published heuristic_ratio, got {:?}",
            report.warnings
        );

        // Tampered `measured: false` despite `total: 1`.
        std::fs::write(
            dir.path().join("report.json"),
            r#"{"quality":{"coverage":{"matched":1,"total":1,"measured":false,"heuristic_ratio":null}},"regression":{"tests":{"untested_code_count":0}}}"#,
        )
        .expect("report json measured false");
        let disk2 = read_disk_artifact_counters(dir.path());
        let mut report2 = ArtifactCounters::default().check_consistency();
        report2.merge_coverage_consistency(
            disk2.coverage_delta_disk.as_ref(),
            disk2.coverage_delta_unreadable,
            disk2.coverage_report_disk.as_ref(),
            disk2.coverage_report_malformed,
            disk2.pr_review_coverage.as_ref(),
            disk2.review_summary_coverage.as_ref(),
        );
        assert!(!report2.consistent);
        assert!(
            report2
                .warnings
                .iter()
                .any(|w| w.field == "coverage_measured"),
            "expected coverage_measured warning, got {:?}",
            report2.warnings
        );
    }

    #[test]
    fn coverage_consistency_detects_conflicting_duplicates_and_unreadable_delta() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("20_quality")).expect("quality dir");
        std::fs::write(
            dir.path().join("20_quality/coverage-delta.txt"),
            "MODIFIED_NO_TEST_CHANGE:\n  a.rs\n\nSummary: 1/2 changed code files have matching test changes (50%)\n",
        )
        .expect("delta");
        std::fs::write(
            dir.path().join("report.json"),
            r#"{"quality":{"coverage":{"matched":1,"total":2,"measured":true,"heuristic_ratio":0.5}},"regression":{"tests":{"untested_code_count":1}}}"#,
        )
        .expect("report json");
        // Conflicting duplicate lines in PR_REVIEW.md where the LAST line matches report.json
        // (would have silently passed under last-wins parsing).
        std::fs::write(
            dir.path().join("PR_REVIEW.md"),
            "# PR Review\n\n\
             - Test-change matching: 100% (2/2 changed code files; heuristic)\n\
             - Test-change matching: 50% (1/2 changed code files; heuristic)\n",
        )
        .expect("pr review");

        let disk = read_disk_artifact_counters(dir.path());
        let mut report = ArtifactCounters::default().check_consistency();
        report.merge_coverage_consistency(
            disk.coverage_delta_disk.as_ref(),
            disk.coverage_delta_unreadable,
            disk.coverage_report_disk.as_ref(),
            disk.coverage_report_malformed,
            disk.pr_review_coverage.as_ref(),
            disk.review_summary_coverage.as_ref(),
        );
        assert!(
            !report.consistent,
            "conflicting duplicate narrative lines must fail consistency instead of last-wins"
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.field == "coverage_narrative"
                    && w.message.contains("Conflicting coverage narrative")),
            "expected conflicting narrative warning, got {:?}",
            report.warnings
        );

        // Duplicate conflicting Summary lines in `coverage-delta.txt` -> fail closed as unreadable.
        std::fs::write(
            dir.path().join("20_quality/coverage-delta.txt"),
            "Summary: 0/2 changed code files have matching test changes (0%)\n\
             Summary: 1/2 changed code files have matching test changes (50%)\n",
        )
        .expect("dup summary delta");
        std::fs::write(dir.path().join("PR_REVIEW.md"), "# PR Review\n").expect("clean pr");

        let disk_dup = read_disk_artifact_counters(dir.path());
        assert!(disk_dup.coverage_delta_unreadable);
        assert!(disk_dup.coverage_delta_disk.is_none());
        let mut report_dup = ArtifactCounters::default().check_consistency();
        report_dup.merge_coverage_consistency(
            disk_dup.coverage_delta_disk.as_ref(),
            disk_dup.coverage_delta_unreadable,
            disk_dup.coverage_report_disk.as_ref(),
            disk_dup.coverage_report_malformed,
            disk_dup.pr_review_coverage.as_ref(),
            disk_dup.review_summary_coverage.as_ref(),
        );
        assert!(!report_dup.consistent);
        assert!(
            report_dup
                .warnings
                .iter()
                .any(|w| w.field == "coverage_delta"),
            "expected coverage_delta unreadable warning, got {:?}",
            report_dup.warnings
        );

        // Corrupt / missing-Summary `coverage-delta.txt` -> fail closed as unreadable.
        std::fs::write(
            dir.path().join("20_quality/coverage-delta.txt"),
            "# Coverage Delta (heuristic)\nGARBAGE WITHOUT SUMMARY\n",
        )
        .expect("corrupt delta");
        let disk_corrupt = read_disk_artifact_counters(dir.path());
        assert!(disk_corrupt.coverage_delta_unreadable);
        let mut report_corrupt = ArtifactCounters::default().check_consistency();
        report_corrupt.merge_coverage_consistency(
            disk_corrupt.coverage_delta_disk.as_ref(),
            disk_corrupt.coverage_delta_unreadable,
            disk_corrupt.coverage_report_disk.as_ref(),
            disk_corrupt.coverage_report_malformed,
            disk_corrupt.pr_review_coverage.as_ref(),
            disk_corrupt.review_summary_coverage.as_ref(),
        );
        assert!(!report_corrupt.consistent);
        assert!(
            report_corrupt
                .warnings
                .iter()
                .any(|w| w.field == "coverage_delta"),
            "expected coverage_delta unreadable warning for corrupt file, got {:?}",
            report_corrupt.warnings
        );
    }

    #[test]
    fn coverage_consistency_rejects_malformed_report_coverage_but_allows_absent_report() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("20_quality")).expect("quality dir");
        std::fs::write(
            dir.path().join("20_quality/coverage-delta.txt"),
            "Summary: 1/1 changed code files have matching test changes (100%)\n",
        )
        .expect("delta");

        // 1. Legal absence of `report.json` during pack generation must stay clean.
        let disk_absent = read_disk_artifact_counters(dir.path());
        assert!(!disk_absent.coverage_report_malformed);
        assert!(disk_absent.coverage_report_disk.is_none());
        let mut report_absent = ArtifactCounters::default().check_consistency();
        report_absent.merge_coverage_consistency(
            disk_absent.coverage_delta_disk.as_ref(),
            disk_absent.coverage_delta_unreadable,
            disk_absent.coverage_report_disk.as_ref(),
            disk_absent.coverage_report_malformed,
            disk_absent.pr_review_coverage.as_ref(),
            disk_absent.review_summary_coverage.as_ref(),
        );
        assert!(
            report_absent.consistent,
            "absent report.json during generation must not trigger malformed error: {:?}",
            report_absent.warnings
        );

        // 2. Malformed `/quality/coverage` variants must fail closed instead of dropping silently.
        for payload in [
            r#"{"quality":{"coverage":{"matched":"1","total":1}}}"#,
            r#"{"quality":{"coverage":{"matched":1}}}"#,
            r#"{"quality":{"coverage":"corrupt"}}"#,
            r#"{"quality":{"coverage":{"matched":1,"total":1}},"regression":{"tests":{"untested_code_count":"0"}}}"#,
        ] {
            std::fs::write(dir.path().join("report.json"), payload).expect("write malformed");
            let disk = read_disk_artifact_counters(dir.path());
            assert!(
                disk.coverage_report_malformed,
                "expected coverage_report_malformed for payload {payload}"
            );
            let mut consistency = ArtifactCounters::default().check_consistency();
            consistency.merge_coverage_consistency(
                disk.coverage_delta_disk.as_ref(),
                disk.coverage_delta_unreadable,
                disk.coverage_report_disk.as_ref(),
                disk.coverage_report_malformed,
                disk.pr_review_coverage.as_ref(),
                disk.review_summary_coverage.as_ref(),
            );
            assert!(
                !consistency.consistent,
                "malformed payload {payload} must flip consistent=false"
            );
            assert!(
                consistency
                    .warnings
                    .iter()
                    .any(|w| w.field == "coverage_report"),
                "expected coverage_report warning for {payload}, got {:?}",
                consistency.warnings
            );
        }
    }

    #[test]
    fn coverage_consistency_catches_zero_test_alert_count_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("20_quality")).expect("quality dir");
        std::fs::write(
            dir.path().join("20_quality/coverage-delta.txt"),
            "MODIFIED_NO_TEST_CHANGE:\n  src/a.rs\n  src/b.rs\n  src/c.rs\n\n\
             Summary: 0/3 changed code files have matching test changes (0%)\n",
        )
        .expect("delta");
        std::fs::write(
            dir.path().join("report.json"),
            r#"{"quality":{"coverage":{"matched":0,"total":3,"measured":true,"heuristic_ratio":0.0}},"regression":{"tests":{"untested_code_count":3}}}"#,
        )
        .expect("report json");

        // Narrative claims 7 files without test changes while reference reports 3 untested -> mismatch!
        std::fs::write(
            dir.path().join("PR_REVIEW.md"),
            "# PR Review\n\n## Warnings\n\n- Coverage alert: 7 code files changed without test changes\n",
        )
        .expect("mismatched pr review");
        let disk_bad = read_disk_artifact_counters(dir.path());
        let mut report_bad = ArtifactCounters::default().check_consistency();
        report_bad.merge_coverage_consistency(
            disk_bad.coverage_delta_disk.as_ref(),
            disk_bad.coverage_delta_unreadable,
            disk_bad.coverage_report_disk.as_ref(),
            disk_bad.coverage_report_malformed,
            disk_bad.pr_review_coverage.as_ref(),
            disk_bad.review_summary_coverage.as_ref(),
        );
        assert!(
            !report_bad.consistent,
            "alert_count=7 vs ref_untested=3 must fail consistency"
        );
        assert!(
            report_bad
                .warnings
                .iter()
                .any(|w| w.field == "coverage_narrative"
                    && w.message
                        .contains("7 code files changed without test changes")),
            "expected coverage_narrative warning, got {:?}",
            report_bad.warnings
        );

        // Narrative matching `alert_count == 3` with `matched == 0` stays consistent.
        std::fs::write(
            dir.path().join("PR_REVIEW.md"),
            "# PR Review\n\n## Warnings\n\n- Coverage alert: 3 code files changed without test changes\n",
        )
        .expect("matching pr review");
        let disk_ok = read_disk_artifact_counters(dir.path());
        let mut report_ok = ArtifactCounters::default().check_consistency();
        report_ok.merge_coverage_consistency(
            disk_ok.coverage_delta_disk.as_ref(),
            disk_ok.coverage_delta_unreadable,
            disk_ok.coverage_report_disk.as_ref(),
            disk_ok.coverage_report_malformed,
            disk_ok.pr_review_coverage.as_ref(),
            disk_ok.review_summary_coverage.as_ref(),
        );
        assert!(
            report_ok.consistent,
            "matching alert_count=3 with ref_untested=3 must stay consistent: {:?}",
            report_ok.warnings
        );
    }
}
