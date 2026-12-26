use anyhow::{Context, Result, bail};
#[cfg(test)]
use clap::Parser;
use clap::{CommandFactory, FromArgMatches};
use colored::Colorize;
use prview::cli::{GateArgs, McpArgs};
use prview::git::git_cmd;
use prview::governor::{
    CtrlC, DeadlineOrCtrlC, deadline_exceeded, format_budget, is_cancellation,
    supervise_startup_stage, with_cancellation, with_cancellation_after_commit_if,
};
use prview::{App, Cli, CliCommand, Config, OpenArgs, RunsArgs, ScopeArgs, StateArgs};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Stack reserved for the thread that polls the review pipeline.
///
/// The root future is ONE composed async state machine: the check dispatcher's
/// `FuturesUnordered`, the artifact stage and every nested generator all live in
/// the frame that `block_on` polls. A debug build of that frame does not fit
/// Windows' 1 MiB default main-thread stack — the first real review CI ever ran
/// on Windows died with `STATUS_STACK_OVERFLOW` before printing a byte — and
/// Tokio's `thread_stack_size` does not apply to the thread running `block_on`,
/// so nothing but prview can size it. The reservation is address space, not
/// committed memory, which is why the entrypoint stays platform-neutral instead
/// of branching on `cfg(windows)`: Unix's 8 MiB default never overflowed, and a
/// larger reservation there costs nothing.
const ROOT_STACK_BYTES: usize = 64 * 1024 * 1024;

// Internal child transport extends the binary parser, not the exhaustive Cli
// struct consumed by downstream Rust callers.
fn runtime_command() -> clap::Command {
    Cli::command().arg(
        clap::Arg::new("auto-selected-bases")
            .long("auto-selected-bases")
            .hide(true)
            .action(clap::ArgAction::SetTrue),
    )
}

fn main() {
    let root = std::thread::Builder::new()
        .name("prview-main".into())
        .stack_size(ROOT_STACK_BYTES)
        .spawn(run_on_root_thread)
        .expect("spawn the prview root thread");

    // The default hook already reported a panic on the root thread. Resuming it
    // here reproduces what a panic on `main` did before: one message, exit 101.
    if let Err(panic) = root.join() {
        std::panic::resume_unwind(panic);
    }
}

fn run_on_root_thread() {
    // The same runtime the attribute macro built before it was removed:
    // multi-thread flavour with every driver enabled.
    // `governor::blocking_stage` asks for that flavour by name, and
    // `block_in_place` is only legal underneath it.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed building the Runtime");

    if let Err(err) = runtime.block_on(run()) {
        // An expired run is prview failing to reach a verdict inside the time
        // it was given: an execution error (exit 3, the same contract as
        // `prview gate`), not an interrupt. 130 is reserved for the operator,
        // and reporting it here would name them as the author of a stop they
        // had nothing to do with.
        if let Some(budget) = deadline_exceeded(&err) {
            eprintln!(
                "{} run deadline of {} exceeded — no verdict was reached; \
                 re-run with --deadline <time> for a longer budget or --no-deadline for none \
                 (a budget longer than the default, or none, also lifts the per-command check and test time limits)",
                "⏱".yellow().bold(),
                format_budget(budget),
            );
            std::process::exit(prview::gate::GATE_EXECUTION_ERROR_EXIT_CODE);
        }
        // A cancelled run produced no verdict. Reporting one of prview's own
        // codes would claim it did, so it exits on the shell's interrupt
        // convention instead.
        if is_cancellation(&err) {
            eprintln!("{} run cancelled", "^C".yellow().bold());
            std::process::exit(prview::governor::CANCELLED_EXIT_CODE);
        }
        display_error(&err);
        std::process::exit(1);
    }
}

fn display_error(err: &anyhow::Error) {
    eprintln!("{} {}", "error:".red().bold(), err);

    // Show cause chain (skip root which we already printed)
    for cause in err.chain().skip(1) {
        eprintln!("  {} {cause}", "caused by:".yellow());
    }

    let partial_clone =
        || std::env::current_dir().is_ok_and(|cwd| prview::git::is_partial_clone_checkout(&cwd));
    if let Some(hint) = error_hint(err, partial_clone) {
        eprintln!("  {} {hint}", "hint:".cyan().bold());
    }
}

const PARTIAL_CLONE_HINT: &str = "this repository is a partial clone and the review needs an \
    object that is not stored locally; prview does not download objects on demand. Fetch them \
    with `git fetch --refetch --no-filter origin`, or review pushed refs with `--remote-only` or \
    `--pr <N>`, which fetch into prview's own copy";

/// Whether any cause is libgit2 failing to find the object or repository it
/// was asked for, as opposed to text that merely mentions one.
fn git_not_found(err: &anyhow::Error, class: git2::ErrorClass) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<git2::Error>()
            .is_some_and(|git| git.code() == git2::ErrorCode::NotFound && git.class() == class)
    })
}

/// Contextual hint for a failed run. `partial_clone` is consulted only for a
/// missing object, so ordinary failures never inspect the repository again.
fn error_hint(err: &anyhow::Error, partial_clone: impl FnOnce() -> bool) -> Option<String> {
    // An error that embeds a user-supplied ref would match on the ref's name,
    // not on the failure.
    if err.downcast_ref::<UnresolvableGateBase>().is_some()
        || err
            .downcast_ref::<prview::git::MissingRequiredBase>()
            .is_some()
    {
        return None;
    }
    if git_not_found(err, git2::ErrorClass::Odb) && partial_clone() {
        return Some(PARTIAL_CLONE_HINT.to_string());
    }
    let msg = format!("{err:?}").to_lowercase();
    // Only a missing repository earns this hint. Git transport and object
    // errors mention "git" and "repository" too, from inside a healthy one.
    if git_not_found(err, git2::ErrorClass::Repository)
        || msg.contains("not inside a git repository")
    {
        Some("make sure you're running prview from inside a git repository".to_string())
    } else if msg.contains("remote") || msg.contains("fetch") {
        Some("check your network connection and remote repository access".to_string())
    } else if msg.contains("permission") || msg.contains("denied") {
        Some("check file permissions on ~/.prview/".to_string())
    } else if msg.contains("not found") {
        ["cargo", "npm", "python", "node"]
            .iter()
            .find(|tool| msg.contains(**tool))
            .map(|tool| format!("make sure {tool} is installed and in your PATH"))
    } else {
        None
    }
}

async fn run() -> Result<()> {
    // Dispatch before the public CLI, but only with the explicit application
    // argument and its matching environment. Environment-only activation must
    // never turn an ordinary invocation into a worker or a recursive review.
    match private_worker_mode(
        &std::env::args_os().skip(1).collect::<Vec<_>>(),
        std::env::var_os(prview::artifacts::api_delta::RUST_API_WORKER_ENV).as_deref(),
        std::env::var_os(prview::heuristics::LOCTREE_WORKER_ROOT_ENV).as_deref(),
    )? {
        Some(PrivateWorker::RustApi) => return run_private_rust_api_worker(),
        Some(PrivateWorker::Loctree(root)) => {
            return prview::heuristics::run_loctree_worker(&root);
        }
        None => {}
    }

    let matches = runtime_command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    let explicit_bases =
        (!cli.bases.is_empty() && !matches.get_flag("auto-selected-bases")) || cli.pr.is_some();

    if cli.build_source_sha {
        // Build-script provenance is intentionally a private binary probe, not
        // a new public library API surface.
        println!("{}", env!("PRVIEW_BUILD_SOURCE_SHA"));
        return Ok(());
    }

    // Force-disable ANSI color for --no-color / --ci before anything prints.
    // set_override wins over colored's auto-detection; the NO_COLOR env
    // convention is already honored natively by the colored crate.
    if cli.color_disabled() {
        colored::control::set_override(false);
    }

    if cli.shell_setup {
        print_shell_setup();
        return Ok(());
    }

    if let Some(command) = &cli.command {
        return match command {
            CliCommand::Gate(args) => match run_gate_command(&cli, args).await {
                Ok(exit_code) => std::process::exit(exit_code),
                // A cancelled gate run did not fail to execute — it was stopped.
                // `main` owns that distinction and the exit code for it.
                Err(err) if is_cancellation(&err) => Err(err),
                Err(err) => {
                    display_error(&err);
                    std::process::exit(prview::gate::GATE_EXECUTION_ERROR_EXIT_CODE);
                }
            },
            CliCommand::State(args) => {
                let config = optional_supervised_config(&cli).await?;
                run_state_command(config.as_ref(), args).await
            }
            CliCommand::Doctor => {
                let config = supervised_config_result(&cli).await?;
                run_doctor_command(config, cli.allow_project_execution).await
            }
            CliCommand::Runs(args) => run_runs_command(args),
            CliCommand::Open(args) => run_open_command(args),
            CliCommand::Fix => run_fix_command(cli.allow_project_execution).await,
            CliCommand::Init => run_init_command(&cli).await,
            CliCommand::Completions(args) => {
                args.run();
                Ok(())
            }
            CliCommand::Scope(args) => run_scope_command(args),
            CliCommand::Mcp { args } => run_mcp_command(args).await,
        };
    }

    let config = supervised_config(&cli).await?;

    // TUI mode owns Ctrl-C in two phases: its preflight installs a signal
    // supervisor before raw mode, then the event loop receives Ctrl-C as a key
    // and owns analysis cancellation/terminal cleanup.
    if cli.tui {
        prview::tui::run_tui_with_explicit_bases(config, explicit_bases).await?;
        return Ok(());
    }

    let app = App::from_config(config)?
        .with_explicit_bases(explicit_bases)
        .with_command_caps(prview::config::resolve_command_caps(&cli));
    let governor = app.governor();

    // Watch mode. Deliberately unbounded: the deadline bounds ONE review, and
    // watch is a loop the operator leaves running for as long as they are
    // editing. Bounding it would kill a healthy session at the half hour; each
    // iteration is still cancellable with Ctrl-C.
    if cli.watch {
        with_cancellation(app.run_watch(), &governor, CtrlC).await?;
        return Ok(());
    }

    // Normal run, bounded by its own deadline unless the operator removed it.
    let report = with_cancellation_after_commit_if(
        app.run(),
        &governor,
        DeadlineOrCtrlC::new(app.config.deadline),
        |report| !report.unchanged,
    )
    .await;
    let report = match report {
        Ok(report) => report,
        Err(err) => {
            keep_interrupted_checks(&app, &err).await;
            return Err(err);
        }
    };

    // The verdict comes from the pack's MERGE_GATE.json and nowhere else. If it
    // cannot be read, prview cannot report a verdict — that is an execution
    // error (exit 3, same contract as `prview gate`), never a guessed summary.
    let cli_summary = match prview::output::build_cli_json_summary(&app.config, &report) {
        Ok(summary) => summary,
        Err(err) => {
            display_error(&err);
            std::process::exit(prview::gate::GATE_EXECUTION_ERROR_EXIT_CODE);
        }
    };

    // JSON output mode. Human summaries are emitted by App::run(); do not
    // print them a second time here.
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&cli_summary)?);
    }

    // An unchanged `--update` run re-checked nothing, but it REPORTS the pack it
    // reused, and the exit code follows the summary it just published — the same
    // rule every other run obeys. Forcing 0 here made a second `--ci
    // --fail-on-warnings` invocation turn green over a pack that still warned,
    // and it swallowed a reused BLOCK just as quietly. The original reason for
    // the shortcut is gone: the code was derived from an EMPTY gate back when a
    // missing pack was re-derived, and an unreadable pack now exits 3 above.
    // `--soft-exit` stays the one deliberate way to ask for 0.
    let exit_code = if cli.soft_exit {
        0
    } else {
        prview::output::compute_exit_code(
            &cli_summary,
            app.config.enforcement_mode.is_strict(),
            app.config.enforcement_mode.fails_on_warnings(),
        )
    };

    // A human unchanged run prints "Nothing to update." and no verdict, so say
    // which verdict the exit code came from instead of failing wordlessly.
    if report.unchanged && !cli.json && !cli.quiet && exit_code != 0 {
        println!(
            "{} Reused verdict: {} (exit {})",
            "ℹ".blue(),
            cli_summary.verdict,
            exit_code
        );
    }

    std::process::exit(exit_code);
}

#[derive(Debug, PartialEq, Eq)]
enum PrivateWorker {
    RustApi,
    Loctree(PathBuf),
}

fn private_worker_mode(
    args: &[std::ffi::OsString],
    rust_api_env: Option<&std::ffi::OsStr>,
    loctree_root: Option<&std::ffi::OsStr>,
) -> Result<Option<PrivateWorker>> {
    use std::ffi::OsStr;

    if let [arg] = args {
        if arg == OsStr::new(prview::artifacts::api_delta::RUST_API_WORKER_ARG)
            && rust_api_env == Some(OsStr::new("1"))
            && loctree_root.is_none()
        {
            return Ok(Some(PrivateWorker::RustApi));
        }
        if arg == OsStr::new(prview::heuristics::LOCTREE_WORKER_ARG)
            && rust_api_env.is_none()
            && let Some(root) = loctree_root.filter(|root| !root.is_empty())
        {
            return Ok(Some(PrivateWorker::Loctree(PathBuf::from(root))));
        }
    }
    anyhow::ensure!(
        rust_api_env.is_none()
            && loctree_root.is_none()
            && !args
                .iter()
                .any(|arg| arg.to_string_lossy().starts_with("--prview-internal-")),
        "invalid private worker invocation: exactly one matching argument and worker environment are required"
    );
    Ok(None)
}

#[derive(serde::Deserialize)]
struct RustApiWorkerPair {
    base_revision: String,
    target_revision: String,
}

fn run_private_rust_api_worker() -> Result<()> {
    let repo_root = std::env::var_os("PRVIEW_INTERNAL_RUST_API_REPO")
        .map(PathBuf::from)
        .context("missing private Rust API worker repository")?;
    let pairs_json = std::env::var("PRVIEW_INTERNAL_RUST_API_PAIRS")
        .context("missing private Rust API worker revision pairs")?;
    let pairs: Vec<RustApiWorkerPair> =
        serde_json::from_str(&pairs_json).context("parse private Rust API worker request")?;
    anyhow::ensure!(
        !pairs.is_empty(),
        "private Rust API worker request is empty"
    );

    let repo = prview::git::Repository::open(&repo_root)?;
    let diffs = pairs
        .into_iter()
        .map(|pair| prview::git::Diff {
            base: pair.base_revision.clone(),
            target: pair.target_revision.clone(),
            base_commit_id: pair.base_revision,
            target_commit_id: pair.target_revision,
            files: Vec::new(),
            stats: Default::default(),
            commits: Vec::new(),
        })
        .collect::<Vec<_>>();
    let delta = prview::artifacts::api_delta::compare_rust_api_revisions(&repo, &diffs)?
        .context("private Rust API worker received no comparisons")?;
    serde_json::to_writer(std::io::stdout().lock(), &delta)
        .context("write private Rust API worker result")?;
    Ok(())
}

/// Keep what an expired run's checks had finished, as incomplete evidence.
///
/// Called once `with_cancellation_after_commit_if` has returned, which is after
/// the interrupt supervisor has stopped and, with it, after the governor has
/// killed every process group the run started. Only a deadline gets here with
/// evidence to keep: an operator's Ctrl-C stays what it has always been — no
/// pack, exit 130. The operator is present, has watched each finished check
/// print its own line, and may press Ctrl-C again to exit immediately; a
/// deadline usually fires with nobody watching (CI, an MCP deep review, a long
/// local run), which is exactly when the finished work used to be lost.
///
/// Bounded and best effort: a failure or a stuck filesystem is reported on
/// stderr and never replaces the exit code the deadline already owns. A Ctrl-C
/// while it writes exits 130 at once.
async fn keep_interrupted_checks(app: &App, err: &anyhow::Error) {
    let Some(budget) = deadline_exceeded(err) else {
        return;
    };
    if let Some(pending) = app.take_interrupted_checks() {
        // The interrupt supervisor has stopped, so nothing else answers Ctrl-C
        // now; without this the operator would wait out the writer's limit.
        let ctrl_c = async {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        match prview::artifacts::interrupted::write_bounded_unless(
            pending,
            prview::config::prview_home(),
            budget,
            prview::artifacts::interrupted::EVIDENCE_WRITE_LIMIT,
            ctrl_c,
        )
        .await
        {
            None => {
                eprintln!(
                    "{} interrupted while keeping incomplete evidence — exiting now",
                    "^C".yellow().bold()
                );
                std::process::exit(prview::governor::CANCELLED_EXIT_CODE);
            }
            Some(Ok(kept)) => {
                for line in kept.describe() {
                    eprintln!("{} {line}", "⏱".yellow().bold());
                }
            }
            Some(Err(error)) => eprintln!(
                "{} incomplete evidence could not be kept: {error:#}",
                "⏱".yellow().bold()
            ),
        }
    }
    // An explicit --output-dir is single-use: whatever this run left in it —
    // checks evidence, or an incomplete pack from artifact generation — the
    // rerun the deadline message suggests needs a directory of its own.
    if let Ok(Some(out_dir)) = app.config.explicit_output_dir()
        && out_dir.exists()
    {
        eprintln!(
            "{} {} now holds this run's incomplete output; re-run with a new --output-dir",
            "⏱".yellow().bold(),
            out_dir.display()
        );
    }
}

async fn supervised_config(cli: &Cli) -> Result<Config> {
    supervise_startup_stage(|| Config::from_cli(cli), CtrlC).await
}

async fn optional_supervised_config(cli: &Cli) -> Result<Option<Config>> {
    match supervise_startup_stage(|| Config::from_cli(cli), CtrlC).await {
        Ok(config) => Ok(Some(config)),
        Err(error) if is_cancellation(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

async fn supervised_config_result(cli: &Cli) -> Result<Result<Config>> {
    match supervise_startup_stage(|| Config::from_cli(cli), CtrlC).await {
        Err(error) if is_cancellation(&error) => Err(error),
        result => Ok(result),
    }
}

async fn run_gate_command(cli: &Cli, args: &GateArgs) -> Result<i32> {
    // Before config loading: `Config::from_cli` resolves `--pr` through GitHub.
    ensure_gate_base_is_unambiguous(cli, args)?;
    let mut run_cli = cli.clone();
    run_cli.command = None;
    run_cli.quick = true;
    run_cli.deep = false;
    run_cli.ci = false;
    run_cli.ai_only = false;
    run_cli.update = false;
    run_cli.watch = false;
    run_cli.tui = false;
    run_cli.shell_setup = false;
    run_cli.quiet = true;
    run_cli.json = false;
    run_cli.soft_exit = false;
    // `gate` forces `ci = false` and derives its exit from the gate contract, so
    // the `--ci`-scoped warnings escape hatch must not leak into it.
    run_cli.fail_on_warnings = false;
    // An explicit gate base replaces base auto-detection; the target stays the
    // current checkout.
    if let Some(base) = &args.base {
        run_cli.bases = vec![base.clone()];
    }

    let mut config = supervised_config(&run_cli).await?;
    let enforcement_mode = prview::policy::engine::EnforcementMode::from_gate_flags(
        args.strict,
        args.fail_on_warnings,
    );
    config.apply_gate_profile(enforcement_mode, prview::config::resolve_gate_deadline(cli));
    let mut app = App::from_config(config)?
        .with_explicit_bases(!run_cli.bases.is_empty() || run_cli.pr.is_some())
        .with_command_caps(prview::config::resolve_gate_command_caps(cli));
    if let Some(base) = &args.base {
        pin_explicit_gate_base(&mut app, base, args.exact_base)?;
    }
    let governor = app.governor();
    let report = with_cancellation_after_commit_if(
        app.run(),
        &governor,
        DeadlineOrCtrlC::new(app.config.deadline),
        |report| !report.unchanged,
    )
    .await;
    let report = match report {
        Ok(report) => report,
        Err(err) => {
            keep_interrupted_checks(&app, &err).await;
            return Err(err.context("gate review run failed"));
        }
    };
    let cli_summary = prview::output::build_cli_json_summary(&app.config, &report)?;
    let merge_gate_path = report
        .artifacts_dir
        .join("00_summary")
        .join("MERGE_GATE.json");
    let summary = prview::gate::build_gate_json_output(
        &cli_summary,
        &merge_gate_path,
        app.config.enforcement_mode,
    )?;

    if args.json || cli.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        print_gate_summary(&summary);
    }

    Ok(summary.exit_code)
}

/// `--pr` makes `Config::from_cli` replace the bases with the pull request's
/// base, which would silently discard an explicit `--base`. Clap already
/// rejects top-level flags before a subcommand (`args_conflicts_with_subcommands`),
/// so this guards the gate path itself rather than today's parser.
fn ensure_gate_base_is_unambiguous(cli: &Cli, args: &GateArgs) -> Result<()> {
    if args.base.is_some() && cli.pr.is_some() {
        // Worded to avoid the keywords `display_error` turns into hints.
        bail!("gate --base cannot be combined with --pr: the pull request defines its own base");
    }
    Ok(())
}

/// An explicit gate base that names no commit. Typed so `display_error` does not
/// derive a hint from keywords inside the user's ref name (e.g. `remote-fix`).
#[derive(Debug)]
struct UnresolvableGateBase {
    base: String,
}

impl std::fmt::Display for UnresolvableGateBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "gate base '{}' does not resolve to a commit \
             (make sure the ref exists locally, or pass an existing branch, tag, or commit SHA)",
            self.base
        )
    }
}

impl std::error::Error for UnresolvableGateBase {}

/// Pin an explicit gate base to the commit it names, before the run starts.
///
/// Two failures are closed here. The first is a base that names nothing: the
/// review resolves bases leniently, so an unknown ref is dropped with a warning
/// the quiet gate suppresses, leaving an empty change that would pass. The gate
/// fails to execute (exit 3) instead of approving a review of nothing.
///
/// The second is a base that stops naming the same thing mid-run. `App::run`
/// begins with `git fetch --quiet --prune origin`, which deletes
/// remote-tracking refs whose upstream branch is gone — so `--base
/// origin/feature` can resolve here and be gone by the time the run resolves it,
/// with the same silent-empty-review result. Prune removes refs, never objects,
/// so the run is handed the commit id rather than the caller's ref name: a
/// pinned object cannot be pruned out from under it. The id is also recorded in
/// [`Config::required_base`], which makes the run's own resolution fail loud if
/// the pin still fails to survive it, and which keeps the caller's spelling for
/// the error message.
///
/// `exact` carries `--exact-base` into the run. Diff bases are otherwise
/// normalized to their merge-base with the target, which is right for the
/// three-dot review model and wrong for the one question a push asks: on a
/// force-push the pre-push commit is not an ancestor of the new tip, so
/// normalization would review `merge-base(before, after)..after` — a wider range
/// than the push delivered. Set, it keeps this base pinned exactly as resolved.
fn pin_explicit_gate_base(app: &mut App, base: &str, exact: bool) -> Result<()> {
    let base_error = || UnresolvableGateBase {
        base: base.to_string(),
    };
    let resolved = app
        .repo
        .resolve_bases(&app.config)
        .with_context(base_error)?;
    let pinned = resolved.into_iter().next().ok_or_else(base_error)?;
    app.config.bases = vec![pinned.commit_id.clone()];
    app.config.required_base = Some(pinned);
    app.config.required_base_exact = exact;
    Ok(())
}

fn print_gate_summary(summary: &prview::gate::GateJsonOutput) {
    println!(
        "prview gate: {} (exit {})",
        summary.verdict.as_str(),
        summary.exit_code
    );
    println!("output: {}", summary.output_dir);

    if !summary.blocking_issues.is_empty() {
        println!("blocking issues:");
        for issue in &summary.blocking_issues {
            println!("  - {issue}");
        }
    }

    if !summary.caveats.is_empty() {
        println!("caveats:");
        for caveat in &summary.caveats {
            println!("  - {caveat}");
        }
    }

    if let Some(reason) = &summary.decision_reason {
        println!("reason: {reason}");
    }
}

async fn run_fix_command(allow_project_execution: bool) -> Result<()> {
    anyhow::ensure!(
        allow_project_execution,
        prview::checks::PROJECT_EXECUTION_NOT_AUTHORIZED
    );
    println!(
        "{}",
        "Applying automatic fixes for common findings...".cyan()
    );

    // Track per-tool outcomes so the final message tells the truth.
    let mut ran: Vec<(&str, bool)> = Vec::new();
    let fix_status = |cmd: &mut Command| -> bool {
        cmd.stdin(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };

    if Path::new("Cargo.toml").exists() {
        println!("  {} Running cargo fmt...", "▶".blue());
        ran.push(("cargo fmt", fix_status(Command::new("cargo").arg("fmt"))));

        println!("  {} Running cargo clippy --fix...", "▶".blue());
        ran.push((
            "cargo clippy --fix",
            fix_status(Command::new("cargo").args([
                "clippy",
                "--fix",
                "--allow-dirty",
                "--allow-staged",
                "--allow-no-vcs-ignore",
            ])),
        ));
    }

    if Path::new("package.json").exists() {
        println!("  {} Running eslint --fix...", "▶".blue());
        // --no-install + null stdin: a missing eslint must fail fast, not
        // auto-install from the registry or sit on an interactive prompt.
        let ok = if which::which("pnpm").is_ok() {
            fix_status(Command::new("pnpm").args(["exec", "eslint", "--fix", "."]))
        } else {
            fix_status(Command::new("npx").args(["--no-install", "eslint", "--fix", "."]))
        };
        ran.push(("eslint --fix", ok));
    }

    let failed: Vec<&str> = ran
        .iter()
        .filter(|(_, ok)| !ok)
        .map(|(name, _)| *name)
        .collect();
    if failed.is_empty() {
        println!(
            "\n{} Fixes applied. Run `git diff` to review changes.",
            "✓".green()
        );
    } else {
        println!(
            "\n{} Some fixers did not succeed: {}. Run `git diff` to review what was applied.",
            "⚠".yellow(),
            failed.join(", ")
        );
    }
    Ok(())
}

async fn run_init_command(cli: &prview::Cli) -> Result<()> {
    use prview::config::ProfileKind;
    use std::fs;
    println!(
        "{}",
        "=== Initializing prview in the current repository ==="
            .cyan()
            .bold()
    );

    let repo_root = std::env::current_dir()?;
    let config = supervised_config(cli).await?;
    let profile_kind = config.profile.kind;
    println!(
        "  {} Detected project profile: {:?}",
        "✓".green(),
        profile_kind
    );

    // 1. Check if it's a git repo
    if !repo_root.join(".git").exists() {
        println!(
            "  {} Warning: .git directory not found. Not a git repository?",
            "⚠".yellow()
        );
    } else {
        println!("  {} Git repository detected", "✓".green());
    }

    // 2. Create .prview-policy.yml if missing
    let policy_path = repo_root.join(".prview-policy.yml");
    if !policy_path.exists() {
        println!(
            "  {} Creating profile-aware .prview-policy.yml...",
            "▶".blue()
        );

        let checks_preset = match profile_kind {
            ProfileKind::Rust => {
                r#"
  cargo_audit: block
  cargo_geiger: block
  clippy: warn
  dead_exports: warn
  cycles: block"#
            }
            ProfileKind::Js => {
                r#"
  eslint: warn
  stylelint: warn
  dep_audit: block"#
            }
            ProfileKind::Python => {
                r#"
  ruff: warn
  mypy: warn
  pip_audit: block"#
            }
            _ => {
                r#"
  breaking_changes: block
  coverage_regression: warn"#
            }
        };

        let default_policy = format!(
            r#"# prview merge gate policy (v1)
version: 1

# Mode: shadow (log only), warn (non-blocking), block (fail on violation)
mode: warn

# Default severity for checks not explicitly listed
default_severity: warn

# Explicit check severity overrides for {:?} profile
checks:{}
  breaking_changes: block
  coverage_regression: warn
"#,
            profile_kind, checks_preset
        );

        fs::write(&policy_path, default_policy)?;
        println!("  {} Created .prview-policy.yml", "✓".green());
    } else {
        println!(
            "  {} .prview-policy.yml already exists, skipping.",
            "ℹ".blue()
        );
    }

    // 3. Update .gitignore if missing prview-artifacts
    let gitignore_path = repo_root.join(".gitignore");
    if gitignore_path.exists() {
        let content = fs::read_to_string(&gitignore_path)?;
        if !content.contains("prview-artifacts") {
            println!("  {} Adding prview-artifacts to .gitignore...", "▶".blue());
            let mut file = fs::OpenOptions::new().append(true).open(&gitignore_path)?;
            use std::io::Write;
            writeln!(file, "\n# prview artifacts\nprview-artifacts/")?;
            println!("  {} Updated .gitignore", "✓".green());
        } else {
            println!(
                "  {} prview-artifacts already in .gitignore, skipping.",
                "ℹ".blue()
            );
        }
    } else {
        println!("  {} .gitignore not found, skipping.", "ℹ".blue());
    }

    println!(
        "\n{} Initialization complete! Run `prview` to start your first analysis.",
        "✓".green()
    );
    Ok(())
}

fn print_shell_setup() {
    let bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "prview".into());

    let shell = std::env::var("SHELL").unwrap_or_default();
    let is_zsh = shell.contains("zsh");
    let rc_file = if is_zsh { "~/.zshrc" } else { "~/.bashrc" };

    println!("# prview shell setup");
    println!("#");
    println!("# Add this to {} :", rc_file);
    println!();
    println!("# --- prview aliases ---");
    println!("alias prview='{bin}'");
    println!("alias prv='prview --quick'");
    println!();
    println!("prvpr() {{");
    println!("  if [ -z \"${{1:-}}\" ]; then");
    println!("    echo \"Usage: prvpr <PR_NUMBER> [extra flags]\"");
    println!("    return 2");
    println!("  fi");
    println!("  local pr_number=\"$1\"");
    println!("  shift");
    println!("  prview --pr \"$pr_number\" --quick \"$@\"");
    println!("}}");
    println!();
    println!("prvjson() {{");
    println!("  prview --json --quiet \"$@\"");
    println!("}}");
    println!("# --- end prview ---");
    println!();
    println!("# Aliases:");
    println!("#   prview             Full binary, all flags available");
    println!("#   prv                Quick run (skip lint+tests)");
    println!("#   prvpr <N>          Quick run for GitHub PR #N");
    println!("#   prvjson            Machine-readable JSON output");
    println!();
    println!("# Or source the bundled file:");
    println!("#   source <prview-repo>/tools/shell/prview-aliases.zsh");
}

async fn run_state_command(_config: Option<&Config>, args: &StateArgs) -> Result<()> {
    let root = if let Some(path) = &args.repo_path {
        path.clone()
    } else {
        find_repo_root()?
    };

    let opts = prview::state::StateOpts {
        fast: args.fast,
        json: args.json,
        hot: args.hot,
    };

    if args.tui {
        if args.json {
            eprintln!("prview state: --json is ignored in --tui mode");
        }
        let repo_state = prview::state::collect_state(&root, &opts)?;
        let config = if let Some(c) = _config {
            c.clone()
        } else {
            Config::for_state_viewer(&root)?
        };
        prview::tui::run_tui_state(config, repo_state).await?;
        return Ok(());
    }

    prview::state::run(&root, &opts)
}

async fn run_doctor_command(config: Result<Config>, allow_project_execution: bool) -> Result<()> {
    use colored::Colorize;
    println!(
        "{}",
        "╔════════════════════════════════════════════════════════════════╗".cyan()
    );
    println!(
        "{}",
        "║                      PRVIEW DOCTOR                             ║"
            .cyan()
            .bold()
    );
    println!(
        "{}",
        "╠════════════════════════════════════════════════════════════════╣".cyan()
    );
    println!("{} {}", "║".cyan(), "Vetcoders".bold());
    println!(
        "{}",
        "╚════════════════════════════════════════════════════════════════╝".cyan()
    );
    println!();

    let cwd = std::env::current_dir()?;
    let _repo_root = match find_repo_root() {
        Ok(root) => {
            println!("{} Repository found at: {}", "✓".green(), root.display());
            root
        }
        Err(_) => {
            println!("{} Not inside a git repository.", "⚠".yellow());
            cwd
        }
    };

    // Check active profile
    match &config {
        Ok(config) => {
            println!(
                "{} Active profile: {}",
                "✓".green(),
                format!("{:?}", config.profile.kind).bold()
            );
            if config.profile.is_workspace {
                println!("   (detected as monorepo/workspace)");
            }
        }
        Err(e) => {
            // Surface the real reason (policy parse error, not-a-repo, ...)
            // instead of the previous blanket "maybe not in a project?".
            println!("{} Could not determine active profile: {}", "⚠".yellow(), e);
            for cause in e.chain().skip(1) {
                println!("   {} {cause}", "caused by:".yellow());
            }
        }
    }

    println!();
    println!("{}", "--- Toolchains & Dependencies ---".bold());

    let mut tools = vec![
        ("git", "git --version"),
        ("make", "make --version"),
        ("semgrep", "semgrep --version"),
    ];

    // Profile-specific tools
    if let Ok(config) = &config {
        match config.profile.kind {
            prview::config::ProfileKind::Rust | prview::config::ProfileKind::Mixed => {
                tools.push(("cargo", "cargo --version"));
                tools.push(("rustc", "rustc --version"));
                tools.push(("rustfmt", "cargo fmt --version"));
                tools.push(("clippy", "cargo clippy --version"));
            }
            _ => {}
        }

        match config.profile.kind {
            prview::config::ProfileKind::Js | prview::config::ProfileKind::Mixed => {
                tools.push(("node", "node --version"));
                tools.push(("npm", "npm --version"));
                tools.push(("pnpm", "pnpm --version"));
                tools.push(("yarn", "yarn --version"));
            }
            _ => {}
        }

        match config.profile.kind {
            prview::config::ProfileKind::Python | prview::config::ProfileKind::Mixed => {
                tools.push(("python3", "python3 --version"));
                tools.push(("pip", "pip --version"));
                tools.push(("ruff", "ruff --version"));
            }
            _ => {}
        }
    } else {
        // Fallback for no config
        tools.extend([
            ("cargo", "cargo --version"),
            ("npm", "npm --version"),
            ("python3", "python3 --version"),
        ]);
    }

    if !allow_project_execution {
        println!("{}", prview::checks::PROJECT_EXECUTION_NOT_AUTHORIZED);
        return Ok(());
    }
    for (name, cmd) in tools {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        let mut command = std::process::Command::new(parts[0]);
        for arg in &parts[1..] {
            command.arg(arg);
        }

        match command.output() {
            Ok(output) if output.status.success() => {
                let version = String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                println!("  {} {:<10} ({})", "✓".green(), name, version.trim());
            }
            _ => {
                println!("  {} {:<10} not found", "✗".red(), name);
            }
        }
    }

    println!();
    Ok(())
}

fn find_repo_root() -> Result<PathBuf> {
    let output = git_cmd()
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("Failed to run git — is git installed?")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Not a git repository: {}", stderr.trim());
    }

    let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if root.is_empty() {
        bail!("Not a git repository (empty git output)");
    }

    Ok(PathBuf::from(root))
}

fn run_runs_command(args: &RunsArgs) -> Result<()> {
    let opts = prview::storage::RunsOpts {
        all: args.all,
        branch: args.branch.clone(),
        status: args.status.clone(),
        json: args.json,
        rebuild: args.rebuild,
    };
    prview::storage::run_runs_command(&opts)
}

fn run_open_command(args: &OpenArgs) -> Result<()> {
    let opts = prview::storage::OpenOpts {
        run_id: args.run_id.clone(),
        dir_only: args.dir,
    };
    prview::storage::run_open_command(&opts)
}

fn run_scope_command(args: &ScopeArgs) -> Result<()> {
    prview::scope::run(args)
}

async fn run_mcp_command(args: &McpArgs) -> Result<()> {
    if args.probe {
        prview::mcp::probe(args.json).await
    } else {
        prview::mcp::serve().await
    }
}

#[cfg(test)]
mod error_hint_tests {
    use super::*;

    fn git_error(class: git2::ErrorClass, message: &str) -> anyhow::Error {
        git2::Error::new(git2::ErrorCode::NotFound, class, message).into()
    }

    #[test]
    fn missing_object_in_partial_clone_names_the_partial_clone() {
        let err = git_error(
            git2::ErrorClass::Odb,
            "object not found - cannot read header",
        );
        let hint = error_hint(&err, || true).expect("partial clone hint");
        assert!(hint.contains("partial clone"), "{hint}");
        assert!(
            hint.contains("git fetch --refetch --no-filter origin"),
            "{hint}"
        );
        assert!(!hint.contains("inside a git repository"), "{hint}");
        assert!(!hint.contains("  "), "one sentence, single-spaced: {hint}");

        let wrapped = git_error(git2::ErrorClass::Odb, "object not found").context("diff failed");
        assert_eq!(
            error_hint(&wrapped, || true).as_deref(),
            Some(PARTIAL_CLONE_HINT)
        );
    }

    #[test]
    fn missing_object_in_complete_clone_gets_no_partial_clone_hint() {
        let err = git_error(
            git2::ErrorClass::Odb,
            "object not found - cannot read header",
        );
        assert_eq!(error_hint(&err, || false), None);
    }

    #[test]
    fn git_transport_failure_is_not_blamed_on_the_working_directory() {
        let err = anyhow::anyhow!(
            "cannot copy remote review objects: fatal: git upload-pack: aborting due to \
             possible repository corruption on the remote side."
        );
        let hint = error_hint(&err, || panic!("only a missing object inspects the clone"))
            .expect("transport hint");
        assert!(!hint.contains("inside a git repository"), "{hint}");
        assert!(hint.contains("remote repository access"), "{hint}");

        let denied = anyhow::anyhow!("git fetch failed: Permission denied (publickey)");
        assert_eq!(
            error_hint(&denied, || false).as_deref(),
            Some("check your network connection and remote repository access")
        );
    }

    #[test]
    fn missing_repository_keeps_the_repository_hint() {
        let expected = Some("make sure you're running prview from inside a git repository");
        let libgit = git_error(
            git2::ErrorClass::Repository,
            "could not find repository at '/x'",
        );
        assert_eq!(error_hint(&libgit, || false).as_deref(), expected);
        let worded = anyhow::anyhow!("Not inside a git repository");
        assert_eq!(error_hint(&worded, || false).as_deref(), expected);
    }
}

#[cfg(test)]
mod gate_base_tests {
    use super::*;

    fn gate_args(base: Option<&str>) -> GateArgs {
        GateArgs {
            strict: false,
            fail_on_warnings: false,
            json: true,
            base: base.map(str::to_string),
            exact_base: false,
        }
    }

    #[test]
    fn explicit_gate_base_conflicts_with_pr() {
        let mut cli = Cli::parse_from(["prview"]);
        cli.pr = Some(42);

        let err = ensure_gate_base_is_unambiguous(&cli, &gate_args(Some("main")))
            .expect_err("--base with --pr must be rejected");
        assert_eq!(
            err.to_string(),
            "gate --base cannot be combined with --pr: the pull request defines its own base"
        );
        assert!(ensure_gate_base_is_unambiguous(&cli, &gate_args(None)).is_ok());

        cli.pr = None;
        assert!(ensure_gate_base_is_unambiguous(&cli, &gate_args(Some("main"))).is_ok());
    }
}

#[cfg(test)]
mod private_worker_tests {
    use super::*;
    use std::ffi::{OsStr, OsString};

    #[test]
    fn private_worker_dispatch_requires_matching_argument_and_environment() {
        let rust_arg = OsString::from(prview::artifacts::api_delta::RUST_API_WORKER_ARG);
        let loctree_arg = OsString::from(prview::heuristics::LOCTREE_WORKER_ARG);
        assert_eq!(
            private_worker_mode(&[rust_arg], Some(OsStr::new("1")), None).unwrap(),
            Some(PrivateWorker::RustApi)
        );
        assert_eq!(
            private_worker_mode(&[loctree_arg], None, Some(OsStr::new("repo"))).unwrap(),
            Some(PrivateWorker::Loctree(PathBuf::from("repo")))
        );
        assert_eq!(
            private_worker_mode(&["--help".into()], None, None).unwrap(),
            None
        );
    }

    #[test]
    fn private_worker_dispatch_rejects_partial_mixed_and_extra_activation() {
        let rust_arg = OsString::from(prview::artifacts::api_delta::RUST_API_WORKER_ARG);
        let loctree_arg = OsString::from(prview::heuristics::LOCTREE_WORKER_ARG);
        let cases = [
            (vec![], Some(OsStr::new("1")), None),
            (vec![], None, Some(OsStr::new("repo"))),
            (vec![rust_arg.clone()], None, None),
            (vec![loctree_arg.clone()], None, None),
            (vec![rust_arg.clone()], Some(OsStr::new("0")), None),
            (vec![loctree_arg.clone()], None, Some(OsStr::new(""))),
            (
                vec![rust_arg.clone()],
                Some(OsStr::new("1")),
                Some(OsStr::new("repo")),
            ),
            (
                vec![loctree_arg],
                Some(OsStr::new("1")),
                Some(OsStr::new("repo")),
            ),
            (vec![rust_arg, "--help".into()], Some(OsStr::new("1")), None),
        ];
        for (args, rust_env, loctree_env) in cases {
            assert!(
                private_worker_mode(&args, rust_env, loctree_env).is_err(),
                "{args:?}"
            );
        }
    }
}
