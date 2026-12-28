//! prview - PR Review & Artifact Generator
//!
//! A cross-language PR analysis tool that generates diffs, quality reports,
//! and AI-ready artifact packs.

pub mod artifacts;
pub mod cache;
pub mod check_id;
pub mod checks;
pub mod cli;
pub mod config;
pub mod gate;
pub mod git;
pub mod governor;
pub mod heuristics;
pub mod ledger;
pub mod mcp;
pub mod mdrender;
pub mod output;
pub(crate) mod owned_output;
pub mod paths;
pub mod policy;
pub mod proc;
pub mod regression;
mod review_workspace;
pub(crate) mod rust_source;
pub mod scope;
pub mod state;
pub mod storage;
pub mod tui;

pub use cli::{
    Cli, CliCommand, CompletionsArgs, GateArgs, OpenArgs, RunsArgs, ScopeArgs, StateArgs,
};
pub use config::Config;

use anyhow::Result;
use std::time::Instant;

/// Run a synchronous headless phase without starving the interrupt supervisor.
///
/// `App` owns a non-`Send` libgit2 repository, so ref resolution and diff
/// generation cannot simply be moved into `spawn_blocking`. `block_in_place`
/// gives Tokio another worker while keeping that repository on this task's
/// thread. Cancellation wins over a command/libgit2 error from the interrupted
/// phase so the CLI reports exit 130 rather than an execution failure.
fn run_headless_sync_stage<T>(
    governor: &std::sync::Arc<governor::ResourceGovernor>,
    stage: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let result = governor::blocking_stage(stage);
    if governor.is_cancelled() {
        return Err(governor::Cancelled.into());
    }
    result
}

/// Use the selected check/context tree for a local or exact-target run.
async fn run_local_heuristics(
    config: &Config,
    target_commit: &str,
    ledger: &ledger::TaskLedger,
) -> Result<heuristics::HeuristicsResult> {
    let mut result =
        heuristics::run_with_diagnostics(config, config.scan_dir_override.as_deref(), Some(ledger))
            .await?;
    if config.scan_dir_override.is_some() {
        result.analysis_sha = Some(target_commit.to_owned());
    }
    Ok(result)
}

/// Select one project profile from the tree this run reviews, before choosing
/// checks or writing profile-dependent artifacts. The ledger keeps an exact
/// target snapshot alive through both stages.
pub(crate) fn prepare_review_profile(
    config: &mut Config,
    ledger: &ledger::TaskLedger,
) -> Result<()> {
    match checks::review_substrate(config)? {
        checks::ReviewSubstrate::ExactTarget(target) => {
            let plan = checks::plan_check_run(config)?;
            config.refresh_profile_from_target(&target.commit_id)?;
            config.scan_dir_override = Some(plan.scan_dir);
            ledger.set_shared_snapshot(plan._snapshot);
        }
        checks::ReviewSubstrate::Ambient => {
            let repo_root = config.repo_root.clone();
            config.refresh_profile_from_tree(&repo_root)?;
        }
    }
    Ok(())
}

/// Main application context holding all state
pub struct App {
    pub config: Config,
    pub repo: git::Repository,
    pub(crate) start_time: Instant,
    /// The ONE machine-wide budget for this run, and the registry of the
    /// children it spawned.
    ///
    /// It lives here rather than inside `checks::run_all` because two callers
    /// need it and neither is that function: the checks stage and the artifact
    /// stage both put load on the same machine, so a governor scoped to one of
    /// them would be a budget per stage — the exact thing it exists to replace.
    /// The signal handler in `main` needs it too, and can only reach it through
    /// something that outlives the run future.
    governor: std::sync::Arc<governor::ResourceGovernor>,
    /// Selection intent belongs to this run, outside the exhaustive Config API.
    explicit_bases: bool,
    execution_repo: Option<std::sync::Arc<review_workspace::IndependentReview>>,
    /// What the checks stage had finished when a cancellation stopped the run
    /// before artifact generation. Shared with the review-workspace `App` a
    /// remote run executes in, and taken by `main` once the interrupt
    /// supervisor has stopped — after the run's process groups are gone.
    interrupted_checks: InterruptedChecksSlot,
    /// The per-command caps this run's check and test commands run under.
    /// Resolved from the command line by the caller (`with_command_caps`):
    /// only it knows whether a budget was asked for or is the default.
    command_caps: config::CommandCaps,
}

type InterruptedChecksSlot =
    std::sync::Arc<std::sync::Mutex<Option<artifacts::interrupted::PendingChecksEvidence>>>;

/// How long a stopped run may spend observing its caller once more before it
/// keeps its checks evidence. A stuck filesystem must not hold the exit.
const EVIDENCE_CALLER_OBSERVATION_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

impl App {
    fn should_emit_human_stdout(&self) -> bool {
        // Human progress is emitted only when neither machine mode is active:
        // --json keeps stdout machine-only (human progress would interleave with
        // the JSON payload and make stdout unparseable), and --quiet suppresses
        // the interactive banner/progress stream the CLI advertises it silences.
        !self.config.json && !self.config.quiet
    }

    /// Create new App instance from CLI arguments
    pub fn new(cli: &Cli) -> Result<Self> {
        let config = Config::from_cli(cli)?;
        Ok(Self::from_config(config)?
            .with_explicit_bases(!cli.bases.is_empty() || cli.pr.is_some())
            .with_command_caps(config::resolve_command_caps(cli)))
    }

    /// Create new App instance from Config
    pub fn from_config(config: Config) -> Result<Self> {
        let repo = git::Repository::open(&config.repo_root)?;
        let governor =
            std::sync::Arc::new(governor::ResourceGovernor::from_plan(config.resource_plan));

        Ok(Self {
            explicit_bases: config.pr_number.is_some(),
            config,
            repo,
            start_time: Instant::now(),
            governor,
            execution_repo: None,
            interrupted_checks: InterruptedChecksSlot::default(),
            command_caps: config::CommandCaps::Default,
        })
    }

    /// Preserve caller selection intent without changing the public Config shape.
    ///
    /// `from_config` retains its historical automatic classification: a Config
    /// alone cannot distinguish explicit bases from materialized CLI defaults.
    /// `new` records CLI intent; other callers can supply it with this builder.
    #[must_use]
    pub fn with_explicit_bases(mut self, explicit_bases: bool) -> Self {
        self.explicit_bases = explicit_bases;
        self
    }

    /// Run the check and test commands under `caps` instead of the default
    /// per-command caps (see [`config::CommandCaps`]).
    #[must_use]
    pub fn with_command_caps(mut self, caps: config::CommandCaps) -> Self {
        self.command_caps = caps;
        self
    }

    /// This run's resource governor, for a supervisor that has to cancel it.
    #[must_use]
    pub fn governor(&self) -> std::sync::Arc<governor::ResourceGovernor> {
        std::sync::Arc::clone(&self.governor)
    }

    /// The checks evidence a cancelled run left behind, if the cancellation
    /// landed after the checks stage began and before artifact generation.
    /// Taken once.
    pub fn take_interrupted_checks(&self) -> Option<artifacts::interrupted::PendingChecksEvidence> {
        self.interrupted_checks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Park `checks` for `main` when `error` is the run being cancelled, and
    /// return the error the run ends in.
    async fn park_interrupted_checks(
        &self,
        error: anyhow::Error,
        known: Option<checks::ChecksInterrupted>,
        ledger: &ledger::TaskLedger,
        run_config: &Config,
        target: &git::ResolvedRef,
    ) -> anyhow::Error {
        if !governor::is_cancellation(&error) || !self.governor.is_cancelled() {
            return error;
        }
        let (mut evidence, error) = match known {
            Some(evidence) => (evidence, error),
            None => match error.downcast::<checks::ChecksInterrupted>() {
                Ok(evidence) => (evidence, self.governor.cancellation_error()),
                Err(error) => return error,
            },
        };
        // A caller that drifted voids the finished results, whether the drift
        // surfaced while the checks settled, the guard latched it since, or the
        // checkout changed after the last observation (an edit during the
        // heuristics, say): the caller is observed once more before any result
        // is trusted. The observation is bounded, and one that does not finish
        // in time vouches for nothing.
        //
        // Only a deadline keeps the evidence (`main` writes it for exit 3 and
        // drops it for Ctrl-C), so only a deadline pays for the observation:
        // Ctrl-C still exits at once, on the drift the guard already latched.
        let deadline = matches!(
            self.governor.cancel_reason(),
            Some(governor::CancelReason::Deadline { .. })
        );
        if evidence.caller_drift.is_none() && !deadline {
            evidence.caller_drift = ledger
                .ensure_caller_valid()
                .err()
                .map(|drift| format!("{drift:#}"));
        } else if evidence.caller_drift.is_none() {
            let observed = tokio::time::timeout(
                EVIDENCE_CALLER_OBSERVATION_LIMIT,
                ledger.verify_caller("before-interrupted-evidence", None),
            )
            .await;
            let drift = match observed {
                Ok(Ok(())) => None,
                Ok(Err(drift)) => Some(format!("{drift:#}")),
                Err(_) => Some(format!(
                    "caller observation before keeping the evidence did not finish within {}s",
                    EVIDENCE_CALLER_OBSERVATION_LIMIT.as_secs()
                )),
            };
            evidence.caller_drift = drift;
        }
        // A planning layer may have translated a command timeout into a
        // workspace error. Use the captured log independently of its wording.
        for check in &evidence.finished {
            if check.status == checks::CheckStatus::Error
                && let Some(partial) = ledger.partial_output(&check.name)
            {
                evidence
                    .partial_outputs
                    .entry(check.name.clone())
                    .or_insert(partial);
            }
        }
        *self
            .interrupted_checks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(artifacts::interrupted::PendingChecksEvidence::new(
                run_config.clone(),
                target.commit_id.clone(),
                self.governor.stage_label(),
                evidence,
            ));
        error
    }

    /// End the run here if a cancel has been asked for.
    ///
    /// The checks stage notices cancellation on its own — it has a `select!` arm
    /// for it — but it is one stage of several, and a cancel that lands anywhere
    /// else used to be ignored completely: the heuristics ran, the artifact
    /// stage wrote a pack whose context commands were all recorded `cancelled`,
    /// and `main` then computed an exit code from the verdict in it. The
    /// operator asked the run to stop and was handed an ACCEPT.
    ///
    /// So the contract is absolute, and this is what enforces it between the
    /// stages: a run in which cancellation was requested NEVER ends in a
    /// verdict. It ends in [`governor::Cancelled`], which `main` turns into
    /// [`governor::CANCELLED_EXIT_CODE`]. A partial pack may survive on disk —
    /// it is evidence of what got done — but nothing claims a verdict from it.
    fn ensure_not_cancelled(&self) -> Result<()> {
        if self.governor.is_cancelled() {
            return Err(governor::Cancelled.into());
        }
        Ok(())
    }

    /// Whether this run requests an independently owned review repository.
    pub(crate) fn remote_review_requested(&self) -> bool {
        self.config.remote_mode || self.config.remote_only || self.config.pr_number.is_some()
    }

    /// Plan a remote run within its governed blocking phase.
    pub(crate) fn independent_review(&self) -> Result<Option<Self>> {
        if self.execution_repo.is_some() || !self.remote_review_requested() {
            return Ok(None);
        }
        self.ensure_not_cancelled()?;
        let workspace =
            std::sync::Arc::new(review_workspace::IndependentReview::create(&self.config)?);
        self.review_in_workspace(workspace).map(Some)
    }

    pub(crate) fn prepare_refs(&self) -> Result<()> {
        if let Some(workspace) = &self.execution_repo {
            anyhow::ensure!(
                !self.config.do_fetch || !workspace.origin_present || workspace.transport.is_some(),
                "retained remote review was created without fetch; start a new review to enable fetch"
            );
        }
        self.repo.prepare_refs_with_transport(
            &self.config,
            self.execution_repo
                .as_ref()
                .and_then(|workspace| workspace.transport.as_ref()),
        )
    }

    pub(crate) fn review_in_workspace(
        &self,
        workspace: std::sync::Arc<review_workspace::IndependentReview>,
    ) -> Result<Self> {
        self.ensure_not_cancelled()?;
        anyhow::ensure!(
            std::fs::canonicalize(&self.config.repo_root)? == workspace.caller_root,
            "retained review workspace belongs to a different caller"
        );
        let config = workspace.config(&self.config)?;
        let repo = git::Repository::open(&config.repo_root)?;
        Ok(Self {
            config,
            repo,
            start_time: self.start_time,
            governor: std::sync::Arc::clone(&self.governor),
            explicit_bases: self.explicit_bases,
            execution_repo: Some(workspace),
            interrupted_checks: std::sync::Arc::clone(&self.interrupted_checks),
            command_caps: self.command_caps,
        })
    }

    /// Audit the invocation checkout separately from the execution guard.
    /// Each run/watch iteration takes this observation before checks; it is
    /// metadata, never a baseline against which foreign edits can fail the run.
    pub(crate) fn operator_worktree_provenance(&self) -> artifacts::WorktreeProvenance {
        let caller = self
            .execution_repo
            .as_ref()
            .map_or(self.config.repo_root.as_path(), |workspace| {
                workspace.caller_root.as_path()
            });
        artifacts::capture_worktree_provenance(caller)
    }

    /// Run the PR review process
    pub async fn run(&self) -> Result<output::Report> {
        let execution = run_headless_sync_stage(&self.governor, || self.independent_review())?;
        match execution {
            Some(app) => app.run_inner().await,
            None => self.run_inner().await,
        }
    }

    async fn run_inner(&self) -> Result<output::Report> {
        use colored::Colorize;
        // The governor may already be closed before the run starts a single
        // stage — `--watch` shares one across iterations, and a cancel can land
        // between `App` construction and here. Asked first so the run does no
        // work it has already been told to abandon.
        self.ensure_not_cancelled()?;
        let emit_human_stdout = self.should_emit_human_stdout();

        if emit_human_stdout {
            println!(
                "{}",
                "=== prview - PR Review & Artifact Generator ==="
                    .cyan()
                    .bold()
            );
            println!();
        }

        // 1-2. Refresh and resolve refs. These operations are synchronous and
        // libgit2-backed; on a one-worker runtime they must yield the worker to
        // the separately spawned Ctrl-C supervisor just like the TUI sync phase.
        let (worktree, target, bases, diff_bases) =
            run_headless_sync_stage(&self.governor, || {
                self.ensure_not_cancelled()?;
                // Capture source provenance only after the run-wide Ctrl-C scope is
                // installed. `git2::statuses` can block on a large worktree, and
                // doing it in `from_config` starved a one-worker runtime before its
                // interrupt supervisor had ever been polled. This remains the first
                // tree read of the run, before ref refresh, checks, or artifacts.
                let worktree = self.operator_worktree_provenance();
                self.ensure_not_cancelled()?;
                self.prepare_refs()?;
                self.ensure_not_cancelled()?;

                let target = self.repo.resolve_target(&self.config)?;
                let bases = if self.config.current_only {
                    Vec::new()
                } else {
                    self.repo.resolve_bases(&self.config)?
                };
                // Capture the effective comparison before update reuse as well as
                // diff generation: exact and merge-base modes can share both tips.
                let diff_bases = self.repo.resolve_diff_bases(&self.config, &target, &bases);
                self.ensure_not_cancelled()?;
                Ok((worktree, target, bases, diff_bases))
            })?;
        self.ensure_not_cancelled()?;

        // 3. Check for update mode
        self.ensure_not_cancelled()?;
        if self.config.update_mode
            && let Some(prev_run) = self.find_previous_run()?
            && let Some(report) =
                self.reuse_unchanged_run(&target, &bases, &diff_bases, prev_run, emit_human_stdout)?
        {
            return Ok(report);
        }

        // 4. Generate diffs
        let diffs = run_headless_sync_stage(&self.governor, || {
            self.repo
                .generate_diffs(&target, &diff_bases, self.config.quiet)
        })?;
        self.ensure_not_cancelled()?;

        // 5. Run checks (reduced set in update mode).
        // The ledger is the run's record of what work was considered and how it
        // resolved. It also OWNS the run's shared target snapshot, so it must
        // outlive artifact generation (step 7), which reads that snapshot.
        let ledger = ledger::TaskLedger::new().with_explicit_bases(
            self.config
                .bases_were_explicitly_selected(self.explicit_bases),
        );
        ledger.retain_execution_repo(self.execution_repo.clone());
        let mut run_config = self.config.clone();
        run_config.pinned_target = Some(target.clone());
        // Profile detection at CLI startup sees the operator checkout. An
        // exact review instead selects its checks and describes its pack from
        // the same pinned target tree that the checks will consume.
        run_headless_sync_stage(&self.governor, || {
            prepare_review_profile(&mut run_config, &ledger)
        })?;
        if emit_human_stdout {
            output::print_config(&run_config, &target, &bases);
        }
        let mut check_config = run_config.clone();
        // Pin the BASE alongside the target. Step 4 already resolved the review
        // range once; handing checks only the target would let a check that needs
        // a base range re-read a symbolic base ref that has since advanced (a
        // merge of this branch into `main` mid-run makes the re-derived
        // merge-base equal the target), so the scanner would see an empty delta
        // while the pack diff is non-empty. One captured range, one truth.
        check_config.pinned_diff_bases = Some(diff_bases.clone());
        // The change the test-scope decision reads, captured from the SAME
        // pinned range the pack diff used so the two cannot describe different
        // changes. `single_base` is false as soon as the run has more than one
        // base: a selection drawn from the union of several review ranges
        // cannot be pinned to any of them — the same reason Semgrep drops to a
        // full scan there.
        // The other half of what the scope decision needs: whether the tree the
        // checks may end up reading is the operator's own, and whether it is
        // clean. Frozen before the run like every other provenance fact, so a
        // file written during the run cannot retroactively change the decision.
        check_config.operator_worktree_clean = worktree.clean;
        check_config.changed_paths = run_headless_sync_stage(&self.governor, || {
            Ok(diff_bases
                .first()
                .and_then(|base| self.repo.changed_paths(base, &target).ok())
                .map(|paths| checks::scope::ChangeSet::new(paths, diff_bases.len() == 1)))
        })?;
        self.ensure_not_cancelled()?;
        // An explicit --output-dir the pack writer will refuse must fail the run
        // now, before the checks spend an hour, not when the pack is written.
        if let Some(out_dir) = self.config.explicit_output_dir()? {
            artifacts::validate_explicit_output_dir(&out_dir)?;
        }
        // Where the run is, for an interrupt that has to say where it landed.
        // A deadline in the checks or the heuristics leaves incomplete evidence
        // of the checks that finished; one in artifact generation leaves a
        // pack marked incomplete.
        self.governor.enter_stage(governor::RunStage::Checks);
        let checks_outcome = if self.config.update_mode {
            // In update mode, skip heavy checks UNLESS user explicitly forced them
            // via --with-tests or --with-security (respect user intent over preset)
            let mut update_config = check_config.clone();
            let any_skipped = !self.config.run_tests || !self.config.run_security;
            if !self.config.run_tests {
                // Only disable if not already force-enabled by --with-tests
                update_config.run_tests = false;
            }
            update_config.run_bundle = false;
            if !self.config.run_security {
                update_config.run_security = false;
            }
            if emit_human_stdout && any_skipped {
                println!("{}", "  Skipping heavy checks (--update mode)".yellow());
            }
            checks::with_command_caps(
                self.command_caps,
                checks::run_all(&update_config, &ledger, &self.governor),
            )
            .await
        } else {
            checks::with_command_caps(
                self.command_caps,
                checks::run_all(&check_config, &ledger, &self.governor),
            )
            .await
        };
        // A deadline that stops the checks keeps what they finished: the
        // stage's cancellation carries it, and `main` writes it once the
        // supervisor has killed what was still running.
        let (check_results, skipped_checks) = match checks_outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                return Err(self
                    .park_interrupted_checks(error, None, &ledger, &run_config, &target)
                    .await);
            }
        };
        // The test scope as the CHECKS saw it. Decided inside `run_all`, at the
        // first point where the tree they read is known, and parked on the
        // ledger because the config it was installed on died with that frame.
        // Re-deriving it here would be a second computation of a decision the
        // commands have already acted on, and a second computation is a second
        // answer.
        let run_scope = ledger.test_scope();

        // 6. Run heuristics (loctree-suite)
        // In remote/remote-only mode, use git snapshots for deterministic analysis.
        // Feed the SAME merge-base range the artifact diff uses (`diff_bases`), not
        // the raw base tips: when the base branch has advanced with unrelated work,
        // snapshotting the tip would compute the regression delta against base-only
        // files the patch excludes, fabricating regressions/caveats. All signals
        // must share one range.
        //
        // Every check has finished by now. A cancel from here to artifact
        // generation — including one that arrived while nothing was running: a
        // run whose gates all replayed from the cache never builds the
        // dispatcher's `select!` loop at all — must not lose them either.
        let heuristics_outcome = async {
            self.ensure_not_cancelled()?;
            self.governor.enter_heuristics();
            let heuristics_result = if self.config.remote_mode || self.config.remote_only {
                self.run_heuristics_with_snapshots(&run_config, &target, &diff_bases, &ledger)
                    .await?
            } else {
                run_local_heuristics(&run_config, &target.commit_id, &ledger).await?
            };
            // This is the last cancellation check before artifact generation
            // takes responsibility for marking an incomplete run. Keep it
            // inside the path that preserves the completed checks.
            self.ensure_not_cancelled()?;
            self.governor.enter_stage(governor::RunStage::Artifacts);
            Ok::<_, anyhow::Error>(heuristics_result)
        }
        .await;
        let heuristics_result = match heuristics_outcome {
            Ok(result) => result,
            Err(error) => {
                let finished = checks::ChecksInterrupted {
                    finished: check_results,
                    interrupted: Vec::new(),
                    not_started: Vec::new(),
                    skipped: skipped_checks,
                    partial_outputs: std::collections::BTreeMap::new(),
                    settle_error: None,
                    caller_drift: None,
                };
                return Err(self
                    .park_interrupted_checks(error, Some(finished), &ledger, &run_config, &target)
                    .await);
            }
        };

        // 7. Generate artifacts. The ledger is still alive here, and with it the
        // run's shared target snapshot — that is what lets the context
        // generators read the reviewed tree instead of the local checkout.
        //
        // `blocking_stage`: everything below is synchronous and does not yield
        // for as long as it runs, so the runtime is told to keep a thread free
        // for the interrupt supervisor.
        let artifacts_dir = governor::blocking_stage(|| {
            artifacts::generate(artifacts::GenerateInput {
                config: &run_config,
                ledger: &ledger,
                scope: run_scope.as_ref(),
                diffs: &diffs,
                checks: &check_results,
                heuristics: Some(&heuristics_result),
                resolved_target: &target,
                resolved_bases: &bases,
                run_start: self.start_time,
                skipped_checks,
                worktree_clean: worktree.clean,
                worktree_status_digest: worktree.status_digest.clone(),
                worktree_dirty_paths: worktree.dirty_paths.clone(),
                worktree_head_sha: worktree.head_sha.clone(),
                governor: &self.governor,
            })
        })?;
        // `generate` owns the publication commit boundary. Before that point a
        // cancel returns Err with INCOMPLETE and no advertisement; after the
        // durable latest+index commit the run is completed and a late signal
        // must not retroactively relabel its published verdict as cancelled.

        // 8. Build report
        let report = output::Report {
            target: target.name.clone(),
            bases: bases.iter().map(|b| b.name.clone()).collect(),
            diffs,
            checks: check_results,
            heuristics: Some(heuristics_result),
            artifacts_dir,
            duration: self.start_time.elapsed(),
            unchanged: false,
        };

        if emit_human_stdout {
            output::print_summary(&report);
        }

        Ok(report)
    }

    /// Run heuristics using git archive snapshots for deterministic results.
    ///
    /// Creates temporary snapshots of target (and optionally base) commits,
    /// runs heuristics against extracted trees instead of the working directory,
    /// and computes regression delta when both snapshots are available.
    pub(crate) async fn run_heuristics_with_snapshots(
        &self,
        run_config: &Config,
        target: &git::ResolvedRef,
        bases: &[git::ResolvedRef],
        ledger: &ledger::TaskLedger,
    ) -> Result<heuristics::HeuristicsResult> {
        if !run_config.run_heuristics {
            return Ok(heuristics::HeuristicsResult::default());
        }

        use colored::Colorize;
        let emit = self.should_emit_human_stdout();
        // Clone config so &self is not held across async await points,
        // keeping the future Send-compatible for tokio::spawn in TUI mode.
        let config = run_config.clone();

        // 1. Create target snapshot (required — fallback to cwd on failure)
        let target_snap = match run_headless_sync_stage(&self.governor, || {
            self.ensure_not_cancelled()?;
            self.repo.create_snapshot(&target.commit_id)
        }) {
            Ok(snap) => {
                if emit {
                    println!(
                        "  {} Snapshot (target): {} → {}",
                        "ℹ".blue(),
                        git::short_sha(&target.commit_id),
                        snap.path.display()
                    );
                }
                Some(snap)
            }
            Err(e) if governor::is_cancellation(&e) => return Err(e),
            Err(e) => {
                if emit {
                    eprintln!(
                        "  {} Snapshot failed for target {}: {} — falling back to working tree",
                        "⚠".yellow(),
                        git::short_sha(&target.commit_id),
                        e
                    );
                }
                None
            }
        };

        let analysis_root = target_snap.as_ref().map(|s| s.path.as_path());

        // 2. Run heuristics on target. `run_all` records the analysis-root
        //    provenance itself (see heuristics::run_all); the commit that root
        //    materialises is read off the snapshot here, since only this scope
        //    holds it.
        let mut result =
            heuristics::run_with_diagnostics(&config, analysis_root, Some(ledger)).await?;
        result.analysis_sha = target_snap.as_ref().map(|snap| snap.sha.clone());

        // 3. Try base snapshot for regression detection in heavier modes only.
        if should_compute_snapshot_regression(run_config)
            && let Some(base) = bases.first()
        {
            match run_headless_sync_stage(&self.governor, || {
                self.ensure_not_cancelled()?;
                // Archive extraction can succeed with bytes that require an
                // unsupported checkout conversion. Prove availability before
                // the archive can run filters or Loctree can count a subset.
                let checkout = git::create_worktree_snapshot(self.repo.path(), &base.commit_id)?;
                git::WorktreeSnapshot::ensure_checkout_complete(&checkout.worktree_path)?;
                // The proof names an immutable commit. Retaining its checkout
                // cannot strengthen that proof while the same commit is archived.
                drop(checkout);
                self.ensure_not_cancelled()?;
                self.repo.create_snapshot(&base.commit_id)
            }) {
                Ok(base_snap) => {
                    if emit {
                        println!(
                            "  {} Snapshot (base): {} → {}",
                            "ℹ".blue(),
                            git::short_sha(&base.commit_id),
                            base_snap.path.display()
                        );
                    }

                    match heuristics::run_all(&config, Some(&base_snap.path)).await {
                        Ok(base_result) => {
                            match heuristics::compute_delta_checked(
                                &base_result,
                                &result,
                                &base.commit_id,
                                &target.commit_id,
                            ) {
                                Some(regression) => {
                                    if emit {
                                        let symbol = if regression.regression_detected {
                                            "⚠".yellow()
                                        } else if regression.improvement_detected {
                                            "✓".green()
                                        } else {
                                            "─".dimmed()
                                        };
                                        println!(
                                            "  {} Regression: dead_exports={:+}, cycles={:+}, unused_symbols={:+}",
                                            symbol,
                                            regression.dead_exports_delta,
                                            regression.cycles_delta,
                                            regression.unused_symbols_delta(),
                                        );
                                    }

                                    result.regression = Some(regression);
                                }
                                None => {
                                    // Loctree was blind on at least one side — no
                                    // honest delta exists, so emit no regression
                                    // rather than a fabricated one.
                                    if emit {
                                        println!(
                                            "  {} Regression: loctree signal unavailable — skipped",
                                            "○".dimmed(),
                                        );
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            if emit {
                                eprintln!(
                                    "  {} Base heuristics failed: {} — skipping regression",
                                    "⚠".yellow(),
                                    e
                                );
                            }
                        }
                    }
                    // base_snap dropped here → auto-cleanup
                }
                Err(e) if governor::is_cancellation(&e) => return Err(e),
                Err(e) => {
                    if emit {
                        eprintln!(
                            "  {} Snapshot failed for base {}: {} — skipping regression",
                            "⚠".yellow(),
                            git::short_sha(&base.commit_id),
                            e
                        );
                    }
                }
            }
        }

        // target_snap dropped here → auto-cleanup
        Ok(result)
    }

    /// Run in watch mode - monitor changes and regenerate
    pub async fn run_watch(&self) -> Result<()> {
        use colored::Colorize;
        use std::time::Duration;

        let emit_human_stdout = self.should_emit_human_stdout();
        let mut last_hash = String::new();

        if emit_human_stdout {
            println!("{}", "=== prview Watch Mode ===".cyan().bold());
            println!("{} Monitoring for changes (Ctrl+C to stop)...", "ℹ".blue());
            println!();
        }

        self.run_watch_iteration(&mut last_hash, emit_human_stdout)
            .await?;

        match self.init_repo_watcher() {
            Ok((_watcher, mut receiver)) => {
                if emit_human_stdout {
                    println!(
                        "{} Filesystem watcher active (hash fallback every 30s)",
                        "ℹ".blue()
                    );
                }

                let debounce_window = Duration::from_millis(350);
                let fallback_interval = Duration::from_secs(30);

                loop {
                    tokio::select! {
                        biased;

                        // A cancelled watcher has nothing left to run. One
                        // governor is shared by every iteration and closing it
                        // is one-way, so without this arm the first Ctrl-C left
                        // the watcher alive on a budget that could never grant
                        // work again: each later edit produced a pack with an
                        // empty context stage and printed "Regenerated
                        // artifacts" over it, until the operator interrupted a
                        // second time. Biased so the cancel wins a race with an
                        // edit that landed at the same moment.
                        () = self.governor.cancelled() => {
                            return Err(governor::Cancelled.into());
                        }

                        maybe_signal = receiver.recv() => match maybe_signal {
                            Some(WatchSignal::FilesChanged) => {
                                tokio::time::sleep(debounce_window).await;
                                self.drain_watch_queue(&mut receiver, emit_human_stdout);
                                self.run_watch_iteration(&mut last_hash, emit_human_stdout).await?;
                            }
                            Some(WatchSignal::WatchError(err)) => {
                                if emit_human_stdout {
                                    eprintln!(
                                        "{} Watcher error: {} — checking repo state anyway",
                                        "⚠".yellow(),
                                        err
                                    );
                                }
                                self.run_watch_iteration(&mut last_hash, emit_human_stdout).await?;
                            }
                            None => {
                                if emit_human_stdout {
                                    eprintln!(
                                        "{} Watcher channel closed — falling back to 5s polling",
                                        "⚠".yellow()
                                    );
                                }
                                return self
                                    .run_watch_polling(
                                        &mut last_hash,
                                        Duration::from_secs(5),
                                        emit_human_stdout,
                                    )
                                    .await;
                            }
                        },
                        _ = tokio::time::sleep(fallback_interval) => {
                            self.run_watch_iteration(&mut last_hash, emit_human_stdout).await?;
                        }
                    }
                }
            }
            Err(err) => {
                if emit_human_stdout {
                    eprintln!(
                        "{} Filesystem watcher unavailable: {} — falling back to 5s polling",
                        "⚠".yellow(),
                        err
                    );
                }
                self.run_watch_polling(&mut last_hash, Duration::from_secs(5), emit_human_stdout)
                    .await
            }
        }
    }

    /// Quick run for watch mode (skip heavy checks)
    async fn run_quick(&self) -> Result<output::Report> {
        self.run_quick_with_sync_probe(|| {}).await
    }

    async fn run_quick_with_sync_probe(&self, sync_probe: impl FnOnce()) -> Result<output::Report> {
        let execution = run_headless_sync_stage(&self.governor, || self.independent_review())?;
        match execution {
            Some(app) => app.run_quick_inner(sync_probe).await,
            None => self.run_quick_inner(sync_probe).await,
        }
    }

    async fn run_quick_inner(&self, sync_probe: impl FnOnce()) -> Result<output::Report> {
        let run_started_at = Instant::now();
        // `--watch` reuses one governor across every iteration, and closing it is
        // one-way, so a cancelled watcher must not start another pack.
        self.ensure_not_cancelled()?;
        // `--watch` builds ONE App and then produces a pack per detected edit,
        // so the state frozen at construction describes the tree as it was when
        // the watcher started — by definition not the tree that just changed.
        // Each iteration is its own run and freezes its own worktree state, at
        // the start of that run and before this pack is written.
        let (worktree, target, bases, diffs) = run_headless_sync_stage(&self.governor, || {
            sync_probe();
            self.ensure_not_cancelled()?;
            let worktree = self.operator_worktree_provenance();
            let target = self.repo.resolve_target(&self.config)?;
            let bases = if self.config.current_only {
                Vec::new()
            } else {
                self.repo.resolve_bases(&self.config)?
            };
            self.ensure_not_cancelled()?;
            let diff_bases = self.repo.resolve_diff_bases(&self.config, &target, &bases);
            let diffs = self
                .repo
                .generate_diffs(&target, &diff_bases, self.config.quiet)?;
            self.ensure_not_cancelled()?;
            Ok((worktree, target, bases, diffs))
        })?;

        // Quick mode skips checks and heuristics, but profile-dependent context
        // still needs the reviewed tree. An exact target keeps its snapshot in
        // the ledger through artifact generation; an ambient watch iteration
        // reads the live working tree it is watching.
        let ledger = ledger::TaskLedger::new().with_explicit_bases(
            self.config
                .bases_were_explicitly_selected(self.explicit_bases),
        );
        ledger.retain_execution_repo(self.execution_repo.clone());
        let mut run_config = self.config.clone();
        run_config.pinned_target = Some(target.clone());
        run_headless_sync_stage(&self.governor, || {
            prepare_review_profile(&mut run_config, &ledger)
        })?;
        let artifacts_dir = governor::blocking_stage(|| {
            artifacts::generate(artifacts::GenerateInput {
                config: &run_config,
                ledger: &ledger,
                // `--watch`/quick runs no checks at all, so there is no test
                // scope to decide and nothing to report one on.
                scope: None,
                diffs: &diffs,
                checks: &[],
                heuristics: None,
                resolved_target: &target,
                resolved_bases: &bases,
                run_start: run_started_at,
                skipped_checks: vec![],
                worktree_clean: worktree.clean,
                worktree_status_digest: worktree.status_digest.clone(),
                worktree_dirty_paths: worktree.dirty_paths.clone(),
                worktree_head_sha: worktree.head_sha.clone(),
                governor: &self.governor,
            })
        })?;
        Ok(output::Report {
            target: target.name.clone(),
            bases: bases.iter().map(|b| b.name.clone()).collect(),
            diffs,
            checks: vec![],
            heuristics: None,
            artifacts_dir,
            duration: run_started_at.elapsed(),
            unchanged: false,
        })
    }

    fn get_repo_state_hash(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        let repo = git2::Repository::discover(&self.config.repo_root)?;
        let head = repo.head()?.peel_to_commit()?.id().to_string();
        let mut options = git2::StatusOptions::new();
        options.include_untracked(true).recurse_untracked_dirs(true);
        let statuses = repo.statuses(Some(&mut options))?;
        let mut hasher = Sha256::new();
        for entry in statuses.iter() {
            hasher.update(entry.path_bytes());
            hasher.update(entry.status().bits().to_le_bytes());
        }
        let tree = repo.head()?.peel_to_tree()?;
        let diff = repo.diff_tree_to_workdir_with_index(Some(&tree), None)?;
        diff.print(git2::DiffFormat::Patch, |_, _, line| {
            hasher.update(line.content());
            true
        })?;
        Ok(format!("{}:{:x}", head, hasher.finalize()))
    }

    async fn run_watch_iteration(
        &self,
        last_hash: &mut String,
        emit_human_stdout: bool,
    ) -> Result<()> {
        use colored::Colorize;

        // Asked before the change is even measured: a cancelled watcher is over,
        // and reading the repo state for it would only delay saying so.
        self.ensure_not_cancelled()?;

        let current_hash = run_headless_sync_stage(&self.governor, || {
            self.ensure_not_cancelled()?;
            self.get_repo_state_hash()
        })?;
        if current_hash == *last_hash {
            return Ok(());
        }

        if emit_human_stdout {
            println!(
                "\n{} Change detected at {}",
                "→".yellow(),
                chrono::Local::now().format("%H:%M:%S")
            );
        }

        match self.run_quick().await {
            Ok(_) => {
                if emit_human_stdout {
                    println!("{} Regenerated artifacts", "✓".green());
                }
            }
            // A cancelled run is not a failed iteration — it is the end of the
            // watch, and the only thing that can end it. Reporting it as an
            // ordinary error and carrying on is what kept `--watch` running
            // after the first Ctrl-C.
            Err(e) if governor::is_cancellation(&e) => return Err(e),
            Err(e) => {
                if emit_human_stdout {
                    println!("{} Error: {}", "✗".red(), e);
                }
            }
        }

        *last_hash = match run_headless_sync_stage(&self.governor, || {
            self.ensure_not_cancelled()?;
            self.get_repo_state_hash()
        }) {
            Ok(hash) => hash,
            Err(error) if governor::is_cancellation(&error) => return Err(error),
            Err(_) => current_hash,
        };

        if emit_human_stdout {
            println!("\n{} Waiting for changes...", "ℹ".blue());
        }

        Ok(())
    }

    async fn run_watch_polling(
        &self,
        last_hash: &mut String,
        interval: std::time::Duration,
        emit_human_stdout: bool,
    ) -> Result<()> {
        loop {
            tokio::select! {
                biased;

                // Same reason as the watcher loop above: a cancel must end the
                // polling fallback too, not wait out its next interval.
                () = self.governor.cancelled() => {
                    return Err(governor::Cancelled.into());
                }

                () = tokio::time::sleep(interval) => {}
            }
            self.run_watch_iteration(last_hash, emit_human_stdout)
                .await?;
        }
    }

    fn init_repo_watcher(
        &self,
    ) -> Result<(
        notify::RecommendedWatcher,
        tokio::sync::mpsc::UnboundedReceiver<WatchSignal>,
    )> {
        use notify::{RecursiveMode, Watcher};

        let repo_root = self.config.repo_root.clone();
        let ignored_output_dir = self
            .config
            .output_dir
            .as_ref()
            .filter(|dir| dir.starts_with(&repo_root))
            .cloned();

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let event_sender = sender.clone();

        let mut watcher = notify::recommended_watcher(
            move |result: notify::Result<notify::Event>| match result {
                Ok(event) => {
                    if should_ignore_watch_event(&repo_root, ignored_output_dir.as_deref(), &event)
                    {
                        return;
                    }
                    let _ = event_sender.send(WatchSignal::FilesChanged);
                }
                Err(err) => {
                    let _ = sender.send(WatchSignal::WatchError(err.to_string()));
                }
            },
        )?;

        watcher.watch(&self.config.repo_root, RecursiveMode::Recursive)?;
        Ok((watcher, receiver))
    }

    fn drain_watch_queue(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<WatchSignal>,
        emit_human_stdout: bool,
    ) {
        use colored::Colorize;

        while let Ok(signal) = receiver.try_recv() {
            if let WatchSignal::WatchError(err) = signal
                && emit_human_stdout
            {
                eprintln!("{} Watcher error: {}", "⚠".yellow(), err);
            }
        }
    }

    /// The `--update` short circuit: when HEAD has not moved since `prev_run`,
    /// hand that pack back instead of building a new one.
    ///
    /// `Ok(None)` means the previous run is stale and the caller should go on to
    /// review incrementally.
    ///
    /// This is the one early return in [`App::run`] that reaches `main` with a
    /// report without passing a single `ensure_not_cancelled` — every other gate
    /// sits after the checks stage. `prepare_refs` now registers `git fetch`
    /// with the run governor so cancel can stop it, but a Ctrl-C that lands
    /// after fetch already returned on a repo with no new commits used to print
    /// "^C stopping..." and then reuse the previous pack, and `main` computed an
    /// ACCEPT or a BLOCK from it. The gate below is what makes the contract hold
    /// here too: a run in which cancellation was requested never ends in a
    /// verdict, not even one it is only quoting from last time.
    ///
    /// Split out of `run` so the seam can be driven with a fabricated previous
    /// run: `find_previous_run` resolves through `PRVIEW_HOME`, and a library
    /// test must not reach the operator's real one.
    fn reuse_unchanged_run(
        &self,
        target: &git::ResolvedRef,
        bases: &[git::ResolvedRef],
        diff_bases: &[git::ResolvedRef],
        prev_run: std::path::PathBuf,
        emit_human_stdout: bool,
    ) -> Result<Option<output::Report>> {
        use colored::Colorize;

        // A previous execution never supplies this invocation's consent or
        // substitutes its successful results for today's NOT_RUN evidence.
        if !self.config.allow_project_execution {
            return Ok(None);
        }

        self.ensure_not_cancelled()?;
        // New packs record comparison coverage. Reuse may not carry an
        // explicit self-diff assessment into an automatic/current-only run, or
        // an automatic PASS into a different requested comparison.
        let explicit_self_diff = !self.config.current_only
            && self
                .config
                .bases_were_explicitly_selected(self.explicit_bases)
            && bases.iter().any(|base| base.commit_id == target.commit_id);
        let read_json = |path: &str| {
            crate::paths::read_to_string_within(&prev_run, std::path::Path::new(path))
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        };
        let (Some(previous_report), Some(previous_run)) =
            (read_json("report.json"), read_json("00_summary/RUN.json"))
        else {
            return Ok(None);
        };
        if previous_run["project_execution"]["allowed"].as_bool() != Some(true) {
            // Opting in after an inert run must actually run the requested
            // checks. Legacy packs have no consent evidence either.
            return Ok(None);
        }

        // A matching commit can still have an obsolete source/test pairing
        // and a different review signal. Recompute once under the new rules.
        if previous_report["regression"]["tests"]["metric_fingerprint"].as_str()
            != Some(crate::regression::tests::COVERAGE_METRIC_FINGERPRINT)
        {
            return Ok(None);
        }

        // The same commits can be reviewed for a different PR. RUN records the
        // original number and URL separately even when report.meta.pr is absent
        // (for example, --pr-url without --pr). A display label alone can be
        // ambiguous. Require the modern PR and risk contract before reuse.
        let expected_url = artifacts::sanitize_pr_url(self.config.pr_url.as_deref());
        let expected_display =
            artifacts::pr_display(self.config.pr_number, self.config.pr_url.as_deref());
        let meta = &previous_report["meta"];
        let matching_pr = match self.config.pr_number {
            Some(number) => {
                meta["pr"]["number"].as_u64() == Some(number)
                    && meta["pr"]["url"] == serde_json::json!(expected_url)
            }
            None => meta["pr"].is_null(),
        };
        let risk = &previous_report["quality"]["risk_heatmap"];
        if !matching_pr
            || meta["repo"]["full_name"].as_str() != self.config.gh_repo.as_deref()
            || previous_run["repo"]["gh_repo"].as_str().unwrap_or("")
                != self.config.gh_repo.as_deref().unwrap_or("")
            || previous_run["repo"].get("pr_number")
                != Some(&serde_json::json!(self.config.pr_number))
            || previous_run["repo"]["pr_url"].as_str() != Some(expected_url.unwrap_or(""))
            || meta["pr_display"].as_str() != Some(expected_display.as_str())
            || meta["pr_status"].as_str() != Some(artifacts::pr_identity_status(&self.config))
            || risk["risk_level"].as_str().is_none()
            || risk["summary"].as_str().is_none()
            || risk["fully_assessed"].as_bool().is_none()
        {
            return Ok(None);
        }

        let previous_range = previous_report.get("review_range");
        if let Some(range) = previous_range {
            let same_modes = range["current_only"].as_bool() == Some(self.config.current_only)
                && range["explicit_bases"].as_bool()
                    == Some(
                        self.config
                            .bases_were_explicitly_selected(self.explicit_bases),
                    );
            let same_bases = range["comparisons"].as_array().is_some_and(|comparisons| {
                comparisons.len() == bases.len()
                    && diff_bases.len() == bases.len()
                    && comparisons.iter().zip(bases.iter().zip(diff_bases)).all(
                        |(previous, (base, diff_base))| {
                            previous["base"].as_str() == Some(base.name.as_str())
                                && previous["requested_base_sha"].as_str()
                                    == Some(base.commit_id.as_str())
                                && previous["effective_base_sha"].as_str()
                                    == Some(diff_base.commit_id.as_str())
                                && previous["target_sha"].as_str()
                                    == Some(target.commit_id.as_str())
                        },
                    )
            });
            if !same_modes || !same_bases {
                return Ok(None);
            }
        }
        // An identical modern self-diff already records the required caveat.
        // CLI verdicts come from MERGE_GATE, so report-only coverage cannot
        // authorize a legacy PASS or an inconsistent copied pack.
        if explicit_self_diff {
            let (Some(range), Some(gate), Some(provenance)) = (
                previous_range,
                read_json("00_summary/MERGE_GATE.json"),
                read_json("00_summary/PROVENANCE.json"),
            ) else {
                return Ok(None);
            };
            let decision = &gate["decision"];
            let verdict = decision["verdict"].as_str();
            let disposition = decision["enforcement_disposition"].as_str();
            let covers_self = range["comparisons"].as_array().is_some_and(|comparisons| {
                comparisons
                    .iter()
                    .zip(bases)
                    .filter(|(_, base)| base.commit_id == target.commit_id)
                    .all(|(comparison, base)| {
                        comparison["status"].as_str() == Some("self_diff")
                            && decision["review_caveats"]
                                .as_array()
                                .is_some_and(|caveats| {
                                    let prefix = format!(
                                        "No change reviewed against '{}' ({}): self_diff;",
                                        base.name, target.commit_id
                                    );
                                    caveats.iter().any(|caveat| {
                                        caveat
                                            .as_str()
                                            .is_some_and(|text| text.starts_with(&prefix))
                                    })
                                })
                    })
            });
            if !matches!(
                (verdict, disposition),
                (Some("CONDITIONAL"), Some("review_required")) | (Some("BLOCK"), Some("block"))
            ) || previous_report["gate"]["status"].as_str() != verdict
                || gate.get("review_range") != Some(range)
                || provenance.get("review_range") != Some(range)
                || decision["allow_merge"].as_bool() != Some(false)
                || decision["analysis_status"].as_str() != Some("incomplete")
                || !covers_self
            {
                return Ok(None);
            }
        }
        let prev_head = self.read_previous_head(&prev_run)?;
        let current_head = target.commit_id.clone();

        if commit_ids_match(&prev_head, &current_head) {
            self.ensure_not_cancelled()?;
            if emit_human_stdout {
                println!(
                    "{} No new commits since last run (HEAD: {})",
                    "ℹ".blue(),
                    git::short_sha(&current_head)
                );
                println!("{} Previous artifacts: {}", "ℹ".blue(), prev_run.display());
                println!("{} Nothing to update.", "ℹ".blue());
            }
            return Ok(Some(output::Report {
                target: target.name.clone(),
                bases: bases.iter().map(|b| b.name.clone()).collect(),
                diffs: vec![],
                checks: vec![],
                heuristics: None,
                artifacts_dir: prev_run,
                duration: self.start_time.elapsed(),
                unchanged: true,
            }));
        }

        if emit_human_stdout {
            println!(
                "{} Found previous run, updating incrementally...",
                "ℹ".blue()
            );
        }
        Ok(None)
    }

    fn find_previous_run(&self) -> Result<Option<std::path::PathBuf>> {
        let artifacts_base = self.config.artifacts_base();

        if !artifacts_base.exists() {
            return Ok(None);
        }

        let mut entries: Vec<_> = std::fs::read_dir(&artifacts_base)?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir() && !e.path().is_symlink())
            .collect();

        entries.sort_by_key(|e| std::cmp::Reverse(e.path()));

        let Some(previous_run) = entries.first().map(|e| e.path()) else {
            return Ok(None);
        };
        // RUN and report are written before finalization. A crash can leave
        // both files behind without SANITY or a committed publication row.
        // Match the durable completion boundary used by the MCP readers;
        // neither the newest directory nor a latest alias proves publication.
        let sanity_path = std::path::Path::new("00_summary/SANITY.json");
        if !crate::paths::metadata_within(&previous_run, sanity_path)
            .is_ok_and(|metadata| metadata.is_file())
            || crate::paths::read_to_string_within(&previous_run, sanity_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .is_none_or(|sanity| sanity["valid"].as_bool() != Some(true))
        {
            return Ok(None);
        }
        let (Some(run_id), Ok(canonical_path)) = (
            previous_run.file_name().and_then(|name| name.to_str()),
            previous_run.canonicalize(),
        ) else {
            return Ok(None);
        };
        let index = crate::storage::RunIndex::load_strict()?;
        let published = index.entries().iter().any(|entry| {
            entry.id == run_id
                && entry
                    .path
                    .canonicalize()
                    .is_ok_and(|path| path == canonical_path)
        });
        Ok(published.then_some(previous_run))
    }

    fn read_previous_head(&self, prev_run: &std::path::Path) -> Result<String> {
        // Older empty-diff packs omitted HEAD from the text metadata, but their
        // provenance still captured the resolved target. Prefer that identity.
        if let Some(target) = crate::paths::read_to_string_within(
            prev_run,
            std::path::Path::new("00_summary/PROVENANCE.json"),
        )
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|provenance| provenance["target_sha"].as_str().map(str::to_owned))
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Ok(target);
        }
        // Try new layout first, fall back to legacy path
        let metadata_file = {
            let new_path = prev_run.join("00_summary/pr-metadata.txt");
            if new_path.exists() {
                std::path::PathBuf::from("00_summary/pr-metadata.txt")
            } else {
                std::path::PathBuf::from("ai-context/pr-metadata.txt")
            }
        };
        let content = crate::paths::read_to_string_within(prev_run, &metadata_file)?;

        for line in content.lines() {
            if line.starts_with("HEAD:")
                && let Some(start) = line.rfind('(')
                && let Some(end) = line.rfind(')')
            {
                return Ok(line[start + 1..end].to_string());
            }
        }

        anyhow::bail!("Could not parse HEAD from previous run metadata")
    }
}

fn should_compute_snapshot_regression(config: &Config) -> bool {
    matches!(
        config.execution_mode,
        crate::cli::ExecutionMode::Deep | crate::cli::ExecutionMode::Ci
    )
}

fn commit_ids_match(previous: &str, current: &str) -> bool {
    let previous = previous.trim();
    let current = current.trim();

    previous == current || current.starts_with(previous) || previous.starts_with(current)
}

enum WatchSignal {
    FilesChanged,
    WatchError(String),
}

fn should_ignore_watch_event(
    repo_root: &std::path::Path,
    ignored_output_dir: Option<&std::path::Path>,
    event: &notify::Event,
) -> bool {
    if matches!(event.kind, notify::EventKind::Access(_)) {
        return true;
    }

    ignored_output_dir.is_some_and(|output_dir| {
        output_dir.starts_with(repo_root)
            && !event.paths.is_empty()
            && event.paths.iter().all(|path| path.starts_with(output_dir))
    })
}

#[cfg(test)]
mod tests {
    use super::{
        commit_ids_match, prepare_review_profile, should_compute_snapshot_regression,
        should_ignore_watch_event,
    };
    use crate::cli::ExecutionMode;
    use crate::config::test_config;
    use notify::EventKind;
    use notify::event::{AccessKind, CreateKind, EventAttributes};
    use std::path::PathBuf;

    #[cfg(unix)]
    struct InterruptWhenFileExists {
        path: PathBuf,
        delivered: bool,
    }

    #[cfg(unix)]
    impl InterruptWhenFileExists {
        fn new(path: PathBuf) -> Self {
            Self {
                path,
                delivered: false,
            }
        }
    }

    #[cfg(unix)]
    impl crate::governor::Interrupts for InterruptWhenFileExists {
        async fn next(&mut self) -> crate::governor::Interrupt {
            if self.delivered {
                std::future::pending::<()>().await;
            }
            while crate::proc::read_published_unix_pid(&self.path).is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            self.delivered = true;
            crate::governor::Interrupt::Operator
        }
    }

    #[cfg(unix)]
    fn blocking_script(dir: &std::path::Path, name: &str, pidfile: &std::path::Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join(name);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{}'\nsleep 30\n",
                pidfile.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&script, permissions).unwrap();
        script
    }

    #[cfg(unix)]
    async fn assert_recorded_process_gone(pidfile: &std::path::Path) {
        let pid: i32 = std::fs::read_to_string(pidfile)
            .expect("blocking child records its pid before interrupt")
            .trim()
            .parse()
            .expect("recorded pid is numeric");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            // SAFETY: kill(pid, 0) is an existence probe; no signal is sent.
            let exists = unsafe { libc::kill(pid, 0) } == 0;
            if !exists {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "governed child {pid} survived cancellation"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn snapshot_regression_is_disabled_for_standard_mode() {
        let mut config = test_config();
        config.execution_mode = ExecutionMode::Standard;
        assert!(!should_compute_snapshot_regression(&config));
    }

    #[test]
    fn snapshot_regression_stays_enabled_for_deep_and_ci_modes() {
        let mut config = test_config();
        config.execution_mode = ExecutionMode::Deep;
        assert!(should_compute_snapshot_regression(&config));

        config.execution_mode = ExecutionMode::Ci;
        assert!(should_compute_snapshot_regression(&config));
    }

    #[test]
    fn watch_ignores_access_only_events() {
        let repo_root = PathBuf::from("/tmp/repo");
        let event = notify::Event {
            kind: EventKind::Access(AccessKind::Any),
            paths: vec![repo_root.join("src/lib.rs")],
            attrs: EventAttributes::default(),
        };

        assert!(should_ignore_watch_event(&repo_root, None, &event));
    }

    #[test]
    fn watch_ignores_output_dir_changes_inside_repo() {
        let repo_root = PathBuf::from("/tmp/repo");
        let output_dir = repo_root.join("tmp-artifacts");
        let event = notify::Event {
            kind: EventKind::Create(CreateKind::File),
            paths: vec![output_dir.join("report.json")],
            attrs: EventAttributes::default(),
        };

        assert!(should_ignore_watch_event(
            &repo_root,
            Some(output_dir.as_path()),
            &event
        ));
    }

    #[test]
    fn watch_keeps_source_file_changes() {
        let repo_root = PathBuf::from("/tmp/repo");
        let output_dir = repo_root.join("tmp-artifacts");
        let event = notify::Event {
            kind: EventKind::Create(CreateKind::File),
            paths: vec![repo_root.join("src/lib.rs")],
            attrs: EventAttributes::default(),
        };

        assert!(!should_ignore_watch_event(
            &repo_root,
            Some(output_dir.as_path()),
            &event
        ));
    }

    #[test]
    fn commit_ids_match_accepts_legacy_short_sha_metadata() {
        assert!(commit_ids_match("abc1234", "abc1234def56789"));
        assert!(commit_ids_match("abc1234def56789", "abc1234"));
        assert!(commit_ids_match("abc1234def56789", "abc1234def56789"));
        assert!(!commit_ids_match("abc1234", "def5678"));
    }

    fn git_run(repo: &std::path::Path, args: &[&str]) {
        let status = crate::git::git_cmd()
            .args(args)
            .current_dir(repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    }

    fn rev_parse(repo: &std::path::Path, rev: &str) -> String {
        let out = crate::git::git_cmd()
            .args(["rev-parse", rev])
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "git rev-parse {} failed", rev);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn resolved(sha: &str) -> crate::git::ResolvedRef {
        crate::git::ResolvedRef {
            name: sha[..7.min(sha.len())].to_string(),
            commit_id: sha.to_string(),
            is_remote: false,
        }
    }

    #[test]
    fn exact_profile_uses_reviewed_markers_across_dirty_and_remote_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        git_run(repo, &["init", "-q", "-b", "main"]);
        git_run(repo, &["config", "user.email", "t@t.t"]);
        git_run(repo, &["config", "user.name", "T"]);
        git_run(repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("package.json"), "{}\n").unwrap();
        git_run(repo, &["add", "package.json"]);
        git_run(repo, &["commit", "-q", "-m", "js target"]);
        let js_target = rev_parse(repo, "HEAD");

        // Exact same-HEAD must not let a local deletion remove JS checks.
        std::fs::remove_file(repo.join("package.json")).unwrap();
        let mut exact = test_config();
        exact.requested_profile = Some(crate::cli::Profile::Auto);
        exact.repo_root = repo.to_path_buf();
        exact.target = Some("HEAD".to_owned());
        exact.pinned_target = Some(resolved(&js_target));
        let ledger = crate::ledger::TaskLedger::new();
        prepare_review_profile(&mut exact, &ledger).unwrap();
        assert_eq!(exact.profile.kind, crate::config::ProfileKind::Js);
        assert!(exact.profile.has_package_json);
        assert!(
            crate::checks::get_checks_for_profile(&exact)
                .iter()
                .any(|check| check.name() == "ESLint")
        );

        // A normal local review remains about the live, dirty checkout.
        let mut ambient = test_config();
        ambient.requested_profile = Some(crate::cli::Profile::Auto);
        ambient.repo_root = repo.to_path_buf();
        ambient.pinned_target = Some(resolved(&js_target));
        prepare_review_profile(&mut ambient, &crate::ledger::TaskLedger::new()).unwrap();
        assert_eq!(ambient.profile.kind, crate::config::ProfileKind::Generic);

        git_run(repo, &["add", "-u"]);
        git_run(repo, &["commit", "-q", "-m", "remove JS marker"]);
        let mut remote = test_config();
        remote.requested_profile = Some(crate::cli::Profile::Auto);
        remote.repo_root = repo.to_path_buf();
        remote.remote_mode = true;
        remote.pinned_target = Some(resolved(&js_target));
        let remote_ledger = crate::ledger::TaskLedger::new();
        prepare_review_profile(&mut remote, &remote_ledger).unwrap();
        assert_eq!(remote.profile.kind, crate::config::ProfileKind::Js);
        assert!(remote.profile.has_package_json);

        // An explicit --profile still selects its requested kind.
        remote.requested_profile = Some(crate::cli::Profile::Rust);
        let target_tree = remote.scan_dir_override.clone().expect("target snapshot");
        remote.refresh_profile_from_tree(&target_tree).unwrap();
        assert_eq!(remote.profile.kind, crate::config::ProfileKind::Rust);
    }

    #[tokio::test]
    async fn same_head_heuristics_name_the_selected_snapshot() {
        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut config = reviewable_repo(repo.path(), out.path());
        let target_sha = rev_parse(repo.path(), "HEAD");
        config.target = Some("HEAD".to_owned());
        config.pinned_target = Some(resolved(&target_sha));
        config.run_heuristics = false;
        let ledger = crate::ledger::TaskLedger::new();
        prepare_review_profile(&mut config, &ledger).unwrap();
        let selected = config.scan_dir_override.clone().expect("exact snapshot");
        assert_ne!(selected, config.repo_root);

        let result = super::run_local_heuristics(&config, &target_sha, &ledger)
            .await
            .unwrap();
        assert_eq!(result.analysis_root, Some(selected.display().to_string()));
        assert_eq!(result.analysis_sha, Some(target_sha));
    }

    #[cfg(unix)]
    #[test]
    fn exact_profile_ignores_committed_symlinks_into_operator_files() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let operator = tmp.path().join("operator");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&operator).unwrap();
        std::fs::write(operator.join("package.json"), "{}\n").unwrap();
        std::fs::write(operator.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(
            operator.join("prview.toml"),
            "[project]\ncargo_root = 'backend'\n",
        )
        .unwrap();
        std::fs::write(
            operator.join("pyproject.toml"),
            "[project]\nname = 'outside'\n",
        )
        .unwrap();
        std::fs::write(operator.join("tsconfig.json"), "{}\n").unwrap();
        std::fs::create_dir(operator.join("src")).unwrap();
        std::fs::write(operator.join("src/main.ts"), "export {};\n").unwrap();
        std::fs::write(operator.join("src/main.py"), "print('outside')\n").unwrap();
        git_run(&repo, &["init", "-q", "-b", "main"]);
        git_run(&repo, &["config", "user.email", "t@t.t"]);
        git_run(&repo, &["config", "user.name", "T"]);
        git_run(&repo, &["config", "commit.gpgsign", "false"]);
        for name in [
            "package.json",
            "Cargo.toml",
            "prview.toml",
            "pyproject.toml",
            "tsconfig.json",
        ] {
            symlink(operator.join(name), repo.join(name)).unwrap();
        }
        symlink(operator.join("src"), repo.join("src")).unwrap();
        std::fs::create_dir(repo.join("backend")).unwrap();
        symlink(operator.join("Cargo.toml"), repo.join("backend/Cargo.toml")).unwrap();
        std::fs::write(repo.join("README.md"), "target\n").unwrap();
        git_run(&repo, &["add", "."]);
        git_run(&repo, &["commit", "-q", "-m", "symlink target"]);
        let target = rev_parse(&repo, "HEAD");
        let mut config = test_config();
        config.repo_root = repo;
        config.target = Some("HEAD".to_owned());
        config.pinned_target = Some(resolved(&target));
        config.requested_profile = Some(crate::cli::Profile::Auto);
        prepare_review_profile(&mut config, &crate::ledger::TaskLedger::new()).unwrap();
        assert_eq!(config.profile.kind, crate::config::ProfileKind::Generic);
        assert_eq!(config.profile.cargo_root, None);
        assert!(config.profile.rust_dirs.is_empty());
    }

    #[test]
    fn exact_profile_normalizes_manifest_cargo_root() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        git_run(repo, &["init", "-q", "-b", "main"]);
        git_run(repo, &["config", "user.email", "t@t.t"]);
        git_run(repo, &["config", "user.name", "T"]);
        git_run(repo, &["config", "commit.gpgsign", "false"]);
        std::fs::create_dir(repo.join("backend")).unwrap();
        std::fs::write(
            repo.join("backend/Cargo.toml"),
            "[package]\nname = 'backend'\nversion = '0.1.0'\n",
        )
        .unwrap();
        let mut config = test_config();
        config.repo_root = repo.to_path_buf();
        config.requested_profile = Some(crate::cli::Profile::Auto);
        let backend = repo.join("backend");
        for root in [
            "backend",
            "./backend",
            "backend/",
            "backend/../backend",
            "../outside",
        ] {
            std::fs::write(
                repo.join("prview.toml"),
                format!("[project]\ncargo_root = '{root}'\n"),
            )
            .unwrap();
            git_run(repo, &["add", "."]);
            git_run(repo, &["commit", "-q", "-m", "manifest root"]);
            config
                .refresh_profile_from_target(&rev_parse(repo, "HEAD"))
                .unwrap();
            if root == "../outside" {
                assert_eq!(config.profile.kind, crate::config::ProfileKind::Generic);
                assert_eq!(config.profile.cargo_root, None);
            } else {
                assert_eq!(
                    config.profile.kind,
                    crate::config::ProfileKind::Rust,
                    "{root}"
                );
                assert_eq!(
                    config.profile.cargo_root.as_deref(),
                    Some(backend.as_path()),
                    "{root}"
                );
            }
        }
    }

    #[tokio::test]
    async fn tui_exact_profile_uses_target_commit_instead_of_checkout() {
        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut config = reviewable_repo(repo.path(), out.path());
        std::fs::write(repo.path().join("package.json"), "{}\n").unwrap();
        git_run(repo.path(), &["add", "package.json"]);
        git_run(repo.path(), &["commit", "-q", "-m", "js target"]);
        let target = rev_parse(repo.path(), "HEAD");
        git_run(repo.path(), &["rm", "-q", "package.json"]);
        git_run(repo.path(), &["commit", "-q", "-m", "remove JS marker"]);
        config.target = Some(target);
        config.requested_profile = Some(crate::cli::Profile::Auto);
        config.run_lint = false;
        config.run_tests = false;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let governor = std::sync::Arc::new(crate::governor::ResourceGovernor::from_plan(
            config.resource_plan,
        ));
        crate::tui::run_analysis(config, tx, governor)
            .await
            .unwrap_or_else(|error| panic!("analysis failed: {error:#}"));
        let mut pack = None;
        let mut saw_profile = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                crate::tui::types::TuiEvent::ProfileReady { profile, .. } => {
                    assert!(!saw_profile);
                    assert_eq!(profile.kind, crate::config::ProfileKind::Js);
                    saw_profile = true;
                }
                crate::tui::types::TuiEvent::AnalysisComplete { report } => {
                    assert!(saw_profile, "visible profile must arrive before completion");
                    pack = Some(report.artifacts_dir);
                }
                _ => {}
            }
        }
        assert!(saw_profile);
        let gate: serde_json::Value = serde_json::from_slice(
            &std::fs::read(pack.expect("TUI report").join("00_summary/MERGE_GATE.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(gate["profile"], "Js", "{gate}");
    }

    #[tokio::test]
    async fn tui_and_watch_quick_runs_publish_the_captured_base_selection() {
        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut config = reviewable_repo(repo.path(), out.path());
        config.target = Some("main".to_owned());
        config.run_lint = false;
        config.run_tests = false;
        for (index, explicit) in [false, true, true].into_iter().enumerate() {
            config.output_dir = Some(out.path().join(format!("tui-{index}")));
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let governor = std::sync::Arc::new(crate::governor::ResourceGovernor::from_plan(
                config.resource_plan,
            ));
            crate::tui::run_analysis_with_explicit_bases(config.clone(), tx, governor, explicit)
                .await
                .unwrap_or_else(|error| panic!("analysis failed: {error:#}"));
            let read = |name: &str| -> serde_json::Value {
                serde_json::from_slice(
                    &std::fs::read(config.output_dir.as_ref().unwrap().join(name)).unwrap(),
                )
                .unwrap()
            };
            let gate = read("00_summary/MERGE_GATE.json");
            assert_eq!(gate["review_range"]["explicit_bases"], explicit);
            assert_eq!(gate["review_range"], read("report.json")["review_range"]);
            assert_eq!(
                gate["review_range"],
                read("00_summary/PROVENANCE.json")["review_range"]
            );
        }
        let mut app = crate::App::from_config(config)
            .unwrap()
            .with_explicit_bases(true);
        // run_watch delegates every iteration to this same quick entry point.
        for index in 0..2 {
            // Each immutable pack needs its own explicit output directory.
            app.config.output_dir = Some(out.path().join(format!("quick-watch-{index}")));
            let report = app
                .run_quick()
                .await
                .unwrap_or_else(|error| panic!("quick run failed: {error:#}"));
            let gate: serde_json::Value = serde_json::from_slice(
                &std::fs::read(report.artifacts_dir.join("00_summary/MERGE_GATE.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(gate["review_range"]["explicit_bases"], true);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ambient_review_keeps_external_manifest_cargo_root() {
        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        std::fs::write(
            external.path().join("Cargo.toml"),
            "[package]\nname = 'outside'\nversion = '0.1.0'\n",
        )
        .unwrap();
        let mut config = reviewable_repo(repo.path(), out.path());
        std::fs::write(
            repo.path().join("prview.toml"),
            format!("[project]\ncargo_root = '{}'\n", external.path().display()),
        )
        .unwrap();
        config.target = None;
        config.requested_profile = Some(crate::cli::Profile::Auto);
        config.run_lint = false;
        config.run_tests = false;
        let app = crate::App::from_config(config).unwrap();
        let report = app
            .run_quick()
            .await
            .unwrap_or_else(|error| panic!("quick run failed: {error:#}"));
        let gate: serde_json::Value = serde_json::from_slice(
            &std::fs::read(report.artifacts_dir.join("00_summary/MERGE_GATE.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(gate["profile"], "Rust", "{gate}");
    }

    /// `--watch` reuses ONE `App` for every pack it emits, so worktree state
    /// frozen at construction describes the tree as it was when the watcher
    /// started — never the edit that triggered this iteration. Each quick run
    /// must freeze its own.
    #[tokio::test]
    async fn watch_iterations_record_their_own_worktree_state() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        git_run(repo, &["init", "-q", "-b", "main"]);
        git_run(repo, &["config", "user.email", "t@t.t"]);
        git_run(repo, &["config", "user.name", "T"]);
        git_run(repo, &["config", "commit.gpgsign", "false"]);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn keep() {}\n").unwrap();
        git_run(repo, &["add", "."]);
        git_run(repo, &["commit", "-q", "-m", "base"]);
        git_run(repo, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.join("src/lib.rs"), "pub fn keep() {}\n// edit\n").unwrap();
        git_run(repo, &["commit", "-qam", "feature"]);

        let out = tempfile::tempdir().unwrap();
        let mut config = test_config();
        config.repo_root = repo.to_path_buf();
        config.target = Some("feature".to_string());
        config.bases = vec!["main".to_string()];
        config.output_dir = Some(out.path().join("pack"));
        config.run_heuristics = false;
        config.skip_security = true;
        config.quiet = true;
        config.create_zip = false;

        // The watcher starts while the tree is clean.
        let watcher_start = crate::artifacts::capture_worktree_provenance(repo);
        assert_eq!(watcher_start.clean, Some(true), "fixture starts clean");
        let app = crate::App::from_config(config).unwrap();

        // A watched edit lands, then the iteration runs.
        std::fs::write(
            repo.join("src/lib.rs"),
            "pub fn keep() {}\n// watched edit\n",
        )
        .unwrap();
        let report = app
            .run_quick()
            .await
            .unwrap_or_else(|error| panic!("quick run failed: {error:#}"));

        let provenance: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(report.artifacts_dir.join("00_summary/PROVENANCE.json"))
                .expect("PROVENANCE.json"),
        )
        .expect("parse PROVENANCE.json");

        assert_eq!(
            provenance["operator_worktree"]["clean"], false,
            "the pack must describe the tree this iteration ran on, not the one \
             the watcher started with",
        );
        assert_ne!(
            provenance["operator_worktree"]["status_digest"].as_str(),
            watcher_start.status_digest.as_deref(),
            "a re-frozen digest must differ from the watcher's start-of-process one",
        );
    }

    /// Build a two-commit repo and a config that reviews `feature` against
    /// `main`, writing its pack into `out`.
    fn reviewable_repo(repo: &std::path::Path, out: &std::path::Path) -> crate::Config {
        git_run(repo, &["init", "-q", "-b", "main"]);
        git_run(repo, &["config", "user.email", "t@t.t"]);
        git_run(repo, &["config", "user.name", "T"]);
        git_run(repo, &["config", "commit.gpgsign", "false"]);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn keep() {}\n").unwrap();
        git_run(repo, &["add", "."]);
        git_run(repo, &["commit", "-q", "-m", "base"]);
        git_run(repo, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.join("src/lib.rs"), "pub fn keep() {}\n// edit\n").unwrap();
        git_run(repo, &["commit", "-qam", "feature"]);

        let mut config = test_config();
        config.repo_root = repo.to_path_buf();
        config.target = Some("feature".to_string());
        config.bases = vec!["main".to_string()];
        config.output_dir = Some(out.join("pack"));
        config.run_heuristics = false;
        config.skip_security = true;
        config.do_fetch = false;
        config.quiet = true;
        config.create_zip = false;
        config
    }

    #[tokio::test]
    async fn ambient_provenance_follows_the_tree_used_by_context() {
        for remote_label in [true, false] {
            let repo = tempfile::tempdir().unwrap();
            let out = tempfile::tempdir().unwrap();
            let other = tempfile::tempdir().unwrap();
            let mut config = reviewable_repo(repo.path(), out.path());
            config.target = None;
            config.allow_project_execution = false;
            config.pinned_target = Some(crate::git::ResolvedRef {
                name: "feature".into(),
                commit_id: rev_parse(repo.path(), "HEAD"),
                is_remote: remote_label,
            });
            if !remote_label {
                config.scan_dir_override = Some(other.path().to_owned());
            }
            let report = crate::App::from_config(config)
                .unwrap()
                .run_quick()
                .await
                .unwrap();
            let provenance: serde_json::Value = serde_json::from_slice(
                &std::fs::read(report.artifacts_dir.join("00_summary/PROVENANCE.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(provenance["operator_worktree"]["used_for_analysis"], true);
        }
    }

    /// A programmatic Config may supply its own profile through the public
    /// App::from_config entrypoint. Only CLI/opt-in Configs re-detect markers
    /// from the target tree; both paths still review the same exact target.
    #[tokio::test]
    async fn from_config_preserves_supplied_profile_unless_refresh_is_requested() {
        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut supplied = reviewable_repo(repo.path(), out.path());
        supplied.profile = crate::config::test_js_profile(true);
        assert_eq!(supplied.requested_profile, None);

        let app = crate::App::from_config(supplied.clone()).unwrap();
        let report = app
            .run_quick()
            .await
            .unwrap_or_else(|error| panic!("quick run failed: {error:#}"));
        let gate: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(report.artifacts_dir.join("00_summary/MERGE_GATE.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(gate["profile"], "Js", "{gate}");

        let mut automatic = supplied.clone();
        automatic.requested_profile = Some(crate::cli::Profile::Auto);
        automatic.output_dir = Some(out.path().join("auto-pack"));
        let app = crate::App::from_config(automatic).unwrap();
        let report = app
            .run_quick()
            .await
            .unwrap_or_else(|error| panic!("quick run failed: {error:#}"));
        let gate: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(report.artifacts_dir.join("00_summary/MERGE_GATE.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(gate["profile"], "Generic", "{gate}");

        // Config::from_cli also exposes `profile` for callers to change before
        // handing the Config to App::from_config. A changed value is an override
        // even though the original CLI request was Auto.
        let mut overridden_cli = supplied;
        overridden_cli.requested_profile = Some(crate::cli::Profile::Auto);
        overridden_cli.profile_at_cli_detection = Some(crate::config::test_generic_profile());
        overridden_cli.output_dir = Some(out.path().join("overridden-cli-pack"));
        let app = crate::App::from_config(overridden_cli).unwrap();
        let report = app
            .run_quick()
            .await
            .unwrap_or_else(|error| panic!("quick run failed: {error:#}"));
        let gate: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(report.artifacts_dir.join("00_summary/MERGE_GATE.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(gate["profile"], "Js", "{gate}");
    }

    /// A one-worker production runtime used to enter synchronous ref/diff work
    /// before the separately spawned interrupt task had a chance to install or
    /// poll its handler. The headless sync wrapper must free that only worker
    /// and turn the interrupt into the run's typed cancellation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn headless_sync_work_keeps_the_interrupt_supervisor_live() {
        use crate::governor::{Interrupts, ResourceGovernor};
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        use tokio::sync::mpsc;

        struct OneInterrupt(mpsc::UnboundedReceiver<()>);

        impl Interrupts for OneInterrupt {
            async fn next(&mut self) -> crate::governor::Interrupt {
                if self.0.recv().await.is_none() {
                    std::future::pending::<()>().await;
                }
                crate::governor::Interrupt::Operator
            }
        }

        let governor = Arc::new(ResourceGovernor::new());
        let run_governor = Arc::clone(&governor);
        let (tx, rx) = mpsc::unbounded_channel();
        let started = Instant::now();

        let work = async move {
            tx.send(()).expect("interrupt receiver remains live");
            super::run_headless_sync_stage(&run_governor, || -> anyhow::Result<()> {
                assert!(
                    crate::governor::current_run_governor().is_some(),
                    "blocking headless sync must retain run scope for git child registration"
                );
                let deadline = Instant::now() + Duration::from_secs(2);
                while !run_governor.is_cancelled() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if run_governor.is_cancelled() {
                    Err(crate::governor::Cancelled.into())
                } else {
                    Err(anyhow::anyhow!(
                        "interrupt supervisor was starved by headless sync work"
                    ))
                }
            })
        };

        let error = crate::governor::with_cancellation(work, &governor, OneInterrupt(rx))
            .await
            .expect_err("the interrupted sync phase returns no result");
        assert!(crate::governor::is_cancellation(&error), "{error:#}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "interrupt was not observed promptly: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn watch_quick_sync_phase_keeps_the_interrupt_supervisor_live() {
        use crate::governor::Interrupts;
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        use tokio::sync::mpsc;

        struct OneInterrupt(mpsc::UnboundedReceiver<()>);

        impl Interrupts for OneInterrupt {
            async fn next(&mut self) -> crate::governor::Interrupt {
                if self.0.recv().await.is_none() {
                    std::future::pending::<()>().await;
                }
                crate::governor::Interrupt::Operator
            }
        }

        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let app = crate::App::from_config(reviewable_repo(repo.path(), out.path())).unwrap();
        let governor = app.governor();
        let probe_governor = Arc::clone(&governor);
        let (tx, rx) = mpsc::unbounded_channel();
        let started = Instant::now();

        let work = app.run_quick_with_sync_probe(move || {
            tx.send(()).expect("watch interrupt receiver remains live");
            let deadline = Instant::now() + Duration::from_secs(2);
            while !probe_governor.is_cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let error = crate::governor::with_cancellation(work, &governor, OneInterrupt(rx))
            .await
            .expect_err("cancelled watch sync phase produces no quick pack");

        assert!(crate::governor::is_cancellation(&error), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            std::fs::read_dir(out.path()).unwrap().next().is_none(),
            "watch cancellation before diff resolution must publish no pack"
        );
    }

    /// Contract §12 pt 7: a deadline that expires while the run is still
    /// working stops it with no pack and no verdict, through the production
    /// interrupt source and nobody pressing anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_expired_deadline_stops_the_run_and_publishes_no_pack() {
        use crate::governor::DeadlineOrCtrlC;
        use std::sync::Arc;
        use std::time::Duration;

        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let app = crate::App::from_config(reviewable_repo(repo.path(), out.path())).unwrap();
        let governor = app.governor();
        let probe_governor = Arc::clone(&governor);
        let budget = Duration::from_millis(50);

        let work = app.run_quick_with_sync_probe(move || {
            let limit = std::time::Instant::now() + Duration::from_secs(5);
            while !probe_governor.is_cancelled() && std::time::Instant::now() < limit {
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let error =
            crate::governor::with_cancellation(work, &governor, DeadlineOrCtrlC::new(Some(budget)))
                .await
                .expect_err("an expired run produces no report");

        assert!(crate::governor::is_cancellation(&error), "{error:#}");
        assert_eq!(
            crate::governor::deadline_exceeded(&error),
            Some(budget),
            "the run must end in its own typed deadline: {error:#}"
        );
        assert_eq!(
            governor.cancel_reason(),
            Some(crate::governor::CancelReason::Deadline { budget })
        );
        assert!(
            std::fs::read_dir(out.path()).unwrap().next().is_none(),
            "a run stopped during its checks must publish no pack at all"
        );
    }

    /// Watch state is an in-process read: even a configured Git executable
    /// override is never started to discover a worktree edit.
    #[cfg(unix)]
    #[test]
    fn project_execution_watch_hash_does_not_spawn_git() {
        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let app = crate::App::from_config(reviewable_repo(repo.path(), out.path())).unwrap();
        let pidfile = repo.path().join("watch-git.pid");
        let shim = blocking_script(repo.path(), "blocking-git", &pidfile);
        let _override = crate::git::override_test_git_program(shim);
        assert!(!app.get_repo_state_hash().unwrap().is_empty());
        assert!(!pidfile.exists());
    }

    /// Snapshot creation is a synchronous `git archive | tar` pipeline. On a
    /// one-worker runtime it must both leave the interrupt supervisor runnable
    /// and register the real pipeline children for termination.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn snapshot_pipeline_cancels_from_the_real_heuristics_call_path() {
        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut config = reviewable_repo(repo.path(), out.path());
        config.run_heuristics = true;
        let target_sha = rev_parse(repo.path(), "feature");
        let app = crate::App::from_config(config).unwrap();
        let governor = app.governor();
        let pidfile = repo.path().join("snapshot-tar.pid");
        let shim = blocking_script(repo.path(), "blocking-tar", &pidfile);
        let _override = crate::git::override_test_tar_program(shim);
        let target = resolved(&target_sha);
        let started = std::time::Instant::now();

        let error = crate::governor::with_cancellation(
            app.run_heuristics_with_snapshots(&app.config, &target, &[], &Default::default()),
            &governor,
            InterruptWhenFileExists::new(pidfile.clone()),
        )
        .await
        .expect_err("interrupt must cancel the real snapshot pipeline");

        assert!(crate::governor::is_cancellation(&error), "{error:#}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(governor.inflight_count(), 0);
        assert_recorded_process_gone(&pidfile).await;
    }

    /// The contract behind exit 130, pinned end to end: a run in which
    /// cancellation was requested NEVER ends in a verdict. The gates stage
    /// notices a cancel on its own, but it is one stage of several — a cancel
    /// landing between them used to be ignored outright, and the operator who
    /// asked the run to stop was handed an ACCEPT or a BLOCK computed from a
    /// pack the run had kept on building.
    ///
    /// The fixture explicitly opts out of external security scans. This pins
    /// the cancellation outcome without depending on host-installed scanners;
    /// `a_cancelled_watch_iteration_produces_no_pack` also checks that a cancelled
    /// watcher cannot enter another iteration.
    #[tokio::test]
    async fn a_cancelled_run_never_reports_a_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let config = reviewable_repo(tmp.path(), out.path());

        let app = crate::App::from_config(config).unwrap();
        app.governor().cancel();

        let err = app
            .run()
            .await
            .expect_err("a cancelled run must not return a report to take a verdict from");
        assert!(
            crate::governor::is_cancellation(&err),
            "the run must end as cancelled, not as some other failure: {err:?}",
        );
    }

    /// `--watch` shares one governor across every iteration and closing it is
    /// one-way, so a cancelled watcher must refuse the next pack instead of
    /// quietly emitting one with an empty context stage.
    #[tokio::test]
    async fn a_cancelled_watch_iteration_produces_no_pack() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let config = reviewable_repo(tmp.path(), out.path());

        let app = crate::App::from_config(config).unwrap();
        app.governor().cancel();

        let err = app
            .run_quick()
            .await
            .expect_err("a cancelled watcher must not regenerate artifacts");
        assert!(crate::governor::is_cancellation(&err), "{err:?}");
        assert_eq!(
            std::fs::read_dir(out.path()).unwrap().count(),
            0,
            "nothing may be written for a run that was already cancelled",
        );
    }

    /// The first Ctrl-C must END `--watch`, not degrade it. The iteration used
    /// to report every failure from the quick run as an ordinary error and carry
    /// on, so a cancelled watcher stayed alive on a governor that can never
    /// grant work again: each later edit produced a pack with an empty context
    /// stage under a cheerful "Regenerated artifacts", until the operator
    /// interrupted a second time and took the cleanup with them.
    #[tokio::test]
    async fn a_cancelled_watch_iteration_ends_the_watch() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let config = reviewable_repo(tmp.path(), out.path());

        let app = crate::App::from_config(config).unwrap();
        app.governor().cancel();

        let mut last_hash = String::new();
        let err = app
            .run_watch_iteration(&mut last_hash, false)
            .await
            .expect_err("a cancelled iteration must end the watch, not be reported and skipped");
        assert!(crate::governor::is_cancellation(&err), "{err:?}");
        assert_eq!(
            std::fs::read_dir(out.path()).unwrap().count(),
            0,
            "a cancelled watcher regenerates nothing",
        );
    }

    fn modern_update_report() -> serde_json::Value {
        serde_json::json!({
            "meta": {"pr_display": "not queried", "pr_status": "not_queried"},
            "regression": {"tests": {
                "metric_fingerprint": crate::regression::tests::COVERAGE_METRIC_FINGERPRINT
            }},
            "quality": {"risk_heatmap": {
                "risk_level": "not_fully_assessed", "summary": "not fully assessed",
                "fully_assessed": false
            }}
        })
    }

    #[test]
    fn project_execution_update_requires_current_and_previous_consent() {
        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let config = reviewable_repo(repo.path(), out.path());
        let head = rev_parse(repo.path(), "HEAD");
        let previous = tempfile::tempdir().unwrap();
        std::fs::create_dir(previous.path().join("00_summary")).unwrap();
        std::fs::write(
            previous.path().join("00_summary/pr-metadata.txt"),
            format!("HEAD: feature ({head})\n"),
        )
        .unwrap();
        std::fs::write(
            previous.path().join("report.json"),
            modern_update_report().to_string(),
        )
        .unwrap();
        let target = resolved(&head);
        for allowed_now in [false, true] {
            for allowed_before in [None, Some(false), Some(true)] {
                let mut current = config.clone();
                current.allow_project_execution = allowed_now;
                let app = crate::App::from_config(current).unwrap();
                let mut run = serde_json::json!({"repo":{"pr_number":null,"pr_url":""}});
                if let Some(allowed) = allowed_before {
                    run["project_execution"] = serde_json::json!({"allowed":allowed});
                }
                std::fs::write(previous.path().join("00_summary/RUN.json"), run.to_string())
                    .unwrap();
                let reused = app
                    .reuse_unchanged_run(&target, &[], &[], previous.path().to_owned(), false)
                    .unwrap();
                assert_eq!(
                    reused.is_some(),
                    allowed_now && allowed_before == Some(true)
                );
            }
        }
    }

    #[test]
    fn update_reuse_requires_consistent_pr_identity_and_modern_risk_contract() {
        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut config = reviewable_repo(repo.path(), out.path());
        let url = "https://example.test/team/repo/pull/42";
        config.pr_number = Some(42);
        config.pr_url = Some(format!(" {url} "));
        config.gh_repo = Some("team/repo".to_owned());
        let app = crate::App::from_config(config).unwrap();
        let head = rev_parse(repo.path(), "HEAD");
        let target = resolved(&head);
        let previous = tempfile::tempdir().unwrap();
        std::fs::create_dir(previous.path().join("00_summary")).unwrap();
        std::fs::write(
            previous.path().join("00_summary/pr-metadata.txt"),
            format!("HEAD: feature ({head})\n"),
        )
        .unwrap();

        for flaw in [
            "none",
            "run-number",
            "run-url",
            "run-repo",
            "report-repo",
            "report-number",
            "report-url",
            "display",
            "status",
            "risk-level",
            "summary",
            "fully-assessed",
            "old-matching-rules",
            "missing-matching-rules",
        ] {
            let mut run = serde_json::json!({
                "project_execution": {"allowed": true},
                "repo": {"pr_number": 42, "pr_url": url, "gh_repo": "team/repo"}
            });
            let mut report = modern_update_report();
            report["meta"] = serde_json::json!({
                "repo": {"full_name": "team/repo"},
                "pr": {"number": 42, "url": url},
                "pr_display": format!("42 ({url})"), "pr_status": "provided_number"
            });
            match flaw {
                "run-repo" => run["repo"]["gh_repo"] = serde_json::json!("another/repo"),
                "report-repo" => {
                    report["meta"]["repo"]["full_name"] = serde_json::json!("another/repo");
                }
                "run-number" => run["repo"]["pr_number"] = serde_json::json!(43),
                "run-url" => run["repo"]["pr_url"] = serde_json::json!("other"),
                "report-number" => report["meta"]["pr"]["number"] = serde_json::json!(43),
                "report-url" => report["meta"]["pr"]["url"] = serde_json::json!("other"),
                "display" => report["meta"]["pr_display"] = serde_json::json!("other"),
                "status" => report["meta"]["pr_status"] = serde_json::json!("not_queried"),
                "risk-level" => {
                    report["quality"]["risk_heatmap"]["risk_level"] = serde_json::json!(0);
                }
                "summary" => {
                    report["quality"]["risk_heatmap"]["summary"] = serde_json::Value::Null;
                }
                "fully-assessed" => {
                    report["quality"]["risk_heatmap"]["fully_assessed"] = serde_json::Value::Null;
                }
                "old-matching-rules" => {
                    report["regression"]["tests"]["metric_fingerprint"] =
                        serde_json::json!("source_test_change_match/js-hop-v15");
                }
                "missing-matching-rules" => report["regression"] = serde_json::Value::Null,
                _ => {}
            }
            std::fs::write(previous.path().join("00_summary/RUN.json"), run.to_string()).unwrap();
            std::fs::write(previous.path().join("report.json"), report.to_string()).unwrap();
            let reused = app
                .reuse_unchanged_run(&target, &[], &[], previous.path().to_owned(), false)
                .unwrap();
            assert_eq!(reused.is_some(), flaw == "none", "flaw={flaw}");
        }
    }

    #[test]
    fn explicit_self_reuse_requires_a_matching_modern_non_pass_assessment() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut config = reviewable_repo(tmp.path(), out.path());
        let head = rev_parse(tmp.path(), "HEAD");
        let mut base = resolved(&head);
        base.name = "feature".to_owned();
        config.bases = vec![base.name.clone()];
        config.required_base = Some(base);
        let app = crate::App::from_config(config).unwrap();
        let target = app.repo.resolve_target(&app.config).unwrap();
        let bases = app.repo.resolve_bases(&app.config).unwrap();
        let effective = app.repo.resolve_diff_bases(&app.config, &target, &bases);
        let prev = tempfile::tempdir().unwrap();
        std::fs::create_dir(prev.path().join("00_summary")).unwrap();
        std::fs::write(
            prev.path().join("00_summary/RUN.json"),
            r#"{"project_execution":{"allowed":true},"repo":{"pr_number":null,"pr_url":""}}"#,
        )
        .unwrap();
        std::fs::write(
            prev.path().join("00_summary/pr-metadata.txt"),
            format!("HEAD: feature ({head})\n"),
        )
        .unwrap();
        for (verdict, flaw, expected) in [
            ("PASS", "legacy", false),
            ("PASS", "none", false),
            ("CONDITIONAL", "none", true),
            ("BLOCK", "none", true),
            ("CONDITIONAL", "missing-gate", false),
            ("CONDITIONAL", "canonical-pass", false),
            ("CONDITIONAL", "gate-range", false),
            ("CONDITIONAL", "provenance-range", false),
            ("CONDITIONAL", "wrong-status", false),
            ("CONDITIONAL", "missing-caveat", false),
            ("CONDITIONAL", "warnings-only", false),
            ("CONDITIONAL", "allow-merge", false),
            ("CONDITIONAL", "complete", false),
        ] {
            let mut report = modern_update_report();
            report["gate"] = serde_json::json!({"status": verdict});
            if flaw != "legacy" {
                report["review_range"] = serde_json::json!({
                    "current_only": false, "explicit_bases": true,
                    "comparisons": [{"base": "feature", "requested_base_sha": head,
                        "effective_base_sha": head, "target_sha": head, "status": "self_diff"}]
                });
            }
            if flaw == "wrong-status" {
                report["review_range"]["comparisons"][0]["status"] = serde_json::json!("compared");
            }
            let mut gate = serde_json::json!({
                "review_range": report["review_range"],
                "decision": {"verdict": verdict, "allow_merge": false, "analysis_status": "incomplete",
                    "enforcement_disposition": if verdict == "BLOCK" { "block" } else { "review_required" },
                    "review_caveats": [format!("No change reviewed against 'feature' ({head}): self_diff; target-tree checks do not establish review of a change.")]}
            });
            let mut provenance = serde_json::json!({"review_range": report["review_range"]});
            match flaw {
                "canonical-pass" => gate["decision"]["verdict"] = serde_json::json!("PASS"),
                "gate-range" => gate["review_range"]["explicit_bases"] = serde_json::json!(false),
                "provenance-range" => {
                    provenance["review_range"]["explicit_bases"] = serde_json::json!(false)
                }
                "missing-caveat" => gate["decision"]["review_caveats"] = serde_json::json!([]),
                "warnings-only" => {
                    gate["decision"]["enforcement_disposition"] = serde_json::json!("warnings_only")
                }
                "allow-merge" => gate["decision"]["allow_merge"] = serde_json::json!(true),
                "complete" => gate["decision"]["analysis_status"] = serde_json::json!("complete"),
                _ => {}
            }
            let gate_path = prev.path().join("00_summary/MERGE_GATE.json");
            if flaw == "missing-gate" {
                std::fs::remove_file(gate_path).unwrap();
            } else {
                std::fs::write(gate_path, gate.to_string()).unwrap();
            }
            std::fs::write(
                prev.path().join("00_summary/PROVENANCE.json"),
                provenance.to_string(),
            )
            .unwrap();
            std::fs::write(prev.path().join("report.json"), report.to_string()).unwrap();
            let reused = app
                .reuse_unchanged_run(
                    &target,
                    &bases,
                    &effective,
                    prev.path().to_path_buf(),
                    false,
                )
                .unwrap();
            assert_eq!(reused.is_some(), expected, "flaw={flaw}, verdict={verdict}");
        }
    }

    #[test]
    fn update_reuse_checks_effective_bases_in_both_normalization_directions() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut config = reviewable_repo(tmp.path(), out.path());
        let ancestor = rev_parse(tmp.path(), "main");
        git_run(tmp.path(), &["checkout", "-q", "-b", "other", "main"]);
        std::fs::write(tmp.path().join("src/lib.rs"), "pub fn keep() {}\n// edit\n").unwrap();
        git_run(tmp.path(), &["commit", "-qam", "divergent equal tree"]);
        let other = rev_parse(tmp.path(), "HEAD");
        git_run(tmp.path(), &["checkout", "-q", "feature"]);
        config.bases = vec!["other".to_owned()];
        let mut requested = resolved(&other);
        requested.name = "other".to_owned();
        config.required_base = Some(requested);
        let prev = tempfile::tempdir().unwrap();
        std::fs::create_dir(prev.path().join("00_summary")).unwrap();
        std::fs::write(
            prev.path().join("00_summary/RUN.json"),
            r#"{"project_execution":{"allowed":true},"repo":{"pr_number":null,"pr_url":""}}"#,
        )
        .unwrap();

        for exact in [false, true] {
            config.required_base_exact = exact;
            let app = crate::App::from_config(config.clone()).unwrap();
            let target = app.repo.resolve_target(&app.config).unwrap();
            let bases = app.repo.resolve_bases(&app.config).unwrap();
            let effective = app.repo.resolve_diff_bases(&app.config, &target, &bases);
            let expected = if exact { &other } else { &ancestor };
            let different = if exact { &ancestor } else { &other };
            assert_eq!(&effective[0].commit_id, expected);
            std::fs::write(
                prev.path().join("00_summary/pr-metadata.txt"),
                format!("HEAD: feature ({})\n", target.commit_id),
            )
            .unwrap();
            for previous_effective in [different, expected] {
                let mut report = modern_update_report();
                report["review_range"] = serde_json::json!({
                    "current_only": false, "explicit_bases": true,
                    "comparisons": [{"base": "other", "requested_base_sha": other,
                        "effective_base_sha": previous_effective,
                        "target_sha": target.commit_id}]
                });
                std::fs::write(prev.path().join("report.json"), report.to_string()).unwrap();
                let reused = app
                    .reuse_unchanged_run(
                        &target,
                        &bases,
                        &effective,
                        prev.path().to_path_buf(),
                        false,
                    )
                    .unwrap();
                assert_eq!(
                    reused.is_some(),
                    previous_effective == expected,
                    "exact={exact}"
                );
            }
        }
    }

    /// `--update` is the one path that returns a report without running a
    /// single stage, and so the one that reached `main` with a verdict while
    /// the operator was pressing Ctrl-C. Even after `git fetch` is registered
    /// with the governor, a cancel that lands after fetch already returned on a
    /// HEAD with no new commits used to hand back the previous pack, from which
    /// `main` computed an ACCEPT or a BLOCK. The pack itself is fine; claiming a
    /// verdict for a cancelled run from it is not.
    ///
    /// Driven at the seam with a fabricated previous run: `find_previous_run`
    /// resolves through `PRVIEW_HOME`, which a library test sharing a process
    /// with every other lib test must not reach for or mutate.
    #[tokio::test]
    async fn a_cancelled_update_run_does_not_reuse_a_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let config = reviewable_repo(tmp.path(), out.path());
        let head = rev_parse(tmp.path(), "HEAD");

        // A previous pack recorded at exactly this HEAD — the input that makes
        // `--update` short-circuit.
        let prev = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(prev.path().join("00_summary")).unwrap();
        std::fs::write(
            prev.path().join("00_summary/RUN.json"),
            r#"{"project_execution":{"allowed":true},"repo":{"pr_number":null,"pr_url":""}}"#,
        )
        .unwrap();
        std::fs::write(
            prev.path().join("00_summary/pr-metadata.txt"),
            format!("HEAD: feature ({head})\n"),
        )
        .unwrap();
        std::fs::write(
            prev.path().join("report.json"),
            modern_update_report().to_string(),
        )
        .unwrap();

        let app = crate::App::from_config(config).unwrap();
        let target = resolved(&head);

        // Uncancelled, the seam does what `--update` exists to do.
        let reused = app
            .reuse_unchanged_run(&target, &[], &[], prev.path().to_path_buf(), false)
            .unwrap()
            .expect("HEAD has not moved, so the previous pack is reused");
        assert!(reused.unchanged, "the reused report is the unchanged one");
        assert_eq!(reused.artifacts_dir, prev.path());

        app.governor().cancel();
        let err = app
            .reuse_unchanged_run(&target, &[], &[], prev.path().to_path_buf(), false)
            .expect_err("a cancelled run must not hand back a pack to take a verdict from");
        assert!(
            crate::governor::is_cancellation(&err),
            "the run must end as cancelled, not as some other failure: {err:?}",
        );
    }

    /// Rerunning a deadline-stopped command with the same `--output-dir` used
    /// to run every check and only then fail to claim the directory its
    /// evidence now occupies. It must fail before the checks start.
    #[tokio::test]
    async fn a_taken_output_dir_fails_the_run_before_the_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let config = reviewable_repo(tmp.path(), out.path());
        let taken = config.output_dir.clone().unwrap();
        std::fs::create_dir_all(taken.join("00_summary")).unwrap();
        std::fs::write(taken.join("00_summary/INCOMPLETE.json"), "{}").unwrap();

        let app = crate::App::from_config(config).unwrap();
        let error = app
            .run()
            .await
            .expect_err("the directory can never be claimed");
        assert!(
            error
                .to_string()
                .contains("--output-dir must name a new directory for one immutable pack"),
            "{error:#}"
        );
        assert_eq!(
            app.governor().stage(),
            crate::governor::RunStage::Preparing,
            "refused before the checks stage began"
        );
    }

    /// `--update` reuses the newest run directory when HEAD has not moved. A
    /// deadline-stopped run's evidence is the newest directory after such a
    /// run, at the very same HEAD — and it must never be reused as a review.
    #[tokio::test]
    async fn update_never_reuses_incomplete_checks_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let config = reviewable_repo(tmp.path(), out.path());
        let head = rev_parse(tmp.path(), "HEAD");

        let evidence_root = tempfile::tempdir().unwrap();
        let evidence = evidence_root.path().join("run");
        let mut evidence_config = config.clone();
        evidence_config.output_dir = Some(evidence.clone());
        crate::artifacts::interrupted::write_now(
            crate::artifacts::interrupted::PendingChecksEvidence::new(
                evidence_config,
                head.clone(),
                "checks",
                crate::checks::ChecksInterrupted {
                    finished: vec![crate::checks::CheckResult {
                        name: "Cargo check".to_string(),
                        status: crate::checks::CheckStatus::Passed,
                        duration: std::time::Duration::from_secs(1),
                        output: String::new(),
                        cached: false,
                        provenance: None,
                    }],
                    interrupted: vec!["Cargo test".to_string()],
                    not_started: Vec::new(),
                    skipped: Vec::new(),
                    partial_outputs: std::collections::BTreeMap::new(),
                    settle_error: None,
                    caller_drift: None,
                },
            ),
            evidence_root.path().join("home"),
            std::time::Duration::from_secs(60),
        )
        .expect("evidence is written");

        let app = crate::App::from_config(config).unwrap();
        let reused = app
            .reuse_unchanged_run(&resolved(&head), &[], &[], evidence, false)
            .expect("an incomplete directory is not an error, just not a review");
        assert!(
            reused.is_none(),
            "incomplete evidence must never be reused as a previous review"
        );
    }

    fn finished_check(name: &str, output: &str) -> crate::checks::CheckResult {
        crate::checks::CheckResult {
            name: name.to_string(),
            status: crate::checks::CheckStatus::Error,
            duration: std::time::Duration::from_secs(1),
            output: output.to_string(),
            cached: false,
            provenance: None,
        }
    }

    fn only_finished(checks: Vec<crate::checks::CheckResult>) -> crate::checks::ChecksInterrupted {
        crate::checks::ChecksInterrupted {
            finished: checks,
            interrupted: Vec::new(),
            not_started: Vec::new(),
            skipped: Vec::new(),
            partial_outputs: std::collections::BTreeMap::new(),
            settle_error: None,
            caller_drift: None,
        }
    }

    /// A deadline after the checks finished: the caller is observed once more
    /// before their results are kept, so an edit made after the last check
    /// (during the heuristics, say) turns them into untrusted logs. An
    /// unchanged caller keeps them as results. Ctrl-C keeps no evidence, so it
    /// does not wait on an observation and relies on the latched drift only.
    #[tokio::test]
    async fn interrupted_evidence_observes_the_caller_once_more() {
        for (edited, deadline) in [(false, true), (true, true), (true, false)] {
            let tmp = tempfile::tempdir().unwrap();
            let out = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let _home = crate::config::override_test_prview_home(home.path());
            let config = reviewable_repo(tmp.path(), out.path());
            let head = rev_parse(tmp.path(), "HEAD");
            let app = crate::App::from_config(config.clone()).unwrap();
            let ledger = crate::ledger::TaskLedger::new();
            ledger
                .initialize_caller_guard(&config.repo_root)
                .await
                .unwrap();
            if edited {
                std::fs::write(tmp.path().join("src/lib.rs"), "pub fn edited() {}\n").unwrap();
            }
            app.governor().cancel_with(if deadline {
                crate::governor::CancelReason::Deadline {
                    budget: std::time::Duration::from_secs(60),
                }
            } else {
                crate::governor::CancelReason::Operator
            });
            let error = app
                .park_interrupted_checks(
                    app.governor().cancellation_error(),
                    Some(only_finished(vec![finished_check("Cargo check", "")])),
                    &ledger,
                    &config,
                    &resolved(&head),
                )
                .await;
            assert!(crate::governor::is_cancellation(&error), "{error:#}");
            let kept = crate::artifacts::interrupted::write_now(
                app.take_interrupted_checks()
                    .expect("the evidence is parked"),
                home.path().join("home"),
                std::time::Duration::from_secs(60),
            )
            .expect("evidence is written");
            let voided = edited && deadline;
            assert_eq!(
                kept.caller_drift.is_some(),
                voided,
                "{:?}",
                kept.caller_drift
            );
            assert_eq!(kept.finished.is_empty(), voided, "{kept:?}");
        }
    }

    /// A finished check whose tool exited with its output held open keeps
    /// what it captured in its log when the deadline stops the run later.
    #[tokio::test]
    async fn interrupted_evidence_keeps_the_output_of_an_undrained_check() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home = crate::config::override_test_prview_home(home.path());
        let config = reviewable_repo(tmp.path(), out.path());
        let head = rev_parse(tmp.path(), "HEAD");
        let app = crate::App::from_config(config.clone()).unwrap();
        let ledger = crate::ledger::TaskLedger::new();
        let captured = "--- stdout captured before the output was abandoned (partial output, not a result) ---\nfound 3 errors\n";
        ledger.record_partial_output("Mypy", captured.to_string());
        let check = finished_check(
            "Mypy",
            "exited but its output stayed open (exit status: 1; held by a process outside its tree), no result: `mypy`",
        );
        assert!(crate::checks::output_not_drained(&check));
        app.governor().enter_heuristics();
        app.governor()
            .cancel_with(crate::governor::CancelReason::Deadline {
                budget: std::time::Duration::from_secs(60),
            });
        let _ = app
            .park_interrupted_checks(
                app.governor().cancellation_error(),
                Some(only_finished(vec![check])),
                &ledger,
                &config,
                &resolved(&head),
            )
            .await;
        let kept = crate::artifacts::interrupted::write_now(
            app.take_interrupted_checks()
                .expect("the evidence is parked"),
            home.path().join("home"),
            std::time::Duration::from_secs(60),
        )
        .expect("evidence is written");
        let marker: serde_json::Value = serde_json::from_slice(
            &std::fs::read(kept.dir.join("00_summary/INCOMPLETE.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(marker["stage"], "heuristics");
        let gate = crate::check_id::check_id_from_name("Mypy");
        let log = std::fs::read_to_string(kept.dir.join(format!("20_quality/{gate}.log"))).unwrap();
        assert!(log.contains("found 3 errors"), "{log}");
    }

    /// The snapshot-regression base must be exactly the base ref handed to
    /// `run_heuristics_with_snapshots`. `run()` now feeds it the merge-base
    /// (`diff_bases`), not the base tip, so that when the base branch advances
    /// with unrelated work the regression is computed over the same range as the
    /// artifact diff — not against base-only files the patch excludes.
    #[tokio::test]
    async fn snapshot_regression_is_anchored_to_the_base_ref_passed_in() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        git_run(repo, &["init", "-q", "-b", "main"]);
        git_run(repo, &["config", "user.email", "t@t.t"]);
        git_run(repo, &["config", "user.name", "T"]);

        // Merge-base commit M: a valid, loctree-analysable crate.
        std::fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"t\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn keep() {}\n").unwrap();
        git_run(repo, &["add", "."]);
        git_run(repo, &["commit", "-q", "-m", "base"]);
        let merge_base = rev_parse(repo, "HEAD");

        // Target branch T forks from M with an unrelated source tweak.
        git_run(repo, &["checkout", "-q", "-b", "target"]);
        std::fs::write(repo.join("src/lib.rs"), "pub fn keep() {}\n// t\n").unwrap();
        git_run(repo, &["add", "."]);
        git_run(repo, &["commit", "-q", "-m", "target"]);
        let target_sha = rev_parse(repo, "HEAD");

        // Base branch B advances beyond the merge-base with its own unrelated file.
        git_run(repo, &["checkout", "-q", "main"]);
        git_run(repo, &["checkout", "-q", "-b", "advanced-base"]);
        std::fs::write(repo.join("src/extra.rs"), "pub fn other() {}\n").unwrap();
        git_run(repo, &["add", "."]);
        git_run(repo, &["commit", "-q", "-m", "advance base"]);
        let base_tip = rev_parse(repo, "HEAD");
        assert_ne!(merge_base, base_tip);

        let mut config = test_config();
        config.repo_root = repo.to_path_buf();
        config.run_heuristics = true;
        config.execution_mode = ExecutionMode::Deep;
        config.quiet = true;
        let app = crate::App::from_config(config).unwrap();

        let target_ref = resolved(&target_sha);

        // Handed the merge-base: regression anchors to it (what `run()` now does).
        let via_merge_base = app
            .run_heuristics_with_snapshots(
                &app.config,
                &target_ref,
                &[resolved(&merge_base)],
                &Default::default(),
            )
            .await
            .unwrap();
        let reg_mb = via_merge_base
            .regression
            .expect("loctree signal available on both merge-base and target snapshots");
        assert_eq!(
            reg_mb.base_sha, merge_base,
            "regression base snapshot must be the merge-base commit"
        );

        // Handed the base tip: it would anchor there instead — the pre-fix bug.
        let via_tip = app
            .run_heuristics_with_snapshots(
                &app.config,
                &target_ref,
                &[resolved(&base_tip)],
                &Default::default(),
            )
            .await
            .unwrap();
        let reg_tip = via_tip
            .regression
            .expect("loctree signal available on both base-tip and target snapshots");
        assert_eq!(reg_tip.base_sha, base_tip);
        assert_ne!(
            reg_mb.base_sha, reg_tip.base_sha,
            "the chosen base ref changes which tree the regression is computed against"
        );
    }

    #[tokio::test]
    async fn review80_round3_baseline_conversion_must_be_available_before_loctree() {
        if std::env::var_os("PRVIEW_ROUND4_BASELINE_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::review80_round3_baseline_conversion_must_be_available_before_loctree",
                    "--nocapture",
                ])
                .env("PRVIEW_ROUND4_BASELINE_CHILD", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                diagnostic.matches("Snapshot failed for base").count(),
                2,
                "{diagnostic}"
            );
            assert!(
                diagnostic.contains("working-tree-encoding=UTF-16LE"),
                "{diagnostic}"
            );
            assert!(diagnostic.contains("filter=review80base"), "{diagnostic}");
            assert!(
                diagnostic.contains("source analysis NOT_RUN"),
                "{diagnostic}"
            );
            return;
        }
        for conversion in ["working-tree-encoding=UTF-16LE", "filter=review80base"] {
            let repo_dir = tempfile::tempdir().unwrap();
            let out = tempfile::tempdir().unwrap();
            let mut config = reviewable_repo(repo_dir.path(), out.path());
            let repo = git2::Repository::open(repo_dir.path()).unwrap();
            std::fs::write(
                repo_dir.path().join(".gitattributes"),
                format!("src/lib.rs {conversion}\n"),
            )
            .unwrap();
            let mut index = repo.index().unwrap();
            index
                .add_path(std::path::Path::new(".gitattributes"))
                .unwrap();
            index.write().unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let parent = repo.head().unwrap().peel_to_commit().unwrap();
            let sig = repo.signature().unwrap();
            let base = repo
                .commit(
                    Some("HEAD"),
                    &sig,
                    &sig,
                    "base conversion",
                    &tree,
                    &[&parent],
                )
                .unwrap();
            index
                .remove_path(std::path::Path::new(".gitattributes"))
                .unwrap();
            index.write().unwrap();
            std::fs::remove_file(repo_dir.path().join(".gitattributes")).unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let parent = repo.find_commit(base).unwrap();
            let target = repo
                .commit(
                    Some("HEAD"),
                    &sig,
                    &sig,
                    "target identity checkout",
                    &tree,
                    &[&parent],
                )
                .unwrap();
            repo.config()
                .unwrap()
                .set_str("filter.review80base.smudge", "review80-unavailable-driver")
                .unwrap();
            config.run_heuristics = true;
            config.execution_mode = ExecutionMode::Deep;
            config.allow_project_execution = false;
            config.quiet = false;
            config.json = false;
            let app = crate::App::from_config(config).unwrap();
            let result = app
                .run_heuristics_with_snapshots(
                    &app.config,
                    &resolved(&target.to_string()),
                    &[resolved(&base.to_string())],
                    &Default::default(),
                )
                .await
                .unwrap();
            assert!(
                result.loctree.is_some() && result.summary.total_files > 0,
                "the target identity checkout remains measured"
            );
            assert!(
                result.regression.is_none(),
                "baseline conversion {conversion} must not become a measured archive comparison"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review80_round4_base_checkout_is_released_before_archive_extraction() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut config = reviewable_repo(root.path(), out.path());
        let repo = git2::Repository::open(root.path()).unwrap();
        let base = repo.head().unwrap().peel_to_commit().unwrap();
        std::fs::write(root.path().join("src/lib.rs"), "pub fn target_only() {}\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("src/lib.rs")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = repo.signature().unwrap();
        let target = repo
            .commit(Some("HEAD"), &sig, &sig, "target", &tree, &[&base])
            .unwrap();
        let marker = out.path().join("archive-worktree-counts");
        let tar = out.path().join("owned-tar");
        std::fs::write(&tar, format!("#!/bin/sh\nGIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 /usr/bin/git -c core.fsmonitor=false -C '{}' worktree list --porcelain | /usr/bin/awk '/^worktree / {{ count++ }} END {{ print count }}' >> '{}'\nexec /usr/bin/tar \"$@\"\n", root.path().display(), marker.display())).unwrap();
        std::fs::set_permissions(&tar, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _tar = crate::git::override_test_tar_program(tar.into_os_string());
        config.run_heuristics = true;
        config.execution_mode = ExecutionMode::Deep;
        let app = crate::App::from_config(config).unwrap();
        app.run_heuristics_with_snapshots(
            &app.config,
            &resolved(&target.to_string()),
            &[resolved(&base.id().to_string())],
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(marker).unwrap(),
            "1\n1\n",
            "neither target nor base archive extraction may retain the proof checkout"
        );
    }
}
