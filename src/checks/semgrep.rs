//! Semgrep security scan check

use super::{
    Check, CheckEligibility, CheckResult, CheckStatus, ProvenanceBuilder, ReviewSubstrate,
    review_substrate, run_command_without_git_context,
};
use crate::Config;
use crate::git::{Repository, ResolvedRef, WorktreeSnapshot, create_worktree_snapshot};
use anyhow::Result;
use async_trait::async_trait;
use chrono::Local;
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub struct SemgrepCheck;

#[async_trait]
impl Check for SemgrepCheck {
    fn name(&self) -> &str {
        "Semgrep scan"
    }

    /// Heavy: see [`Check::resource_weight`] for the one list of tools that
    /// want the whole machine.
    fn resource_weight(&self) -> crate::governor::Weight {
        crate::governor::Weight::Heavy
    }

    fn check_eligibility(&self, config: &Config) -> CheckEligibility {
        if config.skip_security {
            // Use the shared declared-mode reason recognized by the policy engine.
            return CheckEligibility::Skip("security disabled".to_string());
        }
        if which::which("semgrep").is_ok() {
            CheckEligibility::Run
        } else {
            CheckEligibility::Skip("semgrep not available".to_string())
        }
    }

    fn cache_key(&self, _config: &Config) -> Option<String> {
        None
    }

    async fn run(&self, config: &Config) -> Result<CheckResult> {
        if let Some(skipped) = super::project_execution_denied(config, self.name()) {
            return Ok(skipped);
        }
        let start = std::time::Instant::now();
        let started_at = Local::now().to_rfc3339();

        // Exact targets and Ambient baseline scans own a detached worktree.
        // Semgrep's baseline handler can reset its cwd to the merge-base; it
        // must never perform that transition in the operator checkout.
        // `_snapshot` keeps the isolated tree alive through provenance capture.
        let plan = match plan_semgrep_scan(config) {
            Ok(plan) => plan,
            Err(reason) => {
                // Hard blocker materialising the target: fail loud (SKIPPED with
                // a reason) instead of silently scanning the local checkout as if
                // it were the target.
                return Ok(CheckResult {
                    name: self.name().to_string(),
                    status: CheckStatus::Skipped,
                    duration: start.elapsed(),
                    output: reason,
                    cached: false,
                    provenance: None,
                });
            }
        };

        let cwd = plan.scan_dir.as_path();

        let config_path = cwd.join("semgrep.yml");
        let config_arg = if config_path.exists() {
            "semgrep.yml"
        } else {
            "auto"
        };

        let args = build_semgrep_args(
            config_arg,
            plan.baseline_commit.as_deref(),
            config.resource_plan.worker_limit,
        );
        let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();

        // Windows Command only adds .exe during PATH lookup. Use the same
        // discovery policy as eligibility, including .cmd fixtures.
        #[cfg(windows)]
        let executable_path = match which::which("semgrep") {
            Ok(path) => path,
            Err(error) => {
                return Ok(semgrep_execution_error_result(
                    config,
                    cwd,
                    "semgrep",
                    &args_ref,
                    error.into(),
                    start,
                    &started_at,
                ));
            }
        };
        #[cfg(windows)]
        let executable = match executable_path.to_str() {
            Some(executable) => executable,
            None => {
                return Ok(semgrep_execution_error_result(
                    config,
                    cwd,
                    "semgrep",
                    &args_ref,
                    anyhow::anyhow!("Semgrep executable path is not UTF-8"),
                    start,
                    &started_at,
                ));
            }
        };
        #[cfg(not(windows))]
        let executable = "semgrep";
        let output = match run_command_without_git_context(
            executable,
            &args_ref,
            cwd,
            super::command_cap_secs(super::CHECK_TIMEOUT_SECS),
        )
        .await
        {
            Ok(output) => output,
            Err(error) => {
                return Ok(semgrep_execution_error_result(
                    config,
                    cwd,
                    executable,
                    &args_ref,
                    error,
                    start,
                    &started_at,
                ));
            }
        };
        let finished_at = Local::now().to_rfc3339();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{}\n{}", stdout, stderr);

        let status = classify_semgrep_status(output.status.success(), &stdout, &combined);

        // A tool/config error (non-zero exit, no findings payload) is
        // classified Skipped above; give it a reason-carrying output instead
        // of the raw combined dump, so the gate's skip-reason plumbing
        // (policy/engine.rs reads `result.output` verbatim as the reason) shows
        // *why* it was skipped rather than a wall of stderr noise.
        let output_text = if status == CheckStatus::Skipped && !output.status.success() {
            format_tool_error_reason(output.status.code(), &stdout, &stderr)
        } else {
            combined.clone()
        };

        Ok(CheckResult {
            name: self.name().to_string(),
            status,
            duration: start.elapsed(),
            output: output_text,
            cached: false,
            provenance: Some(
                ProvenanceBuilder {
                    check: self.name(),
                    cmd: executable,
                    args: &args_ref,
                    cwd,
                    repo_root: &config.repo_root,
                    exit_code: output.status.code(),
                    combined_output: &combined,
                    started_at: &started_at,
                    finished_at: &finished_at,
                    cache_key: None,
                }
                .build(),
            ),
        })
    }
}

/// Capture execution errors while the owned scan tree still exists. The
/// dispatcher cannot reconstruct this cwd after the private snapshot is dropped;
/// in particular a killed baseline handler may have left it at the base SHA.
fn semgrep_execution_error_result(
    config: &Config,
    cwd: &Path,
    executable: &str,
    args: &[&str],
    error: anyhow::Error,
    start: std::time::Instant,
    started_at: &str,
) -> CheckResult {
    let (reason, exit_code) = match super::stopped_command(SemgrepCheck.name(), &error) {
        Some(stop) => {
            if let Some(partial) = stop.partial {
                let _ = super::CHECK_PARTIAL_LOG.try_with(|slot| slot.set(Some(partial)));
            }
            (stop.output, stop.exit_code)
        }
        None => (error.to_string(), None),
    };
    let finished_at = Local::now().to_rfc3339();
    let provenance = ProvenanceBuilder {
        check: SemgrepCheck.name(),
        cmd: executable,
        args,
        cwd,
        repo_root: &config.repo_root,
        exit_code,
        combined_output: &reason,
        started_at,
        finished_at: &finished_at,
        cache_key: None,
    }
    .build();
    CheckResult {
        name: SemgrepCheck.name().to_string(),
        status: CheckStatus::Error,
        duration: start.elapsed(),
        output: reason,
        cached: false,
        provenance: Some(provenance),
    }
}

/// Classify a semgrep scan result.
///
/// Semgrep OSS cannot parse some modern Rust constructs (`&raw const`,
/// `unsafe extern "C"`, raw identifiers, …). When it hits one it records a
/// `PartialParsing` entry in the JSON `errors[]` array at `level: "warn"` and
/// silently skips the unparseable spans, while still exiting 0 with
/// `results: []`. The previous classifier looked for the substring "warning"
/// in the combined output, which never matched semgrep's `"level":"warn"`
/// errors, so a degraded scan was reported as a clean PASS — hiding the fact
/// that part of the tree was never analysed.
///
/// Any non-empty `errors[]` (parse errors / partial parsing) downgrades a
/// successful scan to `Warnings`, making degraded coverage a visible review
/// signal instead of a silent pass.
///
/// A non-zero exit is ambiguous on its own: `--error` makes semgrep exit 1
/// when it found real results, but semgrep also exits non-zero (commonly 2)
/// on a config/tool error — an invalid ruleset, a crash — where it never
/// produced a findings payload at all. Counting the latter as a code `Failed`
/// makes a broken scanner look like a regression in the PR's own code
/// (TOOL-VS-CODE). So a non-zero exit is only `Failed` when stdout carries a
/// parsable payload with at least one actual result; otherwise it is a tool
/// error and classifies `Skipped`, mirroring the missing-tool pattern already
/// used for ruff/mypy (`checks/python.rs`).
fn classify_semgrep_status(command_succeeded: bool, stdout: &str, _combined: &str) -> CheckStatus {
    if !command_succeeded {
        return if output_has_findings_payload(stdout) {
            CheckStatus::Failed
        } else {
            CheckStatus::Skipped
        };
    }

    if output_reports_scan_errors(stdout) {
        return CheckStatus::Warnings;
    }

    CheckStatus::Passed
}

/// True when semgrep's output reports any scan/parse errors (including
/// `PartialParsing`) in its JSON `errors[]` array — i.e. part of the target
/// could not be analysed, so the reported finding set is incomplete.
///
/// Robust to trailing bytes after the JSON object: the check stores stdout and
/// stderr combined, so a stray progress/warning line may follow the JSON. A
/// streaming deserializer reads the first JSON value and ignores the rest,
/// rather than failing the whole parse the way `from_str` (which rejects
/// trailing input) would.
pub(crate) fn output_reports_scan_errors(output: &str) -> bool {
    let Some(start) = output.find('{') else {
        return false;
    };
    let mut de = serde_json::Deserializer::from_str(&output[start..]);
    let Ok(parsed) = serde_json::Value::deserialize(&mut de) else {
        return false;
    };
    parsed
        .get("errors")
        .and_then(|errors| errors.as_array())
        .is_some_and(|errors| !errors.is_empty())
}

/// Files Semgrep names inside its JSON `errors[]` payload. Semgrep versions use
/// several shapes (`path`, `location.path`, or span `file` fields), so collect
/// path-like leaves recursively and deduplicate them in stable order.
pub(crate) fn scan_error_paths(output: &str) -> Vec<String> {
    fn collect(value: &serde_json::Value, paths: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    if matches!(key.as_str(), "path" | "file")
                        && let Some(path) = value.as_str()
                        && !path.trim().is_empty()
                        && !paths.iter().any(|existing| existing == path)
                    {
                        paths.push(path.to_string());
                    }
                    collect(value, paths);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    collect(value, paths);
                }
            }
            _ => {}
        }
    }

    let Some(start) = output.find('{') else {
        return Vec::new();
    };
    let mut de = serde_json::Deserializer::from_str(&output[start..]);
    let Ok(parsed) = serde_json::Value::deserialize(&mut de) else {
        return Vec::new();
    };
    let Some(errors) = parsed.get("errors").and_then(|value| value.as_array()) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for error in errors {
        collect(error, &mut paths);
    }
    paths
}

/// True when `stdout` carries a parsable JSON payload with at least one entry
/// in `results` — i.e. semgrep actually produced findings, as opposed to a
/// non-zero exit with no results at all (config/tool error). Used to
/// distinguish a genuine `--error` exit (real findings in the code, stays
/// `Failed`) from a tool/config error exit (no payload, classifies `Skipped`
/// as a tool error rather than a code failure).
fn output_has_findings_payload(stdout: &str) -> bool {
    let Some(start) = stdout.find('{') else {
        return false;
    };
    let mut de = serde_json::Deserializer::from_str(&stdout[start..]);
    let Ok(parsed) = serde_json::Value::deserialize(&mut de) else {
        return false;
    };
    parsed
        .get("results")
        .and_then(|results| results.as_array())
        .is_some_and(|results| !results.is_empty())
}

/// First excerpt in `candidates` that carries any text.
fn first_nonempty<const N: usize>(candidates: [String; N]) -> String {
    candidates
        .into_iter()
        .find(|candidate| !candidate.is_empty())
        .unwrap_or_default()
}

/// Up to five non-empty lines of raw tool output, on one line.
fn text_excerpt(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(5)
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Messages from a semgrep `--json` payload's `errors[]`, if it carries any.
///
/// Field naming varies across semgrep versions, so the first of
/// `message` / `long_msg` / `short_msg` / `type` that is present wins.
fn json_errors_excerpt(stdout: &str) -> String {
    let Some(start) = stdout.find('{') else {
        return String::new();
    };
    let mut de = serde_json::Deserializer::from_str(&stdout[start..]);
    let Ok(parsed) = serde_json::Value::deserialize(&mut de) else {
        return String::new();
    };
    let Some(errors) = parsed.get("errors").and_then(|e| e.as_array()) else {
        return String::new();
    };

    errors
        .iter()
        .filter_map(|error| {
            ["message", "long_msg", "short_msg", "type"]
                .iter()
                .find_map(|field| error.get(field).and_then(|v| v.as_str()))
        })
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .take(5)
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Human-readable skip reason for a semgrep tool/config error: the exit code
/// plus a short excerpt of whatever diagnostic the run produced — stderr when
/// there is any, otherwise the stdout payload's `errors[]`, otherwise raw
/// stdout — so a reviewer (and the policy engine, which reads
/// `CheckResult.output` verbatim as the skip reason) sees why the check did not
/// run rather than a raw stdout/stderr dump or a generic sentence.
fn format_tool_error_reason(exit_code: Option<i32>, stdout: &str, stderr: &str) -> String {
    // Under `--json` semgrep reports config/rule failures in the stdout payload's
    // `errors[]` and can leave stderr completely empty, so reading stderr alone
    // discarded the only diagnostic there was and the policy engine received the
    // generic "no findings payload" sentence as its skip reason.
    let excerpt = first_nonempty([
        text_excerpt(stderr),
        json_errors_excerpt(stdout),
        text_excerpt(stdout),
    ]);

    let exit_label = exit_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "unknown".to_string());

    if excerpt.is_empty() {
        format!(
            "semgrep exited {exit_label} with no findings payload (tool/config error, not a code failure)"
        )
    } else {
        format!(
            "semgrep exited {exit_label} with no findings payload (tool/config error, not a code failure): {excerpt}"
        )
    }
}

/// Build the `semgrep scan` argument list. Excludes build/vendor artifacts —
/// `target`, `node_modules`, minified bundles (`*.min.js`) and the generated
/// `public_dist/` site — so the scan does not emit forever-red findings on
/// unreviewable code that no PR author can fix (vendored `dagre.min.js`
/// prototype-pollution, `public_dist` missing-integrity, …). Extracted as a
/// pure helper so the exclude set is hermetically testable without invoking the
/// semgrep binary.
fn build_semgrep_args(
    config_arg: &str,
    baseline_commit: Option<&str>,
    worker_limit: u32,
) -> Vec<String> {
    let mut args = vec![
        "scan".to_string(),
        "--config".to_string(),
        config_arg.to_string(),
        "--jobs".to_string(),
        worker_limit.max(1).to_string(),
        "--json".to_string(),
        "--error".to_string(),
        "--quiet".to_string(),
    ];

    if let Some(commit) = baseline_commit {
        args.push("--baseline-commit".to_string());
        args.push(commit.to_string());
    }

    args.extend([
        ".".to_string(),
        "--exclude".to_string(),
        "target".to_string(),
        "--exclude".to_string(),
        "node_modules".to_string(),
        "--exclude".to_string(),
        "*.min.js".to_string(),
        "--exclude".to_string(),
        "public_dist".to_string(),
    ]);

    args
}

/// A resolved plan for where a semgrep scan runs and how it is baselined.
struct SemgrepScanPlan {
    /// Directory to run semgrep in — the working tree in place, or an ephemeral
    /// detached snapshot of an exact target or Ambient baseline target.
    scan_dir: PathBuf,
    /// Merge-base for a diff-scoped `--baseline-commit` scan, or `None` for a
    /// full scan.
    baseline_commit: Option<String>,
    /// Kept alive so the ephemeral worktree is not cleaned up before the scan
    /// finishes; `None` for an in-place scan.
    _snapshot: Option<WorktreeSnapshot>,
}

/// Decide where semgrep should scan.
///
/// Ambient reviews with a baseline scan an owned detached snapshot: Semgrep
/// may reset that cwd while comparing the baseline. Ambient full scans retain
/// the working tree (including dirty/untracked inputs). Exact-target reviews always
/// scan an ephemeral detached worktree, including when the requested commit is
/// the checked-out `HEAD`; otherwise uncommitted and untracked operator files
/// would leak into a scan advertised as that commit. When the dispatcher already
/// owns the shared snapshot, Semgrep reuses it instead of creating a twin.
///
/// Returns `Err(reason)` when the required snapshot cannot be materialised, so the
/// caller can fail loud (SKIPPED) rather than scan the wrong tree.
fn plan_semgrep_scan(config: &Config) -> std::result::Result<SemgrepScanPlan, String> {
    let repo_root = config.repo_root.clone();
    let substrate = review_substrate(config).map_err(|error| {
        format!("semgrep: the exact review target is unavailable for scan planning: {error:#}")
    })?;
    let ReviewSubstrate::ExactTarget(target) = substrate else {
        let Some((target, baseline)) = semgrep_baseline_commit(config, &repo_root)? else {
            return Ok(SemgrepScanPlan {
                baseline_commit: None,
                scan_dir: repo_root,
                _snapshot: None,
            });
        };
        let snapshot =
            create_worktree_snapshot(&repo_root, &target.commit_id).map_err(|error| {
                format!(
                    "semgrep: could not isolate the Ambient baseline scan at {} ({error}); \
                 skipping instead of allowing baseline checkout in the operator tree",
                    short_oid(&target.commit_id),
                )
            })?;
        WorktreeSnapshot::ensure_checkout_complete(&snapshot.worktree_path)
            .map_err(|error| format!("semgrep: {error:#}; skipping incomplete source"))?;
        return Ok(SemgrepScanPlan {
            baseline_commit: Some(baseline),
            scan_dir: snapshot.worktree_path.clone(),
            _snapshot: Some(snapshot),
        });
    };

    let repo = Repository::open(&repo_root).map_err(|error| {
        format!(
            "semgrep: the exact review target is unavailable, its repository cannot be opened: {error:#}"
        )
    })?;
    if let Some(scan_dir) = &config.scan_dir_override {
        WorktreeSnapshot::ensure_checkout_complete(scan_dir)
            .map_err(|error| format!("semgrep: {error:#}; skipping incomplete source"))?;
        return Ok(SemgrepScanPlan {
            scan_dir: scan_dir.clone(),
            baseline_commit: snapshot_baseline_commit(&repo, config, &target)?,
            _snapshot: None,
        });
    }

    let snapshot = create_worktree_snapshot(&repo_root, &target.commit_id).map_err(|e| {
        format!(
            "semgrep: could not create an ephemeral worktree for target {} ({e}); \
             skipping instead of scanning the local checkout",
            short_oid(&target.commit_id),
        )
    })?;
    WorktreeSnapshot::ensure_checkout_complete(&snapshot.worktree_path)
        .map_err(|error| format!("semgrep: {error:#}; skipping incomplete source"))?;
    let baseline = snapshot_baseline_commit(&repo, config, &target)?;

    Ok(SemgrepScanPlan {
        scan_dir: snapshot.worktree_path.clone(),
        baseline_commit: baseline,
        _snapshot: Some(snapshot),
    })
}

/// Capture the exact target together with its allowed Ambient baseline. The
/// target must not be re-resolved after checking cleanliness: a ref can move
/// before snapshot creation. The merge-base enables an isolated diff-scoped
/// `--baseline-commit` scan; `Ok(None)` forces
/// a full scan (dirty worktree, `--security-full`, or no distinct base).
/// `Err(reason)` is a refusal to guess the range — see `merge_base_for_baseline`.
fn semgrep_baseline_commit(
    config: &Config,
    cwd: &Path,
) -> std::result::Result<Option<(ResolvedRef, String)>, String> {
    let Ok(repo) = Repository::open(cwd) else {
        return Ok(None);
    };
    let Ok(target) = repo.resolve_target(config) else {
        return Ok(None);
    };
    let Ok(head) = repo.head_commit_id() else {
        return Ok(None);
    };
    let target_is_checkout = head == target.commit_id;
    let dirty = worktree_has_uncommitted_changes(cwd);

    if !baseline_scan_allowed(
        config.security_full,
        dirty,
        target_is_checkout,
        config.current_only,
    ) {
        return Ok(None);
    }

    Ok(merge_base_for_baseline(&repo, config, &target)?.map(|base| (target, base)))
}

/// Baseline commit for an ephemeral worktree snapshot of a remote target. The
/// snapshot has HEAD == target and a clean tree, so a diff-scoped baseline is
/// sound unless the run opts out (`--security-full`). An `Ok(None)` result runs
/// a full scan of the target's state.
fn snapshot_baseline_commit(
    repo: &Repository,
    config: &Config,
    target: &ResolvedRef,
) -> std::result::Result<Option<String>, String> {
    // In the snapshot the target IS the checkout and the tree is clean.
    if !baseline_scan_allowed(config.security_full, false, true, config.current_only) {
        return Ok(None);
    }
    merge_base_for_baseline(repo, config, target)
}

/// Shared base resolution: the single base commit the review range was captured
/// from, or `None` when a diff-scoped scan would be unsound.
///
/// The run pins its review range ONCE, at diff-capture time
/// (`Config::pinned_diff_bases`, already merge-base resolved). Use that SHA
/// verbatim. Re-deriving the merge-base here would re-read a symbolic base ref,
/// and a base branch that advanced past the target after capture (this branch
/// merged into `main` mid-run) collapses the re-derived merge-base onto the
/// target: the scanner would see an empty delta while the pack diff is
/// non-empty, so the report and the scanner would describe different ranges.
///
/// `semgrep --baseline-commit` diffs against exactly ONE commit. With more than
/// one captured base (the default probe resolves develop/main/master, and
/// `generate_diffs` builds a diff for each) baselining only the first base would
/// silently suppress a finding that is pre-existing versus that base but NEW
/// versus another — even though the artifact pack contains the other base's diff
/// (R3-15). Rather than baseline the wrong single base, fall back to a full scan
/// whenever the run captured anything other than exactly one base. Reconciling a
/// true multi-baseline scan is deliberately out of scope here.
///
/// Fail closed: a run that pinned its target but carries no captured base has
/// lost its range, and refusing is the same class of refusal the planner already
/// raises for an unavailable pinned target — never a silent symbolic fallback.
fn merge_base_for_baseline(
    repo: &Repository,
    config: &Config,
    target: &ResolvedRef,
) -> std::result::Result<Option<String>, String> {
    if let Some(captured) = &config.pinned_diff_bases {
        let [base] = captured.as_slice() else {
            return Ok(None);
        };
        if base.commit_id == target.commit_id {
            return Ok(None);
        }
        return Ok(Some(base.commit_id.clone()));
    }

    if config.pinned_target.is_some() {
        return Err(
            "semgrep: the review target is pinned but no base was captured with it; \
             refusing to re-resolve the base range from a symbolic ref"
                .to_string(),
        );
    }

    // Unpinned entry points (direct CLI probes, non-review callers) still
    // resolve their own range; they have no captured range to honour.
    let Ok(bases) = repo.resolve_bases(config) else {
        return Ok(None);
    };
    let [base] = bases.as_slice() else {
        return Ok(None);
    };
    if base.commit_id == target.commit_id {
        return Ok(None);
    }
    Ok(repo.merge_base(&base.commit_id, &target.commit_id).ok())
}

/// Whether semgrep may run a diff-scoped `--baseline-commit` scan.
///
/// Baseline mode diffs the *working tree* against the baseline commit, so it is
/// only sound when the analysed target is the commit currently checked out
/// (`target_is_checkout`). In remote-target modes (`--pr`, `--remote`, the fast
/// remote-only preset) the target is a fetched ref that is NOT checked out, so
/// the working tree would diff empty and mask real findings — those runs must
/// fall back to a full scan. A dirty worktree or an explicit `--security-full`
/// also forces a full scan. `--current-only` deliberately drops the bases to
/// scan the whole current state, so it must never be diff-scoped against a
/// resolved default base.
fn baseline_scan_allowed(
    security_full: bool,
    worktree_dirty: bool,
    target_is_checkout: bool,
    current_only: bool,
) -> bool {
    !security_full && !worktree_dirty && target_is_checkout && !current_only
}

/// First 8 hex chars of a commit id for human-readable logs (oids are ASCII).
fn short_oid(id: &str) -> &str {
    &id[..id.len().min(8)]
}

fn worktree_has_uncommitted_changes(cwd: &Path) -> bool {
    let Ok(repo) = git2::Repository::discover(cwd) else {
        return true;
    };

    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .renames_head_to_index(true);

    repo.statuses(Some(&mut opts))
        .map(|statuses| !statuses.is_empty())
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_config;
    use crate::git::git_cmd;

    #[test]
    fn build_semgrep_args_excludes_vendored_and_generated_and_emits_json() {
        let args = build_semgrep_args("auto", None, 2);
        let has_exclude = |val: &str| args.windows(2).any(|w| w[0] == "--exclude" && w[1] == val);
        assert!(
            args.iter().any(|arg| arg == "--json"),
            "structured parser expects JSON"
        );
        assert!(
            args.windows(2).any(|w| w[0] == "--jobs" && w[1] == "2"),
            "semgrep worker pool must be capped"
        );
        assert!(has_exclude("*.min.js"), "must exclude minified bundles");
        assert!(has_exclude("public_dist"), "must exclude generated site");
        assert!(has_exclude("node_modules"));
        assert!(has_exclude("target"));
        assert!(
            args.iter().any(|arg| arg == "auto"),
            "config arg threaded through"
        );
    }

    #[test]
    fn build_semgrep_args_adds_baseline_commit_when_available() {
        let args = build_semgrep_args("auto", Some("abc123"), 1);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--baseline-commit" && w[1] == "abc123"),
            "baseline commit must be threaded to semgrep"
        );
    }

    #[test]
    fn build_semgrep_args_omits_baseline_without_merge_base() {
        let args = build_semgrep_args("auto", None, 1);
        assert!(
            !args.iter().any(|arg| arg == "--baseline-commit"),
            "full-tree fallback must not pass a bogus baseline"
        );
    }

    #[test]
    fn test_semgrep_check_name() {
        let check = SemgrepCheck;
        assert_eq!(check.name(), "Semgrep scan");
    }

    #[test]
    fn partial_parsing_errors_degrade_to_warnings() {
        // Real semgrep OSS output: clean results but PartialParsing errors on
        // modern Rust constructs. Must NOT be reported as a clean PASS.
        let stdout = r#"{"version":"1.135.0","results":[],"errors":[{"code":3,"level":"warn","type":["PartialParsing",[]],"message":"Syntax error: `unsafe extern \"C\"` was unexpected"}]}"#;
        let combined = format!("{stdout}\n");
        assert_eq!(
            classify_semgrep_status(true, stdout, &combined),
            CheckStatus::Warnings
        );
    }

    #[test]
    fn clean_scan_with_no_errors_passes() {
        let stdout = r#"{"version":"1.135.0","results":[],"errors":[]}"#;
        let combined = format!("{stdout}\n");
        assert_eq!(
            classify_semgrep_status(true, stdout, &combined),
            CheckStatus::Passed
        );
    }

    #[test]
    fn clean_scan_with_warning_word_in_stderr_passes() {
        let stdout = r#"{"version":"1.135.0","results":[],"errors":[]}"#;
        let combined = format!("{stdout}\nscanned /tmp/warning-fixture/src/lib.rs\n");
        assert_eq!(
            classify_semgrep_status(true, stdout, &combined),
            CheckStatus::Passed
        );
    }

    #[test]
    fn non_zero_exit_with_findings_payload_is_failed() {
        // `--error` makes semgrep exit 1 when it found real results: that is a
        // genuine code failure, not a tool error.
        let stdout = r#"{"version":"1.135.0","results":[{"check_id":"rust.lang.security.blah","path":"src/x.rs","start":{"line":1}}],"errors":[]}"#;
        let combined = format!("{stdout}\n");
        assert_eq!(
            classify_semgrep_status(false, stdout, &combined),
            CheckStatus::Failed
        );
    }

    #[test]
    fn non_zero_exit_with_no_payload_is_skipped_as_tool_error() {
        // exit 2 with no results at all (invalid ruleset / crash): a tool or
        // config error, not a code regression — must not be Failed
        // (TOOL-VS-CODE, verify-ledger claim #8).
        let stdout = "";
        let combined = "Invalid configuration file\nsemgrep: error while validating rules\n";
        assert_eq!(
            classify_semgrep_status(false, stdout, combined),
            CheckStatus::Skipped
        );
    }

    #[test]
    fn non_zero_exit_with_empty_results_array_is_skipped_as_tool_error() {
        // A JSON payload that parses but carries zero results is still "no
        // findings" — a non-zero exit alongside it is a tool error, not a
        // code failure hiding behind an empty result set.
        let stdout = r#"{"version":"1.135.0","results":[],"errors":[]}"#;
        let combined = format!("{stdout}\n");
        assert_eq!(
            classify_semgrep_status(false, stdout, &combined),
            CheckStatus::Skipped
        );
    }

    #[test]
    fn output_reports_scan_errors_detects_partial_parsing() {
        let with_errors = r#"{"results":[],"errors":[{"type":["PartialParsing",[]]}]}"#;
        let without_errors = r#"{"results":[],"errors":[]}"#;
        assert!(output_reports_scan_errors(with_errors));
        assert!(!output_reports_scan_errors(without_errors));
        assert!(!output_reports_scan_errors("not json"));
    }

    #[test]
    fn output_reports_scan_errors_tolerates_trailing_stderr() {
        // The check stores stdout+stderr combined, so a stderr progress line may
        // follow the JSON object. A strict `from_str` would reject the trailing
        // bytes and miss the errors; the streaming reader must still see them.
        let combined = "{\"results\":[],\"errors\":[{\"type\":[\"PartialParsing\",[]]}]}\nsome semgrep stderr noise\n";
        assert!(output_reports_scan_errors(combined));
    }

    #[test]
    fn scan_error_paths_handles_semgrep_error_shapes_and_deduplicates() {
        let output = r#"{
          "errors": [
            {"path":"src/lib.rs"},
            {"location":{"path":"src/parser.rs"}},
            {"spans":[{"file":"src/lib.rs"},{"file":"src/ffi.rs"}]}
          ]
        } trailing stderr"#;
        assert_eq!(
            scan_error_paths(output),
            vec!["src/lib.rs", "src/parser.rs", "src/ffi.rs"]
        );
    }

    #[test]
    fn output_has_findings_payload_detects_nonempty_results() {
        let with_results = r#"{"results":[{"check_id":"x"}],"errors":[]}"#;
        let empty_results = r#"{"results":[],"errors":[]}"#;
        assert!(output_has_findings_payload(with_results));
        assert!(!output_has_findings_payload(empty_results));
        assert!(!output_has_findings_payload("not json"));
        assert!(!output_has_findings_payload(""));
    }

    #[test]
    fn format_tool_error_reason_includes_exit_code_and_stderr_excerpt() {
        let reason = format_tool_error_reason(
            Some(2),
            "",
            "Invalid configuration file\nsemgrep: error while validating rules\n",
        );
        assert!(reason.contains('2'), "reason must surface the exit code");
        assert!(
            reason.contains("Invalid configuration file"),
            "reason must surface a stderr excerpt"
        );
        assert!(
            reason.contains("tool/config error"),
            "reason must name it as a tool error, not a code failure"
        );
    }

    #[test]
    fn format_tool_error_reason_handles_missing_exit_code_and_empty_stderr() {
        let reason = format_tool_error_reason(None, "", "");
        assert!(reason.contains("unknown"));
        assert!(reason.contains("tool/config error"));
    }

    #[test]
    fn format_tool_error_reason_reads_json_errors_from_stdout() {
        // With `--json`, semgrep puts its diagnostics in the stdout payload's
        // `errors[]` and can leave stderr empty. Reading stderr alone threw the
        // only explanation away and handed the policy engine the generic "no
        // findings payload" line as the skip reason.
        let stdout = r#"{"results":[],"errors":[
            {"type":"InvalidRuleSchemaError","message":"invalid rule: missing key `pattern`"},
            {"type":"SemgrepError","long_msg":"config auto is unreachable"}
        ]}"#;
        let reason = format_tool_error_reason(Some(2), stdout, "");

        assert!(
            reason.contains("invalid rule: missing key `pattern`"),
            "the JSON error must reach the skip reason: {reason}"
        );
        assert!(
            reason.contains("config auto is unreachable"),
            "a second error must not be dropped: {reason}"
        );
        assert!(reason.contains("tool/config error"), "{reason}");
    }

    #[test]
    fn format_tool_error_reason_falls_back_to_non_json_stdout() {
        // A crashing semgrep can print a traceback on stdout with nothing on
        // stderr; that text is still the only diagnostic there is.
        let reason = format_tool_error_reason(Some(2), "Traceback (most recent call last)\n", "");
        assert!(
            reason.contains("Traceback"),
            "non-JSON stdout is still a diagnostic: {reason}"
        );
    }

    #[test]
    fn format_tool_error_reason_prefers_stderr_when_both_carry_text() {
        let reason = format_tool_error_reason(Some(2), "{\"results\":[],\"errors\":[]}", "boom\n");
        assert!(reason.contains("boom"), "{reason}");
    }

    #[test]
    fn explicit_security_opt_out_disables_semgrep_before_tool_discovery() {
        let mut config = test_config();
        config.skip_security = true;
        for heavy_opt_in in [false, true] {
            config.run_security = heavy_opt_in;
            assert!(matches!(
                SemgrepCheck.check_eligibility(&config),
                CheckEligibility::Skip(reason) if reason == "security disabled"
            ));
        }
    }

    #[test]
    fn explicit_security_opt_out_is_a_declared_skip_for_block_policy() {
        use crate::policy::engine::{
            AnalysisStatus, CheckExecutionState, MergeRecommendation, PolicyConclusion,
            PolicyEngine, ToolOutcome,
        };

        let mut config = test_config();
        config.skip_security = true;
        config.policy.checks.insert(
            "semgrep_scan".to_string(),
            crate::policy::PolicySeverity::Block,
        );
        let CheckEligibility::Skip(reason) = SemgrepCheck.check_eligibility(&config) else {
            panic!("the explicit opt-out must skip the scanner");
        };
        let skipped = super::super::SkippedCheck {
            id: "semgrep_scan".to_string(),
            name: SemgrepCheck.name().to_string(),
            reason,
        };
        let engine = PolicyEngine::new(&config);
        let evaluation = engine.evaluate_skip(&skipped);
        assert_eq!(evaluation.execution_state, CheckExecutionState::Skipped);
        assert_eq!(evaluation.outcome, ToolOutcome::Skipped);
        assert_eq!(evaluation.conclusion, PolicyConclusion::Advisory);
        assert_eq!(evaluation.confidence_impact, AnalysisStatus::Incomplete);
        assert_eq!(evaluation.merge_impact, MergeRecommendation::ReviewRequired);

        let unavailable = engine.evaluate_skip(&super::super::SkippedCheck {
            reason: "semgrep not available".to_string(),
            ..skipped
        });
        assert_eq!(unavailable.conclusion, PolicyConclusion::Blocked);
        assert_eq!(unavailable.merge_impact, MergeRecommendation::Block);
    }

    #[test]
    fn semgrep_default_eligibility_does_not_require_heavy_security_opt_in() {
        let mut config = test_config();
        config.run_security = false;
        assert!(!config.skip_security);
        assert_eq!(
            matches!(
                SemgrepCheck.check_eligibility(&config),
                CheckEligibility::Run
            ),
            which::which("semgrep").is_ok()
        );
    }

    #[test]
    fn baseline_allowed_when_target_is_checkout_and_clean() {
        // Local run whose analysed target IS the checked-out commit: diffing the
        // working tree against the baseline is sound.
        assert!(baseline_scan_allowed(false, false, true, false));
    }

    #[test]
    fn baseline_disallowed_when_target_not_checked_out() {
        // `--pr` / `--remote` / fast remote-only: the fetched target is not the
        // working tree, so a baseline diff would hide real findings → full scan.
        assert!(!baseline_scan_allowed(false, false, false, false));
    }

    #[test]
    fn baseline_disallowed_when_security_full_or_dirty() {
        // `--security-full` forces a full scan even on the checked-out target.
        assert!(!baseline_scan_allowed(true, false, true, false));
        // A dirty worktree cannot be trusted as a clean diff base.
        assert!(!baseline_scan_allowed(false, true, true, false));
    }

    #[test]
    fn baseline_disallowed_when_current_only() {
        // `--current-only` drops the bases to scan the whole current state, so
        // semgrep must never diff-scope against a resolved default base — even on
        // a clean, checked-out target.
        assert!(!baseline_scan_allowed(false, false, true, true));
    }

    // ── R2-10: ephemeral worktree snapshot for remote targets ──────────

    fn run_git(repo: &Path, args: &[&str]) {
        let status = git_cmd()
            .args(args)
            .current_dir(repo)
            .status()
            .expect("git command");
        assert!(status.success(), "git {args:?} failed with {status}");
    }

    fn write_commit(repo: &Path, name: &str, body: &str) -> String {
        std::fs::write(repo.join(name), body).expect("write fixture");
        run_git(repo, &["add", name]);
        run_git(
            repo,
            &[
                "-c",
                "user.name=prview test",
                "-c",
                "user.email=prview@example.test",
                "commit",
                "-m",
                name,
            ],
        );
        let output = git_cmd()
            .args(["rev-parse", "HEAD"])
            .current_dir(repo)
            .output()
            .expect("rev-parse");
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn worktree_count(repo: &Path) -> usize {
        let output = git_cmd()
            .args(["worktree", "list"])
            .current_dir(repo)
            .output()
            .expect("worktree list");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count()
    }

    #[test]
    fn pinned_semgrep_target_unavailable_never_scans_operator_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        write_commit(tmp.path(), "a.txt", "operator checkout\n");
        let mut config = test_config();
        config.repo_root = tmp.path().to_path_buf();
        config.pinned_target = Some(ResolvedRef {
            name: "missing reviewed target".to_owned(),
            commit_id: "f".repeat(40),
            is_remote: true,
        });
        let Err(reason) = plan_semgrep_scan(&config) else {
            panic!("an unavailable pin cannot be planned");
        };
        assert_eq!(worktree_count(tmp.path()), 1);

        // The refusal must reach the gate as missing evidence, never as one of
        // the declared mode skips that merely make the run advisory.
        use crate::policy::engine::{
            CheckExecutionState, MergeRecommendation, PolicyConclusion, PolicyEngine, ToolOutcome,
        };
        config.policy.checks.insert(
            "semgrep_scan".to_string(),
            crate::policy::PolicySeverity::Block,
        );
        let evaluation = PolicyEngine::new(&config).evaluate_run(&CheckResult {
            name: SemgrepCheck.name().to_string(),
            status: CheckStatus::Skipped,
            duration: std::time::Duration::ZERO,
            output: reason.clone(),
            cached: false,
            provenance: None,
        });
        assert_eq!(
            evaluation.execution_state,
            CheckExecutionState::Unavailable,
            "{reason}"
        );
        assert_eq!(evaluation.outcome, ToolOutcome::Unavailable, "{reason}");
        assert_eq!(evaluation.conclusion, PolicyConclusion::Blocked, "{reason}");
        assert_eq!(
            evaluation.merge_impact,
            MergeRecommendation::Block,
            "{reason}"
        );
    }

    #[test]
    fn pinned_semgrep_target_requires_its_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = test_config();
        config.repo_root = tmp.path().to_path_buf();
        config.pinned_target = Some(ResolvedRef {
            name: "missing reviewed repository".to_owned(),
            commit_id: "f".repeat(40),
            is_remote: true,
        });
        assert!(plan_semgrep_scan(&config).is_err());
        config.pinned_target = None;
        let unpinned = plan_semgrep_scan(&config).unwrap();
        assert_eq!(unpinned.scan_dir, config.repo_root);
    }

    #[test]
    fn worktree_snapshot_materialises_target_and_cleans_up_on_drop() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let earlier = write_commit(tmp.path(), "a.txt", "one\n");
        let _head = write_commit(tmp.path(), "b.txt", "two\n");

        let worktree_path;
        {
            let snapshot =
                create_worktree_snapshot(tmp.path(), &earlier).expect("snapshot creation");
            worktree_path = snapshot.worktree_path.clone();

            // The snapshot is checked out at the earlier commit: a.txt present,
            // b.txt (added later) absent.
            assert!(snapshot.worktree_path.join("a.txt").exists());
            assert!(!snapshot.worktree_path.join("b.txt").exists());
            // The main repo now has a second, registered worktree.
            assert_eq!(worktree_count(tmp.path()), 2);
        }

        // Dropped: the worktree directory is removed and deregistered.
        assert!(
            !worktree_path.exists(),
            "worktree dir must be removed on drop"
        );
        assert_eq!(
            worktree_count(tmp.path()),
            1,
            "worktree must be deregistered on drop"
        );
    }

    fn issue69_ambient_fixture() -> (tempfile::TempDir, Config, String, String) {
        let tmp = tempfile::tempdir().unwrap();
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        write_commit(tmp.path(), "operator.md", "operator note\n");
        let base = write_commit(tmp.path(), "source.js", "const source = 'BASE';\n");
        run_git(tmp.path(), &["checkout", "-q", "-b", "feature"]);
        let target = write_commit(tmp.path(), "source.js", "const source = 'CANDIDATE';\n");
        let mut config = test_config();
        config.repo_root = tmp.path().to_path_buf();
        config.target = None;
        config.bases = vec!["main".into()];
        config.pinned_target = Some(ResolvedRef {
            name: "feature".into(),
            commit_id: target.clone(),
            is_remote: false,
        });
        config.pinned_diff_bases = Some(vec![ResolvedRef {
            name: "main".into(),
            commit_id: base.clone(),
            is_remote: false,
        }]);
        assert!(matches!(
            review_substrate(&config).unwrap(),
            ReviewSubstrate::Ambient
        ));
        (tmp, config, base, target)
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Issue69CallerIdentity {
        head: Vec<u8>,
        branch: Vec<u8>,
        index: Vec<u8>,
        source: Vec<u8>,
        operator: Vec<u8>,
        untracked: Option<Vec<u8>>,
    }

    fn issue69_caller_identity(root: &Path) -> Issue69CallerIdentity {
        Issue69CallerIdentity {
            head: std::fs::read(root.join(".git/HEAD")).unwrap(),
            branch: std::fs::read(root.join(".git/refs/heads/feature")).unwrap(),
            index: std::fs::read(root.join(".git/index")).unwrap(),
            source: std::fs::read(root.join("source.js")).unwrap(),
            operator: std::fs::read(root.join("operator.md")).unwrap(),
            untracked: std::fs::read(root.join("operator-new.txt")).ok(),
        }
    }

    #[test]
    fn issue69_ambient_baseline_owns_a_detached_snapshot() {
        let (tmp, config, base, target) = issue69_ambient_fixture();
        let before = issue69_caller_identity(tmp.path());
        let plan = plan_semgrep_scan(&config).unwrap();
        assert_eq!(plan.baseline_commit.as_deref(), Some(base.as_str()));
        assert_ne!(
            plan.scan_dir, config.repo_root,
            "diff-aware Ambient Semgrep must not reset the caller checkout"
        );
        assert!(plan._snapshot.is_some());
        let scanned = git2::Repository::open(&plan.scan_dir).unwrap();
        assert!(scanned.head_detached().unwrap());
        assert_eq!(
            scanned
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id()
                .to_string(),
            target
        );
        assert_eq!(issue69_caller_identity(tmp.path()), before);
    }

    #[test]
    fn issue69_ambient_baseline_refuses_unsafe_in_place_fallback() {
        let (tmp, config, _, _) = issue69_ambient_fixture();
        // Registration cannot succeed, but the caller remains a valid clean
        // repository. Only this owned fixture's Git administration is changed.
        std::fs::write(tmp.path().join(".git/worktrees"), "not a directory").unwrap();
        let before = issue69_caller_identity(tmp.path());
        let reason = match plan_semgrep_scan(&config) {
            Ok(_) => panic!("failed isolation must never fall back to the caller"),
            Err(reason) => reason,
        };
        assert!(reason.contains("could not isolate the Ambient baseline scan"));
        assert_eq!(issue69_caller_identity(tmp.path()), before);
    }

    #[test]
    fn issue69_ambient_baseline_preserves_writes_after_planning() {
        let (tmp, config, base, _) = issue69_ambient_fixture();
        let plan = plan_semgrep_scan(&config).unwrap();
        // The caller was clean at planning. A later operator write must not be
        // discarded if the external scanner checks out its baseline afterward.
        std::fs::write(tmp.path().join("operator.md"), "concurrent staged edit\n").unwrap();
        std::fs::write(
            tmp.path().join("operator-new.txt"),
            "concurrent untracked edit\n",
        )
        .unwrap();
        run_git(tmp.path(), &["add", "operator.md"]);
        let after_writer = issue69_caller_identity(tmp.path());
        run_git(&plan.scan_dir, &["reset", "--hard", &base]);
        assert_eq!(
            issue69_caller_identity(tmp.path()),
            after_writer,
            "baseline reset changed caller HEAD/ref/index or discarded concurrent files"
        );
    }

    #[test]
    fn issue69_dirty_full_and_current_only_keep_ambient_bytes() {
        let (tmp, mut config, _, _) = issue69_ambient_fixture();
        for current_only in [false, true] {
            config.current_only = current_only;
            config.security_full = !current_only;
            let plan = plan_semgrep_scan(&config).unwrap();
            assert_eq!(plan.scan_dir, config.repo_root);
            assert!(plan.baseline_commit.is_none());
        }
        config.current_only = false;
        config.security_full = false;
        std::fs::write(tmp.path().join("source.js"), "dirty ambient violation\n").unwrap();
        std::fs::write(
            tmp.path().join("operator-new.txt"),
            "untracked ambient input\n",
        )
        .unwrap();
        let before = issue69_caller_identity(tmp.path());
        let plan = plan_semgrep_scan(&config).unwrap();
        assert_eq!(plan.scan_dir, config.repo_root);
        assert!(plan.baseline_commit.is_none());
        assert_eq!(issue69_caller_identity(tmp.path()), before);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopped_semgrep_keeps_its_substrate_status_and_partial_log_separate() {
        use crate::checks::{
            CommandTimedOut, execute_live_check, output_not_drained, timed_out_limit_secs,
        };
        use crate::proc::{CapturedAtCancel, CapturedBeforeStop, OutputNotDrained};
        use std::{os::unix::process::ExitStatusExt, time::Duration};

        struct ScanError(&'static str, PathBuf);
        #[async_trait::async_trait]
        impl Check for ScanError {
            fn name(&self) -> &str {
                SemgrepCheck.name()
            }
            fn check_eligibility(&self, _: &Config) -> CheckEligibility {
                CheckEligibility::Run
            }
            async fn run(&self, config: &Config) -> Result<CheckResult> {
                let captured = CapturedBeforeStop {
                    stdout: b"private scan fragment".to_vec(),
                    stderr: b"private diagnostic".to_vec(),
                };
                let command = "semgrep scan".to_owned();
                let error = match self.0 {
                    "timeout" => anyhow::Error::new(CommandTimedOut {
                        program: "semgrep".into(),
                        command,
                        timeout_secs: 23,
                        captured,
                    }),
                    "drain" => anyhow::Error::new(OutputNotDrained {
                        label: command,
                        status: std::process::ExitStatus::from_raw(7 << 8),
                        waited: Duration::from_secs(1),
                        captured,
                    }),
                    _ => anyhow::Error::new(CapturedAtCancel {
                        label: command,
                        captured,
                    })
                    .context(crate::governor::Cancelled),
                };
                Ok(semgrep_execution_error_result(
                    config,
                    &self.1,
                    "semgrep",
                    &["scan"],
                    error,
                    std::time::Instant::now(),
                    &Local::now().to_rfc3339(),
                ))
            }
        }

        let (repo, config, _, target) = issue69_ambient_fixture();
        let plan = plan_semgrep_scan(&config).expect("owned scan");
        assert_ne!(plan.scan_dir, repo.path());
        let root = tempfile::tempdir().unwrap();
        let cache = crate::cache::Cache::with_dir(root.path().to_path_buf(), true);
        for mode in ["timeout", "drain", "cancel"] {
            let ledger = crate::ledger::TaskLedger::new();
            let result = execute_live_check(
                Box::new(ScanError(mode, plan.scan_dir.clone())),
                &config,
                &cache,
                Some(&ledger),
            )
            .await;
            assert_eq!(result.status, CheckStatus::Error);
            assert_eq!(
                timed_out_limit_secs(&result),
                (mode == "timeout").then_some(23)
            );
            assert_eq!(output_not_drained(&result), mode == "drain");
            let prov = result.provenance.as_ref().unwrap();
            assert_eq!(Path::new(&prov.cwd), plan.scan_dir);
            assert_eq!(prov.target_sha.as_deref(), Some(target.as_str()));
            assert_eq!(prov.exit_code, (mode == "drain").then_some(7));
            let partial = ledger
                .partial_output(SemgrepCheck.name())
                .expect("partial log");
            for marker in ["private scan fragment", "private diagnostic"] {
                assert!(partial.contains(marker), "{mode}: {partial}");
                assert!(!serde_json::to_string(&result).unwrap().contains(marker));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn issue69_ambient_baseline_timeout_preserves_caller() {
        let (tmp, config, base, _) = issue69_ambient_fixture();
        let plan = plan_semgrep_scan(&config).unwrap();
        let before = issue69_caller_identity(tmp.path());
        let result = crate::checks::run_command_with_timeout(
            "sh",
            &[
                "-c",
                "git reset --hard \"$1\"; exec sleep 30",
                "issue69",
                &base,
            ],
            &plan.scan_dir,
            1,
        )
        .await;
        let error = result.expect_err("real owned command must time out");
        let result = semgrep_execution_error_result(
            &config,
            &plan.scan_dir,
            "sh",
            &["baseline fixture"],
            error,
            std::time::Instant::now(),
            &Local::now().to_rfc3339(),
        );
        assert_eq!(result.status, CheckStatus::Error);
        assert_eq!(crate::checks::timed_out_limit_secs(&result), Some(1));
        let provenance = result.provenance.unwrap();
        assert_eq!(Path::new(&provenance.cwd), plan.scan_dir);
        assert_eq!(
            provenance.target_sha.as_deref(),
            Some(base.as_str()),
            "record the observed baseline SHA, not the configured candidate"
        );
        assert_eq!(provenance.exit_code, None);
        assert_eq!(
            issue69_caller_identity(tmp.path()),
            before,
            "timeout/SIGKILL left the caller at Semgrep's baseline"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn issue69_ambient_cancellation_keeps_reader_and_writer_isolated() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let (tmp, config, base, _) = issue69_ambient_fixture();
        let signal = tempfile::tempdir().unwrap();
        let ready = signal.path().join("baseline-entered");
        let plan = plan_semgrep_scan(&config).unwrap();
        let before = issue69_caller_identity(tmp.path());
        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        let source = tmp.path().join("source.js");
        let reader = std::thread::spawn(move || {
            let mut seen = std::collections::BTreeSet::new();
            while !reader_stop.load(Ordering::SeqCst) {
                seen.insert(std::fs::read(&source).unwrap());
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            seen
        });
        let scan_dir = plan.scan_dir.clone();
        let ready_arg = ready.to_str().unwrap().to_owned();
        let task = tokio::spawn(async move {
            crate::checks::run_command_with_timeout(
                "sh",
                &[
                    "-c",
                    "git reset --hard \"$1\"; printf ready > \"$2\"; exec sleep 30",
                    "issue69",
                    &base,
                    &ready_arg,
                ],
                &scan_dir,
                30,
            )
            .await
        });
        let entered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !ready.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        let while_running = issue69_caller_identity(tmp.path());
        std::fs::write(tmp.path().join("operator.md"), "concurrent staged edit\n").unwrap();
        std::fs::write(
            tmp.path().join("operator-new.txt"),
            "concurrent untracked edit\n",
        )
        .unwrap();
        run_git(tmp.path(), &["add", "operator.md"]);
        let after_writer = issue69_caller_identity(tmp.path());
        task.abort();
        let cancelled = task.await.unwrap_err().is_cancelled();
        stop.store(true, Ordering::SeqCst);
        let observed = reader.join().unwrap();
        assert!(entered, "synthetic baseline command never entered");
        assert!(cancelled);
        assert_eq!(
            while_running, before,
            "caller changed while baseline context was active"
        );
        assert_eq!(
            issue69_caller_identity(tmp.path()),
            after_writer,
            "cancellation discarded operator writes or changed the caller index/ref"
        );
        assert_eq!(
            observed,
            std::collections::BTreeSet::from([before.source]),
            "concurrent reader consumed baseline source bytes"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn issue69_semgrep_error_records_owned_snapshot_before_drop() {
        const CHILD_ROOT: &str = "PRVIEW_ISSUE69_ERROR_REPO";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            let base = std::env::var("PRVIEW_ISSUE69_ERROR_BASE").unwrap();
            let target = std::env::var("PRVIEW_ISSUE69_ERROR_TARGET").unwrap();
            let mut config = test_config();
            config.repo_root = root.clone();
            config.target = None;
            config.bases = vec!["main".into()];
            config.pinned_target = Some(ResolvedRef {
                name: "feature".into(),
                commit_id: target.clone(),
                is_remote: false,
            });
            config.pinned_diff_bases = Some(vec![ResolvedRef {
                name: "main".into(),
                commit_id: base,
                is_remote: false,
            }]);
            let before = issue69_caller_identity(&root);
            let result = SemgrepCheck.run(&config).await.expect(
                "a Semgrep execution error must retain its real substrate before snapshot drop",
            );
            assert_eq!(result.status, CheckStatus::Error);
            let provenance = result.provenance.expect("actual failed scan provenance");
            assert_ne!(Path::new(&provenance.cwd), root);
            assert_eq!(provenance.target_sha.as_deref(), Some(target.as_str()));
            assert_eq!(provenance.exit_code, None);
            assert!(provenance.command.starts_with("semgrep "));
            assert_eq!(issue69_caller_identity(&root), before);
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let (repo, _, base, target) = issue69_ambient_fixture();
        let fixture = tempfile::tempdir().unwrap();
        let executable = fixture.path().join("semgrep");
        // This is discoverable and executable but cannot be spawned. Unlike a
        // killed child returning Output, it exercises the real execution Err.
        std::fs::write(&executable, "#!/prview-issue69-missing-interpreter\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut paths = vec![fixture.path().to_path_buf()];
        paths.extend([PathBuf::from("/usr/bin"), PathBuf::from("/bin")]);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "checks::semgrep::tests::issue69_semgrep_error_records_owned_snapshot_before_drop",
                "--nocapture",
            ])
            .env(CHILD_ROOT, repo.path())
            .env("PRVIEW_ISSUE69_ERROR_BASE", base)
            .env("PRVIEW_ISSUE69_ERROR_TARGET", target)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn issue69_semgrep_strips_inherited_git_context_only_in_child() {
        const CHILD_ROOT: &str = "PRVIEW_ISSUE69_ENV_REPO";
        const CONTEXT_VARS: [&str; 6] = [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
        ];
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            let base = std::env::var("PRVIEW_ISSUE69_ENV_BASE").unwrap();
            let target = std::env::var("PRVIEW_ISSUE69_ENV_TARGET").unwrap();
            let mut config = test_config();
            config.repo_root = root.clone();
            config.target = None;
            config.bases = vec!["main".into()];
            config.pinned_target = Some(ResolvedRef {
                name: "feature".into(),
                commit_id: target,
                is_remote: false,
            });
            config.pinned_diff_bases = Some(vec![ResolvedRef {
                name: "main".into(),
                commit_id: base,
                is_remote: false,
            }]);
            let inherited: Vec<_> = CONTEXT_VARS.iter().map(std::env::var_os).collect();
            let before = issue69_caller_identity(&root);
            let result = SemgrepCheck.run(&config).await.unwrap();
            assert_eq!(result.status, CheckStatus::Passed, "{}", result.output);
            assert_eq!(
                issue69_caller_identity(&root),
                before,
                "inherited Git context redirected Semgrep's baseline into its caller"
            );
            let mut decoder = serde_json::Deserializer::from_str(result.output.trim());
            let payload = serde_json::Value::deserialize(&mut decoder).unwrap();
            assert_eq!(payload["inherited_git_context"], serde_json::json!([]));
            assert_eq!(payload["ordinary_env"], "retained");
            for (name, value) in CONTEXT_VARS.iter().zip(inherited) {
                assert_eq!(std::env::var_os(name), value, "parent environment changed");
            }
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        for case in 0..=CONTEXT_VARS.len() {
            let (repo, _, base, target) = issue69_ambient_fixture();
            let fixture = tempfile::tempdir().unwrap();
            let executable = fixture.path().join("semgrep");
            let program = if let Some(python) = std::env::var_os("PRVIEW_ISSUE69_REAL_PYTHON") {
                // Optional local proof uses the installed Semgrep BaselineHandler,
                // while ordinary CI has the same Git reset via a hermetic shell.
                format!(
                    "#!{}\nimport json, os\nfrom semgrep.git import BaselineHandler\nwith BaselineHandler(os.environ['PRVIEW_ISSUE69_ENV_BASE'], is_mergebase=True).baseline_context():\n print(json.dumps({{'results': [], 'inherited_git_context': [k for k in {} if k in os.environ], 'ordinary_env': os.environ.get('PRVIEW_ISSUE69_ORDINARY')}}))\n",
                    PathBuf::from(python).display(),
                    serde_json::to_string(&CONTEXT_VARS).unwrap()
                )
            } else {
                "#!/bin/sh\ngit reset --hard \"$PRVIEW_ISSUE69_ENV_BASE\" >/dev/null 2>&1 || exit 2\nprintf '{\"results\":[],\"inherited_git_context\":['\nsep=''\nfor key in GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR; do\n if printenv \"$key\" >/dev/null; then printf '%s\"%s\"' \"$sep\" \"$key\"; sep=','; fi\ndone\nprintf '],\"ordinary_env\":\"%s\"}\\n' \"$PRVIEW_ISSUE69_ORDINARY\"\n".to_string()
            };
            std::fs::write(&executable, program).unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "checks::semgrep::tests::issue69_semgrep_strips_inherited_git_context_only_in_child", "--nocapture"])
                .env(CHILD_ROOT, repo.path())
                .env("PRVIEW_ISSUE69_ENV_BASE", base)
                .env("PRVIEW_ISSUE69_ENV_TARGET", target)
                .env("PRVIEW_ISSUE69_ORDINARY", "retained")
                .env("PATH", std::env::join_paths([fixture.path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap());
            for name in CONTEXT_VARS {
                command.env_remove(name);
            }
            for (index, name) in CONTEXT_VARS.iter().enumerate() {
                if case != index && case != CONTEXT_VARS.len() {
                    continue;
                }
                let value = match *name {
                    "GIT_WORK_TREE" => repo.path().to_path_buf(),
                    "GIT_INDEX_FILE" => repo.path().join(".git/index"),
                    "GIT_OBJECT_DIRECTORY" | "GIT_ALTERNATE_OBJECT_DIRECTORIES" => {
                        repo.path().join(".git/objects")
                    }
                    _ => repo.path().join(".git"),
                };
                command.env(name, value);
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "case {case}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn exact_same_head_semgrep_excludes_ambient_violation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let head = write_commit(tmp.path(), "clean.js", "const clean = 1;\n");
        std::fs::write(
            tmp.path().join("ambient-only.js"),
            "eval(userControlled); // fixture violation\n",
        )
        .expect("ambient violation");

        let mut config = test_config();
        config.repo_root = tmp.path().to_path_buf();
        config.target = Some("main".to_string());
        config.pinned_target = Some(ResolvedRef {
            name: "main".to_string(),
            commit_id: head.clone(),
            is_remote: false,
        });
        config.pinned_diff_bases = Some(Vec::new());

        let plan = plan_semgrep_scan(&config).expect("exact same-HEAD plan");
        assert_ne!(plan.scan_dir, config.repo_root);
        assert!(plan.scan_dir.join("clean.js").is_file());
        assert!(
            !plan.scan_dir.join("ambient-only.js").exists(),
            "untracked operator violation must not enter exact-target Semgrep",
        );
        let substrate =
            crate::checks::resolve_scan_substrate(&plan.scan_dir, &config.repo_root, &[]);
        assert_eq!(substrate.target_sha.as_deref(), Some(head.as_str()));
        assert_eq!(
            substrate.tree_state,
            Some(crate::checks::TreeState::Snapshot),
        );
    }

    #[test]
    fn worktree_snapshot_errors_on_unknown_commit_without_leaking() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let _initial = write_commit(tmp.path(), "a.txt", "one\n");
        let before = worktree_count(tmp.path());

        let result =
            create_worktree_snapshot(tmp.path(), "0000000000000000000000000000000000000000");
        assert!(result.is_err(), "a bogus commit must fail to materialise");
        assert_eq!(
            worktree_count(tmp.path()),
            before,
            "a failed worktree add must not leave a registered worktree"
        );
    }

    // ── R3-15: diff-scoped baseline only with exactly one resolved base ──

    #[test]
    fn merge_base_is_diff_scoped_with_a_single_base() {
        use crate::config::{test_config_builder, test_generic_profile};

        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let base_commit = write_commit(tmp.path(), "a.txt", "one\n");
        run_git(tmp.path(), &["checkout", "-q", "-b", "feature"]);
        let _target = write_commit(tmp.path(), "b.txt", "two\n");

        let config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["main"])
            .profile(test_generic_profile())
            .build();

        let repo = Repository::open(tmp.path()).expect("open repo");
        let resolved_target = repo.resolve_target(&config).expect("resolve target");

        let baseline = merge_base_for_baseline(&repo, &config, &resolved_target).expect("baseline");
        assert_eq!(
            baseline.as_deref(),
            Some(base_commit.as_str()),
            "a single resolved base must diff-scope against its merge-base"
        );
    }

    #[test]
    fn merge_base_baseline_matches_artifact_diff_base_after_base_advances() {
        use crate::config::{test_config_builder, test_generic_profile};

        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let merge_base = write_commit(tmp.path(), "own.rs", "pub fn own() -> u8 { 1 }\n");
        run_git(tmp.path(), &["checkout", "-q", "-b", "feature"]);
        let _target = write_commit(tmp.path(), "own.rs", "pub fn own() -> u8 { 2 }\n");
        run_git(tmp.path(), &["checkout", "-q", "main"]);
        let _advance_one = write_commit(
            tmp.path(),
            "unrelated.rs",
            "pub fn unrelated_one() -> u8 { 1 }\n",
        );
        let _advance_two = write_commit(
            tmp.path(),
            "unrelated.rs",
            "pub fn unrelated_one() -> u8 { 1 }\npub fn unrelated_two() -> u8 { 2 }\n",
        );
        run_git(tmp.path(), &["checkout", "-q", "feature"]);

        let config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["main"])
            .profile(test_generic_profile())
            .build();

        let repo = Repository::open(tmp.path()).expect("open repo");
        let resolved_target = repo.resolve_target(&config).expect("resolve target");
        let resolved_bases = repo.resolve_bases(&config).expect("resolve bases");
        let diff_bases = repo.resolve_diff_bases(&config, &resolved_target, &resolved_bases);

        assert_eq!(
            merge_base_for_baseline(&repo, &config, &resolved_target)
                .expect("baseline")
                .as_deref(),
            diff_bases.first().map(|base| base.commit_id.as_str())
        );
        assert_eq!(
            diff_bases.first().map(|base| base.commit_id.as_str()),
            Some(merge_base.as_str())
        );
    }

    /// P1-01: the base ref can advance PAST the target while the run is still in
    /// flight — the reviewed branch merged into `main` mid-run. The review range
    /// is captured once, at diff time; re-resolving the base here would collapse
    /// the baseline onto the target and hand semgrep an empty delta while the
    /// pack diff is non-empty, so the report and the scanner would describe
    /// different ranges.
    #[test]
    fn baseline_keeps_the_captured_base_after_the_base_ref_advances_past_the_target() {
        use crate::config::{test_config_builder, test_generic_profile};

        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let captured_base = write_commit(tmp.path(), "sample.py", "safe = 1\n");
        run_git(tmp.path(), &["checkout", "-q", "-b", "feature"]);
        let target = write_commit(tmp.path(), "sample.py", "safe = 1\nvulnerable = 1\n");

        let config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["main"])
            .profile(test_generic_profile())
            .build();

        // ── capture: the run resolves its review range exactly once ──
        let repo = Repository::open(tmp.path()).expect("open repo");
        let resolved_target = repo.resolve_target(&config).expect("resolve target");
        assert_eq!(resolved_target.commit_id, target);
        let resolved_bases = repo.resolve_bases(&config).expect("resolve bases");
        let diff_bases = repo.resolve_diff_bases(&config, &resolved_target, &resolved_bases);
        assert_eq!(
            diff_bases.first().map(|base| base.commit_id.as_str()),
            Some(captured_base.as_str()),
            "fixture: the pack diff is computed from the merge-base"
        );
        let pack_files: Vec<String> = repo
            .diff_refs(&diff_bases[0], &resolved_target)
            .expect("pack diff")
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect();
        assert_eq!(
            pack_files,
            vec!["sample.py".to_string()],
            "fixture: the pack diff is non-empty"
        );

        // ── mid-run: the base branch advances past the target ──
        run_git(tmp.path(), &["checkout", "-q", "main"]);
        run_git(
            tmp.path(),
            &[
                "-c",
                "user.name=prview test",
                "-c",
                "user.email=prview@example.test",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge feature",
                "feature",
            ],
        );
        run_git(tmp.path(), &["checkout", "-q", "feature"]);
        let moved_base = repo.resolve_bases(&config).expect("resolve bases")[0]
            .commit_id
            .clone();
        assert_eq!(
            repo.merge_base(&moved_base, &resolved_target.commit_id)
                .expect("merge base"),
            resolved_target.commit_id,
            "fixture: re-resolving the base now yields the target itself"
        );

        // ── the pinned range survives the move ──
        let mut pinned = config.clone();
        pinned.pinned_target = Some(resolved_target.clone());
        pinned.pinned_diff_bases = Some(diff_bases.clone());

        let plan = plan_semgrep_scan(&pinned).expect("plan");
        let baseline = plan
            .baseline_commit
            .clone()
            .expect("a diff-scoped baseline");
        assert_eq!(
            baseline, captured_base,
            "the scan range must stay anchored to the captured base"
        );

        let scanned_files: Vec<String> = repo
            .diff_refs(
                &ResolvedRef {
                    name: diff_bases[0].name.clone(),
                    commit_id: baseline,
                    is_remote: diff_bases[0].is_remote,
                },
                &resolved_target,
            )
            .expect("scanned delta")
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect();
        assert_eq!(
            scanned_files, pack_files,
            "the scanned delta must equal the pack diff"
        );
    }

    /// Fail closed: a run that pinned its target but carries no captured base has
    /// lost its range. Refuse to plan — the same class of refusal an unavailable
    /// pinned target already raises — instead of re-resolving a symbolic base.
    #[test]
    fn a_pinned_target_without_a_captured_base_refuses_to_plan() {
        use crate::config::{test_config_builder, test_generic_profile};

        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let _base = write_commit(tmp.path(), "a.txt", "one\n");
        run_git(tmp.path(), &["checkout", "-q", "-b", "feature"]);
        let _target = write_commit(tmp.path(), "b.txt", "two\n");

        let config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["main"])
            .profile(test_generic_profile())
            .build();

        let repo = Repository::open(tmp.path()).expect("open repo");
        let resolved_target = repo.resolve_target(&config).expect("resolve target");

        let mut pinned = config.clone();
        pinned.pinned_target = Some(resolved_target);
        pinned.pinned_diff_bases = None;

        let Err(reason) = plan_semgrep_scan(&pinned) else {
            panic!("a pinned target with no captured base must not be planned");
        };
        assert!(reason.contains("no base was captured"), "{reason}");
    }

    #[test]
    fn merge_base_falls_back_to_full_scan_with_multiple_bases() {
        use crate::config::{test_config_builder, test_generic_profile};

        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let _base_commit = write_commit(tmp.path(), "a.txt", "one\n");
        // A second base ref pointing at the same commit as `main`; both resolve.
        run_git(tmp.path(), &["branch", "develop", "main"]);
        run_git(tmp.path(), &["checkout", "-q", "-b", "feature"]);
        let _target = write_commit(tmp.path(), "b.txt", "two\n");

        let config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["main", "develop"])
            .profile(test_generic_profile())
            .build();

        let repo = Repository::open(tmp.path()).expect("open repo");
        let resolved_target = repo.resolve_target(&config).expect("resolve target");
        // Sanity: both bases really do resolve, so this is a genuine multi-base run.
        assert_eq!(
            repo.resolve_bases(&config).expect("resolve bases").len(),
            2,
            "fixture must resolve two bases"
        );

        assert_eq!(
            merge_base_for_baseline(&repo, &config, &resolved_target).expect("baseline"),
            None,
            "more than one resolved base must fall back to a full scan (R3-15)"
        );
    }

    #[test]
    fn plan_scans_snapshot_when_target_is_not_checked_out() {
        use crate::config::{test_config_builder, test_generic_profile};

        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let earlier = write_commit(tmp.path(), "a.txt", "one\n");
        let target = write_commit(tmp.path(), "b.txt", "two\n");
        // Move the working tree back so HEAD != target (mirrors a remote target
        // that is fetched but not checked out).
        run_git(tmp.path(), &["checkout", "-q", &earlier]);

        let config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some(target.as_str()))
            .profile(test_generic_profile())
            .build();

        let plan = plan_semgrep_scan(&config).expect("plan");
        assert_ne!(
            plan.scan_dir,
            tmp.path(),
            "a non-checked-out target must scan the snapshot, not the local checkout"
        );
        assert!(
            plan._snapshot.is_some(),
            "the scan dir must be backed by an ephemeral snapshot"
        );
        // The snapshot is checked out at the target commit: b.txt is present.
        assert!(plan.scan_dir.join("b.txt").exists());
    }

    #[test]
    fn review80_round2_ambient_baseline_rejects_unmaterialized_source() {
        let (tmp, mut config, _, _) = issue69_ambient_fixture();
        let target = write_commit(
            tmp.path(),
            ".gitattributes",
            "source.js filter=review80baseline\n",
        );
        let repo = git2::Repository::open(tmp.path()).unwrap();
        repo.config()
            .unwrap()
            .set_str(
                "filter.review80baseline.smudge",
                "review80-owned-unavailable-smudge",
            )
            .unwrap();
        config.allow_project_execution = true;
        config.pinned_target.as_mut().unwrap().commit_id = target;
        let before = issue69_caller_identity(tmp.path());
        let reason = match plan_semgrep_scan(&config) {
            Ok(_) => panic!("Ambient baseline must not scan raw filtered source as a clean PASS"),
            Err(reason) => reason,
        };
        assert!(reason.contains("conversion incomplete"), "{reason}");
        assert!(reason.contains("source.js"), "{reason}");
        assert!(reason.contains("NOT_RUN"), "{reason}");
        assert_eq!(issue69_caller_identity(tmp.path()), before);
    }
}
