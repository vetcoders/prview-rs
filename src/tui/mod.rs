//! TUI module for prview - Ratatui-based interactive interface.
//!
//! Provides a beautiful terminal UI for PR review and artifact generation,
//! inspired by rmcp_mux wizard patterns.

pub mod keys;
pub mod panels;
pub mod types;
pub mod ui;
pub mod widgets;

use std::io::stdout;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::prelude::*;
use tokio::sync::mpsc;

use crate::checks::{CheckEvent, CheckResult, CheckStatus as CrateCheckStatus};
use crate::{App, Config};
use types::{TuiEvent, TuiState, WizardMode};

/// Session-owned Git inputs and the caller's original profile authority.
/// Detected profiles may update the UI without becoming the next run's inputs.
struct ReviewSession {
    workspace: Option<Arc<crate::review_workspace::IndependentReview>>,
    original_profile: crate::config::DetectedProfile,
    original_cli_detection: Option<crate::config::DetectedProfile>,
}

struct AnalysisTask {
    governor: Arc<crate::governor::ResourceGovernor>,
    handle: tokio::task::JoinHandle<Result<()>>,
    /// The run's deadline, as a task that cancels the governor when it elapses.
    ///
    /// The TUI is the laptop path, so it gets the same safety net as the
    /// headless one. It cannot reuse `Interrupts`: raw mode has already taken
    /// Ctrl-C away from the signal handler and the event loop owns
    /// cancellation, so the deadline arrives here as the one thing that path
    /// still understands — a cancelled governor, carrying its reason.
    deadline: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(test)]
tokio::task_local! {
    static TEST_INPUT_EVENTS: std::cell::RefCell<mpsc::UnboundedReceiver<Event>>;
    static TEST_CONTINUOUS_INPUT: Event;
}

impl AnalysisTask {
    fn spawn_with_explicit_bases(
        config: Config,
        tx: mpsc::UnboundedSender<TuiEvent>,
        explicit_bases: bool,
        execution_repo: Option<Arc<ReviewSession>>,
    ) -> Self {
        let governor = Arc::new(crate::governor::ResourceGovernor::from_plan(
            config.resource_plan,
        ));
        let run_governor = Arc::clone(&governor);
        let analysis_governor = Arc::clone(&governor);
        let deadline = arm_deadline(&governor, config.deadline);
        let handle = tokio::spawn(async move {
            crate::governor::with_run_scope(
                run_governor,
                run_analysis_with_workspace(
                    config,
                    tx,
                    analysis_governor,
                    explicit_bases,
                    execution_repo,
                ),
            )
            .await
        });
        Self {
            governor,
            handle,
            deadline,
        }
    }

    /// Stop watching the clock: this analysis is over, one way or another.
    ///
    /// Returns the deadline task when it has ALREADY fired, because that task
    /// owns the process-tree kill and somebody has to wait for it. An unfired
    /// deadline owns nothing and is simply aborted.
    fn disarm_deadline(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let deadline = self.deadline.take()?;
        if matches!(
            self.governor.cancel_reason(),
            Some(crate::governor::CancelReason::Deadline { .. })
        ) {
            Some(deadline)
        } else {
            deadline.abort();
            None
        }
    }
}

/// Cancel `governor` with a deadline reason once `budget` has elapsed.
///
/// `None` is an unbounded analysis and arms nothing at all.
fn arm_deadline(
    governor: &Arc<crate::governor::ResourceGovernor>,
    budget: Option<Duration>,
) -> Option<tokio::task::JoinHandle<()>> {
    let budget = budget?;
    let expiring = Arc::clone(governor);
    Some(tokio::spawn(async move {
        tokio::time::sleep(budget).await;
        // Background termination: the platform tree-kill may block, and this
        // task must not hold the runtime while the event loop still has to
        // redraw and the operator can still press Ctrl-C.
        let termination = expiring
            .begin_background_cancel_with(crate::governor::CancelReason::Deadline { budget });
        // But it must be OWNED to completion. Whoever waits on this task is
        // waiting for the descendants to be gone, not merely for the kill to
        // have been started: `main` ends an expired TUI with `process::exit(3)`,
        // which waits for no worker at all.
        let _ = termination.await;
    }))
}

/// Wait out a fired deadline's process-tree kill before the TUI gives up.
///
/// A second Ctrl-C remains the operator declining to wait, exactly as it is
/// during an ordinary cancel join.
async fn wait_for_deadline_termination(termination: tokio::task::JoinHandle<()>) -> Result<()> {
    wait_for_tree_termination(None, termination).await
}

/// Run the TUI application
pub async fn run_tui(config: Config) -> Result<()> {
    run_tui_with_explicit_bases(config, false).await
}

/// Run the TUI with the entry point's explicit versus automatic base selection.
/// The existing Config and TuiState remain usable by exhaustive Rust callers.
pub async fn run_tui_with_explicit_bases(config: Config, explicit_bases: bool) -> Result<()> {
    // Preflight can fetch and resolve refs. Do it before raw mode, but under a
    // real Ctrl-C supervisor: otherwise the terminal stops translating ^C
    // into a signal before the key-event loop exists, leaving both prview and
    // a governed git fetch with nobody able to observe the operator's abort.
    let mut state = TuiState::new(config);
    let pre_raw_mode = initialize_state_supervised(&mut state, crate::governor::CtrlC).await?;
    let execution_repo = pre_raw_mode.execution_repo.clone();

    // Setup terminal
    pre_raw_mode.ensure_active()?;
    enable_raw_mode()?;
    // Raw mode now turns ^C into an input event for the TUI loop. Stop the
    // signal watcher only after that handoff is real; its biased stop protocol
    // first consumes any signal that was already pending at the boundary.
    if let Err(error) = pre_raw_mode.handoff().await {
        let _ = disable_raw_mode();
        return Err(error);
    }
    let mut out = stdout();
    if let Err(err) = execute!(out, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(err.into());
    }
    let backend = CrosstermBackend::new(out);
    let mut terminal = match Terminal::new(backend) {
        Ok(terminal) => terminal,
        Err(err) => {
            let _ = disable_raw_mode();
            let mut rollback_out = stdout();
            let _ = execute!(rollback_out, LeaveAlternateScreen);
            return Err(err.into());
        }
    };
    if let Err(err) = terminal.hide_cursor() {
        let _ = cleanup_terminal(&mut terminal);
        return Err(err.into());
    }

    let run_result = async {
        // Create event channel. Unbounded so a burst of check events can never
        // fill a fixed buffer and drop a CheckCompleted, which would leave a
        // check stuck rendering as "running" forever.
        let (tx, mut rx) = mpsc::unbounded_channel::<TuiEvent>();
        let mut analysis = None;

        // Run event loop
        run_event_loop_with_explicit_bases(
            &mut terminal,
            &mut state,
            &tx,
            &mut rx,
            &mut analysis,
            explicit_bases,
            execution_repo,
        )
        .await
    }
    .await;

    let cleanup_result = cleanup_terminal(&mut terminal);
    finish_tui_run(run_result, cleanup_result)
}

fn finish_tui_run(run_result: Result<()>, cleanup_result: Result<()>) -> Result<()> {
    match (run_result, cleanup_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(run_err), Ok(())) => Err(run_err),
        (Ok(()), Err(cleanup_err)) => Err(cleanup_err),
        (Err(run_err), Err(cleanup_err)) => {
            Err(run_err.context(format!("terminal cleanup failed: {cleanup_err}")))
        }
    }
}

async fn initialize_state_supervised(
    state: &mut TuiState,
    interrupts: impl crate::governor::Interrupts,
) -> Result<PreRawModeGuard> {
    let governor = Arc::new(crate::governor::ResourceGovernor::from_plan(
        state.config.resource_plan,
    ));
    let supervisor = crate::governor::InterruptSupervisor::start(Arc::clone(&governor), interrupts);
    let work = async { crate::governor::blocking_stage(|| initialize_state(state)) };
    let result = crate::governor::with_run_scope(Arc::clone(&governor), work).await;
    let execution_repo = finish_tui_preflight(result, &governor)?;
    Ok(PreRawModeGuard {
        governor,
        supervisor,
        execution_repo,
    })
}

struct PreRawModeGuard {
    governor: Arc<crate::governor::ResourceGovernor>,
    supervisor: crate::governor::InterruptSupervisor,
    execution_repo: Option<Arc<ReviewSession>>,
}

impl PreRawModeGuard {
    fn ensure_active(&self) -> Result<()> {
        finish_tui_preflight(Ok(()), &self.governor)
    }

    async fn handoff(self) -> Result<()> {
        let Self {
            governor,
            supervisor,
            execution_repo: _,
        } = self;
        supervisor.stop().await;
        finish_tui_preflight(Ok(()), &governor)
    }
}

fn finish_tui_preflight<T>(
    result: Result<T>,
    governor: &crate::governor::ResourceGovernor,
) -> Result<T> {
    if governor.is_cancelled() {
        Err(crate::governor::Cancelled.into())
    } else {
        result
    }
}

fn cleanup_terminal(terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

async fn next_terminal_event(tick_rate: Duration) -> Result<Option<Event>> {
    #[cfg(test)]
    if let Ok(event) = TEST_CONTINUOUS_INPUT.try_with(Event::clone) {
        return Ok(Some(event));
    }

    #[cfg(test)]
    match TEST_INPUT_EVENTS.try_with(|events| events.borrow_mut().try_recv()) {
        Ok(Ok(event)) => return Ok(Some(event)),
        Ok(Err(mpsc::error::TryRecvError::Empty)) => {
            tokio::time::sleep(tick_rate).await;
            return Ok(None);
        }
        Ok(Err(mpsc::error::TryRecvError::Disconnected)) => return Ok(None),
        Err(_) => {}
    }

    if event::poll(tick_rate)? {
        Ok(Some(event::read()?))
    } else {
        Ok(None)
    }
}

/// Main event loop
async fn run_event_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &mut TuiState,
    tx: &mpsc::UnboundedSender<TuiEvent>,
    rx: &mut mpsc::UnboundedReceiver<TuiEvent>,
    analysis: &mut Option<AnalysisTask>,
) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    run_event_loop_with_explicit_bases(terminal, state, tx, rx, analysis, false, None).await
}

async fn run_event_loop_with_explicit_bases<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &mut TuiState,
    tx: &mpsc::UnboundedSender<TuiEvent>,
    rx: &mut mpsc::UnboundedReceiver<TuiEvent>,
    analysis: &mut Option<AnalysisTask>,
    explicit_bases: bool,
    execution_repo: Option<Arc<ReviewSession>>,
) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    let result = run_event_loop_inner(
        terminal,
        state,
        tx,
        rx,
        analysis,
        explicit_bases,
        execution_repo,
    )
    .await;
    join_cancelled_analysis(result, analysis).await
}

async fn run_event_loop_inner<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &mut TuiState,
    tx: &mpsc::UnboundedSender<TuiEvent>,
    rx: &mut mpsc::UnboundedReceiver<TuiEvent>,
    analysis: &mut Option<AnalysisTask>,
    mut explicit_bases: bool,
    execution_repo: Option<Arc<ReviewSession>>,
) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    let tick_rate = Duration::from_millis(100);

    loop {
        reap_finished_analysis(analysis, tx).await?;

        // Draw UI (clear first to handle any stdout pollution from subprocesses)
        terminal.clear()?;
        terminal.draw(|f| ui::draw(f, state))?;

        // Check for quit
        if state.should_quit {
            break;
        }

        // Poll for events with timeout
        if let Some(Event::Key(key)) = next_terminal_event(tick_rate).await? {
            // Skip key release events
            if key.kind == KeyEventKind::Release {
                continue;
            }
            // Handle key event. `r` starts a run only in idle normal mode;
            // wizard filter typing and the help overlay must still reach
            // `keys::handle_key`.
            if key.code == crossterm::event::KeyCode::Char('r')
                && intercepts_run_hotkey(state, analysis)
            {
                state.running = true;
                state.start_time = Some(std::time::Instant::now());
                state.message = "Starting analysis...".to_string();
                *analysis = Some(AnalysisTask::spawn_with_explicit_bases(
                    state.config.clone(),
                    tx.clone(),
                    explicit_bases,
                    execution_repo.clone(),
                ));
            } else {
                handle_selection_key(state, key, tx, &mut explicit_bases).await?;
            }
            if state.should_quit {
                break;
            }
        }

        // Process any pending async events
        while let Ok(evt) = rx.try_recv() {
            handle_tui_event(state, evt);
        }

        // Update message if running
        if state.running {
            state.update_message();
        }
    }

    Ok(())
}

async fn handle_selection_key(
    state: &mut TuiState,
    key: crossterm::event::KeyEvent,
    tx: &mpsc::UnboundedSender<TuiEvent>,
    explicit_bases: &mut bool,
) -> Result<()> {
    let commits_base_selection = state.wizard_mode == WizardMode::SelectBase
        && key.code == crossterm::event::KeyCode::Enter
        && !state.branch_selector.selected_bases.is_empty();
    keys::handle_key(state, key, tx).await?;
    if commits_base_selection && state.wizard_mode == WizardMode::None {
        *explicit_bases = true;
    }
    Ok(())
}

fn intercepts_run_hotkey(state: &TuiState, analysis: &Option<AnalysisTask>) -> bool {
    state.can_run_analysis
        && state.wizard_mode == WizardMode::None
        && !state.show_help
        && !state.running
        && analysis.is_none()
}

async fn join_cancelled_analysis(
    result: Result<()>,
    analysis: &mut Option<AnalysisTask>,
) -> Result<()> {
    let cancel = cancel_analysis(analysis).await;
    match (result, cancel) {
        // A second raw-mode Ctrl-C is the operator declining to wait for an
        // in-process synchronous stage to unwind. Preserve typed cancellation
        // over an earlier UI error so `run_tui` restores the terminal and main
        // exits through the established 130 path.
        (_, Err(err)) if crate::governor::is_cancellation(&err) => Err(err),
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), _) => Err(err),
        (Ok(()), Err(err)) => Err(err),
    }
}

/// Collect a finished analysis.
///
/// An error returned from here ENDS the TUI: an expired run is the one outcome
/// the operator cannot fix by pressing `r` again, and leaving them at an idle
/// screen would hide the fact that the review reached no verdict. Everything
/// else stays inside the session as an error message, exactly as before.
async fn reap_finished_analysis(
    analysis: &mut Option<AnalysisTask>,
    tx: &mpsc::UnboundedSender<TuiEvent>,
) -> Result<()> {
    if !analysis
        .as_ref()
        .is_some_and(|task| task.handle.is_finished())
    {
        return Ok(());
    }

    let mut task = analysis.take().expect("finished task was present");
    let fired_deadline = task.disarm_deadline();
    let expired = task.governor.cancel_reason();
    let joined = task.handle.await;
    // Before anything is returned: an expired run ends the session, and the
    // session ends in `process::exit`, so the kill must be finished by now or
    // the cargo/semgrep descendants outlive the safety net that stopped them.
    if let Some(termination) = fired_deadline {
        wait_for_deadline_termination(termination).await?;
    }
    match joined {
        Ok(Ok(())) => {}
        // The governor, not the error, is the authority on WHY a run stopped:
        // any stage may have returned the plain cancellation it always did.
        Ok(Err(err)) if crate::governor::is_cancellation(&err) => {
            if let Some(crate::governor::CancelReason::Deadline { budget }) = expired {
                return Err(crate::governor::DeadlineExceeded { budget }.into());
            }
        }
        Ok(Err(err)) => {
            let _ = tx.send(TuiEvent::Error {
                message: err.to_string(),
            });
        }
        Err(join_err) => {
            let _ = tx.send(TuiEvent::Error {
                message: format!("analysis task aborted: {join_err}"),
            });
        }
    }
    Ok(())
}

async fn cancel_analysis(analysis: &mut Option<AnalysisTask>) -> Result<()> {
    let Some(mut task) = analysis.take() else {
        return Ok(());
    };
    let fired_deadline = task.disarm_deadline();

    // Publish cancellation before returning, but move platform tree termination
    // off the event-loop thread. Windows may need to wait for taskkill; raw input
    // must remain live throughout that wait so a second Ctrl-C can force exit.
    let termination = task.governor.begin_background_cancel();
    let result = wait_for_cancelled_analysis(task.handle, termination).await;
    // The operator quit into a deadline that had already started killing the
    // tree. Their own cancel batch has nothing left to drain, so the kill that
    // matters is the deadline's, and it is still the one that must finish.
    if let Some(deadline_termination) = fired_deadline {
        if result.is_ok() {
            wait_for_deadline_termination(deadline_termination).await?;
        } else {
            deadline_termination.abort();
        }
    }
    result
}

async fn wait_for_cancelled_analysis(
    handle: tokio::task::JoinHandle<Result<()>>,
    termination: tokio::task::JoinHandle<()>,
) -> Result<()> {
    wait_for_tree_termination(Some(handle), termination).await
}

async fn wait_for_tree_termination(
    mut analysis: Option<tokio::task::JoinHandle<Result<()>>>,
    mut termination: tokio::task::JoinHandle<()>,
) -> Result<()> {
    const INPUT_BATCH: usize = 64;
    const FINAL_INPUT_DRAIN: Duration = Duration::from_millis(100);

    let reason = if analysis.is_some() {
        "cancellation"
    } else {
        "deadline"
    };
    let mut analysis_result = Ok(());
    let mut termination_result = None;
    let mut input_error = None;
    let mut final_input_deadline = None;
    let tick = Duration::from_millis(100);
    let mut input_ticks = tokio::time::interval_at(tokio::time::Instant::now() + tick, tick);
    input_ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let joins_finished = analysis.is_none() && termination_result.is_some();
        if joins_finished {
            // Once the joins are collected, bound how long a continuously
            // busy terminal can delay exit. An idle terminal exits immediately.
            let now = tokio::time::Instant::now();
            let deadline = final_input_deadline.get_or_insert(now + FINAL_INPUT_DRAIN);
            if now >= *deadline {
                break;
            }
        }

        // A blocking terminal poll returns Ready even on an idle TTY.
        // Drain only a bounded burst of ready events before polling the
        // joins, so neither ordinary queued keys nor an idle TTY starve them.
        let mut batch_full = input_error.is_none();
        if batch_full {
            for _ in 0..INPUT_BATCH {
                match next_terminal_event(Duration::ZERO).await {
                    Ok(Some(input)) if is_raw_ctrl_c(Some(&input)) => {
                        // A buffered second Ctrl-C still wins when all
                        // joins are ready for collection.
                        if let Some(handle) = &analysis {
                            handle.abort();
                        }
                        return Err(crate::governor::Cancelled.into());
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        batch_full = false;
                        break;
                    }
                    Err(err) => {
                        // A broken terminal must not detach the owned analysis
                        // or process-tree cleanup before reporting the error.
                        input_error = Some(err);
                        batch_full = false;
                        break;
                    }
                }
            }
        }
        if joins_finished && !batch_full {
            break;
        }
        tokio::select! {
            biased;
            joined = async { analysis.as_mut().expect("analysis join is pending").await }, if analysis.is_some() => {
                analysis_result = match joined {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(err)) if crate::governor::is_cancellation(&err) => Ok(()),
                    Ok(Err(err)) => Err(err),
                    Err(join_err) => Err(anyhow::anyhow!("analysis task aborted: {join_err}")),
                };
                analysis = None;
            }
            finished = &mut termination, if termination_result.is_none() => {
                termination_result = Some(finished);
            }
            _ = tokio::task::yield_now(), if batch_full => {}
            _ = input_ticks.tick(), if !batch_full && input_error.is_none() => {}
        }
    }

    if let Err(join_error) = termination_result.expect("termination branch completed") {
        return Err(anyhow::anyhow!(
            "{reason} tree-termination worker failed: {join_error}"
        ));
    }
    analysis_result?;
    if let Some(err) = input_error {
        return Err(err);
    }
    Ok(())
}

fn is_raw_ctrl_c(event: Option<&Event>) -> bool {
    matches!(
        event,
        Some(Event::Key(key))
            if key.kind == KeyEventKind::Press
                && key.code == crossterm::event::KeyCode::Char('c')
                && key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL)
    )
}

/// Handle async TUI events
fn handle_tui_event(state: &mut TuiState, event: TuiEvent) {
    match event {
        TuiEvent::Tick => {
            state.update_message();
        }
        TuiEvent::Key(_) => {
            // Handled in event loop
        }
        TuiEvent::ProfileReady {
            profile,
            cli_detection,
        } => {
            state.config.profile = profile.clone();
            state.config.profile_at_cli_detection = cli_detection;
            let check_names = state.config.profile.get_check_names();
            state.init_checks(&check_names);
            state.checks_state.selected = 0;
            state.checks_state.scroll_offset = 0;
        }
        TuiEvent::CheckQueued { name } => {
            state.update_check(&name, types::CheckLifecycle::Pending);
        }
        TuiEvent::CheckStarted { name } => {
            state.update_check(&name, types::CheckLifecycle::Running);
        }
        TuiEvent::CheckCompleted { result } => {
            state.set_check_result(&result);
        }
        TuiEvent::DiffsReady { diffs } => {
            state.set_diffs(&diffs);
        }
        TuiEvent::HeuristicsReady { result } => {
            state.set_heuristics(&result);
        }
        TuiEvent::ArtifactsReady { dir } => {
            state.set_artifacts(&dir);
        }
        TuiEvent::AnalysisComplete { report } => {
            state.running = false;
            state.report = Some(report);
            // No dedicated report view exists; point at the panels that do render.
            state.message =
                "Analysis complete! [1-6] browse panels  [4] artifacts  [q]uit".to_string();
        }
        TuiEvent::Error { message } => {
            state.running = false;
            state.message = format!("Error: {}", message);
        }
    }
}

fn map_check_event(event: CheckEvent) -> TuiEvent {
    match event {
        // `Started` is the run considering the check; the governor may hold it
        // in the queue for minutes yet. `Running` is the one that means a
        // process began, so it is the one that lights the spinner.
        CheckEvent::Started { name } => TuiEvent::CheckQueued { name },
        CheckEvent::Running { name } => TuiEvent::CheckStarted { name },
        CheckEvent::Completed { result } => TuiEvent::CheckCompleted { result },
        CheckEvent::Skipped { name } => TuiEvent::CheckCompleted {
            result: Box::new(CheckResult {
                name,
                status: CrateCheckStatus::Skipped,
                duration: Duration::ZERO,
                output: "Skipped in current context.".to_string(),
                cached: false,
                provenance: None,
            }),
        },
    }
}

/// Initialize TUI state with branch info and check list
fn initialize_state(state: &mut TuiState) -> Result<Option<Arc<ReviewSession>>> {
    // Try to resolve branches
    let original = App::from_config(state.config.clone())?;
    let app = original.independent_review()?.unwrap_or(original);
    let repo = &app.repo;

    // Refresh refs (honours --no-fetch / local-only / remote-only)
    app.prepare_refs()?;

    // Populate branch list for wizard
    if let Ok(branch_list) = repo.list_branches() {
        state.branch_selector.local_branches =
            branch_list.local.iter().map(|b| b.name.clone()).collect();
        state.branch_selector.remote_branches =
            branch_list.remote.iter().map(|b| b.name.clone()).collect();
        state.branch_selector.current_branch = branch_list.current.clone();
    }

    if let Ok(target) = repo.resolve_target(&app.config) {
        state.target_branch = target.name;
    }

    if let Ok(bases) = repo.resolve_bases(&app.config) {
        state.base_branches = bases.iter().map(|b| b.name.clone()).collect();
    }

    // Initialize checks list from profile
    let check_names = state.config.profile.get_check_names();
    state.init_checks(&check_names);

    // Update message to include branch selection hint
    state.message = "[b]ranch wizard [r]un [1-6]panel [?]help [q]uit".to_string();

    Ok(Some(Arc::new(ReviewSession {
        workspace: app.execution_repo.clone(),
        original_profile: state.config.profile.clone(),
        original_cli_detection: state.config.profile_at_cli_detection.clone(),
    })))
}

/// Run the TUI in state-only mode (`prview state --tui`)
pub async fn run_tui_state(config: Config, repo_state: crate::state::RepoState) -> Result<()> {
    // Setup terminal
    enable_raw_mode()?;
    let mut out = stdout();
    if let Err(err) = execute!(out, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(err.into());
    }
    let backend = CrosstermBackend::new(out);
    let mut terminal = match Terminal::new(backend) {
        Ok(terminal) => terminal,
        Err(err) => {
            let _ = disable_raw_mode();
            let mut rollback_out = stdout();
            let _ = execute!(rollback_out, LeaveAlternateScreen);
            return Err(err.into());
        }
    };
    if let Err(err) = terminal.hide_cursor() {
        let _ = cleanup_terminal(&mut terminal);
        return Err(err.into());
    }

    let run_result = async {
        let mut state = TuiState::new_state_view(config, repo_state);
        let (tx, mut rx) = mpsc::unbounded_channel::<TuiEvent>();
        let mut analysis = None;
        run_event_loop(&mut terminal, &mut state, &tx, &mut rx, &mut analysis).await
    }
    .await;

    let cleanup_result = cleanup_terminal(&mut terminal);
    finish_tui_run(run_result, cleanup_result)
}

/// Run the full analysis pipeline asynchronously.
///
/// All `git2::Repository` (non-Send) access is done synchronously before
/// the first `.await`, so the resulting future is `Send` and can be used
/// with `tokio::spawn` on a multi-threaded runtime.
pub async fn run_analysis(
    config: Config,
    tx: mpsc::UnboundedSender<TuiEvent>,
    governor: Arc<crate::governor::ResourceGovernor>,
) -> Result<()> {
    run_analysis_with_explicit_bases(config, tx, governor, false).await
}

pub(crate) async fn run_analysis_with_explicit_bases(
    config: Config,
    tx: mpsc::UnboundedSender<TuiEvent>,
    governor: Arc<crate::governor::ResourceGovernor>,
    explicit_bases: bool,
) -> Result<()> {
    run_analysis_with_workspace(config, tx, governor, explicit_bases, None).await
}

async fn run_analysis_with_workspace(
    config: Config,
    tx: mpsc::UnboundedSender<TuiEvent>,
    governor: Arc<crate::governor::ResourceGovernor>,
    explicit_bases: bool,
    execution_repo: Option<Arc<ReviewSession>>,
) -> Result<()> {
    let t_start = std::time::Instant::now();
    let ledger = crate::ledger::TaskLedger::new()
        .with_explicit_bases(config.bases_were_explicitly_selected(explicit_bases));

    // --- Sync phase: all git2 (non-Send) work happens here ---
    // `blocking_stage` keeps a one-worker runtime able to poll q/Escape while
    // this closure occupies the thread; git2 stays on this thread and is
    // dropped before the first `.await`.
    let (
        config,
        diffs,
        target,
        bases,
        target_snap,
        base_snap,
        worktree_clean,
        worktree_status_digest,
        worktree_dirty_paths,
        worktree_head_sha,
    ) = crate::governor::blocking_stage(|| -> Result<_> {
        let mut config = config;
        if let Some(session) = &execution_repo {
            config.profile = session.original_profile.clone();
            config.profile_at_cli_detection = session.original_cli_detection.clone();
        }
        let original = App::from_config(config)?;
        let retained_workspace = execution_repo.and_then(|session| session.workspace.clone());
        let app = match retained_workspace {
            Some(workspace) if original.remote_review_requested() => {
                original.review_in_workspace(workspace)?
            }
            _ => original.independent_review()?.unwrap_or(original),
        };
        ledger.retain_execution_repo(app.execution_repo.clone());
        // Freeze cleanliness before any check runs or artifact is written (R4-19).
        // This closure runs inside the TUI run scope and blocking_stage, so the
        // event loop can cancel even while libgit2 scans a large worktree.
        let worktree = app.operator_worktree_provenance();
        let worktree_clean = worktree.clean;
        let worktree_status_digest = worktree.status_digest;
        let worktree_dirty_paths = worktree.dirty_paths;
        let worktree_head_sha = worktree.head_sha;
        app.prepare_refs()?;
        let target = app.repo.resolve_target(&app.config)?;
        let bases = app.repo.resolve_bases(&app.config)?;
        let diff_bases = app.repo.resolve_diff_bases(&app.config, &target, &bases);
        let diffs = app
            .repo
            .generate_diffs(&target, &diff_bases, app.config.quiet)?;

        // Create snapshots synchronously (for remote/remote-only mode)
        let target_snap = if app.config.remote_mode || app.config.remote_only {
            app.repo.create_snapshot(&target.commit_id).ok()
        } else {
            None
        };
        let base_snap = if app.config.remote_mode || app.config.remote_only {
            bases
                .first()
                .and_then(|b| app.repo.create_snapshot(&b.commit_id).ok())
        } else {
            None
        };

        let mut config = app.config.clone();
        config.pinned_target = Some(target.clone());
        // Pin the captured base range with the target: a check that needs a base
        // must read the SHA this pack's diff was computed from, never re-resolve
        // a symbolic base ref that may have moved since capture.
        // The change the test-scope decision reads, from the SAME pinned range
        // the pack diff used. Mirrors headless `App::run`; see
        // `crate::checks::scope`.
        // Frozen before the run, exactly as headless does it: whether the tree
        // the checks may read is the operator's own, and whether it is clean.
        config.operator_worktree_clean = worktree_clean;
        config.changed_paths = diff_bases
            .first()
            .and_then(|base| app.repo.changed_paths(base, &target).ok())
            .map(|paths| crate::checks::scope::ChangeSet::new(paths, diff_bases.len() == 1));
        config.pinned_diff_bases = Some(diff_bases);
        crate::prepare_review_profile(&mut config, &ledger)?;
        // app (with git2::Repository) is dropped here
        Ok((
            config,
            diffs,
            target,
            bases,
            target_snap,
            base_snap,
            worktree_clean,
            worktree_status_digest,
            worktree_dirty_paths,
            worktree_head_sha,
        ))
    })?;

    // --- Async phase: all work below is Send-safe ---

    ensure_analysis_active(&governor)?;

    let _ = tx.send(TuiEvent::ProfileReady {
        profile: config.profile.clone(),
        cli_detection: config.profile_at_cli_detection.clone(),
    });
    let _ = tx.send(TuiEvent::DiffsReady {
        diffs: diffs.clone(),
    });

    // The same early refusal as headless: an --output-dir the pack writer
    // would refuse fails before the checks run, not after.
    if let Some(out_dir) = config.explicit_output_dir()? {
        crate::artifacts::validate_explicit_output_dir(&out_dir)?;
    }

    // Run all checks with event callbacks for real-time updates
    let tx_checks = tx.clone();
    // The TUI honours `--deadline`/`--no-deadline`, so it honours the
    // per-command caps an explicit budget implies, exactly as headless does.
    // It does not keep incomplete evidence when its deadline fires: the
    // checks it finished are on screen until the operator leaves.
    let (check_results, skipped_checks) = crate::checks::with_command_caps(
        crate::config::command_caps_for_config(&config),
        crate::checks::run_all_with_events(&config, &ledger, &governor, move |event| {
            let tx = tx_checks.clone();
            let _ = tx.send(map_check_event(event));
        }),
    )
    .await?;
    ensure_analysis_active(&governor)?;

    // The test scope as the CHECKS saw it, read back from the ledger. Mirrors
    // headless `App::run`: the decision is made inside `run_all`, where the
    // tree the checks read first becomes known, and the ledger is what carries
    // it past the frame that made it.
    let run_scope = ledger.test_scope();

    // Run heuristics
    let heuristics = if let Some(ref snap) = target_snap {
        let analysis_root = snap.path.clone();
        // `run_all` records analysis-root provenance itself; only this scope
        // knows which commit that root was extracted from.
        let mut result = crate::heuristics::run_with_diagnostics(
            &config,
            Some(analysis_root.as_path()),
            Some(&ledger),
        )
        .await?;
        result.analysis_sha = Some(snap.sha.clone());

        // Base snapshot regression
        if let Some(ref base_snap) = base_snap
            && let Ok(base_result) =
                crate::heuristics::run_all(&config, Some(&base_snap.path)).await
        {
            let base_sha = bases.first().map(|b| b.commit_id.as_str()).unwrap_or("");
            // compute_delta_checked returns None when loctree was blind on a
            // side; assigning directly keeps a fabricated delta out of the TUI.
            result.regression = crate::heuristics::compute_delta_checked(
                &base_result,
                &result,
                base_sha,
                &target.commit_id,
            );
        }
        result
    } else {
        run_tui_local_heuristics(&config, &target.commit_id, &ledger).await?
    };
    ensure_analysis_active(&governor)?;
    let _ = tx.send(TuiEvent::HeuristicsReady {
        result: heuristics.clone(),
    });

    // Generate artifacts. Same `blocking_stage` as headless `App::run`: the
    // pipeline is synchronous and does not yield, so a single-worker runtime
    // must keep a thread free to poll the event loop (q/Escape → cancel).
    ensure_analysis_active(&governor)?;
    let artifacts_dir = crate::governor::blocking_stage(|| {
        crate::artifacts::generate(crate::artifacts::GenerateInput {
            config: &config,
            ledger: &ledger,
            scope: run_scope.as_ref(),
            diffs: &diffs,
            checks: &check_results,
            heuristics: Some(&heuristics),
            resolved_target: &target,
            resolved_bases: &bases,
            run_start: t_start,
            skipped_checks,
            worktree_clean,
            worktree_status_digest,
            worktree_dirty_paths,
            worktree_head_sha,
            governor: &governor,
        })
    })?;
    let _ = tx.send(TuiEvent::ArtifactsReady {
        dir: artifacts_dir.clone(),
    });

    // Build final report
    let report = crate::output::Report {
        target: target.name,
        bases: bases.iter().map(|b| b.name.clone()).collect(),
        diffs,
        checks: check_results,
        heuristics: Some(heuristics),
        artifacts_dir,
        duration: t_start.elapsed(),
        unchanged: false,
    };

    let _ = tx.send(TuiEvent::AnalysisComplete { report });

    Ok(())
}

/// Non-remote TUI runs still have an exact snapshot for explicit targets.
/// Reuse the headless selection so checks, context and heuristics read one tree.
async fn run_tui_local_heuristics(
    config: &Config,
    target_commit: &str,
    ledger: &crate::ledger::TaskLedger,
) -> Result<crate::heuristics::HeuristicsResult> {
    crate::run_local_heuristics(config, target_commit, ledger).await
}

fn ensure_analysis_active(governor: &crate::governor::ResourceGovernor) -> Result<()> {
    if governor.is_cancelled() {
        return Err(governor.cancellation_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_config;
    use crate::tui::types::CheckLifecycle;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn default_config() -> Config {
        test_config()
    }

    #[tokio::test]
    async fn base_selection_intent_commits_only_on_confirmation_and_survives_later_runs() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut state = TuiState::new(default_config());
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut explicit = false;
        state.start_base_wizard();
        state.branch_selector.selected_bases = vec!["main".to_owned()];
        handle_selection_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &tx,
            &mut explicit,
        )
        .await
        .unwrap();
        assert!(!explicit, "an abandoned working selection is not a request");
        state.start_base_wizard();
        handle_selection_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &tx,
            &mut explicit,
        )
        .await
        .unwrap();
        assert!(!explicit, "an empty confirmation changes no bases");
        state.start_base_wizard();
        state.branch_selector.selected_bases = vec!["main".to_owned()];
        handle_selection_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &tx,
            &mut explicit,
        )
        .await
        .unwrap();
        assert!(explicit);
        assert_eq!(state.config.bases, ["main"]);
        state.start_base_wizard();
        state.branch_selector.selected_bases = vec!["other".to_owned()];
        handle_selection_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &tx,
            &mut explicit,
        )
        .await
        .unwrap();
        assert!(
            explicit,
            "a later cancelled wizard preserves committed intent"
        );
        assert_eq!(state.config.bases, ["main"]);
    }

    #[tokio::test]
    async fn exact_target_tui_heuristics_use_prepared_scan_tree() {
        let operator = tempfile::tempdir().unwrap();
        let selected = tempfile::tempdir().unwrap();
        std::fs::write(operator.path().join("dirty.js"), "const broken = ;\n").unwrap();
        let mut config = default_config();
        config.repo_root = operator.path().to_path_buf();
        config.scan_dir_override = Some(selected.path().to_path_buf());
        config.run_heuristics = false;

        let result = run_tui_local_heuristics(&config, "target-commit", &Default::default())
            .await
            .unwrap();
        assert_eq!(
            result.analysis_root,
            Some(selected.path().display().to_string()),
            "the TUI must name the prepared target tree, not the dirty operator tree"
        );
        assert_eq!(result.analysis_sha.as_deref(), Some("target-commit"));
    }

    #[test]
    fn profile_event_replaces_visible_checks_and_allows_next_run_refresh() {
        let mut config = default_config();
        config.requested_profile = Some(crate::cli::Profile::Auto);
        config.profile_at_cli_detection = Some(config.profile.clone());
        let mut state = TuiState::new(config);
        state.init_checks(&state.config.profile.get_check_names());

        let js = crate::config::test_js_profile(true);
        handle_tui_event(
            &mut state,
            TuiEvent::ProfileReady {
                profile: js.clone(),
                cli_detection: Some(js.clone()),
            },
        );
        assert_eq!(state.config.profile, js);
        assert_eq!(state.config.profile_at_cli_detection, Some(js));
        assert!(
            state
                .checks_state
                .entries
                .iter()
                .any(|entry| entry.name == "ESLint")
        );
        state.update_check("ESLint", CheckLifecycle::Running);
        assert_eq!(
            state
                .checks_state
                .entries
                .iter()
                .find(|entry| entry.name == "ESLint")
                .unwrap()
                .status,
            CheckLifecycle::Running
        );

        let rust = crate::config::test_rust_profile(true);
        handle_tui_event(
            &mut state,
            TuiEvent::ProfileReady {
                profile: rust.clone(),
                cli_detection: Some(rust.clone()),
            },
        );
        assert_eq!(state.config.profile, rust);
        assert_eq!(state.config.profile_at_cli_detection, Some(rust));
        assert!(
            state
                .checks_state
                .entries
                .iter()
                .any(|entry| entry.name == "Clippy")
        );
        assert!(
            !state
                .checks_state
                .entries
                .iter()
                .any(|entry| entry.name == "ESLint")
        );
        assert!(
            state
                .checks_state
                .entries
                .iter()
                .all(|entry| entry.status == CheckLifecycle::Pending)
        );

        let manual = crate::config::test_js_profile(true);
        let original_detection = crate::config::test_generic_profile();
        handle_tui_event(
            &mut state,
            TuiEvent::ProfileReady {
                profile: manual.clone(),
                cli_detection: Some(original_detection.clone()),
            },
        );
        assert_eq!(state.config.profile, manual);
        assert_eq!(
            state.config.profile_at_cli_detection,
            Some(original_detection)
        );
    }

    #[test]
    fn cancelled_preflight_cannot_enter_raw_mode_after_work_returns_ok() {
        let governor = crate::governor::ResourceGovernor::new();
        governor.cancel();

        let error = finish_tui_preflight(Ok(()), &governor)
            .expect_err("a late startup interrupt must not become TUI success");

        assert!(crate::governor::is_cancellation(&error), "{error:#}");
    }

    #[test]
    fn terminal_cleanup_context_preserves_typed_cancellation() {
        let error = finish_tui_run(
            Err(crate::governor::Cancelled.into()),
            Err(anyhow::anyhow!("raw-mode cleanup failed")),
        )
        .expect_err("cleanup context must not erase cancellation");

        assert!(crate::governor::is_cancellation(&error), "{error:#}");
        assert!(
            error.to_string().contains("terminal cleanup failed"),
            "cleanup failure remains visible: {error:#}"
        );
    }

    #[test]
    fn reported_repeat_or_release_does_not_force_cancel() {
        let pressed = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        assert!(is_raw_ctrl_c(Some(&pressed)));

        let mut repeated = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        repeated.kind = KeyEventKind::Repeat;
        assert!(
            !is_raw_ctrl_c(Some(&Event::Key(repeated))),
            "a terminal-reported repeat is not a second interrupt"
        );

        let mut released = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        released.kind = KeyEventKind::Release;
        assert!(!is_raw_ctrl_c(Some(&Event::Key(released))));
    }

    #[tokio::test]
    async fn second_ctrl_c_stays_live_while_tree_termination_blocks() {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let termination = tokio::task::spawn_blocking(move || {
            entered_tx
                .send(())
                .expect("test still waits for the termination worker");
            release_rx
                .recv()
                .expect("test releases the blocking termination worker");
        });
        entered_rx
            .await
            .expect("blocking termination worker must start");

        let analysis = tokio::spawn(std::future::pending::<Result<()>>());
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        for _ in 0..128 {
            input_tx
                .send(press(crossterm::event::KeyCode::Char('x')))
                .expect("prefill ordinary keys ahead of the second Ctrl-C");
        }
        input_tx
            .send(Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('c'),
                crossterm::event::KeyModifiers::CONTROL,
            )))
            .expect("inject the second Ctrl-C");

        let wait = TEST_INPUT_EVENTS.scope(
            std::cell::RefCell::new(input_rx),
            wait_for_cancelled_analysis(analysis, termination),
        );
        let error = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("second Ctrl-C must not wait for tree termination")
            .expect_err("second Ctrl-C returns typed forced cancellation");

        release_tx
            .send(())
            .expect("release the blocking termination worker");
        assert!(crate::governor::is_cancellation(&error), "{error:#}");
    }

    #[tokio::test]
    async fn ready_second_ctrl_c_wins_over_completed_analysis_and_termination() {
        let analysis = tokio::spawn(async { Ok(()) });
        let termination = tokio::spawn(async {});
        while !analysis.is_finished() || !termination.is_finished() {
            tokio::task::yield_now().await;
        }

        let (input_tx, input_rx) = mpsc::unbounded_channel();
        for _ in 0..4096 {
            input_tx
                .send(press(crossterm::event::KeyCode::Char('x')))
                .expect("prefill ordinary keys ahead of the second Ctrl-C");
        }
        input_tx
            .send(Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('c'),
                crossterm::event::KeyModifiers::CONTROL,
            )))
            .expect("prefill the second Ctrl-C");

        let error = TEST_INPUT_EVENTS
            .scope(
                std::cell::RefCell::new(input_rx),
                wait_for_cancelled_analysis(analysis, termination),
            )
            .await
            .expect_err("a ready second Ctrl-C must win the completion handoff");

        assert!(crate::governor::is_cancellation(&error), "{error:#}");
    }

    #[tokio::test]
    async fn cancelled_analysis_finishes_with_continuously_ready_input() {
        let analysis = tokio::spawn(async { Ok(()) });
        let termination = tokio::spawn(async {});
        let wait = TEST_CONTINUOUS_INPUT.scope(
            press(crossterm::event::KeyCode::Char('x')),
            wait_for_cancelled_analysis(analysis, termination),
        );

        tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .expect("continuous input must not keep the TUI open after both joins")
            .expect("ordinary keys must not force cancellation");
    }

    struct ChannelInterrupts(tokio::sync::mpsc::UnboundedReceiver<()>);

    impl crate::governor::Interrupts for ChannelInterrupts {
        async fn next(&mut self) -> crate::governor::Interrupt {
            if self.0.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
            crate::governor::Interrupt::Operator
        }

        fn abandon_run(&mut self) {}
    }

    #[tokio::test]
    async fn signal_ready_at_raw_mode_handoff_is_not_dropped() {
        let governor = Arc::new(crate::governor::ResourceGovernor::new());
        let (interrupt_tx, interrupt_rx) = tokio::sync::mpsc::unbounded_channel();
        let supervisor = crate::governor::InterruptSupervisor::start(
            Arc::clone(&governor),
            ChannelInterrupts(interrupt_rx),
        );
        interrupt_tx.send(()).unwrap();

        let error = PreRawModeGuard {
            governor,
            supervisor,
            execution_repo: None,
        }
        .handoff()
        .await
        .expect_err("a signal already pending at handoff must cancel startup");

        assert!(crate::governor::is_cancellation(&error), "{error:#}");
    }

    #[cfg(unix)]
    struct InterruptWhenFileExists {
        path: std::path::PathBuf,
        delivered: bool,
    }

    #[cfg(unix)]
    impl InterruptWhenFileExists {
        fn new(path: std::path::PathBuf) -> Self {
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
            // Opening with shell redirection publishes an empty file before
            // `printf` writes the PID. Existence is not process readiness and
            // can fire cancellation before the parent has registered the just-
            // spawned group; wait for a complete numeric payload instead.
            while crate::proc::read_published_unix_pid(&self.path).is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            self.delivered = true;
            crate::governor::Interrupt::Operator
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn remote_tui_records_invocation_provenance_separately_from_execution() {
        let (caller, home, mut config) = crate::checks::caller_guard_tests::fixture();
        let _home = crate::config::override_test_prview_home(home.path());
        let source = git2::Repository::open(caller.path()).unwrap();
        let head = source.head().unwrap().target().unwrap();
        source
            .reference("refs/remotes/origin/main", head, true, "fixture")
            .unwrap();
        std::fs::write(
            caller.path().join("source.txt"),
            "dirty invocation source\n",
        )
        .unwrap();
        let before = crate::artifacts::capture_worktree_provenance(caller.path());
        config.remote_mode = true;
        config.target = Some("main".to_owned());
        config.bases = vec!["main".to_owned()];
        config.do_fetch = false;
        config.run_tests = false;
        config.run_lint = false;
        config.run_heuristics = false;
        config.skip_security = true;
        config.create_zip = false;
        let output = home.path().join("pack");
        config.output_dir = Some(output.clone());
        let (tx, _rx) = mpsc::unbounded_channel();
        let governor = Arc::new(crate::governor::ResourceGovernor::new());
        run_analysis(config, tx, governor).await.unwrap();
        let provenance: serde_json::Value = serde_json::from_slice(
            &std::fs::read(output.join("00_summary/PROVENANCE.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(provenance["operator_worktree"]["clean"], false);
        assert_eq!(
            provenance["operator_worktree"]["status_digest"].as_str(),
            before.status_digest.as_deref()
        );
        assert_eq!(
            provenance["worktree_head_sha"].as_str(),
            before.head_sha.as_deref()
        );
        assert_eq!(
            std::fs::read(caller.path().join("source.txt")).unwrap(),
            b"dirty invocation source\n"
        );
    }

    #[test]
    fn remote_tui_preflight_refreshes_owned_refs_without_touching_caller_refs() {
        assert_preflight_ref_ownership(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn tui_preflight_retains_a_pr_oid_across_a_successful_force_push_fetch() {
        assert_session_refresh("pinned").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn tui_retained_session_still_refreshes_an_unpinned_pr_target() {
        assert_session_refresh("fresh").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn tui_retained_session_does_not_hide_a_failed_fetch() {
        assert_session_refresh("offline").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn tui_retained_session_preserves_local_wizard_selection_semantics() {
        assert_session_refresh("local").await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tui_session_rebases_auto_profile_again_after_a_target_switch() {
        assert_repeated_profile_runs(false, false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tui_session_preserves_a_manual_profile_override_across_detection_events() {
        assert_repeated_profile_runs(true, false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tui_local_start_retains_profile_authority_after_remote_wizard_runs() {
        assert_repeated_profile_runs(false, true).await;
    }

    fn select_session_target(state: &mut TuiState, remote: bool, target: &str, base: &str) {
        state.start_target_wizard();
        state.branch_selector.show_local = !remote;
        state.branch_selector.selected = state
            .get_filtered_branches()
            .iter()
            .position(|name| name.as_str() == target)
            .expect("fixture target in actual wizard");
        state.select_branch();
        state.branch_selector.show_local = !remote;
        state.branch_selector.selected = state
            .get_filtered_branches()
            .iter()
            .position(|name| name.as_str() == base)
            .expect("fixture base in actual wizard");
        state.select_branch();
        state.finish_base_selection();
        assert_eq!(state.config.remote_mode, remote);
        assert_eq!(state.config.target.as_deref(), Some(target));
        assert_eq!(state.config.bases, vec![base]);
    }

    // Current-thread runtimes retain the fixture's thread-local home through
    // real spawned tasks; no process-global environment mutation is needed.
    async fn assert_repeated_profile_runs(manual: bool, local_start: bool) {
        let (caller, home, mut config) = crate::checks::caller_guard_tests::fixture();
        let _home = crate::config::override_test_prview_home(home.path());
        let source = git2::Repository::open(caller.path()).unwrap();
        let baseline = source.head().unwrap().peel_to_commit().unwrap();
        source.branch("baseline", &baseline, false).unwrap();
        std::fs::write(caller.path().join("Cargo.toml"), "[package]\nname = \"tui_profile_fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
        std::fs::write(
            caller.path().join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"tui_profile_fixture\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        std::fs::write(caller.path().join("lib.rs"), "pub fn value() -> u8 { 1 }\n").unwrap();
        let mut index = source.index().unwrap();
        for path in ["Cargo.toml", "Cargo.lock", "lib.rs"] {
            index.add_path(std::path::Path::new(path)).unwrap();
        }
        index.write().unwrap();
        let tree = source.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("fixture", "fixture@example.invalid").unwrap();
        let rust = source
            .commit(
                Some("HEAD"),
                &sig,
                &sig,
                "Rust profile",
                &tree,
                &[&baseline],
            )
            .unwrap();
        let upstream = home.path().join("upstream.git");
        let bare = git2::Repository::init_bare(&upstream).unwrap();
        assert!(
            crate::git::git_cmd()
                .args(["-c", "core.hooksPath=", "fetch", "--quiet"])
                .arg(caller.path())
                .arg("+refs/heads/*:refs/heads/*")
                .current_dir(&upstream)
                .status()
                .unwrap()
                .success()
        );
        let old = bare.find_commit(rust).unwrap();
        let mut builder = bare.treebuilder(Some(&old.tree().unwrap())).unwrap();
        for path in ["Cargo.toml", "Cargo.lock", "lib.rs"] {
            builder.remove(path).unwrap();
        }
        builder
            .insert(
                "package.json",
                bare.blob(b"{\"name\":\"fixture\",\"version\":\"0.0.0\"}\n")
                    .unwrap(),
                0o100644,
            )
            .unwrap();
        builder
            .insert(
                "index.js",
                bare.blob(b"export const value = 1;\n").unwrap(),
                0o100644,
            )
            .unwrap();
        let js = bare
            .commit(
                Some("refs/heads/next"),
                &sig,
                &sig,
                "JS target",
                &bare.find_tree(builder.write().unwrap()).unwrap(),
                &[&old],
            )
            .unwrap();
        source.remote("origin", upstream.to_str().unwrap()).unwrap();
        config.requested_profile = Some(crate::cli::Profile::Auto);
        config.refresh_profile_from_tree(caller.path()).unwrap();
        assert_eq!(config.profile.kind, crate::config::ProfileKind::Rust);
        config.profile_at_cli_detection = Some(if manual {
            crate::config::test_generic_profile()
        } else {
            config.profile.clone()
        });
        let original_profile = config.profile.clone();
        let original_detection = config.profile_at_cli_detection.clone();
        let caches = [
            config.cache_dir(),
            config.cargo_build_cache_dir(),
            config.uv_env_root(),
        ];
        for path in &caches {
            assert!(path.starts_with(home.path()));
            assert!(!path.starts_with(caller.path()));
        }
        config.remote_mode = !local_start;
        config.target = Some("main".to_owned());
        config.bases = vec!["baseline".to_owned()];
        config.do_fetch = true;
        config.run_tests = false;
        config.run_lint = false;
        config.run_heuristics = false;
        config.skip_security = true;
        config.create_zip = false;
        let mut state = TuiState::new(config);
        let (_interrupt_tx, interrupt_rx) = mpsc::unbounded_channel();
        let preflight = initialize_state_supervised(&mut state, ChannelInterrupts(interrupt_rx))
            .await
            .unwrap();
        let retained = preflight.execution_repo.clone();
        preflight.handoff().await.unwrap();
        // Ambient preflight intentionally fetches; establish the caller baseline
        // only after that existing behavior has completed.
        let head = std::fs::read(source.path().join("HEAD")).unwrap();
        let caller_index = std::fs::read(source.path().join("index")).unwrap();
        let mut remote_main = source
            .find_reference("refs/remotes/origin/main")
            .ok()
            .and_then(|r| r.target());
        let stages = [
            (true, "main", "baseline"),
            (true, "main", "baseline"),
            (true, "next", "main"),
            (false, "main", "baseline"),
            (true, "next", "main"),
        ];
        for (run, (remote, target, base)) in stages.into_iter().enumerate() {
            select_session_target(&mut state, remote, target, base);
            let output = home.path().join(format!("pack-{run}"));
            state.config.output_dir = Some(output.clone());
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut task = AnalysisTask::spawn_with_explicit_bases(
                state.config.clone(),
                tx,
                true,
                retained.clone(),
            );
            let result = (&mut task.handle).await.unwrap();
            if let Some(deadline) = task.disarm_deadline() {
                deadline.await.unwrap();
            }
            result.unwrap_or_else(|err| {
                panic!("matrix stage {run} remote={remote} target={target} base={base}: {err:#}")
            });
            let mut profiles = 0;
            while let Ok(event) = rx.try_recv() {
                if matches!(event, TuiEvent::ProfileReady { .. }) {
                    profiles += 1;
                }
                handle_tui_event(&mut state, event);
            }
            assert_eq!(profiles, 1, "actual prepared profile event at stage {run}");
            assert_eq!(
                state.config.profile.kind,
                if target == "main" || manual {
                    crate::config::ProfileKind::Rust
                } else {
                    crate::config::ProfileKind::Js
                }
            );
            let provenance: serde_json::Value = serde_json::from_slice(
                &std::fs::read(output.join("00_summary/PROVENANCE.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(
                provenance["target_sha"],
                if target == "main" { rust } else { js }.to_string()
            );
            assert_eq!(
                provenance["base_sha"],
                if base == "main" { rust } else { baseline.id() }.to_string()
            );
            if run == 0 {
                let contents = || -> std::collections::BTreeMap<_, _> {
                    walkdir::WalkDir::new(&output)
                        .into_iter()
                        .map(Result::unwrap)
                        .filter(|entry| entry.file_type().is_file())
                        .map(|entry| {
                            (
                                entry.path().strip_prefix(&output).unwrap().to_path_buf(),
                                std::fs::read(entry.path()).unwrap(),
                            )
                        })
                        .collect()
                };
                let before = contents();
                let (tx, mut rx) = mpsc::unbounded_channel();
                let mut repeated = AnalysisTask::spawn_with_explicit_bases(
                    state.config.clone(),
                    tx,
                    true,
                    retained.clone(),
                );
                let error = (&mut repeated.handle).await.unwrap().unwrap_err();
                if let Some(deadline) = repeated.disarm_deadline() {
                    deadline.await.unwrap();
                }
                assert!(
                    format!("{error:#}").contains("immutable pack"),
                    "same explicit output must be refused after profile preparation: {error:#}"
                );
                while let Ok(event) = rx.try_recv() {
                    handle_tui_event(&mut state, event);
                }
                assert_eq!(
                    contents(),
                    before,
                    "failed reuse must preserve every byte of the first pack"
                );
            }
            let roots = output.join("00_summary/EXECUTION_ROOTS.json");
            assert_eq!(
                roots.exists(),
                remote,
                "execution boundary follows wizard selection"
            );
            if remote {
                let roots: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(roots).unwrap()).unwrap();
                assert_eq!(
                    roots["caller_root"],
                    std::fs::canonicalize(caller.path())
                        .unwrap()
                        .to_string_lossy()
                        .as_ref()
                );
                assert_eq!(
                    roots["output_root"],
                    std::fs::canonicalize(&output)
                        .unwrap()
                        .to_string_lossy()
                        .as_ref()
                );
                assert_ne!(roots["execution_repo"], roots["caller_root"]);
            }
            assert_eq!(state.config.repo_root, caller.path());
            for (actual, expected) in [
                state.config.cache_dir(),
                state.config.cargo_build_cache_dir(),
                state.config.uv_env_root(),
            ]
            .iter()
            .zip(&caches)
            {
                assert_eq!(actual, expected);
            }
            assert_eq!(std::fs::read(source.path().join("HEAD")).unwrap(), head);
            assert_eq!(
                std::fs::read(source.path().join("index")).unwrap(),
                caller_index
            );
            let current_remote = source
                .find_reference("refs/remotes/origin/main")
                .ok()
                .and_then(|r| r.target());
            if remote {
                assert_eq!(current_remote, remote_main);
            } else {
                remote_main = current_remote;
            }
        }
        // The session's authority is the caller's input pair, not the final UI
        // profile rooted in an ephemeral execution checkout.
        if let Some(session) = retained {
            assert_eq!(session.original_profile, original_profile);
            assert_eq!(session.original_cli_detection, original_detection);
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn tui_session_rechecks_an_output_parent_redirect_before_allocation() {
        assert_late_session_namespace_redirect(false).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn tui_session_rechecks_a_cache_redirect_before_analysis() {
        assert_late_session_namespace_redirect(true).await;
    }

    #[cfg(unix)]
    async fn assert_late_session_namespace_redirect(cache: bool) {
        let (caller, home, mut config) = crate::checks::caller_guard_tests::fixture();
        let _home = crate::config::override_test_prview_home(home.path());
        let source = git2::Repository::open(caller.path()).unwrap();
        source
            .reference(
                "refs/remotes/origin/main",
                source.head().unwrap().target().unwrap(),
                false,
                "fixture remote target",
            )
            .unwrap();
        config.remote_mode = true;
        config.target = Some("main".to_owned());
        config.bases = vec!["main".to_owned()];
        config.do_fetch = false;
        config.run_tests = false;
        config.run_lint = false;
        config.run_heuristics = false;
        config.skip_security = true;
        config.create_zip = false;
        let parent = home.path().join("external-output");
        std::fs::create_dir(&parent).unwrap();
        config.output_dir = Some(parent.join("pack"));
        let cache_root = config.cache_dir();
        let mut state = TuiState::new(config);
        let (_interrupt_tx, interrupt_rx) = mpsc::unbounded_channel();
        let preflight = initialize_state_supervised(&mut state, ChannelInterrupts(interrupt_rx))
            .await
            .unwrap();
        let retained = preflight.execution_repo.clone();
        preflight.handoff().await.unwrap();
        if cache {
            std::fs::create_dir_all(cache_root.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(caller.path(), &cache_root).unwrap();
        } else {
            std::fs::remove_dir(&parent).unwrap();
            std::os::unix::fs::symlink(caller.path(), &parent).unwrap();
        }
        let before: std::collections::BTreeSet<_> = walkdir::WalkDir::new(caller.path())
            .into_iter()
            .map(Result::unwrap)
            .map(|entry| entry.path().to_path_buf())
            .collect();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut task = AnalysisTask::spawn_with_explicit_bases(state.config, tx, true, retained);
        let result = (&mut task.handle).await.unwrap();
        if let Some(deadline) = task.disarm_deadline() {
            deadline.await.unwrap();
        }
        let after: std::collections::BTreeSet<_> = walkdir::WalkDir::new(caller.path())
            .into_iter()
            .map(Result::unwrap)
            .map(|entry| entry.path().to_path_buf())
            .collect();
        assert_eq!(
            after, before,
            "a late namespace redirect must be refused before any caller directory is allocated"
        );
        let error = result.expect_err("late redirected remote namespace must be refused");
        assert!(
            format!("{error:#}").contains("inside the caller"),
            "external namespace admission: {error:#}"
        );
        while let Ok(event) = rx.try_recv() {
            assert!(
                !matches!(event, TuiEvent::ProfileReady { .. }),
                "namespace admission must happen before profile preparation and checks"
            );
        }
        assert_eq!(
            std::fs::read(caller.path().join("source.txt")).unwrap(),
            b"original\n"
        );
    }

    async fn assert_session_refresh(mode: &str) {
        let (caller, home, mut config) = crate::checks::caller_guard_tests::fixture();
        let _home = crate::config::override_test_prview_home(home.path());
        let upstream = home.path().join("upstream.git");
        let bare = git2::Repository::init_bare(&upstream).unwrap();
        assert!(
            crate::git::git_cmd()
                .args(["-c", "core.hooksPath=", "fetch", "--quiet"])
                .arg(caller.path())
                .arg("+HEAD:refs/heads/main")
                .current_dir(&upstream)
                .status()
                .unwrap()
                .success()
        );
        let parent = bare
            .find_reference("refs/heads/main")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        let signature = git2::Signature::now("fixture", "fixture@example.invalid").unwrap();
        let commit = |contents: &[u8]| {
            let mut builder = bare.treebuilder(Some(&parent.tree().unwrap())).unwrap();
            builder
                .insert("source.txt", bare.blob(contents).unwrap(), 0o100644)
                .unwrap();
            let tree = bare.find_tree(builder.write().unwrap()).unwrap();
            bare.commit(
                None,
                &signature,
                &signature,
                "PR revision",
                &tree,
                &[&parent],
            )
            .unwrap()
        };
        let selected = commit(b"selected PR revision\n");
        let moved = commit(b"later force-push revision\n");
        bare.reference("refs/pull/42/head", selected, true, "fixture")
            .unwrap();
        let source = git2::Repository::open(caller.path()).unwrap();
        source.remote("origin", upstream.to_str().unwrap()).unwrap();
        assert!(source.find_commit(selected).is_err());
        config.remote_mode = true;
        config.pr_number = Some(42);
        config.pr_head_oid = Some(selected.to_string());
        config.target = Some("PR42".to_owned());
        if mode == "local" {
            config.pr_number = None;
            config.pr_head_oid = None;
            config.target = Some("main".to_owned());
        }
        config.bases = vec!["main".to_owned()];
        config.do_fetch = true;
        config.run_tests = false;
        config.run_lint = false;
        config.run_heuristics = false;
        config.skip_security = true;
        config.create_zip = false;
        let output = home.path().join("pack");
        config.output_dir = Some(output.clone());
        let mut state = TuiState::new(config);
        let (_interrupt_tx, interrupt_rx) = mpsc::unbounded_channel();
        let preflight = initialize_state_supervised(&mut state, ChannelInterrupts(interrupt_rx))
            .await
            .unwrap();
        let retained = preflight.execution_repo.clone();
        preflight.handoff().await.unwrap();
        assert!(
            source.find_commit(selected).is_err(),
            "preflight must not write caller objects"
        );
        bare.reference("refs/pull/42/head", moved, true, "force push")
            .unwrap();
        if mode == "fresh" {
            state.config.pr_head_oid = None;
        } else if mode == "offline" {
            std::fs::rename(&upstream, home.path().join("unavailable.git")).unwrap();
        } else if mode == "local" {
            std::fs::write(caller.path().join("source.txt"), "local working source\n").unwrap();
            state.start_target_wizard();
            state.select_branch();
            state.finish_base_selection();
            assert!(!state.config.remote_mode);
        }
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut analysis =
            AnalysisTask::spawn_with_explicit_bases(state.config, tx, false, retained.clone());
        let result = (&mut analysis.handle).await.unwrap();
        if let Some(deadline) = analysis.disarm_deadline() {
            deadline.await.unwrap();
        }
        if mode == "offline" {
            assert!(format!("{:#}", result.unwrap_err()).contains("fetch"));
            assert!(!output.join("00_summary/PROVENANCE.json").exists());
            return;
        }
        result.unwrap();
        let provenance: serde_json::Value = serde_json::from_slice(
            &std::fs::read(output.join("00_summary/PROVENANCE.json")).unwrap(),
        )
        .unwrap();
        if mode == "local" {
            assert_eq!(provenance["target_sha"], parent.id().to_string());
            assert_eq!(provenance["operator_worktree"]["clean"], false);
            assert!(
                !output.join("00_summary/EXECUTION_ROOTS.json").exists(),
                "a local selection must use the ambient caller rather than the retained remote workspace"
            );
            assert_eq!(
                std::fs::read(caller.path().join("source.txt")).unwrap(),
                b"local working source\n"
            );
            return;
        }
        assert_eq!(
            provenance["target_sha"],
            if mode == "pinned" { selected } else { moved }.to_string()
        );
        if let Some(owner) = retained.and_then(|session| session.workspace.clone()) {
            let repo = git2::Repository::open(&owner.repo_root).unwrap();
            assert_eq!(
                repo.find_reference("refs/remotes/origin/pr/42")
                    .unwrap()
                    .target(),
                Some(moved),
                "each run still fetches fresh refs"
            );
        }
        assert!(source.find_commit(selected).is_err());
        assert!(source.find_commit(moved).is_err());
    }

    #[test]
    fn ambient_tui_preflight_retains_its_existing_fetch_behavior() {
        assert_preflight_ref_ownership(false);
    }

    fn assert_preflight_ref_ownership(remote: bool) {
        let (caller, home, mut config) = crate::checks::caller_guard_tests::fixture();
        let _home = crate::config::override_test_prview_home(home.path());
        let upstream = home.path().join("upstream.git");
        let bare = git2::Repository::init_bare(&upstream).unwrap();
        let status = crate::git::git_cmd()
            .args(["-c", "core.hooksPath=", "fetch", "--quiet"])
            .arg(caller.path())
            .arg("+HEAD:refs/heads/fresh-branch")
            .current_dir(&upstream)
            .status()
            .unwrap();
        assert!(status.success());
        let source = git2::Repository::open(caller.path()).unwrap();
        source.remote("origin", upstream.to_str().unwrap()).unwrap();
        let head = source.head().unwrap().target().unwrap();
        source
            .reference("refs/remotes/origin/stale-branch", head, true, "fixture")
            .unwrap();
        let references = || {
            source
                .references()
                .unwrap()
                .map(|r| {
                    let r = r.unwrap();
                    (r.name().unwrap().to_owned(), r.target())
                })
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before = references();
        let fetch_head = std::fs::read(source.path().join("FETCH_HEAD")).ok();
        config.remote_mode = remote;
        config.do_fetch = true;
        let original_root = config.repo_root.clone();
        let mut state = TuiState::new(config);
        let _preflight_owner = initialize_state(&mut state).unwrap();
        assert_eq!(state.config.repo_root, original_root);
        assert!(
            state
                .branch_selector
                .remote_branches
                .iter()
                .any(|name| name.ends_with("fresh-branch"))
        );
        if remote {
            assert_eq!(references(), before);
            assert_eq!(
                std::fs::read(source.path().join("FETCH_HEAD")).ok(),
                fetch_head
            );
            assert!(
                source
                    .find_reference("refs/remotes/origin/fresh-branch")
                    .is_err()
            );
        } else {
            assert!(
                source
                    .find_reference("refs/remotes/origin/fresh-branch")
                    .is_ok()
            );
        }
        assert!(bare.find_reference("refs/heads/fresh-branch").is_ok());
    }

    /// Before raw mode owns Ctrl-C as a key, TUI preflight has to own it as a
    /// signal. This drives the real initialize_state -> prepare_refs -> git
    /// fetch path with a blocking git executable and proves it is registered,
    /// cancelled, reaped, and returned as typed cancellation.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn tui_preflight_ctrl_c_cancels_a_real_git_fetch_before_raw_mode() {
        use std::os::unix::fs::PermissionsExt;

        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@t.t"]);
        git(&["config", "user.name", "T"]);
        std::fs::write(repo.path().join("README.md"), "fixture\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        git(&["remote", "add", "origin", "."]);

        let pidfile = repo.path().join("tui-preflight-git.pid");
        let shim = repo.path().join("blocking-git");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{}'\nsleep 30\n",
                pidfile.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&shim).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&shim, permissions).unwrap();

        let mut config = default_config();
        config.repo_root = repo.path().to_path_buf();
        config.do_fetch = true;
        let mut state = TuiState::new(config);
        let _override = crate::git::override_test_git_program(shim);
        let started = std::time::Instant::now();
        let error = match initialize_state_supervised(
            &mut state,
            InterruptWhenFileExists::new(pidfile.clone()),
        )
        .await
        {
            Ok(_) => panic!("Ctrl-C must cancel TUI preflight fetch"),
            Err(error) => error,
        };

        assert!(crate::governor::is_cancellation(&error), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: signal 0 probes the child PID without sending a signal.
            if unsafe { libc::kill(pid, 0) } == -1 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "TUI preflight git child {pid} survived cancellation"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tui_ctrl_c_cancels_joins_and_reaps_a_real_process_tree() {
        use std::os::unix::process::CommandExt;

        let tmp = tempfile::tempdir().expect("process-tree tempdir");
        let pidfile = tmp.path().join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > {} ; wait", pidfile.display());
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(script).process_group(0);
        let mut child = command.spawn().expect("spawn TUI process tree");
        let root_pid = child.id();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while crate::proc::read_published_unix_pid(&pidfile).is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "complete grandchild pid was not published"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let grandchild_pid = crate::proc::read_published_unix_pid(&pidfile)
            .expect("complete numeric grandchild pid");

        let governor = Arc::new(crate::governor::ResourceGovernor::new());
        assert!(governor.register_child("tui-test", root_pid));
        let oracle_governor = Arc::clone(&governor);
        let wait_governor = Arc::clone(&governor);
        let (cancel_seen_tx, mut cancel_seen_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut release_tx = Some(release_tx);
        let handle = tokio::spawn(async move {
            wait_governor.cancelled().await;
            let _ = cancel_seen_tx.send(());
            release_rx.await.expect("release cancelled analysis join");
            Err(crate::governor::Cancelled.into())
        });
        let mut analysis = Some(AnalysisTask {
            governor,
            handle,
            deadline: None,
        });
        let mut state = TuiState::new(default_config());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        input_tx
            .send(Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('c'),
                crossterm::event::KeyModifiers::CONTROL,
            )))
            .expect("inject quit key");

        let backend = ratatui::backend::TestBackend::new(100, 40);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        {
            let event_loop = TEST_INPUT_EVENTS.scope(
                std::cell::RefCell::new(input_rx),
                run_event_loop(&mut terminal, &mut state, &tx, &mut rx, &mut analysis),
            );
            tokio::pin!(event_loop);

            tokio::select! {
                biased;
                seen = &mut cancel_seen_rx => {
                    seen.expect("analysis task observed production cancellation");
                }
                result = &mut event_loop => {
                    let cancelled = oracle_governor.is_cancelled();
                    oracle_governor.cancel();
                    let _ = release_tx.take().expect("barrier sender").send(());
                    let _ = child.wait();
                    if cancelled {
                        panic!("production event loop returned without awaiting analysis join: {result:?}");
                    }
                    panic!("production event loop returned before cancelling analysis: {result:?}");
                }
            }

            if let Ok(result) =
                tokio::time::timeout(Duration::from_millis(100), &mut event_loop).await
            {
                oracle_governor.cancel();
                let _ = release_tx.take().expect("barrier sender").send(());
                let _ = child.wait();
                panic!("production event loop returned without awaiting analysis join: {result:?}");
            }

            release_tx
                .take()
                .expect("barrier sender")
                .send(())
                .expect("release analysis join");
            event_loop.await.expect("production event loop quit");
        }

        assert!(state.should_quit);
        assert!(analysis.is_none());
        let _ = child.wait();

        let gone_deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: signal 0 only probes the PID published by this fixture.
            if unsafe { libc::kill(grandchild_pid, 0) } == -1 {
                let errno = std::io::Error::last_os_error().raw_os_error();
                if matches!(errno, Some(libc::ESRCH) | Some(libc::EPERM)) {
                    break;
                }
            }
            assert!(
                std::time::Instant::now() < gone_deadline,
                "TUI quit left grandchild {grandchild_pid} alive"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        while let Ok(event) = rx.try_recv() {
            assert!(
                !matches!(event, TuiEvent::AnalysisComplete { .. }),
                "cancelled analysis must not publish a completion/verdict event"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn second_ctrl_c_escapes_a_synchronous_analysis_join() {
        let governor = Arc::new(crate::governor::ResourceGovernor::new());
        let oracle_governor = Arc::clone(&governor);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let handle = tokio::spawn(async move {
            crate::governor::blocking_stage(|| {
                entered_tx.send(()).expect("publish blocking-stage entry");
                release_rx.recv().expect("release blocking-stage barrier");
                finished_tx
                    .send(())
                    .expect("publish blocking-stage completion");
            });
            Err(crate::governor::Cancelled.into())
        });

        // The closure must already own the sole original worker before input is
        // delivered. `blocking_stage` should let Tokio run this test/event loop
        // on a replacement worker, but cancellation cannot preempt the closure.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match entered_rx.try_recv() {
                    Ok(()) => break,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        tokio::task::yield_now().await;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        panic!("blocking-stage entry sender disconnected")
                    }
                }
            }
        })
        .await
        .expect("blocking stage did not start");

        let mut analysis = Some(AnalysisTask {
            governor,
            handle,
            deadline: None,
        });
        let mut state = TuiState::new(default_config());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        input_tx
            .send(press(crossterm::event::KeyCode::Char('q')))
            .expect("inject graceful quit key");
        input_tx
            .send(Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('c'),
                crossterm::event::KeyModifiers::CONTROL,
            )))
            .expect("inject forced quit key");

        let backend = ratatui::backend::TestBackend::new(100, 40);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            TEST_INPUT_EVENTS.scope(
                std::cell::RefCell::new(input_rx),
                run_event_loop(&mut terminal, &mut state, &tx, &mut rx, &mut analysis),
            ),
        )
        .await
        .expect("second Ctrl-C did not escape the synchronous join")
        .expect_err("second Ctrl-C must return typed cancellation");

        assert!(crate::governor::is_cancellation(&error), "{error:#}");
        assert!(
            oracle_governor.is_cancelled(),
            "the graceful quit must cancel the analysis governor first"
        );
        assert!(state.should_quit);
        assert!(analysis.is_none());
        while let Ok(event) = rx.try_recv() {
            assert!(
                !matches!(event, TuiEvent::AnalysisComplete { .. }),
                "forced cancellation must not publish a completion/verdict event"
            );
        }

        // The second Ctrl-C returned while the closure was still blocked. Let
        // the detached block-in-place task finish so the test leaves no worker
        // behind; production main exits 130 after terminal cleanup instead.
        release_tx
            .send(())
            .expect("release blocking-stage barrier after escape");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match finished_rx.try_recv() {
                    Ok(()) => break,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        tokio::task::yield_now().await;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        panic!("blocking-stage completion sender disconnected")
                    }
                }
            }
        })
        .await
        .expect("blocking stage did not finish after release");
    }

    fn press(code: crossterm::event::KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ))
    }

    async fn drive_event_loop(
        state: &mut TuiState,
        analysis: &mut Option<AnalysisTask>,
        keys: impl IntoIterator<Item = Event>,
    ) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        for key in keys {
            input_tx.send(key).expect("inject key");
        }
        let backend = ratatui::backend::TestBackend::new(100, 40);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        let run = TEST_INPUT_EVENTS.scope(
            std::cell::RefCell::new(input_rx),
            run_event_loop(&mut terminal, state, &tx, &mut rx, analysis),
        );
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("event loop timed out")
            .expect("event loop");
    }

    #[test]
    fn run_hotkey_is_not_intercepted_in_wizard_or_help() {
        let mut state = TuiState::new(default_config());
        let analysis = None;
        assert!(intercepts_run_hotkey(&state, &analysis));

        state.wizard_mode = WizardMode::SelectTarget;
        assert!(!intercepts_run_hotkey(&state, &analysis));

        state.wizard_mode = WizardMode::None;
        state.show_help = true;
        assert!(!intercepts_run_hotkey(&state, &analysis));
    }

    #[test]
    fn run_hotkey_is_not_intercepted_in_state_view() {
        let state = TuiState::new_state_view(
            default_config(),
            crate::state::RepoState {
                repo: "fixture".to_string(),
                branch: "main".to_string(),
                head: "abc1234".to_string(),
                files_changed: 0,
                insertions: 0,
                deletions: 0,
                untracked_files: 0,
                hot_files: Vec::new(),
            },
        );
        let analysis = None;
        assert!(!intercepts_run_hotkey(&state, &analysis));
    }

    #[tokio::test]
    async fn r_in_state_view_does_not_start_analysis() {
        let mut state = TuiState::new_state_view(
            default_config(),
            crate::state::RepoState {
                repo: "fixture".to_string(),
                branch: "main".to_string(),
                head: "abc1234".to_string(),
                files_changed: 0,
                insertions: 0,
                deletions: 0,
                untracked_files: 0,
                hot_files: Vec::new(),
            },
        );
        let mut analysis = None;

        drive_event_loop(
            &mut state,
            &mut analysis,
            [
                press(crossterm::event::KeyCode::Char('r')),
                press(crossterm::event::KeyCode::Char('q')),
            ],
        )
        .await;

        assert!(analysis.is_none(), "state-view r must not spawn analysis");
        assert!(!state.running);
        assert!(state.should_quit);
    }

    #[tokio::test]
    async fn r_in_wizard_types_filter_instead_of_starting_analysis() {
        let mut state = TuiState::new(default_config());
        state.wizard_mode = WizardMode::SelectTarget;
        state.branch_selector.local_branches = vec!["release".to_string(), "main".to_string()];
        let mut analysis = None;

        drive_event_loop(
            &mut state,
            &mut analysis,
            [
                press(crossterm::event::KeyCode::Char('r')),
                press(crossterm::event::KeyCode::Esc),
                press(crossterm::event::KeyCode::Char('q')),
            ],
        )
        .await;

        assert!(analysis.is_none(), "wizard r must not spawn analysis");
        assert!(!state.running);
        assert_eq!(state.branch_selector.filter, "r");
    }

    #[tokio::test]
    async fn r_in_help_overlay_does_not_start_analysis() {
        let mut state = TuiState::new(default_config());
        state.show_help = true;
        let mut analysis = None;

        drive_event_loop(
            &mut state,
            &mut analysis,
            [
                press(crossterm::event::KeyCode::Char('r')),
                press(crossterm::event::KeyCode::Char('q')),
                press(crossterm::event::KeyCode::Char('q')),
            ],
        )
        .await;

        assert!(analysis.is_none(), "help r must not spawn analysis");
        assert!(!state.running);
        assert!(state.should_quit);
    }

    #[tokio::test]
    async fn event_loop_error_cancels_and_joins_analysis() {
        let governor = Arc::new(crate::governor::ResourceGovernor::new());
        let wait_governor = Arc::clone(&governor);
        let oracle = Arc::clone(&governor);
        let (joined_tx, mut joined_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            wait_governor.cancelled().await;
            joined_tx.send(()).expect("record that analysis unwound");
            Err(crate::governor::Cancelled.into())
        });
        let mut analysis = Some(AnalysisTask {
            governor,
            handle,
            deadline: None,
        });

        let result =
            join_cancelled_analysis(Err(anyhow::anyhow!("backend clear failed")), &mut analysis)
                .await;

        assert!(
            result.is_err(),
            "backend errors must still surface after cancellation"
        );
        assert!(analysis.is_none(), "error exit must take the analysis task");
        joined_rx
            .try_recv()
            .expect("error exit must await the analysis task, not detach it");
        assert!(
            oracle.is_cancelled(),
            "error exit must cancel the analysis governor"
        );
    }

    #[cfg(unix)]
    #[test]
    fn idle_terminal_cannot_starve_analysis_join() {
        run_test_with_idle_terminal("tui::tests::event_loop_error_cancels_and_joins_analysis");
    }

    #[cfg(unix)]
    #[test]
    fn idle_terminal_cannot_starve_deadline_termination() {
        run_test_with_idle_terminal(
            "tui::tests::an_expired_analysis_waits_for_its_tree_kill_before_giving_up",
        );
    }

    #[cfg(unix)]
    fn run_test_with_idle_terminal(test: &str) {
        use std::fs::File;
        use std::os::fd::FromRawFd;
        use std::process::Command;

        let mut master = -1;
        let mut slave = -1;
        // SAFETY: the two output pointers are writable and the optional
        // name, terminal attributes and window size are not needed.
        let result = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(result, 0, "open PTY: {}", std::io::Error::last_os_error());
        // SAFETY: openpty returned two owned fds. Keep the master alive and
        // idle until the child exits, so stdin is a real, non-EOF terminal.
        let _master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { File::from_raw_fd(slave) };

        let mut child = Command::new(std::env::current_exe().expect("locate test executable"))
            .args(["--exact", test])
            .env("PRVIEW_TEST_IDLE_PTY", "1")
            .stdin(slave)
            .spawn()
            .expect("start exact test with PTY stdin");

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    assert!(status.success(), "PTY test {test} exited {status}");
                    break;
                }
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                outcome => {
                    // Own and reap the exact child even on timeout or a wait
                    // error. The child fixtures spawn no further processes.
                    let _ = child.kill();
                    child.wait().expect("reap PTY test process");
                    panic!("PTY test {test} must complete without input: {outcome:?}");
                }
            }
        }
    }

    #[test]
    fn skipped_check_events_map_to_skipped_results() {
        let event = map_check_event(CheckEvent::Skipped {
            name: "TypeScript".to_string(),
        });

        match event {
            TuiEvent::CheckCompleted { result } => {
                assert_eq!(result.name, "TypeScript");
                assert_eq!(result.status, CrateCheckStatus::Skipped);
                assert_eq!(result.duration, Duration::ZERO);
            }
            other => panic!("expected skipped check to map to CheckCompleted, got {other:?}"),
        }
    }

    #[test]
    fn skipped_check_events_do_not_leave_entries_running() {
        let mut state = TuiState::new(default_config());
        state.init_checks(&["TypeScript"]);

        handle_tui_event(
            &mut state,
            map_check_event(CheckEvent::Skipped {
                name: "TypeScript".to_string(),
            }),
        );

        assert_eq!(
            state.checks_state.entries[0].status,
            CheckLifecycle::Skipped
        );
    }

    /// The TUI is the laptop path, so it gets the safety net too: nobody
    /// presses anything and the analysis still ends, with the deadline's own
    /// reason on the governor the artifact stage will read.
    #[tokio::test]
    async fn an_armed_deadline_cancels_the_tui_analysis_on_its_own() {
        let governor = Arc::new(crate::governor::ResourceGovernor::new());
        let budget = Duration::from_millis(20);

        let armed = arm_deadline(&governor, Some(budget)).expect("a bounded analysis arms a timer");
        tokio::time::timeout(Duration::from_secs(2), governor.cancelled())
            .await
            .expect("the deadline must cancel the analysis without an operator");
        armed.await.expect("the deadline task completes");

        assert_eq!(
            governor.cancel_reason(),
            Some(crate::governor::CancelReason::Deadline { budget })
        );
        assert!(
            arm_deadline(&governor, None).is_none(),
            "an unbounded analysis must arm nothing"
        );
    }

    /// An expired analysis must not fall back to an idle TUI screen that says
    /// nothing: it leaves the session with the typed deadline, and `main` turns
    /// that into exit 3.
    #[tokio::test]
    async fn an_expired_analysis_leaves_the_tui_with_a_typed_deadline() {
        let governor = Arc::new(crate::governor::ResourceGovernor::new());
        let budget = Duration::from_secs(1800);
        governor.cancel_with(crate::governor::CancelReason::Deadline { budget });

        let cancelled = Arc::clone(&governor);
        let handle = tokio::spawn(async move {
            cancelled.cancelled().await;
            // Every inner stage returns the plain cancellation it always did.
            Err(crate::governor::Cancelled.into())
        });
        while !handle.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut analysis = Some(AnalysisTask {
            governor: Arc::clone(&governor),
            handle,
            deadline: None,
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let error = reap_finished_analysis(&mut analysis, &tx)
            .await
            .expect_err("an expired analysis must end the session");

        assert_eq!(crate::governor::deadline_exceeded(&error), Some(budget));
        assert!(
            rx.try_recv().is_err(),
            "an expired run reports through the exit code, not as an in-session error toast",
        );
    }

    /// `main` ends an expired TUI with `process::exit(3)`, which waits for no
    /// worker. So the session must not give up while the deadline's own
    /// process-tree kill is still running: the reap waits for that task before
    /// it returns the typed deadline.
    #[tokio::test]
    async fn an_expired_analysis_waits_for_its_tree_kill_before_giving_up() {
        let governor = Arc::new(crate::governor::ResourceGovernor::new());
        let budget = Duration::from_secs(1800);
        governor.cancel_with(crate::governor::CancelReason::Deadline { budget });

        let cancelled = Arc::clone(&governor);
        let handle = tokio::spawn(async move {
            cancelled.cancelled().await;
            Err(crate::governor::Cancelled.into())
        });
        while !handle.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Stands in for the blocking tree kill the fired deadline task owns.
        let killing = Duration::from_millis(250);
        let still_killing = Arc::new(AtomicBool::new(true));
        let worker = Arc::clone(&still_killing);
        let mut analysis = Some(AnalysisTask {
            governor: Arc::clone(&governor),
            handle,
            deadline: Some(tokio::spawn(async move {
                tokio::time::sleep(killing).await;
                worker.store(false, Ordering::SeqCst);
            })),
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let started = std::time::Instant::now();
        let result = if std::env::var_os("PRVIEW_TEST_IDLE_PTY").is_some() {
            use std::io::IsTerminal;
            assert!(std::io::stdin().is_terminal(), "expected PTY stdin");
            reap_finished_analysis(&mut analysis, &tx).await
        } else {
            let (_input_tx, input_rx) = mpsc::unbounded_channel();
            TEST_INPUT_EVENTS
                .scope(
                    std::cell::RefCell::new(input_rx),
                    reap_finished_analysis(&mut analysis, &tx),
                )
                .await
        };
        let error = result.expect_err("an expired analysis must end the session");

        assert!(
            !still_killing.load(Ordering::SeqCst),
            "the session gave up while the deadline was still killing the tree",
        );
        assert!(
            started.elapsed() >= killing,
            "the reap returned before the termination worker finished",
        );
        assert_eq!(crate::governor::deadline_exceeded(&error), Some(budget));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn second_ctrl_c_can_force_exit_during_deadline_termination() {
        let termination = tokio::spawn(std::future::pending::<()>());
        let ctrl_c = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        let wait = TEST_CONTINUOUS_INPUT.scope(ctrl_c, wait_for_deadline_termination(termination));

        let error = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("second Ctrl-C must not wait for deadline termination")
            .expect_err("second Ctrl-C must return typed cancellation");
        assert!(crate::governor::is_cancellation(&error), "{error:#}");
    }

    #[tokio::test]
    async fn deadline_termination_preserves_its_worker_error() {
        let termination = tokio::spawn(std::future::pending::<()>());
        termination.abort();
        let (_input_tx, input_rx) = mpsc::unbounded_channel();
        let error = TEST_INPUT_EVENTS
            .scope(
                std::cell::RefCell::new(input_rx),
                wait_for_deadline_termination(termination),
            )
            .await
            .expect_err("aborted deadline worker must report a join error");

        assert!(
            error
                .to_string()
                .starts_with("deadline tree-termination worker failed: "),
            "{error:#}"
        );
    }

    /// The other half of the same contract: the deadline task itself owns the
    /// kill, so awaiting it means the descendants are gone — not merely that a
    /// signal has been scheduled.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fired_deadline_owns_the_tree_kill_to_completion() {
        use std::os::unix::process::CommandExt;

        let tmp = tempfile::tempdir().expect("deadline process-tree tempdir");
        let pidfile = tmp.path().join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > {} ; wait", pidfile.display());
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(script).process_group(0);
        let mut child = command.spawn().expect("spawn deadline process tree");
        let root_pid = child.id();

        let published = std::time::Instant::now() + Duration::from_secs(2);
        while crate::proc::read_published_unix_pid(&pidfile).is_none() {
            assert!(
                std::time::Instant::now() < published,
                "complete grandchild pid was not published"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let grandchild_pid = crate::proc::read_published_unix_pid(&pidfile)
            .expect("complete numeric grandchild pid");

        let governor = Arc::new(crate::governor::ResourceGovernor::new());
        assert!(governor.register_child("tui-deadline", root_pid));

        let budget = Duration::from_millis(20);
        let armed = arm_deadline(&governor, Some(budget)).expect("a bounded analysis arms a timer");
        armed
            .await
            .expect("the deadline task completes, kill included");

        assert!(
            governor.is_cancelled(),
            "the deadline must have cancelled the governor before it returned",
        );
        let _ = child.wait();

        let gone = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: signal 0 only probes the PID published by this fixture.
            if unsafe { libc::kill(grandchild_pid, 0) } == -1 {
                let errno = std::io::Error::last_os_error().raw_os_error();
                if matches!(errno, Some(libc::ESRCH) | Some(libc::EPERM)) {
                    break;
                }
            }
            assert!(
                std::time::Instant::now() < gone,
                "deadline grandchild {grandchild_pid} survived the expired run"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
