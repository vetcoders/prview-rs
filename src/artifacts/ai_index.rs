//! AI_INDEX.md generation.

use super::*;

// ── PR_REVIEW.md ────────────────────────────────────────────────────

pub(crate) fn generate_ai_index(
    dir: &Path,
    config: &Config,
    diffs: &[Diff],
    checks: &[CheckResult],
    coverage: &CoverageDelta,
) -> Result<()> {
    use std::fmt::Write;

    let timestamp = chrono::Local::now().to_rfc3339();
    let (target, base, base_sha, target_sha) = if let Some(diff) = diffs.first() {
        (
            diff.target.as_str(),
            diff.base.as_str(),
            diff.base_commit_id.as_str(),
            diff.target_commit_id.as_str(),
        )
    } else {
        (
            config.target.as_deref().unwrap_or("HEAD"),
            display_base_name(config),
            config
                .required_base
                .as_ref()
                .map_or("", |required| required.commit_id.as_str()),
            "",
        )
    };
    let commit_count = diffs.first().map(|d| d.commits.len()).unwrap_or(0);
    let files_changed = diffs.iter().flat_map(|d| &d.files).count();

    let gate_path = Path::new("00_summary/MERGE_GATE.json");
    let gate_doc = dir
        .join(gate_path)
        .exists()
        .then(|| read_to_string_within(dir, gate_path).ok())
        .flatten()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());

    let check_counts = gate_doc
        .as_ref()
        .and_then(|gate| {
            gate.get("checks_summary")
                .and_then(|summary| serde_json::from_value::<CheckCounts>(summary.clone()).ok())
                .or_else(|| {
                    gate.get("checks")
                        .and_then(serde_json::Value::as_array)
                        .map(|rows| check_counts_from_gate_rows(rows))
                })
        })
        .unwrap_or_else(|| summarize_checks(checks, &[]).0);

    let report_path = Path::new("report.json");
    let report_range = dir
        .join(report_path)
        .exists()
        .then(|| read_to_string_within(dir, report_path).ok())
        .flatten()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|report| {
            let range = report.pointer("/meta/range")?;
            let req = range
                .get("requested_base_sha")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            let eff = range
                .get("effective_base_sha")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            Some((req, eff))
        });
    let requested_base_sha = report_range
        .as_ref()
        .and_then(|(req, _)| req.as_deref())
        .or_else(|| {
            config
                .required_base
                .as_ref()
                .map(|required| required.commit_id.as_str())
        });
    let effective_base_sha = report_range
        .as_ref()
        .and_then(|(_, eff)| eff.as_deref())
        .or((!base_sha.is_empty()).then_some(base_sha));

    let mut md = String::new();
    writeln!(md, "# AI Review Index\n")?;
    writeln!(md, "- Generated: {}", timestamp)?;
    writeln!(
        md,
        "- PR: {}",
        config
            .pr_number
            .map_or("n/a".to_string(), |n| n.to_string())
    )?;
    writeln!(md, "- Base: {}", base_ref_display(base, base_sha))?;
    if let (Some(req), Some(eff)) = (requested_base_sha, effective_base_sha)
        && !req.is_empty()
        && !eff.is_empty()
        && req != eff
    {
        writeln!(
            md,
            "- Base SHA delta: requested `{}` vs effective merge-base `{}`",
            short_or_empty(req),
            short_or_empty(eff)
        )?;
    }
    writeln!(md, "- Head: `{}`", target)?;
    writeln!(md, "- Commits: {}", commit_count)?;
    writeln!(md, "- Files changed: {}", files_changed)?;
    writeln!(
        md,
        "- Reviewed range: `{}`...`{}`",
        short_or_empty(base_sha),
        short_or_empty(target_sha)
    )?;
    writeln!(
        md,
        "- Check summary: {} executed ({} passed, {} failure(s), {} warning(s)), {} skipped/not run ({} total)",
        check_counts.executed,
        check_counts.passed,
        check_counts.failed,
        check_counts.warned,
        check_counts.skipped,
        check_counts.total,
    )?;
    writeln!(
        md,
        "- Test-change matching: {}/{} changed code files ({}; heuristic, not execution coverage)",
        coverage.covered_count,
        coverage.total_source,
        crate::artifacts::signal::format_coverage_pct(coverage.pct)
    )?;
    if let Some(gate) = gate_doc.as_ref() {
        let verdict = gate["decision"]["verdict"].as_str().unwrap_or("UNKNOWN");
        let reason = gate["decision"]["decision_reason"]
            .as_str()
            .or_else(|| gate["decision"]["reason"].as_str())
            .unwrap_or("no reason recorded");
        let allow = gate["decision"]["allow_merge"].as_bool();
        let quality_status = gate["decision"]["quality_status"].as_str();
        writeln!(md, "- Gate verdict: `{}` — {}", verdict, reason)?;
        if let Some(quality_status) = quality_status {
            writeln!(md, "- Quality status: `{}`", quality_status)?;
        }
        if let Some(allow) = allow {
            writeln!(md, "- Allow merge: `{}`", allow)?;
        }
        append_review_signals(
            &mut md,
            gate["decision"]["review_caveats"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str),
        );
    }
    writeln!(md)?;

    writeln!(md, "## Recommended reading order (human-first)\n")?;
    let mut step = 1;
    if config.create_dashboard {
        writeln!(
            md,
            "{}. `dashboard.html` — start here: changes, checks and evidence in one offline view.",
            step
        )?;
        step += 1;
    }
    if !config.create_dashboard {
        writeln!(
            md,
            "{}. `review.html` — static review export (dashboard disabled).",
            step
        )?;
        step += 1;
    }
    writeln!(
        md,
        "{}. `00_summary/MERGE_GATE.md` — human gate verdict.",
        step
    )?;
    step += 1;
    writeln!(
        md,
        "{}. `00_summary/MERGE_GATE.json` — canonical gate data.",
        step
    )?;
    step += 1;
    // Written after this index (so an `exists()` guard would always be false),
    // but mandatory for every pack — the sanity check requires it. An agent
    // reading the verdict needs the substrate it was computed on right next to
    // it: which commits, which working tree, which tree each gate actually read.
    writeln!(
        md,
        "{}. `00_summary/PROVENANCE.json` — what this pack judged: target/base \
         commits, working-tree state, per-check substrate.",
        step
    )?;
    step += 1;
    if dir.join("20_quality/SNAPSHOT_INTEGRITY.md").is_file() {
        writeln!(
            md,
            "{}. `20_quality/SNAPSHOT_INTEGRITY.md` — snapshot changes requiring review; complete tracked-path list and original target.",
            step
        )?;
        step += 1;
    }
    if dir.join("00_summary/FAILURES_SUMMARY.md").exists() {
        writeln!(
            md,
            "{}. `00_summary/FAILURES_SUMMARY.md` — failing check details.",
            step
        )?;
        step += 1;
    }
    writeln!(
        md,
        "{}. `PR_REVIEW.md` — review narrative and changed-file map.",
        step
    )?;
    step += 1;
    if dir.join("30_context/INLINE_FINDINGS.sarif").exists() {
        writeln!(
            md,
            "{}. `30_context/INLINE_FINDINGS.sarif` — tool observations: source diagnostics, dependency advisories and general check evidence.",
            step
        )?;
        if let Ok(raw) = read_to_string_within(dir, Path::new("30_context/INLINE_FINDINGS.sarif"))
            && let Ok(sarif) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            // Count emitted rows, preserving unknown/legacy classes explicitly.
            // Origin (`classification`) is a separate axis and never a kind.
            let mut counts = [0usize; 4];
            for row in sarif["runs"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|run| run["results"].as_array().into_iter().flatten())
            {
                let index = match row["properties"]["finding_class"].as_str() {
                    Some("source") => 0,
                    Some("dependency") => 1,
                    Some("general") => 2,
                    _ => 3,
                };
                counts[index] += 1;
            }
            writeln!(
                md,
                "   Observation classes: {} source, {} dependency, {} general, {} unknown. Origin is reported separately by each row's `classification`.",
                counts[0], counts[1], counts[2], counts[3]
            )?;
        }
    }
    writeln!(md)?;

    writeln!(md, "## Layout\n")?;
    writeln!(
        md,
        "- `00_summary/` — run, gate, provenance, metadata, sanity, manifest."
    )?;
    writeln!(
        md,
        "- `10_diff/` — full patch, per-file diffs and bounded per-commit context."
    )?;
    writeln!(
        md,
        "- `20_quality/` — check logs and quality signal reports."
    )?;
    writeln!(md, "- `30_context/` — contextual scanners and SARIF.")?;
    writeln!(md, "- `report.json` — machine-readable aggregate report.")?;
    if !config.create_dashboard {
        writeln!(md, "- `review.html` — standard browser review export.")?;
    }
    if config.create_dashboard {
        writeln!(md, "- `dashboard.html` — browser review dashboard.")?;
    }
    writeln!(md)?;

    writeln!(md, "## Self-check scope\n")?;
    writeln!(
        md,
        "`00_summary/SANITY.json` and `00_summary/CONSISTENCY_CHECK.json` check selected artifact invariants, counters, provenance and checklist consistency. Manifest verification samples at most five files. Passing self-checks do not independently validate classifier or matching results, security-scan completeness, or the reviewed code.\n"
    )?;
    writeln!(md, "## If you need deeper context\n")?;
    writeln!(md, "- `20_quality/full-checks.log` — combined quality log.")?;
    writeln!(md, "- `10_diff/full.patch` — canonical patch text.")?;
    if dir.join("10_diff/per-commit-diffs/00-SUMMARY.md").is_file() {
        if commit_count > MAX_COMMITS_FOR_PER_COMMIT_DIFFS {
            writeln!(
                md,
                "- `10_diff/per-commit-diffs/00-SUMMARY.md` — summary-only: {} commits exceed the limit of {}; top-10 churn summary, no per-commit patch files. Use `10_diff/full.patch` for the complete reviewed range.",
                commit_count, MAX_COMMITS_FOR_PER_COMMIT_DIFFS
            )?;
        } else {
            writeln!(
                md,
                "- `10_diff/per-commit-diffs/00-SUMMARY.md` — index of generated individual or batched commit patches."
            )?;
        }
    } else {
        writeln!(
            md,
            "- `10_diff/per-commit-diffs/` — no per-commit context was emitted for this run; use `10_diff/full.patch`."
        )?;
    }
    if dir.join("00_summary/file-status.txt").exists() {
        writeln!(
            md,
            "- `00_summary/file-status.txt` — changed file status table."
        )?;
    }
    if dir.join("30_context/changed-tests.txt").exists() {
        writeln!(md, "- `30_context/changed-tests.txt` — changed test files.")?;
    }
    writeln!(md)?;

    writeln!(md, "## Packs\n")?;
    if dir.join("artifacts.zip").exists() || config.create_zip {
        writeln!(md, "- `artifacts.zip` — portable artifact pack.")?;
    } else {
        writeln!(md, "- ZIP output was disabled for this run.")?;
    }

    fs::write(dir.join("AI_INDEX.md"), md)?;
    Ok(())
}

pub(crate) fn short_or_empty(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// The base a pack header shows a person: the ref as it was named, with the
/// commit the review was actually taken from beside it.
///
/// A base the caller requested is pinned to a commit id before the run, because
/// a ref name can stop naming the same commit while the run is in flight. That
/// id is the right identity for resolving a range and the wrong one to print in
/// a header, so the name is what is shown and the id is what disambiguates it.
/// An empty id renders the name alone rather than an empty pair of backticks.
pub(crate) fn base_ref_display(name: &str, commit_id: &str) -> String {
    if commit_id.is_empty() {
        format!("`{name}`")
    } else {
        format!("`{name}` (`{}`)", short_or_empty(commit_id))
    }
}

/// The base name to display when the run produced no diff to read it from.
///
/// `Config::bases` holds the *resolution* input, which for an explicitly
/// requested base is the pinned commit id. `Config::required_base` is the only
/// place the caller's own spelling survives, so it wins; the pinned id is the
/// fallback, never the other way round.
pub(crate) fn display_base_name(config: &Config) -> &str {
    config
        .required_base
        .as_ref()
        .map(|required| required.name.as_str())
        .or_else(|| config.bases.first().map(String::as_str))
        .unwrap_or("main")
}
