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
    let failed_checks = checks.iter().filter(|check| check.is_failure()).count();
    let warned_checks = checks
        .iter()
        .filter(|check| matches!(check.status, CheckStatus::Warnings))
        .count();
    let sarif_exists = dir.join("30_context/INLINE_FINDINGS.sarif").is_file();

    let mut md = String::new();
    writeln!(md, "# AI Review Index\n")?;
    writeln!(md, "- Generated: {}", timestamp)?;
    writeln!(
        md,
        "- PR: {}",
        pr_display(config.pr_number, config.pr_url.as_deref())
    )?;
    writeln!(md, "- Base: {}", base_ref_display(base, base_sha))?;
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
        "- Check summary: {} failure(s), {} warning(s)",
        failed_checks, warned_checks
    )?;
    writeln!(
        md,
        "- Test-change matching: {}/{} changed code files ({}; heuristic, not execution coverage)",
        coverage.covered_count,
        coverage.total_source,
        crate::artifacts::signal::format_coverage_pct(coverage.pct)
    )?;
    let gate_path = Path::new("00_summary/MERGE_GATE.json");
    if dir.join(gate_path).exists()
        && let Ok(raw) = read_to_string_within(dir, gate_path)
        && let Ok(gate) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        let verdict = gate["decision"]["verdict"].as_str().unwrap_or("UNKNOWN");
        let reason = gate["decision"]["decision_reason"]
            .as_str()
            .or_else(|| gate["decision"]["reason"].as_str())
            .unwrap_or("no reason recorded");
        let allow = gate["decision"]["allow_merge"].as_bool();
        writeln!(md, "- Gate verdict: `{}` — {}", verdict, reason)?;
        if let Some(allow) = allow {
            writeln!(md, "- Allow merge: `{}`", allow)?;
        }
        let inline_status = gate["inline_findings"]["status"].as_str();
        let inline_class = gate["inline_findings"]["effective_class"].as_str();
        if inline_status.is_some_and(|s| s.eq_ignore_ascii_case("not_run"))
            || inline_class == Some("SKIP")
        {
            writeln!(
                md,
                "- Inline findings: `not_run` (`SKIP`; no inline scanner executed, no SARIF artifact emitted)"
            )?;
        } else if let (Some(status), Some(class)) = (inline_status, inline_class) {
            if !sarif_exists && status.eq_ignore_ascii_case("passed") {
                writeln!(
                    md,
                    "- Inline findings: `{status}` (`{class}`; 0 findings, no SARIF artifact emitted)"
                )?;
            } else {
                writeln!(md, "- Inline findings: `{status}` (`{class}`)")?;
            }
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
    if sarif_exists {
        writeln!(
            md,
            "{}. `30_context/INLINE_FINDINGS.sarif` — tool observations: source diagnostics, dependency advisories and general check evidence.",
            step
        )?;
        if let Ok(raw) = read_to_string_within(dir, Path::new("30_context/INLINE_FINDINGS.sarif"))
            && let Ok(sarif) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            // Count emitted rows along both independent axes (`properties.finding_class`
            // for observation kind, `properties.classification` for diff origin),
            // preserving absent/unrecognized values explicitly as `unknown`.
            let mut class_counts = [0usize; 4];
            let mut origin_counts = [0usize; 4];
            for row in sarif["runs"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|run| run["results"].as_array().into_iter().flatten())
            {
                let class_index = match row["properties"]["finding_class"].as_str() {
                    Some("source") => 0,
                    Some("dependency") => 1,
                    Some("general") => 2,
                    _ => 3,
                };
                class_counts[class_index] += 1;

                let origin_index = match row["properties"]["classification"].as_str() {
                    Some("introduced") => 0,
                    Some("preexisting") => 1,
                    Some("unclassified") => 2,
                    _ => 3,
                };
                origin_counts[origin_index] += 1;
            }
            writeln!(
                md,
                "   Observation classes (`properties.finding_class`): {} source, {} dependency, {} general, {} unknown.",
                class_counts[0], class_counts[1], class_counts[2], class_counts[3]
            )?;
            writeln!(
                md,
                "   Origin is reported separately by `properties.classification` (`properties.in_diff`): {} introduced, {} preexisting, {} unclassified, {} unknown.",
                origin_counts[0], origin_counts[1], origin_counts[2], origin_counts[3]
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
    if sarif_exists {
        writeln!(
            md,
            "- `30_context/` — contextual artifacts and `INLINE_FINDINGS.sarif`."
        )?;
    } else if dir.join("30_context").is_dir() {
        writeln!(
            md,
            "- `30_context/` — contextual artifacts (no `INLINE_FINDINGS.sarif` emitted for this run)."
        )?;
    }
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
    if dir.join("20_quality/full-checks.log").is_file() {
        writeln!(md, "- `20_quality/full-checks.log` — combined quality log.")?;
    }
    let has_full_patch = dir.join("10_diff/full.patch").is_file();
    if has_full_patch {
        writeln!(md, "- `10_diff/full.patch` — canonical patch text.")?;
    }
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
    } else if has_full_patch {
        writeln!(
            md,
            "- `10_diff/per-commit-diffs/` — no per-commit context was emitted for this run; use `10_diff/full.patch`."
        )?;
    } else {
        writeln!(
            md,
            "- `10_diff/per-commit-diffs/` — no per-commit context was emitted for this run."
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

/// Normalize and validate a PR URL for single-line text and Markdown outputs.
///
/// Trims leading and trailing whitespace (including trailing `\r`/`\n`) and
/// rejects values that are empty or contain embedded control characters
/// (`char::is_control`) or Unicode line/paragraph separators (`\u{2028}`,
/// `\u{2029}`). This prevents line or heading injection into `AI_INDEX.md`,
/// `pr-metadata.txt`, and `git_meta.txt`, and keeps whitespace-only values
/// consistently normalized to `None`.
pub(crate) fn sanitize_pr_url(pr_url: Option<&str>) -> Option<&str> {
    let trimmed = pr_url?.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        None
    } else {
        Some(trimmed)
    }
}

/// Format the `- PR:` header line from `pr_number` and `pr_url`.
///
/// Reviewing a local SHA with `--pr-url` populates `pr_url` without a
/// `pr_number`, so showing `pr_url` prevents `AI_INDEX.md` from falling back
/// to `PR: n/a` while keeping the displayed URL aligned with `pr-metadata.txt`.
pub(crate) fn pr_display(pr_number: Option<u64>, pr_url: Option<&str>) -> String {
    let pr_url = sanitize_pr_url(pr_url);
    match (pr_number, pr_url) {
        (Some(num), Some(url)) => format!("{num} ({url})"),
        (Some(num), None) => num.to_string(),
        (None, Some(url)) => url.to_string(),
        (None, None) => "n/a".to_string(),
    }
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
