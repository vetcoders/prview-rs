//! Evidence a run leaves behind when its deadline stops it before artifact
//! generation.
//!
//! Before this existed, a deadline that landed in the checks stage published
//! nothing at all: minutes of `tsc`, Vitest and Clippy that had already
//! finished were thrown away, with no record of which checks finished, which
//! were running and which never started. The directory written here keeps that
//! record — and nothing more. It is typed incomplete evidence, never a review:
//!
//! - `00_summary/INCOMPLETE.json` carries the existing marker fields (`status`,
//!   `reason`, `deadline_secs`, `stage`) plus additive lists of the checks that
//!   finished, were interrupted, never started or were ruled out;
//! - `20_quality/<gate>.result.json` and `<gate>.log` exist for the checks that
//!   finished, exactly as a full pack would write them, so a finished FAILED
//!   check is visible as failed;
//! - no verdict-shaped surface (MERGE_GATE, report.json, RUN.json, SANITY,
//!   PR_REVIEW, AI_INDEX, dashboard, ZIP) is ever written, and neither `latest`
//!   nor the run index is touched.
//!
//! It is written by `main` after the interrupt supervisor has stopped — that
//! is, after the governor has killed the run's process groups — and on a thread
//! of its own under a time limit, so a stuck filesystem can neither hang the
//! process nor replace its exit code.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::check_id::check_id_from_name;
use crate::checks::{CheckStatus, ChecksInterrupted};
use crate::config::Config;

/// How long `main` lets the evidence writer run before it gives up on it.
pub const EVIDENCE_WRITE_LIMIT: Duration = Duration::from_secs(20);

/// A stopped run's checks evidence, parked until the supervisor has finished.
#[derive(Debug)]
pub struct PendingChecksEvidence {
    config: Config,
    target_commit: String,
    stage: &'static str,
    checks: ChecksInterrupted,
}

impl PendingChecksEvidence {
    pub(crate) fn new(
        config: Config,
        target_commit: String,
        stage: &'static str,
        checks: ChecksInterrupted,
    ) -> Self {
        Self {
            config,
            target_commit,
            stage,
            checks,
        }
    }
}

/// What was kept, for the terminal message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptEvidence {
    /// The evidence directory.
    pub dir: PathBuf,
    /// `(name, status)` of every check that finished.
    pub finished: Vec<(String, CheckStatus)>,
    /// Checks that were running when the run was stopped.
    pub interrupted: Vec<String>,
    /// Checks that never started.
    pub not_started: Vec<String>,
    /// Interrupted checks with the slow tests they were still running.
    pub still_running: Vec<(String, Vec<String>)>,
    /// The caller drift that voided the finished results, if any.
    pub caller_drift: Option<String>,
    /// `(name, reported status)` of checks that finished against a caller
    /// that drifted: kept as logs only, never as results.
    pub untrusted: Vec<(String, CheckStatus)>,
}

impl KeptEvidence {
    /// The lines `main` prints before its deadline message, which already
    /// says how to widen the budget.
    #[must_use]
    pub fn describe(&self) -> Vec<String> {
        let list = |names: &[String]| {
            if names.is_empty() {
                "none".to_string()
            } else {
                names.join(", ")
            }
        };
        let finished: Vec<String> = self
            .finished
            .iter()
            .map(|(name, status)| format!("{name} ({})", status.as_str()))
            .collect();
        let untrusted: Vec<String> = self
            .untrusted
            .iter()
            .map(|(name, status)| format!("{name} (reported {})", status.as_str()))
            .collect();
        let drift = self.caller_drift.iter().flat_map(|drift| {
            let detail = drift.trim_start_matches("caller drift: ");
            [
                format!("  caller drift: {detail}"),
                format!(
                    "  untrusted (finished against a checkout that changed; logs only, no results): {}",
                    list(&untrusted)
                ),
            ]
        });
        vec![format!(
            "incomplete evidence kept in {} (no verdict)",
            self.dir.display()
        )]
        .into_iter()
        .chain(drift)
        .chain([
            format!("  finished: {}", list(&finished)),
            format!("  interrupted: {}", list(&self.interrupted)),
            format!("  not started: {}", list(&self.not_started)),
        ])
        .chain(
            self.still_running
                .iter()
                .map(|(name, tests)| format!("  {name} was still running: {}", tests.join(", "))),
        )
        .collect()
    }
}

/// Test helper: write `pending` under `prview_home` on the calling thread.
#[cfg(test)]
pub(crate) fn write_now(
    pending: PendingChecksEvidence,
    prview_home: PathBuf,
    deadline: Duration,
) -> Result<KeptEvidence> {
    write(&pending, &prview_home, deadline)
}

/// Write `pending` under `prview_home` on a thread of its own, giving up after
/// `limit`, for the process that is about to exit 3, which must still answer
/// the operator: `None` when `interrupt` resolves first — a Ctrl-C while the
/// evidence is being written — so the caller can exit at once instead of
/// waiting out the limit.
///
/// `prview_home` is resolved by the caller: a writer thread must not
/// rediscover it. A writer that has not finished by `limit` is abandoned —
/// the process is about to exit, and an incomplete-evidence directory it may
/// leave half-written already carries its `INCOMPLETE.json`, which is written
/// first for that reason. A directory left half-written already carries its
/// `INCOMPLETE.json` if it got that far, and an empty one is never mistaken
/// for a run (`RunIndex::rebuild` registers only directories with a report).
pub async fn write_bounded_unless(
    pending: PendingChecksEvidence,
    prview_home: PathBuf,
    deadline: Duration,
    limit: Duration,
    interrupt: impl std::future::Future<Output = ()>,
) -> Option<Result<KeptEvidence>> {
    run_bounded_unless(
        limit,
        move || write(&pending, &prview_home, deadline),
        interrupt,
    )
    .await
}

async fn run_bounded_unless<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> Result<T> + Send + 'static,
    interrupt: impl std::future::Future<Output = ()>,
) -> Option<Result<T>> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    if let Err(error) = std::thread::Builder::new()
        .name("prview-evidence".into())
        .spawn(move || {
            let _ = sender.send(work());
        })
    {
        return Some(Err(
            anyhow::Error::new(error).context("start the incomplete-evidence writer")
        ));
    }
    tokio::select! {
        biased;
        () = interrupt => None,
        outcome = tokio::time::timeout(limit, receiver) => Some(match outcome {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(anyhow::anyhow!(
                "the incomplete-evidence writer stopped without a result"
            )),
            Err(_) => Err(anyhow::anyhow!(
                "writing the incomplete evidence did not finish within {}s",
                limit.as_secs()
            )),
        }),
    }
}

fn write(
    pending: &PendingChecksEvidence,
    prview_home: &Path,
    deadline: Duration,
) -> Result<KeptEvidence> {
    let config = &pending.config;
    let out_dir =
        config.allocate_artifacts_dir_for_commit_in_home(prview_home, &pending.target_commit)?;
    let managed_root = if config.output_dir.is_some() {
        if let Some(parent) = out_dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        super::claim_explicit_output_dir(&out_dir)? == super::ClaimedOutputDir::McpReservation
    } else {
        std::fs::create_dir_all(&out_dir)?;
        true
    };

    let checks = &pending.checks;
    // A drifted caller follows the caller-drift pack policy: diagnostics kept
    // for a person, never named for retention.
    let managed_root = managed_root && checks.caller_drift.is_none();
    let summary_dir = out_dir.join("00_summary");
    std::fs::create_dir_all(&summary_dir)?;
    // First, so that a directory this writer could not finish is already
    // typed: whatever else is missing, nothing here claims a verdict. It does
    // not yet name the directory for retention, though: retention moves only
    // an incomplete run whose marker names it, and it must not move this one
    // while its logs are still being written (an ordinary pack, likewise,
    // becomes retention's only once its writer has finished it). A writer
    // abandoned at its time limit therefore leaves a directory retention
    // never takes; it stays until removed by hand.
    std::fs::write(
        summary_dir.join("INCOMPLETE.json"),
        serde_json::to_string_pretty(&marker(pending, deadline, &out_dir, false))?,
    )?;

    let quality_dir = out_dir.join("20_quality");
    std::fs::create_dir_all(&quality_dir)?;
    if checks.caller_drift.is_none() {
        super::generate_gate_results_with_partial(&quality_dir, &checks.finished, &|name| {
            checks.partial_outputs.get(name).cloned()
        })?;
    } else {
        // Results reached against a checkout that changed are not results:
        // no result.json, only the log under a name that says so. A check
        // whose command was stopped at its limit or left its output open keeps
        // what it captured in that log, as its trusted log would.
        for check in &checks.finished {
            let mut log = format!(
                "{} finished against a reviewed checkout that changed during the run \
                 (caller drift). It reported `{}`; that is not a trusted result.\n\n{}",
                check.name,
                check.status.as_str(),
                check.output
            );
            if (crate::checks::timed_out_limit_secs(check).is_some()
                || crate::checks::output_not_drained(check))
                && let Some(partial) = checks.partial_outputs.get(&check.name)
            {
                log.push_str("\n\n");
                log.push_str(partial);
            }
            std::fs::write(quality_dir.join(untrusted_log_name(&check.name)), log)?;
        }
    }
    // An interrupted check gets its partial output in a log of its own and no
    // result.json, so nothing can read it as a finished check.
    for name in &checks.interrupted {
        if let Some(partial) = checks.partial_outputs.get(name) {
            std::fs::write(
                quality_dir.join(partial_log_name(name)),
                partial_log(name, partial),
            )?;
        }
    }

    #[cfg(test)]
    if let Some(hook) = BEFORE_RETENTION_IDENTITY.with(std::cell::Cell::get) {
        hook(&out_dir);
    }
    // Last: the writer is done, so the directory may now name itself for
    // retention. Replaced in one rename, so a reader sees one marker or the
    // other, never a torn one.
    if managed_root {
        let final_marker = summary_dir.join(".INCOMPLETE.json.tmp");
        std::fs::write(
            &final_marker,
            serde_json::to_string_pretty(&marker(pending, deadline, &out_dir, true))?,
        )?;
        std::fs::rename(&final_marker, summary_dir.join("INCOMPLETE.json"))?;
    }

    let reached: Vec<(String, CheckStatus)> = checks
        .finished
        .iter()
        .map(|check| (check.name.clone(), check.status))
        .collect();
    let (finished, untrusted) = if checks.caller_drift.is_none() {
        (reached, Vec::new())
    } else {
        (Vec::new(), reached)
    };
    Ok(KeptEvidence {
        dir: out_dir,
        finished,
        untrusted,
        caller_drift: checks.caller_drift.clone(),
        interrupted: checks.interrupted.clone(),
        not_started: checks.not_started.clone(),
        still_running: checks
            .interrupted
            .iter()
            .filter_map(|name| {
                let running = still_running(checks, name);
                (!running.is_empty()).then(|| (name.clone(), running))
            })
            .collect(),
    })
}

#[cfg(test)]
thread_local! {
    /// Runs on the writer's thread just before it names the directory for
    /// retention, so a test can look at the directory mid-write.
    pub(crate) static BEFORE_RETENTION_IDENTITY: std::cell::Cell<Option<fn(&Path)>> =
        const { std::cell::Cell::new(None) };
}

fn untrusted_log_name(name: &str) -> String {
    format!("{}.untrusted.log", check_id_from_name(name))
}

fn partial_log_name(name: &str) -> String {
    format!("{}.partial.log", check_id_from_name(name))
}

/// The partial log of a check the deadline stopped: a heading that says what
/// it is, which slow tests were still running, then the captured tail.
fn partial_log(name: &str, partial: &str) -> String {
    let mut log = format!(
        "{name} was stopped by the run deadline before it finished. \
         This is the output it printed until then: partial, not a result.\n"
    );
    let running = crate::checks::tests_still_running(partial, 3);
    if !running.is_empty() {
        log.push_str(&format!(
            "Tests still running when stopped: {}\n",
            running.join(", ")
        ));
    }
    log.push('\n');
    log.push_str(partial);
    log
}

fn still_running(checks: &ChecksInterrupted, name: &str) -> Vec<String> {
    checks
        .partial_outputs
        .get(name)
        .map(|partial| crate::checks::tests_still_running(partial, 3))
        .unwrap_or_default()
}

/// `INCOMPLETE.json` for a run stopped before artifact generation.
///
/// Schema `1.0`, unchanged: the four fields every incomplete marker carries,
/// `deadline_secs` as the deadline marker already does, and the check lists
/// as additive fields a reader that does not know them can ignore.
///
/// A directory prview owns under its runs root — one it allocated itself, or
/// the one MCP reserved for this run (`managed_root`) — also records
/// `artifacts_root`, the identity retention checks before it ever moves an
/// incomplete run. An operator's explicit `--output-dir` gets none, so
/// retention never touches it.
fn marker(
    pending: &PendingChecksEvidence,
    deadline: Duration,
    out_dir: &Path,
    managed_root: bool,
) -> serde_json::Value {
    let checks = &pending.checks;
    let named = |names: &[String]| -> Vec<serde_json::Value> {
        names
            .iter()
            .map(|name| serde_json::json!({ "gate": check_id_from_name(name), "name": name }))
            .collect()
    };
    let mut marker = serde_json::json!({
        "schema_version": "1.0",
        "status": "incomplete",
        "reason": "deadline exceeded",
        "deadline_secs": deadline.as_secs(),
        "stage": pending.stage,
        "target_sha": pending.target_commit,
        "checks_finished": checks.finished.iter().map(|check| {
            let gate = check_id_from_name(&check.name);
            serde_json::json!({
                "gate": gate,
                "name": check.name,
                "status": check.status.as_str(),
                "duration_secs": check.duration.as_secs_f32(),
                "cached": check.cached,
                "result": format!("20_quality/{gate}.result.json"),
                "log": format!("20_quality/{gate}.log"),
            })
        }).collect::<Vec<_>>(),
        "checks_interrupted": checks.interrupted.iter().map(|name| {
            let mut entry = serde_json::json!({ "gate": check_id_from_name(name), "name": name });
            if checks.partial_outputs.contains_key(name) {
                entry["partial_log"] = serde_json::json!(format!("20_quality/{}", partial_log_name(name)));
                let running = still_running(checks, name);
                if !running.is_empty() {
                    entry["still_running"] = serde_json::json!(running);
                }
            }
            entry
        }).collect::<Vec<_>>(),
        "checks_not_started": named(&checks.not_started),
        "checks_skipped": checks.skipped.iter().map(|skipped| serde_json::json!({
            "gate": skipped.id,
            "name": skipped.name,
            "reason": skipped.reason,
        })).collect::<Vec<_>>(),
    });
    if let Some(drift) = &checks.caller_drift {
        // The caller-drift policy of an artifact-stage pack: the reason says
        // so, the results are not presented as finished, and the directory is
        // never named for retention.
        marker["reason"] = serde_json::json!("caller drift");
        marker["caller_drift"] = serde_json::json!(drift);
        marker["partial_output_dir"] = serde_json::json!(out_dir.display().to_string());
        marker["checks_untrusted"] = marker["checks_finished"].take();
        marker["checks_finished"] = serde_json::json!([]);
        if let Some(untrusted) = marker["checks_untrusted"].as_array_mut() {
            for entry in untrusted {
                let gate = entry["gate"].as_str().unwrap_or_default().to_string();
                let object = entry.as_object_mut().expect("check entry");
                object.remove("result");
                if let Some(status) = object.remove("status") {
                    object.insert("reported_status".to_string(), status);
                }
                object.insert(
                    "log".to_string(),
                    serde_json::json!(format!("20_quality/{gate}.untrusted.log")),
                );
            }
        }
        return marker;
    }
    if managed_root {
        marker["artifacts_root"] = serde_json::json!(out_dir.display().to_string());
    }
    marker
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checks::{CheckResult, SkippedCheck};

    fn result(name: &str, status: CheckStatus, output: &str) -> CheckResult {
        CheckResult {
            name: name.to_string(),
            status,
            duration: Duration::from_millis(1500),
            output: output.to_string(),
            cached: false,
            provenance: None,
        }
    }

    fn pending(output_dir: &Path) -> PendingChecksEvidence {
        let mut config = crate::config::test_config();
        config.output_dir = Some(output_dir.to_path_buf());
        PendingChecksEvidence::new(
            config,
            "0123456789abcdef0123456789abcdef01234567".to_string(),
            "checks",
            ChecksInterrupted {
                finished: vec![
                    result("Cargo check", CheckStatus::Passed, "fast and clean\n"),
                    result("Cargo clippy", CheckStatus::Failed, "error: lint failed\n"),
                ],
                interrupted: vec!["Cargo test".to_string()],
                not_started: vec!["Cargo audit".to_string()],
                skipped: vec![SkippedCheck {
                    id: "eslint".to_string(),
                    name: "ESLint".to_string(),
                    reason: "no JavaScript".to_string(),
                }],
                partial_outputs: [(
                    "Cargo test".to_string(),
                    crate::checks::render_partial_text(
                        "test api::slow has been running for over 60 seconds\n",
                        "the run was stopped",
                    )
                    .unwrap(),
                )]
                .into_iter()
                .collect(),
                settle_error: None,
                caller_drift: None,
            },
        )
    }

    /// A deadline and a caller drift together: the finished checks are not
    /// presented as finished or trusted (no result.json, an untrusted log
    /// each), INCOMPLETE.json names the drift, the directory is never named
    /// for retention, and the terminal says so.
    #[test]
    fn a_caller_drift_with_the_deadline_voids_the_finished_results() {
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("evidence");
        let mut pending = pending(&out);
        pending.checks.caller_drift =
            Some("caller drift: reviewed checkout changed (HEAD moved)".to_string());
        let kept = write_now(pending, root.path().join("home"), Duration::from_secs(90))
            .expect("evidence is written");
        let marker: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out.join("00_summary/INCOMPLETE.json")).unwrap())
                .unwrap();
        assert_eq!(marker["reason"], "caller drift");
        assert_eq!(marker["deadline_secs"], 90);
        assert!(
            marker["caller_drift"]
                .as_str()
                .unwrap()
                .contains("HEAD moved")
        );
        assert_eq!(marker["checks_finished"], serde_json::json!([]));
        assert_eq!(marker["checks_untrusted"][1]["name"], "Cargo clippy");
        assert_eq!(marker["checks_untrusted"][1]["reported_status"], "failed");
        assert!(marker["checks_untrusted"][1].get("result").is_none());
        assert!(marker.get("artifacts_root").is_none());
        assert!(!out.join("20_quality/cargo.result.json").exists());
        assert!(!out.join("20_quality/cargo.log").exists());
        assert!(!out.join("20_quality/cargo_clippy.result.json").exists());
        assert!(
            std::fs::read_to_string(out.join("20_quality/cargo.untrusted.log"))
                .unwrap()
                .contains("not a trusted result")
        );
        assert!(kept.finished.is_empty());
        assert_eq!(kept.untrusted.len(), 2);
        let lines = kept.describe().join("\n");
        assert!(lines.contains("caller drift: reviewed checkout changed"));
        assert!(!lines.contains("caller drift: caller drift:"));
        assert!(lines.contains("untrusted"));
        assert!(lines.contains("finished: none"));
    }

    /// A check that timed out before the caller drifted keeps the output it
    /// captured in its untrusted log, still with no result.json.
    #[test]
    fn an_untrusted_log_keeps_the_output_a_timed_out_check_captured() {
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("evidence");
        let mut pending = pending(&out);
        pending.checks.caller_drift = Some("caller drift: HEAD moved".to_string());
        pending.checks.finished.push(result(
            "Cargo build",
            CheckStatus::Error,
            "timed out after 300s, no result: `cargo build`",
        ));
        let captured =
            crate::checks::render_partial_text("Compiling slow-crate v1.0.0\n", "the time limit")
                .unwrap();
        pending
            .checks
            .partial_outputs
            .insert("Cargo build".to_string(), captured.clone());
        pending.checks.finished.push(result(
            "Semgrep scan",
            CheckStatus::Error,
            "exited but its output stayed open (exit status: 7), no result",
        ));
        pending.checks.partial_outputs.insert(
            "Semgrep scan".to_owned(),
            "scan stopped after printing a fragment".to_owned(),
        );
        write_now(pending, root.path().join("home"), Duration::from_secs(90))
            .expect("evidence is written");
        let gate = check_id_from_name("Cargo build");
        let log =
            std::fs::read_to_string(out.join(format!("20_quality/{gate}.untrusted.log"))).unwrap();
        assert!(log.contains("not a trusted result"), "{log}");
        assert!(log.contains(&captured), "{log}");
        assert!(!out.join(format!("20_quality/{gate}.result.json")).exists());
        let scan = check_id_from_name("Semgrep scan");
        let log =
            std::fs::read_to_string(out.join(format!("20_quality/{scan}.untrusted.log"))).unwrap();
        assert!(
            log.contains("scan stopped after printing a fragment"),
            "{log}"
        );
        assert!(!out.join(format!("20_quality/{scan}.result.json")).exists());
    }

    /// While its writer is still writing, the evidence directory does not
    /// name itself for retention, so a concurrent publication cannot move its
    /// marker away from the logs still being written. It does once the
    /// writer has finished.
    #[test]
    fn evidence_names_itself_for_retention_only_once_written() {
        fn mid_write(out_dir: &Path) {
            let marker: serde_json::Value = serde_json::from_slice(
                &std::fs::read(out_dir.join("00_summary/INCOMPLETE.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(marker["status"], "incomplete");
            assert!(
                marker.get("artifacts_root").is_none(),
                "named for retention while still being written: {marker}"
            );
            MID_WRITE_SEEN.with(|seen| seen.set(true));
        }
        thread_local! {
            static MID_WRITE_SEEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }

        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let mut pending = pending(&root.path().join("unused"));
        pending.config.output_dir = None;
        BEFORE_RETENTION_IDENTITY.with(|hook| hook.set(Some(mid_write)));
        let kept = write_now(pending, home, Duration::from_secs(90));
        BEFORE_RETENTION_IDENTITY.with(|hook| hook.set(None));
        let kept = kept.expect("evidence is written");
        assert!(MID_WRITE_SEEN.with(std::cell::Cell::get), "the hook ran");
        let marker: serde_json::Value = serde_json::from_slice(
            &std::fs::read(kept.dir.join("00_summary/INCOMPLETE.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(marker["artifacts_root"], kept.dir.display().to_string());
        assert!(!kept.dir.join("00_summary/.INCOMPLETE.json.tmp").exists());
    }

    /// Only a directory prview owns under its runs root names itself as
    /// `artifacts_root`: one it allocated, or the one MCP reserved. An
    /// operator's explicit `--output-dir` never does.
    #[test]
    fn only_a_managed_directory_names_itself_for_retention() {
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("evidence");
        let pending = pending(&out);
        let managed = marker(&pending, Duration::from_secs(90), &out, true);
        assert_eq!(managed["artifacts_root"], out.display().to_string());
        let explicit = marker(&pending, Duration::from_secs(90), &out, false);
        assert!(explicit.get("artifacts_root").is_none());
    }

    /// The contract of the whole fix in one directory: finished checks keep
    /// their results (a failed one reads failed), the interrupted one is never
    /// reported as finished, and nothing verdict-shaped exists.
    #[test]
    fn a_checks_stage_deadline_keeps_typed_incomplete_evidence() {
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("evidence");
        let kept = write_now(
            pending(&out),
            root.path().join("home"),
            Duration::from_secs(90),
        )
        .expect("evidence is written");
        assert_eq!(kept.dir, out);

        let marker: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out.join("00_summary/INCOMPLETE.json")).unwrap())
                .unwrap();
        assert_eq!(marker["status"], "incomplete");
        assert_eq!(marker["reason"], "deadline exceeded");
        assert_eq!(marker["deadline_secs"], 90);
        assert_eq!(marker["stage"], "checks");
        let finished: Vec<(&str, &str)> = marker["checks_finished"]
            .as_array()
            .unwrap()
            .iter()
            .map(|check| {
                (
                    check["name"].as_str().unwrap(),
                    check["status"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            finished,
            [("Cargo check", "passed"), ("Cargo clippy", "failed")]
        );
        assert_eq!(marker["checks_interrupted"][0]["name"], "Cargo test");
        assert_eq!(marker["checks_not_started"][0]["name"], "Cargo audit");
        assert_eq!(marker["checks_skipped"][0]["reason"], "no JavaScript");

        let clippy: serde_json::Value = serde_json::from_slice(
            &std::fs::read(out.join("20_quality/cargo_clippy.result.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(clippy["status"], "failed");
        assert_eq!(
            std::fs::read_to_string(out.join("20_quality/cargo_clippy.log")).unwrap(),
            "error: lint failed\n"
        );
        assert!(
            !out.join("20_quality/cargo_test.result.json").exists(),
            "an interrupted check has no result"
        );
        assert!(!out.join("20_quality/cargo_test.log").exists());
        // Its output before the stop is kept apart, referenced and labelled.
        let partial =
            std::fs::read_to_string(out.join("20_quality/cargo_test.partial.log")).unwrap();
        assert!(partial.contains("partial, not a result"), "{partial}");
        assert!(
            partial.contains("Tests still running when stopped: api::slow"),
            "{partial}"
        );
        assert_eq!(
            marker["checks_interrupted"][0]["partial_log"],
            "20_quality/cargo_test.partial.log"
        );
        assert_eq!(
            marker["checks_interrupted"][0]["still_running"][0],
            "api::slow"
        );

        for surface in super::super::CANCELLED_GENERATION_SUCCESS_SURFACES {
            assert!(
                !out.join(surface).exists(),
                "{surface} must not exist in incomplete evidence"
            );
        }

        let lines = kept.describe().join("\n");
        assert!(lines.contains(&out.display().to_string()), "{lines}");
        assert!(lines.contains("Cargo clippy (failed)"), "{lines}");
        assert!(lines.contains("interrupted: Cargo test"), "{lines}");
        assert!(
            lines.contains("Cargo test was still running: api::slow"),
            "{lines}"
        );
        assert!(
            !lines.contains("Cargo test ("),
            "an interrupted check must not read as finished: {lines}"
        );
    }

    /// A Ctrl-C while the evidence is being written answers at once, however
    /// long the writer would still take; without one the writer's own result
    /// comes back.
    #[tokio::test]
    async fn a_ctrl_c_during_the_evidence_write_answers_at_once() {
        let started = std::time::Instant::now();
        let outcome = run_bounded_unless(
            EVIDENCE_WRITE_LIMIT,
            || {
                std::thread::sleep(Duration::from_secs(30));
                Ok(())
            },
            std::future::ready(()),
        )
        .await;
        assert!(outcome.is_none(), "the interrupt wins");
        assert!(started.elapsed() < Duration::from_secs(5));

        let outcome =
            run_bounded_unless(EVIDENCE_WRITE_LIMIT, || Ok(7), std::future::pending()).await;
        assert_eq!(outcome.map(|result| result.unwrap()), Some(7));
    }

    /// The writer runs while the process is on its way to exit 3. A stuck
    /// filesystem may cost it the evidence, never the exit.
    #[tokio::test]
    async fn a_stuck_evidence_writer_is_abandoned_within_its_limit() {
        let started = std::time::Instant::now();
        let outcome: Result<()> = run_bounded_unless(
            Duration::from_millis(200),
            || {
                std::thread::sleep(Duration::from_secs(30));
                Ok(())
            },
            std::future::pending(),
        )
        .await
        .expect("no interrupt");
        let error = outcome.expect_err("a writer past its limit is abandoned");
        assert!(error.to_string().contains("did not finish"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
