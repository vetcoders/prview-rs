//! Rust/Cargo checks

use super::{
    CHECK_TIMEOUT_SECS, COMPILE_TIMEOUT_SECS, Check, CheckResult, CheckStatus, ProvenanceBuilder,
    ReviewSubstrate, TEST_TIMEOUT_SECS, bounded_descendant_limit, command_cap_secs,
    exact_target_commit, has_tool_crash, plan_check_run, review_substrate,
    run_command_with_timeout_and_env,
};
use crate::Config;
use crate::cache;
use anyhow::Result;
use async_trait::async_trait;
use chrono::Local;
use std::path::{Path, PathBuf};

const MAX_CARGO_CONFIG_BYTES: u64 = 1024 * 1024;

/// `cargo geiger` compiles the crate graph to reach it and is routinely slower
/// than the default check timeout, so it carries its own. Named rather than
/// inlined at the call site: a bare `600` next to `CHECK_TIMEOUT_SECS` and
/// `TEST_TIMEOUT_SECS` reads as an accident.
const GEIGER_TIMEOUT_SECS: u64 = 600;

pub struct CargoCheck;
pub struct ClippyCheck;
pub struct CargoTestCheck;
pub struct RustfmtCheck;
pub struct CargoAuditCheck;
pub struct CargoGeigerCheck;

/// The cargo package/workspace root inside the LOCAL checkout.
fn cargo_cache_root(config: &Config) -> &Path {
    config
        .profile
        .cargo_root
        .as_deref()
        .unwrap_or(config.repo_root.as_path())
}

/// Where a cargo check must execute, plus the environment it needs there.
struct CargoRun {
    /// Directory to run `cargo` in — the reviewed snapshot's cargo root in
    /// `--pr`/`--remote` mode, the local cargo root otherwise.
    cwd: PathBuf,
    /// Root of the tree those commands read: the reviewed snapshot in
    /// `--pr`/`--remote` mode, the repo root otherwise. `cwd` always lies
    /// inside it, and every repo-relative path this run reasons about — the
    /// scope decision's `selector_inputs` above all — resolves against it.
    scan_dir: PathBuf,
    /// Extra child environment. Every Cargo invocation receives the canonical
    /// `CARGO_BUILD_JOBS` cap; snapshot runs also redirect `CARGO_TARGET_DIR`.
    env: Vec<(String, String)>,
    /// Ephemeral snapshot, kept alive until the check finishes.
    _snapshot: Option<crate::git::WorktreeSnapshot>,
}

/// Resolve where the cargo commands for this run must execute.
///
/// Cargo checks must judge the REVIEWED commit like every other language check.
/// Running them at the local cargo root meant that a `--pr`/`--remote` pack
/// combined the target's diff with build/clippy/test/fmt results from whatever
/// branch happened to be checked out locally — a foreign tree's verdict printed
/// under the reviewed PR's name (the 2026-07-24 remote-only regression).
///
/// Two cases:
/// - ambient target-less review: unchanged — the local cargo root, no
///   environment override, so the operator's own warm `target/` is used and
///   left exactly as it was;
/// - exact-target review (including target == `HEAD`): the matching cargo root
///   INSIDE the snapshot, with `CARGO_TARGET_DIR` pointed at the per-repo shared build
///   cache. Without that redirect every run would compile the entire dependency
///   graph from zero, because the snapshot is a fresh temp dir thrown away at
///   the end of the run — which is the reason the checks were pinned to the
///   local root in the first place.
///
/// A cargo root configured OUTSIDE the repo has no third case: a snapshot of
/// this repo can never contain it, so the reviewed tree cannot be analysed at
/// all. That combination is refused by [`CargoCheck::check_eligibility`] and
/// friends before a command is built; reaching it here is a bug, and the error
/// is loud rather than a silent fallback onto the operator's local tree.
async fn plan_cargo_run(config: &Config) -> Result<CargoRun> {
    let local_root = cargo_cache_root(config).to_path_buf();
    let plan = plan_check_run(config)?;

    if plan.scan_dir == config.repo_root {
        let cwd = manifest_stays_in_root(local_root)?;
        return Ok(CargoRun {
            env: vec![cargo_jobs_env(config, &cwd)],
            cwd,
            scan_dir: plan.scan_dir,
            _snapshot: plan._snapshot,
        });
    }

    let Some(mapped) = snapshot_cargo_root(&local_root, &config.repo_root, &plan.scan_dir) else {
        anyhow::bail!(
            "cargo root {} lies outside the repository, so the reviewed commit's tree cannot be \
             analysed; configure a cargo_root inside the repo or review the local checkout",
            local_root.display()
        );
    };

    // Cargo creates the target directory itself, so nothing is materialised
    // here — resolving the path stays free of filesystem side effects.
    let target_dir = super::managed_scratch::snapshot_root(
        config,
        config.cargo_build_cache_dir(),
        "cargo-target",
    )?;

    let cwd = match resolve_reviewed_cargo_root(config) {
        // The reviewed commit's own tree said where its manifest is.
        ReviewedCargoRoot::Resolved(relative) => relative
            .split('/')
            .filter(|part| !part.is_empty())
            .fold(plan.scan_dir.clone(), |acc, part| acc.join(part)),
        // Eligibility skips this case, so reaching it means a check ran anyway.
        ReviewedCargoRoot::Unavailable(reason) => anyhow::bail!(
            "the reviewed commit has no cargo root to run in ({reason}), so no cargo verdict can \
             be earned for it"
        ),
        // Git could not answer (an injected scan dir, an unreadable repo): fall
        // back to inspecting the materialised snapshot.
        ReviewedCargoRoot::Unknown => reviewed_cargo_root(mapped, &plan.scan_dir),
    };
    let cwd = contained_in_snapshot(cwd, &plan.scan_dir)?;
    dependency_paths_stay_in_snapshot(&cwd, &plan.scan_dir).await?;

    Ok(CargoRun {
        env: vec![
            cargo_jobs_env(config, &cwd),
            (
                "CARGO_TARGET_DIR".to_string(),
                target_dir.display().to_string(),
            ),
        ],
        cwd,
        scan_dir: plan.scan_dir,
        _snapshot: plan._snapshot,
    })
}

fn cargo_jobs_env(config: &Config, cwd: &Path) -> (String, String) {
    cargo_jobs_env_with_inherited(config, cwd, |key| std::env::var_os(key))
}

/// Resolve Cargo's effective worker ceiling for a command launched from
/// `cwd`, including inherited environment and repository/home configuration.
///
/// Python runners reuse this for Rust-backed build frontends spawned by uv or
/// Python plugins. Exporting `CARGO_BUILD_JOBS` there has the same precedence as
/// a direct Cargo gate, so both paths must preserve the same stricter contract.
pub(super) fn cargo_jobs_env_with_inherited(
    config: &Config,
    cwd: &Path,
    mut inherited: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> (String, String) {
    let cargo_home = cargo_home_path(cwd, inherited("CARGO_HOME"), cargo_operator_home());
    cargo_jobs_env_with(
        config.resource_plan.worker_limit,
        config.resource_plan.logical_cores,
        cwd,
        cargo_home.as_deref(),
        inherited,
    )
}

fn cargo_home_path(
    cwd: &Path,
    configured: Option<std::ffi::OsString>,
    operator_home: Option<PathBuf>,
) -> Option<PathBuf> {
    let path = configured
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| operator_home.map(|path| path.join(".cargo")))?;
    Some(if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    })
}

/// The account home Cargo's `home` crate reads, whose `.cargo` is the Cargo
/// home when `CARGO_HOME` is unset or empty.
pub(crate) fn cargo_operator_home() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::home_dir)
    }
    #[cfg(not(windows))]
    {
        // Match Cargo's `home` crate: on Unix this honors HOME (including an
        // empty value) before falling back to the account database.
        #[allow(deprecated)]
        std::env::home_dir()
    }
}

fn cargo_jobs_env_with(
    worker_limit: u32,
    logical_cores: u32,
    cwd: &Path,
    cargo_home: Option<&Path>,
    mut inherited: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> (String, String) {
    let configured_limit = reviewed_cargo_jobs_limit(cwd, cargo_home, logical_cores).unwrap_or(1);
    let inherited_limit = match inherited("CARGO_BUILD_JOBS") {
        None => u32::MAX,
        Some(value) => match cargo_jobs_directive_from_os(&value, logical_cores) {
            CargoJobsDirective::Default | CargoJobsDirective::Absent => u32::MAX,
            CargoJobsDirective::Limit(limit) => limit,
            CargoJobsDirective::Uncertain => 1,
        },
    };
    (
        "CARGO_BUILD_JOBS".to_string(),
        worker_limit
            .max(1)
            .min(inherited_limit)
            .min(configured_limit)
            .to_string(),
    )
}

fn cargo_jobs_directive_from_os(value: &std::ffi::OsStr, logical_cores: u32) -> CargoJobsDirective {
    value
        .to_str()
        .map(|value| cargo_jobs_directive_from_text(value, logical_cores))
        .unwrap_or(CargoJobsDirective::Uncertain)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CargoJobsDirective {
    Absent,
    Default,
    Limit(u32),
    Uncertain,
}

/// Resolve only Cargo's scalar `build.jobs` contract for the command's exact
/// cwd. A direct environment override is applied separately by
/// [`cargo_jobs_env_with`]. Any config shape we cannot prove falls back to one
/// worker rather than raising a repository-owned ceiling.
fn reviewed_cargo_jobs_limit(
    cwd: &Path,
    cargo_home: Option<&Path>,
    logical_cores: u32,
) -> Option<u32> {
    let mut directories: Vec<PathBuf> = cwd
        .ancestors()
        .map(|ancestor| ancestor.join(".cargo"))
        .collect();
    directories.push(cargo_home?.to_path_buf());

    let mut visited = std::collections::BTreeSet::new();
    for directory in directories {
        if !visited.insert(directory.clone()) {
            continue;
        }
        match cargo_jobs_directive_in(&directory, logical_cores) {
            CargoJobsDirective::Absent => continue,
            CargoJobsDirective::Default => return Some(u32::MAX),
            CargoJobsDirective::Limit(limit) => return Some(limit),
            CargoJobsDirective::Uncertain => return None,
        }
    }
    Some(u32::MAX)
}

fn cargo_jobs_directive_in(directory: &Path, logical_cores: u32) -> CargoJobsDirective {
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return CargoJobsDirective::Uncertain,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return CargoJobsDirective::Absent;
        }
        Err(_) => return CargoJobsDirective::Uncertain,
    }
    let legacy = directory.join("config");
    let modern = directory.join("config.toml");
    let present = |path: &Path| match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    let path = match present(&legacy) {
        Ok(true) => legacy,
        Ok(false) => match present(&modern) {
            Ok(true) => modern,
            Ok(false) => return CargoJobsDirective::Absent,
            Err(_) => return CargoJobsDirective::Uncertain,
        },
        Err(_) => return CargoJobsDirective::Uncertain,
    };
    let Ok(contents) = read_bounded_regular_cargo_config(&path) else {
        return CargoJobsDirective::Uncertain;
    };
    let Ok(document) = toml::from_str::<toml::Value>(&contents) else {
        return CargoJobsDirective::Uncertain;
    };
    // Cargo's recursive include/merge contract is deliberately not
    // reimplemented here. Unknown influence means the only safe upper bound is
    // one worker; Cargo itself will still diagnose an invalid include.
    if document.get("include").is_some() {
        return CargoJobsDirective::Uncertain;
    }
    let Some(jobs) = document.get("build").and_then(|build| build.get("jobs")) else {
        return CargoJobsDirective::Absent;
    };
    jobs.as_str()
        .map(|value| {
            if value == "default" {
                CargoJobsDirective::Default
            } else {
                CargoJobsDirective::Uncertain
            }
        })
        .or_else(|| {
            jobs.as_integer()
                .map(|value| cargo_jobs_directive_from_integer(value, logical_cores))
        })
        .unwrap_or(CargoJobsDirective::Uncertain)
}

/// Read only a finite regular Cargo config without following a final symlink.
///
/// This runs before any governed Cargo child exists, so it must not block on a
/// tracked FIFO/device or consume an unbounded file reached through a snapshot
/// symlink. Unsupported input is intentionally `Uncertain`; the resource plan
/// then lowers Cargo to one worker while Cargo itself reports its config error.
fn read_bounded_regular_cargo_config(path: &Path) -> std::io::Result<String> {
    read_cargo_text(path, MAX_CARGO_CONFIG_BYTES)
}

fn read_cargo_manifest(path: &Path) -> std::io::Result<String> {
    // The dependency guard needs the full manifest even when the file is
    // too large to justify a cache entry. The reader stops at the size of
    // the opened regular file and rejects changes during the read.
    read_cargo_text(path, u64::MAX)
}

fn read_cargo_text(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let bytes = cache::read_regular_file(path, max_bytes)?;
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn cargo_jobs_directive_from_text(value: &str, logical_cores: u32) -> CargoJobsDirective {
    let value = value.trim();
    if value == "default" {
        return CargoJobsDirective::Default;
    }
    value
        .parse::<i64>()
        .ok()
        .map(|value| cargo_jobs_directive_from_integer(value, logical_cores))
        .unwrap_or(CargoJobsDirective::Uncertain)
}

fn cargo_jobs_directive_from_integer(jobs: i64, logical_cores: u32) -> CargoJobsDirective {
    let Ok(jobs) = i32::try_from(jobs) else {
        return CargoJobsDirective::Uncertain;
    };
    if jobs > 0 {
        return CargoJobsDirective::Limit(u32::try_from(jobs).unwrap_or(u32::MAX));
    }
    if jobs < 0 {
        let effective = i64::from(logical_cores.max(1)) + i64::from(jobs);
        return u32::try_from(effective)
            .ok()
            .filter(|value| *value > 0)
            .map(CargoJobsDirective::Limit)
            .unwrap_or(CargoJobsDirective::Uncertain);
    }
    CargoJobsDirective::Uncertain
}

fn cargo_test_thread_env(config: &Config) -> (String, String) {
    cargo_test_thread_env_with(config.resource_plan.worker_limit, |key| {
        std::env::var(key).ok()
    })
}

fn cargo_test_thread_env_with(
    worker_limit: u32,
    mut inherited: impl FnMut(&str) -> Option<String>,
) -> (String, String) {
    (
        "RUST_TEST_THREADS".to_string(),
        bounded_descendant_limit(worker_limit, inherited("RUST_TEST_THREADS").as_deref())
            .to_string(),
    )
}

/// Exact `cargo test` command surface for the run-wide resource envelope.
///
/// Cargo's build-job cap does not constrain libtest's own worker pool. Cap
/// libtest through `RUST_TEST_THREADS` rather than forwarding `--test-threads`
/// after `--`, because `[ARGS]...` are passed to every test binary — including
/// `harness = false` custom targets that reject libtest flags. A stricter
/// positive `RUST_TEST_THREADS` supplied by the operator remains the ceiling.
fn cargo_literal_test_filter(pattern: &str) -> Result<&str> {
    if pattern.trim().is_empty() {
        anyhow::bail!(
            "Cargo test cannot honor an empty --tests-pattern; no Cargo command was started"
        );
    }
    if pattern.starts_with('-') {
        anyhow::bail!(
            "Cargo test filter {pattern:?} is invalid: values beginning with '-' could be interpreted as Cargo or libtest options; no Cargo command was started"
        );
    }
    if pattern.chars().any(char::is_control) {
        anyhow::bail!(
            "Cargo test filter {pattern:?} is invalid: control characters are not accepted; no Cargo command was started"
        );
    }
    if pattern.chars().any(|character| {
        matches!(
            character,
            '\\' | '^' | '$' | '.' | '|' | '?' | '*' | '+' | '(' | ')' | '[' | ']' | '{' | '}'
        )
    }) {
        anyhow::bail!(
            "Cargo test cannot honor --tests-pattern {pattern:?}: Cargo/libtest accepts a literal substring, not a regular expression; use a literal-only substring, omit --tests-pattern, or run a regex-capable test profile separately; no Cargo command was started"
        );
    }
    Ok(pattern)
}

/// Which packages a whole-project cargo command (`check`, `clippy`, a full
/// `test`) selects.
///
/// Without a package flag, cargo selects the package in the current directory
/// — or, at a workspace root, `default-members` when declared and only the
/// root package when the root manifest also carries a `[package]`. A changed
/// member the root package does not depend on was therefore never compiled,
/// linted or tested, while all three checks reported green.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CargoSelection {
    /// The manifest cargo reads is provably not a workspace root, so cargo's
    /// default selection is that one package and the command stays unchanged.
    /// This is also the case for a configured cargo root that is a MEMBER of a
    /// larger workspace: the operator scoped the review to it.
    CurrentPackage,
    /// The manifest declares `[workspace]`, or cannot be read and parsed:
    /// `--workspace`, every member. Doubt widens; on a plain package the flag
    /// selects the same single package.
    Workspace,
}

/// Bump whenever [`CargoSelection`] changes what a cached `check`/`clippy`
/// result covered, so a green earned by a narrower command is never replayed
/// as the verdict of a wider one.
const CARGO_SELECTION_KEY: &str = "sel-workspace-v2";

impl CargoSelection {
    /// The flag inserted right after the cargo subcommand, if any.
    fn flag(self) -> Option<&'static str> {
        match self {
            Self::CurrentPackage => None,
            Self::Workspace => Some("--workspace"),
        }
    }
}

/// Resolve the selection from the manifest cargo will read in `cwd`.
///
/// Uses the same bounded, no-follow reader as Cargo config: the manifest is
/// reviewed-commit content and is read before any governed child exists.
/// Only a manifest that parses AND has no `workspace` table keeps the default
/// selection; anything unproven runs the whole workspace.
fn cargo_selection(cwd: &Path) -> CargoSelection {
    let Ok(contents) = read_cargo_manifest(&cwd.join("Cargo.toml")) else {
        return CargoSelection::Workspace;
    };
    match toml::from_str::<toml::Value>(&contents) {
        Ok(document) if !document.get("workspace").is_some_and(toml::Value::is_table) => {
            CargoSelection::CurrentPackage
        }
        _ => CargoSelection::Workspace,
    }
}

/// `subcommand` followed by the selection flag, then `rest`.
fn cargo_args_with_selection(
    subcommand: &str,
    selection: CargoSelection,
    rest: &[&str],
) -> Vec<String> {
    std::iter::once(subcommand)
        .chain(selection.flag())
        .chain(rest.iter().copied())
        .map(str::to_string)
        .collect()
}

/// What `cargo test` will run, and the evidence of it, given this run's scope
/// decision.
enum CargoTestPlan {
    /// Spawn these arguments; `executed` is the provenance evidence, `None`
    /// when the run is full because the DECISION said so — the decision's own
    /// reason is then the honest report, and duplicating it here would create a
    /// second place for it to drift.
    Run {
        args: Vec<String>,
        executed: Option<crate::checks::scope::ExecutedScope>,
    },
    /// Execute nothing: the decision selected no package.
    Skip,
}

/// The `-p` fragment, exactly as it appears in the command line.
///
/// Packages come from the decision already sorted (a `BTreeSet` produced them),
/// so the selector is stable across runs and diffable between packs.
fn cargo_package_selector(packages: &[String]) -> String {
    packages
        .iter()
        .map(|package| format!("-p {package}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `tree_dir` is the root of the tree the command will read (`CargoRun::scan_dir`);
/// the decision's `selector_inputs` are repo-relative paths inside it.
/// `selection` applies to the FULL run only: a narrowed run names its packages
/// with `-p`, and cargo lets `--workspace` override `-p`.
fn plan_cargo_test(
    config: &Config,
    tree_dir: &Path,
    selection: CargoSelection,
) -> Result<CargoTestPlan> {
    use crate::checks::scope::{Ecosystem, ExecutedScope, ScopeDecision, reason};

    let full = |executed| {
        cargo_test_args(config, selection).map(|args| CargoTestPlan::Run { args, executed })
    };
    let Some(ScopeDecision::ChangeScoped {
        selected,
        selector_inputs,
        ..
    }) = config
        .test_scope
        .as_ref()
        .map(|scope| scope.get(Ecosystem::Cargo))
    else {
        return full(None);
    };
    if selected.is_empty() {
        return Ok(CargoTestPlan::Skip);
    }
    // A package name that cannot be spelled on a command line cannot narrow a
    // run. Widening is the only safe answer: a dropped `-p` would quietly test
    // a different set than the one the decision named.
    if let Some(unusable) = selected
        .iter()
        .find(|package| package.trim().is_empty() || package.split_whitespace().count() > 1)
    {
        return full(Some(ExecutedScope::Full {
            reason: reason::resolution_failed(&format!(
                "package name {unusable:?} cannot be passed to cargo -p"
            )),
        }));
    }
    // Contract §4.1, the same gate the Vitest path applies to its own inputs:
    // the decision was taken against the reviewed tree's path list, and `-p`
    // narrows to the packages those paths belong to. If one of them is not in
    // the tree this command is about to read, the selection describes a
    // different tree, and narrowing on it would quietly stop testing whatever
    // that file belongs to. Widening is the only safe answer.
    if let Some(missing) = selector_inputs
        .iter()
        .find(|input| !tree_dir.join(input).exists())
    {
        return full(Some(ExecutedScope::Full {
            reason: reason::resolution_failed(&format!(
                "{missing} is missing from the reviewed tree"
            )),
        }));
    }
    let mut args = cargo_test_args(config, CargoSelection::CurrentPackage)?;
    // Inserted before the optional literal test filter, which `cargo test`
    // reads as a positional argument: options after it would be handed to the
    // test binaries instead of to cargo.
    let filter = args.len() - usize::from(config.tests_pattern.is_some());
    let selector_args: Vec<String> = selected
        .iter()
        .flat_map(|package| ["-p".to_string(), package.clone()])
        .collect();
    args.splice(filter..filter, selector_args);
    Ok(CargoTestPlan::Run {
        args,
        executed: Some(ExecutedScope::ChangeScoped {
            selected: selected.len(),
            selector: cargo_package_selector(selected),
        }),
    })
}

fn cargo_test_args(config: &Config, selection: CargoSelection) -> Result<Vec<String>> {
    let mut args =
        cargo_args_with_selection("test", selection, &["--all-targets", "--no-fail-fast"]);
    if let Some(pattern) = &config.tests_pattern {
        match cargo_literal_test_filter(pattern) {
            Ok(pattern) => args.push(pattern.to_string()),
            Err(error)
                if config.profile.kind == crate::config::ProfileKind::Mixed
                    && config.profile.has_package_json =>
            {
                anyhow::bail!(
                    "Mixed JS/Rust reviews share one --tests-pattern across Vitest and Cargo. The common portable subset is a literal substring; use a literal-only value or omit the shared selector. Cargo detail: {error:#}"
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(args)
}

fn cargo_test_executed_count(output: &str) -> Option<u64> {
    let mut summaries = 0_u64;
    let mut executed = 0_u64;
    for line in output.lines() {
        let Some(summary) = line.trim().strip_prefix("test result: ") else {
            continue;
        };
        let Some((_, counts)) = summary.split_once(". ") else {
            continue;
        };
        let Some(passed) = counts
            .split(';')
            .find_map(|field| field.trim().strip_suffix(" passed"))
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        summaries += 1;
        executed = executed.saturating_add(passed);
    }
    (summaries > 0).then_some(executed)
}

fn classify_cargo_test_status(
    exit_success: bool,
    filter: Option<&str>,
    output: &str,
) -> (CheckStatus, Option<String>) {
    if !exit_success {
        return (CheckStatus::Failed, None);
    }
    let Some(filter) = filter else {
        return (CheckStatus::Passed, None);
    };
    match cargo_test_executed_count(output) {
        Some(executed) if executed > 0 => (CheckStatus::Passed, None),
        Some(_) => (
            CheckStatus::Error,
            Some(format!(
                "Cargo test filter {filter:?} matched no runnable tests. The check is ERROR, not PASS, because prview cannot prove that any selected Cargo test executed."
            )),
        ),
        None => (
            CheckStatus::Error,
            Some(format!(
                "Cargo test filter {filter:?} produced no verifiable libtest summary. The check is ERROR, not PASS, because prview cannot prove that a selected Cargo test executed."
            )),
        ),
    }
}

/// The directory a cargo check would have run in, given a scan dir that already
/// exists.
///
/// Shares its resolution with [`plan_cargo_run`] rather than repeating it, and
/// materialises nothing: its callers already have the run-wide snapshot (or the
/// local root) in hand and only need to know where within it a cargo command
/// belongs — the error path in the dispatcher, which reports the directory the
/// check was headed for, and the context artifacts, which must run `cargo tree`
/// in the same place the gates did. Collapsing every cargo run to the snapshot
/// root there would name a directory the command did not run in — wrong in
/// exactly the workspace-member case the cache key already learned to
/// distinguish.
///
/// Best effort by construction: a root the reviewed tree cannot offer falls back
/// to the scan dir, which is the closest true statement available.
pub(crate) fn planned_cargo_cwd(config: &Config, scan_dir: &Path) -> PathBuf {
    if scan_dir == config.repo_root {
        return cargo_cache_root(config).to_path_buf();
    }
    match resolve_reviewed_cargo_root(config) {
        ReviewedCargoRoot::Resolved(relative) => relative
            .split('/')
            .filter(|part| !part.is_empty())
            .fold(scan_dir.to_path_buf(), |acc, part| acc.join(part)),
        ReviewedCargoRoot::Unavailable(_) => scan_dir.to_path_buf(),
        ReviewedCargoRoot::Unknown => {
            match snapshot_cargo_root(cargo_cache_root(config), &config.repo_root, scan_dir) {
                Some(mapped) => reviewed_cargo_root(mapped, scan_dir),
                None => scan_dir.to_path_buf(),
            }
        }
    }
}

/// Refuse a manifest that is a link out of the directory cargo will run in.
///
/// [`contained_in_snapshot`] documents that it also covers a local review, but
/// it never sees one: the local plan returns before reaching it. A checkout that
/// tracks `Cargo.toml` as a link to an external manifest therefore had cargo
/// build a foreign project while provenance recorded `local-clean` — the same
/// escape the reviewed-tree guard closes for off-`HEAD` runs.
///
/// Containment is judged against the cargo root itself, not the repository. An
/// externally configured `cargo_root` is a legitimate local setup (recorded as a
/// `foreign` substrate, and refused only for off-`HEAD` reviews); what must not
/// happen is cargo being walked out of the project it was pointed at.
fn manifest_stays_in_root(cwd: PathBuf) -> Result<PathBuf> {
    let manifest = cwd.join("Cargo.toml");
    let (Ok(resolved), Ok(root)) = (manifest.canonicalize(), cwd.canonicalize()) else {
        // Nothing there yet: cargo reporting a missing manifest is a truthful
        // local failure, not a foreign project's verdict.
        return Ok(cwd);
    };
    if !resolved.starts_with(&root) {
        anyhow::bail!(
            "the manifest at {} resolves outside the cargo root ({}), so a verdict earned there \
             would describe another project",
            manifest.display(),
            cwd.display(),
        );
    }
    Ok(cwd)
}

/// Refuse a cargo root that leaves the reviewed snapshot.
///
/// The lexical check in [`repo_relative_cargo_root`] only sees the path the
/// OPERATOR configured. The reviewed commit controls the tree, and a directory
/// it replaced with a symlink to somewhere else resolves to a path with no `..`
/// in it — so cargo would run on a foreign tree and the verdict would be cached
/// under the reviewed commit, exactly the hole the external-root refusal closed.
/// Containment is therefore settled on the real, resolved paths, after the
/// snapshot exists.
///
/// The directory is not the whole answer: a root that stays inside the snapshot
/// can still hold a `Cargo.toml` that is itself a link to an external manifest,
/// and cargo reads the manifest, not the directory. The same is true of
/// `Cargo.lock` — cargo follows a symlinked lockfile even under `--locked`, so a
/// reviewed commit tracking its lock as a link to an external file had the whole
/// dependency graph resolved from another project's pins while provenance
/// recorded an exact `snapshot` scan. All three are therefore resolved.
/// The tree-level guard in [`resolve_reviewed_cargo_root`] already rejects such a
/// manifest for an off-HEAD review; this is the same refusal on the materialised
/// bytes, for the paths that guard cannot reach (a repo whose tree git could not
/// be asked about). A LOCAL review never reaches this function — it returns from
/// `plan_cargo_run` earlier — and is covered by [`manifest_stays_in_root`].
///
/// A path that cannot be canonicalised (nothing there yet) is left alone: cargo
/// reporting a missing directory is a truthful local failure, not a foreign
/// tree's verdict. The path itself is returned unchanged — canonicalisation is
/// the test, not the answer, and resolving it would rewrite the directory
/// provenance reports (`/var` → `/private/var` on macOS).
fn contained_in_snapshot(cwd: PathBuf, scan_dir: &Path) -> Result<PathBuf> {
    let Ok(root) = scan_dir.canonicalize() else {
        return Ok(cwd);
    };
    for target in [cwd.clone(), cwd.join("Cargo.toml"), cwd.join("Cargo.lock")] {
        let Ok(resolved) = target.canonicalize() else {
            continue;
        };
        if !resolved.starts_with(&root) {
            anyhow::bail!(
                "{} resolves outside the reviewed snapshot ({}), so a verdict earned \
                 there would describe another tree",
                target.display(),
                scan_dir.display(),
            );
        }
    }
    Ok(cwd)
}

/// Refuse a manifest that points cargo at source outside the reviewed snapshot.
///
/// The root and its manifest being contained says nothing about what that
/// manifest declares. A reviewed `Cargo.toml` carrying an absolute `path`
/// dependency — or a relative one that climbs out of the snapshot, or resolves
/// through a symlink — has cargo compile a directory the reviewed commit does
/// not contain, while provenance reports a `snapshot` scan and the verdict is
/// cached under the reviewed commit. The same escape as a symlinked cargo root,
/// one level further in.
///
/// Only OFF-`HEAD` runs are held to this. A local review is about the working
/// tree as it stands, and a path dependency on a sibling checkout is an ordinary
/// local setup; nothing there claims the verdict describes a commit's contents.
///
/// The root manifest is not the only one cargo reads. `cargo check --workspace`
/// builds every member, a member declares its own dependencies, and a path
/// dependency is compiled too and declares its own. So the manifests held to
/// this rule are the cargo root's, every workspace member's — exactly the
/// members cargo reports, through the same `cargo metadata --no-deps --frozen`
/// call the test scope makes, never a guess from globs or a depth — and every
/// manifest a path dependency or override leads to, transitively.
///
/// When the members cannot be established, the run is refused: a guard that
/// cannot see what will be compiled cannot vouch that it stays in the
/// snapshot. That call is not the full resolve this guard declines to make:
/// `--no-deps` returns the members' own manifests without resolving the
/// dependency graph, cannot reach the network and cannot write a lockfile, so
/// a project with no `Cargo.lock` or an offline machine reads exactly as
/// before. A workspace root or configured member asks for it; a lone package
/// is followed from its own manifest.
///
/// What it still does not cover is a `[patch]` in `.cargo/config.toml` and
/// anything a build script does: it refuses what it can prove escapes rather
/// than pretending to be complete.
async fn dependency_paths_stay_in_snapshot(cwd: &Path, scan_dir: &Path) -> Result<()> {
    let root = scan_dir.canonicalize()?;
    let mut pending = vec![cwd.to_path_buf()];
    let mut metadata_paths = Vec::new();
    // These directories' effective workspaces are already accounted for.
    // Do not replace Cargo's metadata with an ancestor guess.
    let mut established_dirs = std::collections::HashSet::new();
    let cwd_manifest = cwd.join("Cargo.toml");
    // Process the root manifest before asking Cargo for workspace membership.
    // In particular, do not hand a FIFO or an escaping workspace path to an
    // unbounded local reader, or treat a failed inspection as a plain package.
    match read_snapshot_manifest(&cwd_manifest, &root)? {
        Some(manifest) => {
            if enclosing_workspace(cwd, &manifest, &root)?.is_some() {
                let workspace = snapshot_workspace_metadata(cwd, scan_dir).await?;
                let actual = metadata_workspace_root(&workspace, scan_dir)?;
                // The lockfile Cargo uses belongs to the actual workspace,
                // even when a configured member is the execution directory.
                contained_in_snapshot(actual.clone(), scan_dir)?;
                established_dirs.insert(actual.clone());
                pending.push(actual);
                for member in workspace.member_dirs() {
                    let member = ensure_snapshot_path(member, &root, "workspace member")?;
                    established_dirs.insert(member.clone());
                    pending.push(member);
                }
                metadata_paths.extend(workspace.local_dependency_dirs().map(Path::to_path_buf));
            }
            established_dirs.insert(cwd.canonicalize()?);
        }
        None => {
            // Cargo searches parent directories for a manifest. A missing
            // manifest may only be left to Cargo's error when it cannot read a
            // different project inside or outside the reviewed snapshot.
            if cwd != scan_dir {
                anyhow::bail!(
                    "Cargo manifest at {} could not be established in the reviewed snapshot",
                    cwd_manifest.display()
                );
            }
            for ancestor in root.ancestors().skip(1) {
                let manifest = ancestor.join("Cargo.toml");
                match std::fs::symlink_metadata(&manifest) {
                    Ok(_) => anyhow::bail!(
                        "Cargo may discover a manifest outside the reviewed snapshot at {}",
                        manifest.display()
                    ),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }

    let mut seen = std::collections::HashSet::new();
    // Manifest declarations are handled first, preserving the dependency
    // name and declaring file in the existing escape diagnostic. Metadata
    // paths form a second frontier, with the same transitive manifest walk.
    while let Some(manifest_dir) = pending.pop().or_else(|| metadata_paths.pop()) {
        let canonical = ensure_snapshot_path(&manifest_dir, &root, "manifest directory")?;
        if !seen.insert(canonical.clone()) {
            continue;
        }
        let manifest_path = manifest_dir.join("Cargo.toml");
        let Some(manifest) = read_snapshot_manifest(&manifest_path, &root)? else {
            if manifest_dir == cwd && cwd == scan_dir {
                continue;
            }
            anyhow::bail!(
                "Cargo manifest at {} could not be established in the reviewed snapshot",
                manifest_path.display()
            );
        };
        if !established_dirs.contains(&canonical)
            && let Some(candidate) = enclosing_workspace(&manifest_dir, &manifest, &root)?
            && !established_dirs.contains(&candidate)
        {
            // A transitive path dependency may itself belong to a different
            // workspace. Read that root for inherited dependency paths, but
            // do not add unrelated members of the dependency's workspace.
            let actual = if candidate == canonical {
                candidate
            } else {
                let workspace = snapshot_workspace_metadata(&manifest_dir, scan_dir).await?;
                metadata_workspace_root(&workspace, scan_dir)?
            };
            established_dirs.insert(canonical);
            established_dirs.insert(actual.clone());
            pending.push(actual);
        }
        for (name, declared) in manifest_dependency_paths(&manifest) {
            let path = manifest_dir.join(&declared);
            let resolved = path.canonicalize().map_err(|error| anyhow::anyhow!(
                "dependency `{name}` at {declared}, declared in {}, could not be established in the reviewed snapshot: {error}",
                manifest_path.display()
            ))?;
            if !resolved.starts_with(&root) {
                anyhow::bail!(
                    "dependency `{name}` at {declared}, declared in {}, resolves outside the \
                     reviewed snapshot ({}), so cargo would compile source the reviewed commit \
                     does not contain",
                    manifest_path.display(),
                    scan_dir.display()
                );
            }
            pending.push(resolved);
        }
    }
    Ok(())
}

async fn snapshot_workspace_metadata(
    cwd: &Path,
    scan_dir: &Path,
) -> Result<crate::checks::scope::CargoWorkspace> {
    crate::checks::scope::read_cargo_workspace(cwd)
        .await
        .map_err(|error| {
            let error = error.into_check_error();
            let message = format!(
                "the workspace members cargo would build in the reviewed snapshot ({}) could \
             not be established ({error}), so what they compile cannot be held to it",
                scan_dir.display(),
            );
            error.context(message)
        })
}

fn metadata_workspace_root(
    workspace: &crate::checks::scope::CargoWorkspace,
    scan_dir: &Path,
) -> Result<PathBuf> {
    let actual = workspace.workspace_root().ok_or_else(|| anyhow::anyhow!(
        "the workspace root cargo would build in the reviewed snapshot ({}) could not be established from metadata",
        scan_dir.display()
    ))?;
    ensure_snapshot_path(actual, &scan_dir.canonicalize()?, "workspace root")
}

fn ensure_snapshot_path(path: &Path, root: &Path, description: &str) -> Result<PathBuf> {
    let resolved = path.canonicalize().map_err(|error| {
        anyhow::anyhow!(
            "{description} at {} could not be established in the reviewed snapshot: {error}",
            path.display()
        )
    })?;
    if !resolved.starts_with(root) {
        anyhow::bail!(
            "{description} at {} resolves outside the reviewed snapshot ({}), so cargo would compile source the reviewed commit does not contain",
            path.display(),
            root.display()
        );
    }
    Ok(resolved)
}

fn read_snapshot_manifest(path: &Path, root: &Path) -> Result<Option<toml::Table>> {
    // Canonical containment must precede reading the file, including the case
    // of a symlink with a regular file behind it.
    let readable = match path.canonicalize() {
        Ok(resolved) if !resolved.starts_with(root) => anyhow::bail!(
            "the manifest at {} resolves outside the reviewed snapshot ({}), so cargo would read a project the reviewed commit does not contain",
            path.display(),
            root.display()
        ),
        Ok(resolved) => resolved,
        Err(_) => path.to_path_buf(),
    };
    match read_cargo_manifest(&readable) {
        Ok(contents) => Ok(Some(toml::from_str::<toml::Table>(&contents).map_err(|error| anyhow::anyhow!(
            "Cargo manifest at {} could not be established in the reviewed snapshot: {error}", path.display()
        ))?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => anyhow::bail!("Cargo manifest at {} could not be established in the reviewed snapshot: {error}", path.display()),
    }
}

/// Cargo may inherit settings from an ancestor workspace or an explicit
/// package.workspace path even when executing from a configured member.
/// Metadata is still responsible for establishing the actual member list.
fn enclosing_workspace(
    directory: &Path,
    manifest: &toml::Table,
    boundary: &Path,
) -> Result<Option<PathBuf>> {
    let directory = directory.canonicalize()?;
    if manifest.get("workspace").is_some_and(toml::Value::is_table) {
        return Ok(Some(directory));
    }
    if let Some(declared) = manifest
        .get("package")
        .and_then(|package| package.get("workspace"))
        .and_then(toml::Value::as_str)
    {
        let workspace = directory.join(declared);
        return Ok(Some(ensure_snapshot_path(
            &workspace,
            boundary,
            "declared workspace root",
        )?));
    }
    for ancestor in directory.ancestors().skip(1) {
        let path = ancestor.join("Cargo.toml");
        if !ancestor.starts_with(boundary) {
            // An enclosing Cargo project outside the known tree is not a
            // substrate we can vouch for. Do not read its manifest.
            match std::fs::symlink_metadata(&path) {
                Ok(_) => anyhow::bail!(
                    "Cargo may inherit from a workspace outside the reviewed snapshot at {}",
                    path.display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(manifest) = read_snapshot_manifest(&path, boundary)?
            && manifest.get("workspace").is_some_and(toml::Value::is_table)
        {
            return Ok(Some(ancestor.to_path_buf()));
        }
    }
    Ok(None)
}

/// Every local path a manifest points cargo at, dependencies and overrides alike,
/// paired with the name it is declared under.
fn manifest_dependency_paths(manifest: &toml::Table) -> Vec<(String, String)> {
    fn spec_path((name, spec): (&str, &toml::Value)) -> Option<(String, String)> {
        let path = spec.as_table()?.get("path")?.as_str()?;
        Some((name.to_string(), path.to_string()))
    }

    let mut paths: Vec<(String, String)> = dependency_specs(manifest)
        .into_iter()
        .filter_map(spec_path)
        .collect();
    // `[patch.<source>.<name>]` nests one level deeper than `[replace.<name>]`.
    if let Some(patch) = manifest.get("patch").and_then(|patch| patch.as_table()) {
        for source in patch.values().filter_map(|source| source.as_table()) {
            paths.extend(
                source
                    .iter()
                    .filter_map(|(name, spec)| spec_path((name.as_str(), spec))),
            );
        }
    }
    if let Some(replace) = manifest
        .get("replace")
        .and_then(|replace| replace.as_table())
    {
        paths.extend(
            replace
                .iter()
                .filter_map(|(name, spec)| spec_path((name.as_str(), spec))),
        );
    }
    paths
}

/// Validate the mapped cargo root against the reviewed snapshot.
///
/// `config.profile.cargo_root` is a logical repository path. A programmatic
/// caller can still supply a root from a different tree; when the reviewed
/// branch moved the crate, that path does not exist in the snapshot and projecting it blindly makes
/// cargo fail on a missing manifest — an execution error reported as the reviewed
/// crate's verdict. Fall back to the snapshot root when it carries a manifest of
/// its own: a workspace root still checks its members, and provenance records the
/// directory actually used. With no manifest anywhere, keep the mapped path so
/// cargo's own error names the real problem instead of prview inventing one.
fn reviewed_cargo_root(mapped: PathBuf, scan_dir: &Path) -> PathBuf {
    if mapped.join("Cargo.toml").exists() || !scan_dir.join("Cargo.toml").exists() {
        return mapped;
    }
    scan_dir.to_path_buf()
}

/// Map the local cargo root onto the same relative location inside `scan_dir`.
///
/// Returns `None` when the cargo root is not inside the repo, which a snapshot
/// of that repo can never contain.
fn snapshot_cargo_root(local_root: &Path, repo_root: &Path, scan_dir: &Path) -> Option<PathBuf> {
    let relative = repo_relative_cargo_root(local_root, repo_root)?;
    Some(
        relative
            .components()
            .fold(scan_dir.to_path_buf(), |acc, c| acc.join(c)),
    )
}

/// The cargo root as a path relative to the repo root — the discriminator that
/// says WHICH tree inside the reviewed commit cargo will read.
///
/// `None` when the configured root is not inside the repo (an absolute path
/// elsewhere, or one escaping through `..`).
fn repo_relative_cargo_root(local_root: &Path, repo_root: &Path) -> Option<PathBuf> {
    // A relative cargo root (`.`) is repo-root-relative by construction.
    let relative = if local_root.is_relative() {
        local_root
    } else {
        local_root.strip_prefix(repo_root).ok()?
    };

    if !relative.components().all(|c| {
        matches!(
            c,
            std::path::Component::CurDir | std::path::Component::Normal(_)
        )
    }) {
        return None;
    }

    Some(
        relative
            .components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .collect(),
    )
}

/// Skip reason when the reviewed commit's cargo tree cannot be reached at all.
///
/// A `cargo_root` outside the repository cannot be materialised from a snapshot
/// of that repository. The pre-fix code quietly ran cargo at the local path
/// instead — scanning a tree the review does not describe and filing the verdict
/// under the reviewed commit. The honest answer is no verdict: skip with a reason
/// the pack records, rather than a green light earned by a different tree.
fn unreachable_reviewed_cargo_root(config: &Config) -> Option<String> {
    let commit = exact_target_commit(config).ok().flatten()?;
    let local_root = cargo_cache_root(config);
    if repo_relative_cargo_root(local_root, &config.repo_root).is_some() {
        return None;
    }
    Some(format!(
        "cargo root {} is outside the repo — commit {} cannot be checked there",
        local_root.display(),
        &commit[..commit.len().min(8)]
    ))
}

/// Where the reviewed commit keeps the cargo project this run must judge.
#[derive(Debug, PartialEq, Eq)]
enum ReviewedCargoRoot {
    /// Repo-relative directory inside the reviewed tree (empty = repo root).
    Resolved(String),
    /// The reviewed commit offers no single cargo root to run in; the string is
    /// the skip reason recorded in the pack.
    Unavailable(String),
    /// The question does not apply or could not be asked: a local review, or a
    /// repository git cannot read.
    Unknown,
}

/// How far below the repo root a moved manifest is looked for.
///
/// A crate that moved is moved a level or two (`backend/`, `crates/core`), and
/// every extra level widens the chance of matching an unrelated fixture crate
/// deep in the tree. Two levels covers the realistic moves; anything further is
/// treated as "not found" rather than guessed at.
const CARGO_ROOT_DISCOVERY_DEPTH: usize = 2;

/// Resolve the cargo root from the REVIEWED commit's tree.
///
/// Eligibility used to read `config.profile`, which describes the LOCAL
/// checkout: a branch that dropped or moved its last `Cargo.toml` was still
/// reviewed from a Rust checkout, so the cargo gates ran and filed cargo's own
/// "could not find `Cargo.toml`" as the reviewed commit's verdict — a failure
/// invented by the tool.
///
/// The reviewed tree IS the target commit's tree, so the question is answered
/// from git and no snapshot is materialised to ask it. Three candidates, in the
/// order [`reviewed_cargo_root`] would try them:
///
/// 1. the mapped cargo root — the local root at the same relative path;
/// 2. the repo root — a workspace root still checks its members;
/// 3. exactly one directory within [`CARGO_ROOT_DISCOVERY_DEPTH`] carrying a
///    manifest that [`moved_manifest_is_configured_project`] shows to be the
///    configured project, for a crate the reviewed commit moved somewhere else.
///
/// Several candidates in step 3 resolve to nothing: which crate the review is
/// about is not a thing to guess. Neither is a single unrelated one — being the
/// last manifest standing is not evidence of being the project that moved.
/// Walking the tree also settles containment for
/// free — git trees are not traversed through symlinks, so a root the reviewed
/// commit replaced with a symlink to an external directory has no entries here
/// and simply does not resolve. The manifest itself is held to the same standard
/// by [`crate::git::Repository::tree_entries_with_gitlinks_at_oid`]: a `Cargo.toml` replaced
/// with a link to an external file is not a manifest this review can trust, and
/// resolving it would let cargo read foreign code under the reviewed commit's
/// cache key.
fn resolve_reviewed_cargo_root(config: &Config) -> ReviewedCargoRoot {
    match exact_target_commit(config).ok().flatten() {
        Some(commit) => resolve_reviewed_cargo_root_at(config, &commit),
        None => ReviewedCargoRoot::Unknown,
    }
}

/// [`resolve_reviewed_cargo_root`] for an already-resolved reviewed commit.
fn resolve_reviewed_cargo_root_at(config: &Config, commit: &str) -> ReviewedCargoRoot {
    let Some(relative) = repo_relative_cargo_root(cargo_cache_root(config), &config.repo_root)
    else {
        return ReviewedCargoRoot::Unknown;
    };
    let Ok(repo) = crate::git::Repository::open(&config.repo_root) else {
        return ReviewedCargoRoot::Unknown;
    };

    let mapped = cargo_root_path(&relative);
    let Ok(entries) = repo.tree_entries_with_gitlinks_at_oid(commit) else {
        return ReviewedCargoRoot::Unknown;
    };
    for candidate in [mapped.as_str(), ""] {
        let path = if candidate.is_empty() {
            "Cargo.toml".to_string()
        } else {
            format!("{candidate}/Cargo.toml")
        };
        if entries.iter().any(|entry| {
            entry.path == path && entry.kind == crate::git::GitTreeEntryKind::RegularFile
        }) {
            return ReviewedCargoRoot::Resolved(candidate.to_string());
        }
    }

    let Ok(moved) =
        repo.dirs_containing_at_commit(commit, "Cargo.toml", CARGO_ROOT_DISCOVERY_DEPTH)
    else {
        return ReviewedCargoRoot::Unknown;
    };
    let short = &commit[..commit.len().min(8)];
    let aimed_at = if mapped.is_empty() {
        "the repo root".to_string()
    } else {
        mapped
    };
    match moved.as_slice() {
        [only] => match moved_manifest_is_configured_project(config, &repo, commit, only) {
            Ok(()) => ReviewedCargoRoot::Resolved(only.clone()),
            Err(why) => ReviewedCargoRoot::Unavailable(format!(
                "commit {short} has no Cargo.toml at {aimed_at}; the only one elsewhere ({only}) \
                 {why} — this review is not about it",
            )),
        },
        [] => ReviewedCargoRoot::Unavailable(format!(
            "commit {short} has no Cargo.toml at {aimed_at} or the repo root — not a cargo project",
        )),
        many => ReviewedCargoRoot::Unavailable(format!(
            "commit {short} has no Cargo.toml at {aimed_at}, and several elsewhere ({}) — \
             cannot tell which crate this review is about",
            many.join(", "),
        )),
    }
}

/// Whether the reviewed commit keeps its cargo project somewhere other than the
/// configured cargo root — the moved-manifest case [`plan_cargo_run`] follows.
///
/// Cargo checks of such a commit run in the directory the manifest moved to,
/// while every artifact-side question about the cargo project (which
/// `Cargo.lock` the audit read, whether that lock changed) is still asked of
/// the configured root. The two disagree exactly here, and a proof about the
/// configured root's lockfile says nothing about the lockfile cargo read. The
/// resolution is the one `plan_cargo_run` makes, not a re-derivation, so this
/// answers for the directory the checks actually ran in.
///
/// `false` whenever no relocation is established: the commit keeps the manifest
/// where the configured root maps to, the configured root lies outside the
/// repository, or git cannot answer. Callers use a `true` to withhold a claim,
/// so the unanswerable cases stay with whatever the caller already concluded.
pub(crate) fn reviewed_cargo_root_relocated(config: &Config, commit: &str) -> bool {
    let Some(relative) = repo_relative_cargo_root(cargo_cache_root(config), &config.repo_root)
    else {
        return false;
    };
    matches!(
        resolve_reviewed_cargo_root_at(config, commit),
        ReviewedCargoRoot::Resolved(resolved) if resolved != cargo_root_path(&relative)
    )
}

/// What a manifest says it IS, so a manifest found somewhere else in the
/// reviewed tree can be told apart from the project this review is about.
#[derive(Debug, PartialEq, Eq)]
enum ManifestIdentity {
    /// `[package] name` — the crate this manifest defines.
    Package(String),
    /// A virtual workspace root defines no crate of its own; the member list is
    /// what identifies it.
    Workspace(Vec<String>),
}

impl ManifestIdentity {
    fn describe(&self) -> String {
        match self {
            Self::Package(name) => format!("crate `{name}`"),
            Self::Workspace(members) => format!("a workspace over {}", members.join(", ")),
        }
    }
}

/// Read a manifest's identity, or `None` when it defines neither a package nor a
/// workspace (or does not parse at all).
fn manifest_identity(content: &str) -> Option<ManifestIdentity> {
    let table: toml::Table = toml::from_str(content).ok()?;
    if let Some(name) = table
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(|name| name.as_str())
    {
        return Some(ManifestIdentity::Package(name.to_string()));
    }
    let members = table.get("workspace")?.get("members")?.as_array()?;
    let mut members: Vec<String> = members
        .iter()
        .filter_map(|member| member.as_str().map(str::to_string))
        .collect();
    members.sort();
    Some(ManifestIdentity::Workspace(members))
}

/// Whether the lone manifest found elsewhere in the reviewed tree is the
/// configured project, moved — the only reason to run cargo there.
///
/// "Exactly one manifest is left" is not that evidence. A commit that DELETES
/// the Rust project while keeping an unrelated one within reach — an
/// `examples/demo`, a test fixture crate — left this arm running every cargo
/// gate against the demo and filing a green verdict for a project the reviewed
/// commit no longer contains. Checked out normally that commit would not even be
/// detected as a Rust project, because profile detection never looks at
/// `examples/`.
///
/// The identity being matched is the CONFIGURED project's, read from the
/// configured profile root — the same source the mapped candidate came from, and the only
/// statement anywhere of which crate this review is about. Without it (no local
/// manifest, one that does not parse, one that defines neither a package nor a
/// workspace) there is nothing to compare, and an unproven guess is refused:
/// the run is skipped with a reason instead of judging another project.
///
/// `Err` carries the fragment naming why, for the skip reason.
fn moved_manifest_is_configured_project(
    config: &Config,
    repo: &crate::git::Repository,
    commit: &str,
    candidate: &str,
) -> std::result::Result<(), String> {
    let unproven = "cannot be shown to be the same project".to_string();
    let local_manifest = config
        .repo_root
        .join(cargo_cache_root(config))
        .join("Cargo.toml");
    let configured = read_cargo_manifest(&local_manifest)
        .ok()
        .as_deref()
        .and_then(manifest_identity)
        .ok_or_else(|| unproven.clone())?;
    let found = repo
        .file_at_commit(commit, &format!("{candidate}/Cargo.toml"))
        .ok()
        .as_deref()
        .and_then(manifest_identity)
        .ok_or(unproven)?;

    if found == configured {
        return Ok(());
    }
    Err(format!(
        "is {}, not {}",
        found.describe(),
        configured.describe()
    ))
}

/// Skip reason when the reviewed commit offers no cargo root to run in.
fn missing_reviewed_cargo_manifest(config: &Config) -> Option<String> {
    match resolve_reviewed_cargo_root(config) {
        ReviewedCargoRoot::Unavailable(reason) => Some(reason),
        ReviewedCargoRoot::Resolved(_) | ReviewedCargoRoot::Unknown => None,
    }
}

/// Content hash for dependency-sensitive cargo checks (check/clippy/geiger).
/// A configured member's key includes the enclosing workspace, including its
/// lockfile and siblings, because Cargo can compile sibling dependencies.
fn cargo_content_hash(config: &Config) -> Option<String> {
    let base = cargo_substrate_hash(config)?;
    Some(match unlocked_substrate_stamp(config) {
        Some(day) => format!("{base}-unlocked-{day}"),
        None => base,
    })
}

/// The substrate half of [`cargo_content_hash`], without the freshness stamp.
fn cargo_substrate_hash(config: &Config) -> Option<String> {
    match review_substrate(config).ok()? {
        ReviewSubstrate::ExactTarget(target) => reviewed_substrate_key_for(
            &target.commit_id,
            cargo_cache_root(config),
            &config.repo_root,
        ),
        ReviewSubstrate::Ambient => ambient_cargo_hash(config),
    }
}

/// The synchronous cache lookup cannot run Cargo's resolver. Its candidate
/// set is conservatively the configured root or its enclosing workspace, and
/// no key is returned when a manifest may point beyond that fingerprint.
fn ambient_cargo_hash(config: &Config) -> Option<String> {
    let repo_root = config.repo_root.canonicalize().ok()?;
    let cargo_root = repo_root
        .join(cargo_cache_root(config))
        .canonicalize()
        .ok()?;
    let boundary = if cargo_root.starts_with(&repo_root) {
        &repo_root
    } else {
        &cargo_root
    };
    let manifest = read_cargo_manifest(&cargo_root.join("Cargo.toml")).ok()?;
    let parsed = toml::from_str::<toml::Table>(&manifest).ok()?;
    let workspace = enclosing_workspace(&cargo_root, &parsed, boundary).ok()?;
    let fingerprint_root = match workspace {
        Some(workspace) if cargo_root.starts_with(&workspace) => workspace,
        Some(_) => boundary.clone(),
        None => cargo_root.clone(),
    };
    let digest = cache::checked_rust_hash(&fingerprint_root, |path, bytes| {
        let contents = std::str::from_utf8(bytes).ok()?;
        let manifest = toml::from_str::<toml::Table>(contents).ok()?;
        manifest_paths_in_fingerprint(path.parent()?, &manifest, &fingerprint_root)
    })?;
    let discriminator = cargo_root.strip_prefix(&fingerprint_root).ok()?;
    Some(format!("{digest}-root-{}", cargo_root_token(discriminator)))
}

/// These are containment checks, not a reconstruction of Cargo member globs.
/// Any manifest whose declared workspace or dependencies escape the tree
/// disables persistent replay; an ordinary local execution may still run.
fn manifest_paths_in_fingerprint(
    directory: &Path,
    manifest: &toml::Table,
    root: &Path,
) -> Option<()> {
    let contained = |path: &str| {
        directory
            .join(path)
            .canonicalize()
            .ok()
            .is_some_and(|resolved| resolved.starts_with(root))
    };
    if manifest_dependency_paths(manifest)
        .iter()
        .any(|(_, path)| !contained(path))
    {
        return None;
    }
    if let Some(workspace) = manifest
        .get("package")
        .and_then(|package| package.get("workspace"))
        .and_then(toml::Value::as_str)
        && !contained(workspace)
    {
        return None;
    }
    if let Some(workspace) = manifest.get("workspace").and_then(toml::Value::as_table) {
        for member in ["members", "default-members"]
            .into_iter()
            .filter_map(|key| workspace.get(key).and_then(toml::Value::as_array))
            .flatten()
            .filter_map(toml::Value::as_str)
        {
            let member = Path::new(member);
            if member.is_absolute()
                || member
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return None;
            }
        }
    }
    Some(())
}

/// Freshness stamp for a substrate whose dependencies are not pinned.
///
/// A commit is a permanent content key only for what the commit CONTAINS.
/// Without a committed `Cargo.lock`, cargo resolves the dependency graph when it
/// runs — in a throwaway snapshot, from a registry that keeps moving — so a
/// semver-compatible release published after the first review can change what
/// builds while the entry keyed on the commit alone replays the old verdict
/// until eviction. The local path has the same gap: `rust_hash` folds in a
/// `Cargo.lock` that is not there.
///
/// Appending the day bounds that staleness without throwing the cache away:
/// repeated runs within a session (the case the cache exists for) still hit, and
/// tomorrow's run resolves again. It is the shape `Cargo audit` already uses for
/// advisories, which age the same way.
///
/// A lockfile that is PRESENT but does not cover the manifest pins nothing
/// either: cargo updates it while it runs, from the same moving registry. Only a
/// substrate PROVEN to resolve at run time stamps — when git or the parser cannot
/// answer, the key stays as it was rather than churning on an unrelated failure.
fn unlocked_substrate_stamp(config: &Config) -> Option<String> {
    match substrate_lock_state(config) {
        SubstrateLock::Pinned => None,
        SubstrateLock::Absent | SubstrateLock::OutOfDate => {
            Some(Local::now().format("%Y-%m-%d").to_string())
        }
    }
}

/// What the tree this run judges does about its dependency set.
#[derive(Debug, PartialEq, Eq)]
enum SubstrateLock {
    /// No lockfile: cargo resolves the whole graph when it runs.
    Absent,
    /// A lockfile the manifest has outgrown — cargo must update it, which means
    /// the registry again for at least part of the graph.
    OutOfDate,
    /// Pinned, or a question that could not be answered.
    Pinned,
}

/// Whether the tree this run judges pins its dependency set.
///
/// The exact reviewed commit is asked through git (no snapshot needed); an
/// ambient local review is answered from the working tree. Both look at the
/// cargo root first and the repo root second,
/// because a workspace member resolves from the workspace lockfile.
///
/// Existence used to be the whole test, and existence is not a pin: a target that
/// adds a dependency without regenerating `Cargo.lock` still sends cargo to the
/// registry — none of the commands pass `--locked`, which is what would assert
/// otherwise — while the key promised the commit fully described the run. The
/// manifest's declared dependencies are therefore checked against the lock's
/// package list. It is a name-level test, so it under-reports (a workspace
/// member's own manifest is not read, and a bumped requirement whose name is
/// still locked is not caught); under-reporting is exactly today's behaviour,
/// while over-reporting would only cost one extra cache miss a day.
fn substrate_lock_state(config: &Config) -> SubstrateLock {
    let Ok((manifest, lock)) = substrate_manifest_and_lock(config) else {
        return SubstrateLock::Pinned;
    };
    let Some(lock) = lock else {
        return SubstrateLock::Absent;
    };
    // No manifest to compare against is a question, not an answer.
    let Some(manifest) = manifest else {
        return SubstrateLock::Pinned;
    };
    if lock_covers_manifest(&manifest, &lock) {
        SubstrateLock::Pinned
    } else {
        SubstrateLock::OutOfDate
    }
}

/// The cargo root manifest of the judged tree and the lockfile governing it.
///
/// `Err` means the question could not be asked; `Ok(None)` that the file is
/// genuinely absent. The lock is looked for at the cargo root first and the repo
/// root second, because a workspace member resolves from the workspace lockfile.
#[allow(clippy::result_unit_err)]
fn substrate_manifest_and_lock(
    config: &Config,
) -> std::result::Result<(Option<String>, Option<String>), ()> {
    let at = |dir: &str, name: &str| {
        if dir.is_empty() {
            name.to_string()
        } else {
            format!("{dir}/{name}")
        }
    };

    if let (Some(commit), ReviewedCargoRoot::Resolved(relative)) = (
        exact_target_commit(config).ok().flatten(),
        resolve_reviewed_cargo_root(config),
    ) && let Ok(repo) = crate::git::Repository::open(&config.repo_root)
    {
        let read = |path: String| match repo.regular_file_at_commit(commit.as_str(), &path) {
            Ok(true) => repo.file_at_commit(commit.as_str(), &path).map(Some),
            Ok(false) => Ok(None),
            Err(err) => Err(err),
        };
        let manifest = read(at(&relative, "Cargo.toml")).map_err(|_| ())?;
        let lock = match read(at(&relative, "Cargo.lock")).map_err(|_| ())? {
            Some(content) => Some(content),
            None => read("Cargo.lock".to_string()).map_err(|_| ())?,
        };
        return Ok((manifest, lock));
    }

    // A relative cargo root is repo-root-relative by construction; `join` leaves
    // an absolute one alone, so this reads the same directory either way.
    let cargo_root = config.repo_root.join(cargo_cache_root(config));
    let lock = read_cargo_manifest(&cargo_root.join("Cargo.lock"))
        .or_else(|_| read_cargo_manifest(&config.repo_root.join("Cargo.lock")))
        .ok();
    Ok((
        read_cargo_manifest(&cargo_root.join("Cargo.toml")).ok(),
        lock,
    ))
}

/// Whether the lock already answers every dependency the manifest declares.
///
/// Two ways it does not: a dependency the lock has never heard of, and one whose
/// locked version no longer satisfies the requirement the manifest asks for
/// (`serde = "1"` bumped to `"2"` over a lock still pinning 1.x). Both send cargo
/// back to the registry when it runs, since nothing here passes `--locked`.
///
/// Anything unparsable answers "covered": the stamp exists to bound a KNOWN gap,
/// not to churn the cache on a file this code failed to read. A `[patch]` or
/// `[replace]` that redirects a dependency to a version outside its requirement
/// reads as uncovered — the cost of that is one extra cache miss a day.
fn lock_covers_manifest(manifest: &str, lock: &str) -> bool {
    let (Ok(manifest), Ok(lock)) = (
        toml::from_str::<toml::Table>(manifest),
        toml::from_str::<toml::Table>(lock),
    ) else {
        return true;
    };
    let Some(packages) = lock.get("package").and_then(|packages| packages.as_array()) else {
        return true;
    };
    let mut locked: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    for package in packages {
        let Some(name) = package.get("name").and_then(|name| name.as_str()) else {
            continue;
        };
        let versions = locked.entry(name).or_default();
        if let Some(version) = package.get("version").and_then(|version| version.as_str()) {
            versions.push(version);
        }
    }

    for (name, requirement) in declared_dependencies(&manifest) {
        let Some(versions) = locked.get(name.as_str()) else {
            return false;
        };
        // No requirement to check: a path or git dependency, or one inherited
        // from the workspace, which the root manifest states instead.
        let Some(requirement) = requirement else {
            continue;
        };
        let Ok(requirement) = semver::VersionReq::parse(&requirement) else {
            continue;
        };
        let satisfied = versions
            .iter()
            .any(|version| match semver::Version::parse(version) {
                Ok(version) => requirement.matches(&version),
                // A version this parser cannot read answers nothing, so it
                // counts as satisfying rather than as proof of staleness.
                Err(_) => true,
            });
        if !satisfied {
            return false;
        }
    }
    true
}

/// Every crate the manifest depends on — the name the lockfile would record
/// (following a `package = "..."` rename) and the version requirement asked of
/// it, when one is stated at all.
fn declared_dependencies(manifest: &toml::Table) -> Vec<(String, Option<String>)> {
    dependency_specs(manifest)
        .into_iter()
        .map(|(key, spec)| {
            let (name, requirement) = match spec {
                // `dep = "1.2"` is the requirement, spelled short.
                toml::Value::String(requirement) => (key, Some(requirement.clone())),
                _ => (
                    spec.as_table()
                        .and_then(|spec| spec.get("package"))
                        .and_then(|package| package.as_str())
                        .unwrap_or(key),
                    spec.as_table()
                        .and_then(|spec| spec.get("version"))
                        .and_then(|version| version.as_str())
                        .map(str::to_string),
                ),
            };
            (name.to_string(), requirement)
        })
        .collect()
}

/// Every dependency a manifest declares, as `(key, spec)` — the key being what
/// the manifest calls it, which a `package = "..."` rename may override.
fn dependency_specs(manifest: &toml::Table) -> Vec<(&str, &toml::Value)> {
    /// Normal, dev and build dependencies, wherever they are declared.
    // Cargo still accepts underscore spellings before edition 2024.
    const SECTIONS: &[&str] = &[
        "dependencies",
        "dev-dependencies",
        "build-dependencies",
        "dev_dependencies",
        "build_dependencies",
    ];

    let mut tables: Vec<&toml::Table> = vec![manifest];
    // `[workspace.dependencies]` and `[target.'cfg(...)'.dependencies]` hold the
    // same sections one level down.
    for nested in ["workspace", "target"] {
        let Some(table) = manifest.get(nested).and_then(|value| value.as_table()) else {
            continue;
        };
        tables.push(table);
        tables.extend(table.values().filter_map(|value| value.as_table()));
    }

    let mut specs = Vec::new();
    for table in tables {
        for section in SECTIONS {
            let Some(deps) = table.get(*section).and_then(|deps| deps.as_table()) else {
                continue;
            };
            specs.extend(deps.iter().map(|(key, spec)| (key.as_str(), spec)));
        }
    }
    specs
}

/// Cache-key component naming the substrate a cargo check will actually analyse,
/// when that substrate is NOT the local working tree.
///
/// The reviewed tree is fully determined by the target commit, so the commit id
/// IS the content key — no file hashing needed, and no chance of colliding with
/// a local-tree key written by an earlier local run (which would serve the local
/// checkout's verdict for a PR).
///
/// The commit alone is not the whole substrate though: the same commit checked
/// from the workspace root and from a configured member yields different
/// check/clippy/audit/rustfmt results, so the cargo root travels in the key too
/// — the same discriminator the local hash path already carries.
///
/// `None` when the configured cargo root lies outside the repo: then no reviewed
/// tree is analysed at all (the check is skipped, see
/// [`unreachable_reviewed_cargo_root`]) and a commit-shaped key would promise a
/// result about a commit nothing scanned.
#[cfg(test)]
fn reviewed_substrate_key(config: &Config) -> Option<String> {
    let commit = exact_target_commit(config).ok().flatten()?;
    reviewed_substrate_key_for(&commit, cargo_cache_root(config), &config.repo_root)
}

/// Pure half of [`reviewed_substrate_key`].
fn reviewed_substrate_key_for(commit: &str, local_root: &Path, repo_root: &Path) -> Option<String> {
    let relative = repo_relative_cargo_root(local_root, repo_root)?;
    Some(format!(
        "commit-{commit}-root-{}-guard-v3",
        cargo_root_token(&relative)
    ))
}

/// The repo-relative cargo root as a git-style path (`crates/core`, empty string
/// for the repo root itself) — the form git trees and cache keys both need.
fn cargo_root_path(relative: &Path) -> String {
    relative
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The cargo root as ONE file-name-safe cache-key component.
///
/// A cache key is a file name (`<cache_dir>/<check>/<key>`), and `Cache::set`
/// creates only the check-level directory. A nested root written verbatim put a
/// separator inside the key, so the write targeted a directory that never
/// existed: every store failed and check/clippy/audit/geiger — the slowest gates
/// in the tool — recomputed on every review of a workspace member. Hashing the
/// path keeps the discriminator exact while staying one component; `self` marks
/// the repo root, and cannot be confused with a hash (hex has no `s`).
fn cargo_root_token(relative: &Path) -> String {
    let path = cargo_root_path(relative);
    if path.is_empty() {
        return "self".to_string();
    }
    cache::key_token(&path)
}

/// The audit policy actually selected by cargo-audit: a cwd-local file wins,
/// otherwise Cargo home's audit.toml. A commit pins only its own policy, not
/// the operator's fallback. Unreadable/non-regular inputs disable replay.
fn cargo_audit_policy_key(config: &Config) -> Option<String> {
    let home = std::env::var_os("CARGO_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| cargo_operator_home().map(|path| path.join(".cargo")));
    cargo_audit_policy_key_with_home(config, home.as_deref())
}

/// Identity of a regular policy in the same pinned logical tree the snapshot
/// materializes. Gitlinks are traversed only through their pinned object stores;
/// symlink/non-directory ancestors and case aliases cannot authorize replay.
fn reviewed_audit_policy_blob(
    repo: &crate::git::Repository,
    commit: &str,
    path: &str,
) -> Result<Option<String>> {
    use crate::git::GitTreeEntryKind;
    let entries = repo.tree_entries_with_gitlinks_at_oid(commit)?;
    let components = path.split('/').collect::<Vec<_>>();
    for end in 1..=components.len() {
        let prefix = components[..end].join("/");
        anyhow::ensure!(
            !entries
                .iter()
                .any(|entry| entry.path != prefix && entry.path.eq_ignore_ascii_case(&prefix)),
            "case variant of audit policy path {prefix}"
        );
        let Some(entry) = entries.iter().find(|entry| entry.path == prefix) else {
            return Ok(None);
        };
        if end == components.len() {
            anyhow::ensure!(
                entry.kind == GitTreeEntryKind::RegularFile,
                "audit policy is not a regular file: {path}"
            );
            return Ok(Some(entry.object_id.clone()));
        }
        anyhow::ensure!(
            matches!(
                entry.kind,
                GitTreeEntryKind::Tree | GitTreeEntryKind::Gitlink
            ),
            "audit policy ancestor is not a directory: {prefix}"
        );
    }
    Ok(None)
}

fn cargo_audit_policy_key_with_home(config: &Config, home: Option<&Path>) -> Option<String> {
    match review_substrate(config).ok()? {
        ReviewSubstrate::ExactTarget(target) => {
            let relative = match resolve_reviewed_cargo_root(config) {
                ReviewedCargoRoot::Resolved(relative) => relative,
                ReviewedCargoRoot::Unavailable(_) => return None,
                ReviewedCargoRoot::Unknown => cargo_root_path(&repo_relative_cargo_root(
                    cargo_cache_root(config),
                    &config.repo_root,
                )?),
            };
            let path = if relative.is_empty() {
                ".cargo/audit.toml".to_string()
            } else {
                format!("{relative}/.cargo/audit.toml")
            };
            let repo = crate::git::Repository::open(&config.repo_root).ok()?;
            if let Some(blob) = reviewed_audit_policy_blob(&repo, &target.commit_id, &path).ok()? {
                return Some(format!("blob-{blob}"));
            }
            // Relative homes resolve inside the ephemeral snapshot. Its path
            // and untracked contents are not a stable commit input.
            if home.is_some_and(|path| !path.is_absolute()) {
                return None;
            }
        }
        ReviewSubstrate::Ambient => {
            let policy = cargo_cache_root(config).join(".cargo/audit.toml");
            if policy.try_exists().ok()? {
                return audit_policy_file_key(&policy);
            }
        }
    }
    let Some(home) = home else {
        return Some("no-home".to_string());
    };
    let home = if home.is_absolute() {
        home.to_path_buf()
    } else {
        cargo_cache_root(config).join(home)
    };
    audit_policy_file_key(&home.join("audit.toml"))
}

fn audit_policy_file_key(path: &Path) -> Option<String> {
    let path_key = cache::key_token(&path.to_string_lossy());
    match read_bounded_regular_cargo_config(path) {
        Ok(contents) => Some(format!("file-{path_key}-{}", cache::key_token(&contents))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Some(format!("missing-{path_key}"))
        }
        Err(_) => None,
    }
}

/// Source hash for source-only cargo checks (rustfmt): the reviewed commit when
/// one is being analysed, the local tree hash otherwise.
fn cargo_source_hash(config: &Config) -> Option<String> {
    match review_substrate(config).ok()? {
        ReviewSubstrate::ExactTarget(target) => reviewed_substrate_key_for(
            &target.commit_id,
            cargo_cache_root(config),
            &config.repo_root,
        ),
        ReviewSubstrate::Ambient => ambient_cargo_hash(config),
    }
}

#[async_trait]
impl Check for CargoCheck {
    fn name(&self) -> &str {
        "Cargo check"
    }

    /// Heavy: see [`Check::resource_weight`] for the one list of tools that
    /// want the whole machine.
    fn resource_weight(&self) -> crate::governor::Weight {
        crate::governor::Weight::Heavy
    }

    fn check_eligibility(&self, config: &Config) -> super::CheckEligibility {
        if !config.profile.has_cargo {
            return super::CheckEligibility::Skip(format!(
                "profile {}",
                config.profile.kind.as_str().to_lowercase()
            ));
        }
        if let Some(reason) = unreachable_reviewed_cargo_root(config) {
            return super::CheckEligibility::Skip(reason);
        }
        if let Some(reason) = missing_reviewed_cargo_manifest(config) {
            return super::CheckEligibility::Skip(reason);
        }
        super::CheckEligibility::Run
    }

    fn cache_key(&self, config: &Config) -> Option<String> {
        cargo_content_hash(config).map(|hash| format!("{hash}-{CARGO_SELECTION_KEY}"))
    }

    async fn run(&self, config: &Config) -> Result<CheckResult> {
        if let Some(skipped) = super::project_execution_denied(config, self.name()) {
            return Ok(skipped);
        }
        let start = std::time::Instant::now();
        let started_at = Local::now().to_rfc3339();

        let run = plan_cargo_run(config).await?;
        let cwd = run.cwd.as_path();

        let owned_args =
            cargo_args_with_selection("check", cargo_selection(cwd), &["--message-format=short"]);
        let args: Vec<&str> = owned_args.iter().map(String::as_str).collect();
        let output = run_command_with_timeout_and_env(
            "cargo",
            &args,
            cwd,
            command_cap_secs(COMPILE_TIMEOUT_SECS),
            &run.env,
        )
        .await?;
        let finished_at = Local::now().to_rfc3339();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{}\n{}", stdout, stderr);

        let status = if output.status.success() {
            CheckStatus::Passed
        } else {
            CheckStatus::Failed
        };

        Ok(CheckResult {
            name: self.name().to_string(),
            status,
            duration: start.elapsed(),
            output: combined.clone(),
            cached: false,
            provenance: Some(
                ProvenanceBuilder {
                    check: self.name(),
                    cmd: "cargo",
                    args: &args,
                    cwd,
                    repo_root: &config.repo_root,
                    exit_code: output.status.code(),
                    combined_output: &combined,
                    started_at: &started_at,
                    finished_at: &finished_at,
                    cache_key: self.cache_key(config),
                }
                .build_repo_relative_cwd(),
            ),
        })
    }
}

#[async_trait]
impl Check for ClippyCheck {
    fn name(&self) -> &str {
        "Clippy"
    }

    /// Heavy: see [`Check::resource_weight`] for the one list of tools that
    /// want the whole machine.
    fn resource_weight(&self) -> crate::governor::Weight {
        crate::governor::Weight::Heavy
    }

    fn check_eligibility(&self, config: &Config) -> super::CheckEligibility {
        if !config.profile.has_cargo {
            return super::CheckEligibility::Skip(format!(
                "profile {}",
                config.profile.kind.as_str().to_lowercase()
            ));
        }
        if config.is_fast_remote_only_standard() && !config.should_run_heavy_rust_lint() {
            return super::CheckEligibility::Skip("fast remote-only preset".to_string());
        }
        if !config.run_lint {
            return super::CheckEligibility::Skip("lint disabled".to_string());
        }
        if !config.should_run_heavy_rust_lint() {
            return super::CheckEligibility::Skip("lint disabled".to_string());
        }
        if let Some(reason) = unreachable_reviewed_cargo_root(config) {
            return super::CheckEligibility::Skip(reason);
        }
        if let Some(reason) = missing_reviewed_cargo_manifest(config) {
            return super::CheckEligibility::Skip(reason);
        }
        super::CheckEligibility::Run
    }

    fn cache_key(&self, config: &Config) -> Option<String> {
        cargo_content_hash(config).map(|hash| format!("clippy-{hash}-{CARGO_SELECTION_KEY}"))
    }

    async fn run(&self, config: &Config) -> Result<CheckResult> {
        if let Some(skipped) = super::project_execution_denied(config, self.name()) {
            return Ok(skipped);
        }
        let start = std::time::Instant::now();
        let started_at = Local::now().to_rfc3339();

        let run = plan_cargo_run(config).await?;
        let cwd = run.cwd.as_path();

        // Clippy lints only what it compiles, so it needs the same selection
        // as `cargo check`; the flag goes before `--`, which hands the rest to
        // the linter.
        let owned_args = cargo_args_with_selection(
            "clippy",
            cargo_selection(cwd),
            &["--message-format=short", "--", "-D", "warnings"],
        );
        let args: Vec<&str> = owned_args.iter().map(String::as_str).collect();
        let output = run_command_with_timeout_and_env(
            "cargo",
            &args,
            cwd,
            command_cap_secs(COMPILE_TIMEOUT_SECS),
            &run.env,
        )
        .await?;
        let finished_at = Local::now().to_rfc3339();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{}\n{}", stdout, stderr);

        let status = if output.status.success() {
            if clippy_has_real_warnings(&combined) {
                CheckStatus::Warnings
            } else {
                CheckStatus::Passed
            }
        } else {
            CheckStatus::Failed
        };

        Ok(CheckResult {
            name: self.name().to_string(),
            status,
            duration: start.elapsed(),
            output: combined.clone(),
            cached: false,
            provenance: Some(
                ProvenanceBuilder {
                    check: self.name(),
                    cmd: "cargo",
                    args: &args,
                    cwd,
                    repo_root: &config.repo_root,
                    exit_code: output.status.code(),
                    combined_output: &combined,
                    started_at: &started_at,
                    finished_at: &finished_at,
                    cache_key: self.cache_key(config),
                }
                .build_repo_relative_cwd(),
            ),
        })
    }
}

/// Detect a cargo build-script (`build.rs`) warning print.
///
/// `cargo::warning=` / `cargo:warning=` output from a dependency's build script
/// is surfaced by the compiler driver as a line shaped like
/// `warning: <pkg>@<version>: <message>` (e.g.
/// `warning: codescribe-core@0.12.2: Embedding MiniLM model from: ...`). These
/// are diagnostic prints from a `build.rs`, not rustc/clippy lints, so they must
/// not flip an otherwise-clean clippy run to a WARN status. They are recognised
/// by the `name@version:` prefix that immediately follows the `warning: ` marker
/// — a real lint message never carries an `@version` token before its first
/// `": "` separator.
fn is_cargo_build_script_warning(line: &str) -> bool {
    let trimmed = line.trim_start();
    let Some(rest) = trimmed.strip_prefix("warning: ") else {
        return false;
    };
    match rest.split_once(": ") {
        Some((prefix, _)) => prefix.contains('@') && !prefix.contains(char::is_whitespace),
        None => false,
    }
}

/// True when clippy/rustc emitted at least one real lint warning, ignoring
/// build-script `cargo:warning=` noise emitted by dependencies' `build.rs`.
fn clippy_has_real_warnings(combined: &str) -> bool {
    combined
        .lines()
        .filter(|line| line.contains("warning:"))
        .any(|line| !is_cargo_build_script_warning(line))
}

#[async_trait]
impl Check for CargoTestCheck {
    fn name(&self) -> &str {
        "Cargo test"
    }

    /// Heavy: see [`Check::resource_weight`] for the one list of tools that
    /// want the whole machine.
    fn resource_weight(&self) -> crate::governor::Weight {
        crate::governor::Weight::Heavy
    }

    fn check_eligibility(&self, config: &Config) -> super::CheckEligibility {
        if !config.profile.has_cargo {
            return super::CheckEligibility::Skip(format!(
                "profile {}",
                config.profile.kind.as_str().to_lowercase()
            ));
        }
        if config.is_fast_remote_only_standard() && !config.run_tests {
            return super::CheckEligibility::Skip("fast remote-only preset".to_string());
        }
        if !config.run_tests {
            return super::CheckEligibility::Skip("tests disabled".to_string());
        }
        if let Some(reason) = unreachable_reviewed_cargo_root(config) {
            return super::CheckEligibility::Skip(reason);
        }
        if let Some(reason) = missing_reviewed_cargo_manifest(config) {
            return super::CheckEligibility::Skip(reason);
        }
        super::CheckEligibility::Run
    }

    fn cache_key(&self, _config: &Config) -> Option<String> {
        // Tests shouldn't be cached
        None
    }

    async fn run(&self, config: &Config) -> Result<CheckResult> {
        if let Some(skipped) = super::project_execution_denied(config, self.name()) {
            return Ok(skipped);
        }
        let start = std::time::Instant::now();
        let started_at = Local::now().to_rfc3339();

        // Resolve where the run happens first: the plan has to be judged
        // against the tree that will actually be read, not against whatever
        // tree the decision was taken in. No cargo process is started until the
        // plan below says so, so an invalid or semantically unsupported
        // selector still costs no Cargo work.
        let run = plan_cargo_run(config).await?;
        let cwd = run.cwd.as_path();

        let selection = cargo_selection(cwd);
        let (owned_args, executed_scope) = match plan_cargo_test(config, &run.scan_dir, selection)?
        {
            CargoTestPlan::Run { args, executed } => (args, executed),
            // No cargo process at all: the decision proved no package in this
            // workspace can be affected by the change. That is a finding, not a
            // blank, so it is published as provenance — no command, and the
            // empty selection itself as the executed scope.
            CargoTestPlan::Skip => {
                return Ok(CheckResult {
                    name: self.name().to_string(),
                    status: CheckStatus::Skipped,
                    duration: start.elapsed(),
                    output: crate::checks::scope::NO_TESTS_RELATED_TO_THE_CHANGE.to_string(),
                    cached: false,
                    provenance: Some(super::nothing_selected_provenance(
                        self.name(),
                        cwd,
                        crate::paths::normalize_path_display(
                            &cwd.display().to_string(),
                            &config.repo_root,
                        ),
                        &config.repo_root,
                        started_at,
                    )),
                });
            }
        };

        let args: Vec<&str> = owned_args.iter().map(String::as_str).collect();
        let mut env = run.env.clone();
        env.push(cargo_test_thread_env(config));
        let output = run_command_with_timeout_and_env(
            "cargo",
            &args,
            cwd,
            command_cap_secs(TEST_TIMEOUT_SECS),
            &env,
        )
        .await?;
        let finished_at = Local::now().to_rfc3339();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut combined = format!("{}\n{}", stdout, stderr);
        let (status, diagnostic) = classify_cargo_test_status(
            output.status.success(),
            config.tests_pattern.as_deref(),
            &combined,
        );
        if let Some(diagnostic) = diagnostic {
            combined.push_str("\nprview: ");
            combined.push_str(&diagnostic);
            combined.push('\n');
        }

        Ok(CheckResult {
            name: self.name().to_string(),
            status,
            duration: start.elapsed(),
            output: combined.clone(),
            cached: false,
            provenance: Some(
                ProvenanceBuilder {
                    check: self.name(),
                    cmd: "cargo",
                    args: &args,
                    cwd,
                    repo_root: &config.repo_root,
                    exit_code: output.status.code(),
                    combined_output: &combined,
                    started_at: &started_at,
                    finished_at: &finished_at,
                    cache_key: self.cache_key(config),
                }
                .build_repo_relative_cwd()
                .with_executed_scope(executed_scope),
            ),
        })
    }
}

#[async_trait]
impl Check for RustfmtCheck {
    fn name(&self) -> &str {
        "Rustfmt"
    }

    fn resource_weight(&self) -> crate::governor::Weight {
        crate::governor::Weight::Light
    }

    fn check_eligibility(&self, config: &Config) -> super::CheckEligibility {
        if !config.profile.has_cargo {
            return super::CheckEligibility::Skip(format!(
                "profile {}",
                config.profile.kind.as_str().to_lowercase()
            ));
        }
        if config.is_fast_remote_only_standard() && !config.should_run_heavy_rust_lint() {
            return super::CheckEligibility::Skip("fast remote-only preset".to_string());
        }
        if !config.run_lint {
            return super::CheckEligibility::Skip("lint disabled".to_string());
        }
        if !config.should_run_heavy_rust_lint() {
            return super::CheckEligibility::Skip("lint disabled".to_string());
        }
        if let Some(reason) = unreachable_reviewed_cargo_root(config) {
            return super::CheckEligibility::Skip(reason);
        }
        if let Some(reason) = missing_reviewed_cargo_manifest(config) {
            return super::CheckEligibility::Skip(reason);
        }
        super::CheckEligibility::Run
    }

    fn cache_key(&self, config: &Config) -> Option<String> {
        cargo_source_hash(config).map(|hash| format!("rustfmt-{hash}"))
    }

    async fn run(&self, config: &Config) -> Result<CheckResult> {
        if let Some(skipped) = super::project_execution_denied(config, self.name()) {
            return Ok(skipped);
        }
        let start = std::time::Instant::now();
        let started_at = Local::now().to_rfc3339();

        let run = plan_cargo_run(config).await?;
        let cwd = run.cwd.as_path();

        let args = &["fmt", "--check"];
        let output = run_command_with_timeout_and_env(
            "cargo",
            args,
            cwd,
            command_cap_secs(CHECK_TIMEOUT_SECS),
            &run.env,
        )
        .await?;
        let finished_at = Local::now().to_rfc3339();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{}\n{}", stdout, stderr);

        let status = classify_rustfmt_status(output.status.success(), &combined);
        let result_output = if status == CheckStatus::Skipped {
            format!(
                "Rustfmt skipped: rustfmt component is not installed or cargo fmt is unavailable.\n{combined}"
            )
        } else if status == CheckStatus::Error {
            format!("Rustfmt error: cargo fmt failed unexpectedly.\n{combined}")
        } else {
            combined.clone()
        };

        Ok(CheckResult {
            name: self.name().to_string(),
            status,
            duration: start.elapsed(),
            output: result_output.clone(),
            cached: false,
            provenance: Some(
                ProvenanceBuilder {
                    check: self.name(),
                    cmd: "cargo",
                    args,
                    cwd,
                    repo_root: &config.repo_root,
                    exit_code: output.status.code(),
                    combined_output: &result_output,
                    started_at: &started_at,
                    finished_at: &finished_at,
                    cache_key: self.cache_key(config),
                }
                .build_repo_relative_cwd(),
            ),
        })
    }
}

fn classify_rustfmt_status(command_succeeded: bool, output: &str) -> CheckStatus {
    if command_succeeded {
        return CheckStatus::Passed;
    }

    if rustfmt_tool_unavailable(output) {
        return CheckStatus::Skipped;
    }

    if has_tool_crash(output) {
        return CheckStatus::Error;
    }

    // `cargo fmt --check` exits non-zero when files need formatting.
    CheckStatus::Warnings
}

fn rustfmt_tool_unavailable(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    (lower.contains("rustfmt") || lower.contains("cargo-fmt"))
        && (lower.contains("is not installed")
            || lower.contains("component") && lower.contains("missing")
            || lower.contains("no such command") && lower.contains("fmt"))
}

#[async_trait]
impl Check for CargoAuditCheck {
    fn name(&self) -> &str {
        "Cargo audit"
    }

    /// Heavy: see [`Check::resource_weight`] for the one list of tools that
    /// want the whole machine.
    fn resource_weight(&self) -> crate::governor::Weight {
        crate::governor::Weight::Heavy
    }

    fn check_eligibility(&self, config: &Config) -> super::CheckEligibility {
        if !config.profile.has_cargo {
            return super::CheckEligibility::Skip(format!(
                "profile {}",
                config.profile.kind.as_str().to_lowercase()
            ));
        }
        if !config.run_security && !config.run_lint {
            return super::CheckEligibility::Skip("security disabled".to_string());
        }
        if which::which("cargo-audit").is_err() {
            return super::CheckEligibility::Skip(
                "tool not installed (cargo-audit is missing)".to_string(),
            );
        }
        if let Some(reason) = unreachable_reviewed_cargo_root(config) {
            return super::CheckEligibility::Skip(reason);
        }
        if let Some(reason) = missing_reviewed_cargo_manifest(config) {
            return super::CheckEligibility::Skip(reason);
        }
        super::CheckEligibility::Run
    }

    fn cache_key(&self, config: &Config) -> Option<String> {
        // Advisories change over time even when the code does not, so the audit
        // result must not be cached indefinitely — a freshly published RUSTSEC
        // advisory has to reach the gate. Key on the dependency manifest plus the
        // current day: repeated runs on the same day stay cached, but a new day
        // (or a Cargo.lock change) re-runs the audit. Source churn is irrelevant
        // to the advisory set, so it is deliberately excluded.
        let day = Local::now().format("%Y-%m-%d");
        // Hash the lock at the SAME directory the audit runs in — cargo_root,
        // which may be a workspace member with its own Cargo.lock — not the repo
        // root. Keying on the root lock while executing in a member meant a
        // member Cargo.lock change never invalidated the cache and a stale audit
        // was served (PR #12 review #22). When a reviewed commit is analysed the
        // lock that matters lives in the snapshot, and the commit id names it
        // exactly.
        let lock = match review_substrate(config).ok()? {
            ReviewSubstrate::ExactTarget(target) => reviewed_substrate_key_for(
                &target.commit_id,
                cargo_cache_root(config),
                &config.repo_root,
            )?,
            ReviewSubstrate::Ambient => {
                cache::checked_cargo_lock_hash(&config.repo_root.join(cargo_cache_root(config)))?
            }
        };
        let policy = cargo_audit_policy_key(config)?;
        Some(format!("audit-v2-{lock}-policy-{policy}-{day}"))
    }

    fn replays_cached(&self, status: CheckStatus) -> bool {
        // Preserve the live-only treatment of non-clean reports: their
        // pre-existing-debt proof is captured during this run, not a replay.
        status == CheckStatus::Passed
    }

    async fn run(&self, config: &Config) -> Result<CheckResult> {
        if let Some(skipped) = super::project_execution_denied(config, self.name()) {
            return Ok(skipped);
        }
        let start = std::time::Instant::now();
        let started_at = Local::now().to_rfc3339();

        let run = plan_cargo_run(config).await?;
        let cwd = run.cwd.as_path();

        let args = &["audit", "--json"];
        let output = run_command_with_timeout_and_env(
            "cargo",
            args,
            cwd,
            command_cap_secs(CHECK_TIMEOUT_SECS),
            &run.env,
        )
        .await?;
        let finished_at = Local::now().to_rfc3339();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{}\n{}", stdout, stderr);
        let status = classify_cargo_audit_status(output.status.success(), &stdout, &combined);

        Ok(CheckResult {
            name: self.name().to_string(),
            status,
            duration: start.elapsed(),
            output: combined.clone(),
            cached: false,
            provenance: Some(
                ProvenanceBuilder {
                    check: self.name(),
                    cmd: "cargo",
                    args,
                    cwd,
                    repo_root: &config.repo_root,
                    exit_code: output.status.code(),
                    combined_output: &combined,
                    started_at: &started_at,
                    finished_at: &finished_at,
                    cache_key: self.cache_key(config),
                }
                .build_repo_relative_cwd(),
            ),
        })
    }
}

fn classify_cargo_audit_status(
    command_succeeded: bool,
    stdout: &str,
    combined: &str,
) -> CheckStatus {
    let Some(vulnerability_count) = cargo_audit_vulnerability_count(stdout) else {
        return CheckStatus::Failed;
    };
    if vulnerability_count > 0 {
        return CheckStatus::Failed;
    }

    if cargo_audit_has_warnings(stdout, combined) {
        return CheckStatus::Warnings;
    }

    if command_succeeded {
        CheckStatus::Passed
    } else {
        CheckStatus::Failed
    }
}

fn cargo_audit_vulnerability_count(stdout: &str) -> Option<usize> {
    let parsed = serde_json::from_str::<serde_json::Value>(stdout).ok()?;
    Some(validated_cargo_audit_vulnerability_list(&parsed)?.len())
}

/// Return the advisory list only when cargo-audit's redundant structural
/// fields agree. Both the check classifier and artifact parsers use this gate,
/// so malformed output cannot fail at execution time and then be laundered as
/// a clean or pre-existing baseline downstream.
pub(crate) fn validated_cargo_audit_vulnerability_list(
    report: &serde_json::Value,
) -> Option<&[serde_json::Value]> {
    let vulnerabilities = report.get("vulnerabilities")?;
    let list = vulnerabilities.get("list")?.as_array()?;

    if let Some(count) = vulnerabilities.get("count") {
        let count = usize::try_from(count.as_u64()?).ok()?;
        if count != list.len() {
            return None;
        }
    }

    if let Some(found) = vulnerabilities.get("found")
        && found.as_bool()? == list.is_empty()
    {
        return None;
    }

    Some(list.as_slice())
}

fn cargo_audit_has_warnings(stdout: &str, output: &str) -> bool {
    cargo_audit_warning_count(stdout).is_some_and(|count| count > 0)
        || output
            .lines()
            .any(|line| line.to_ascii_lowercase().contains("warning:"))
}

fn cargo_audit_warning_count(stdout: &str) -> Option<usize> {
    let parsed = serde_json::from_str::<serde_json::Value>(stdout).ok()?;
    let warnings = parsed.get("warnings")?;
    Some(count_cargo_audit_warning_items(warnings))
}

/// How many advisory-like items one `warnings` value carries, as the check
/// status counts them. The baseline key builder holds itself to this same
/// count, so an item that makes the check report warnings can never be one the
/// pre-existing comparison silently cannot see.
pub(crate) fn count_cargo_audit_warning_items(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Array(items) => items.len(),
        serde_json::Value::Object(map) => {
            if let Some(count) = map.get("count").and_then(|value| value.as_u64()) {
                return count as usize;
            }

            map.values().map(count_cargo_audit_warning_items).sum()
        }
        serde_json::Value::Bool(true) => 1,
        _ => 0,
    }
}

#[async_trait]
impl Check for CargoGeigerCheck {
    fn name(&self) -> &str {
        "Cargo geiger"
    }

    /// Heavy: see [`Check::resource_weight`] for the one list of tools that
    /// want the whole machine.
    fn resource_weight(&self) -> crate::governor::Weight {
        crate::governor::Weight::Heavy
    }

    fn check_eligibility(&self, config: &Config) -> super::CheckEligibility {
        if !config.profile.has_cargo {
            return super::CheckEligibility::Skip(format!(
                "profile {}",
                config.profile.kind.as_str().to_lowercase()
            ));
        }
        if !config.run_security {
            // An explicit global security-off (`--skip-security`, or a fast
            // preset like `--quick` without `--with-security`) must win over
            // `--security-full`: geiger is minutes-slow and has no business
            // running when security was deliberately disabled. `--security-full`
            // on its own still implies security intent (see
            // `Cli::should_run_security`), so the plain opt-in path stays live.
            return super::CheckEligibility::Skip("security disabled".to_string());
        }
        if !config.security_full {
            return super::CheckEligibility::Skip("requires --security-full".to_string());
        }
        if which::which("cargo-geiger").is_err() {
            return super::CheckEligibility::Skip(
                "tool not installed (cargo-geiger is missing)".to_string(),
            );
        }
        if let Some(reason) = unreachable_reviewed_cargo_root(config) {
            return super::CheckEligibility::Skip(reason);
        }
        if let Some(reason) = missing_reviewed_cargo_manifest(config) {
            return super::CheckEligibility::Skip(reason);
        }
        super::CheckEligibility::Run
    }

    fn cache_key(&self, config: &Config) -> Option<String> {
        cargo_content_hash(config).map(|hash| format!("geiger-{hash}"))
    }

    async fn run(&self, config: &Config) -> Result<CheckResult> {
        if let Some(skipped) = super::project_execution_denied(config, self.name()) {
            return Ok(skipped);
        }
        let start = std::time::Instant::now();
        let started_at = Local::now().to_rfc3339();

        let run = plan_cargo_run(config).await?;
        let cwd = run.cwd.as_path();

        if cargo_metadata_is_virtual_manifest(cwd).await {
            let output = "Cargo geiger skipped: cargo metadata reports a virtual workspace manifest; cargo-geiger requires a concrete package. Configure package selection or run geiger per workspace member.".to_string();
            return Ok(CheckResult {
                name: self.name().to_string(),
                status: CheckStatus::Skipped,
                duration: start.elapsed(),
                // The snapshot was materialised and `cargo metadata` read it, so
                // this skip HAS a substrate — see `skipped_after_reading`.
                provenance: Some(self.skipped_after_reading(
                    config,
                    &["metadata", "--format-version", "1", "--no-deps", "--frozen"],
                    cwd,
                    &output,
                    &started_at,
                )),
                output,
                cached: false,
            });
        }

        let args = &["geiger", "--output-format", "Ratio"];
        let output = match run_command_with_timeout_and_env(
            "cargo",
            args,
            cwd,
            command_cap_secs(GEIGER_TIMEOUT_SECS),
            &run.env,
        )
        .await
        {
            Ok(output) => output,
            Err(err) if super::is_timeout_error(&err) => {
                // `cargo geiger` can take many minutes on large dependency trees
                // and is a non-blocking advisory signal. A timeout is a tooling
                // limitation, not a quality failure — degrade to Skipped instead
                // of a hard Error so it does not pollute the merge gate.
                let output = format!("cargo geiger skipped: {err}");
                return Ok(CheckResult {
                    name: self.name().to_string(),
                    status: CheckStatus::Skipped,
                    duration: start.elapsed(),
                    // Ten minutes of reading the reviewed tree happened before
                    // this — the substrate is known, only the exit status is not.
                    provenance: Some(self.skipped_after_reading(
                        config,
                        args,
                        cwd,
                        &output,
                        &started_at,
                    )),
                    output,
                    cached: false,
                });
            }
            Err(err) => return Err(err),
        };
        let finished_at = Local::now().to_rfc3339();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{}\n{}", stdout, stderr);

        let status = classify_cargo_geiger_status(output.status.success(), &combined);

        Ok(CheckResult {
            name: self.name().to_string(),
            status,
            duration: start.elapsed(),
            output: combined.clone(),
            cached: false,
            provenance: Some(
                ProvenanceBuilder {
                    check: self.name(),
                    cmd: "cargo",
                    args,
                    cwd,
                    repo_root: &config.repo_root,
                    exit_code: output.status.code(),
                    combined_output: &combined,
                    started_at: &started_at,
                    finished_at: &finished_at,
                    cache_key: self.cache_key(config),
                }
                .build_repo_relative_cwd(),
            ),
        })
    }
}

impl CargoGeigerCheck {
    /// Provenance for a geiger run that READ the reviewed tree and then skipped.
    ///
    /// Both of this check's internal skips happen after the snapshot exists and
    /// a cargo command has run in it: the virtual-manifest pre-flight (`cargo
    /// metadata` answered from the reviewed tree) and the ten-minute timeout
    /// (geiger spent that time reading it). Returning `Ok` with no provenance
    /// meant `execute_live_check`'s error fallback never fired either — it only
    /// covers `Err` — so the pack recorded null `cwd`, `target_sha` and
    /// `tree_state` for a gate whose substrate was never in doubt.
    ///
    /// Only the exit status is genuinely unknown here, and `exit_code: None`
    /// says exactly that.
    fn skipped_after_reading(
        &self,
        config: &Config,
        args: &[&str],
        cwd: &Path,
        output: &str,
        started_at: &str,
    ) -> super::CheckProvenance {
        ProvenanceBuilder {
            check: self.name(),
            cmd: "cargo",
            args,
            cwd,
            repo_root: &config.repo_root,
            exit_code: None,
            combined_output: output,
            started_at,
            finished_at: &Local::now().to_rfc3339(),
            cache_key: self.cache_key(config),
        }
        .build_repo_relative_cwd()
    }
}

fn classify_cargo_geiger_status(command_succeeded: bool, output: &str) -> CheckStatus {
    if output.contains("is a virtual manifest")
        && output.contains("requires running against an actual package")
    {
        return CheckStatus::Skipped;
    }

    if has_tool_crash(output) {
        return CheckStatus::Error;
    }

    // A virtual workspace manifest (the root `Cargo.toml` of a `[workspace]`
    // with no `[package]`) cannot be scanned by `cargo geiger` directly — cargo
    // refuses with "requires running against an actual package". That is a
    // workspace-shape limitation, not an unsafe-code signal or a tool crash, so
    // degrade to a clean Skipped status instead of a permanent gate error.
    if is_virtual_manifest_error(output) {
        return CheckStatus::Skipped;
    }

    let dependency_scan_warnings = output
        .lines()
        .any(|line| line.starts_with("WARNING: Dependency file was never scanned:"));
    let warning_summary = output.lines().any(|line| {
        line.starts_with("error: Found ")
            && line
                .split_whitespace()
                .last()
                .is_some_and(|token| token == "warnings")
    });

    if !command_succeeded {
        if dependency_scan_warnings && warning_summary {
            return CheckStatus::Warnings;
        }
        return CheckStatus::Error;
    }

    // Command succeeded: read the actual `used/total=pct%` ratio table.
    //
    // The old `contains("0/0") || !contains("unsafe")` heuristic was structurally
    // blind: geiger's legend ALWAYS contains the word "unsafe" (dead second
    // branch), and a `0/0=100.00%` cell appears in the Impls/Traits/Methods
    // columns of nearly every crate — including crates that DO use unsafe — so
    // the first branch painted real unsafe green. Classify from the numbers.
    match geiger_unsafe_found(output) {
        Some(true) => CheckStatus::Warnings,
        Some(false) => CheckStatus::Passed,
        // Exit 0 but no ratio table parsed — an unexpected output shape we must
        // not report as a clean Passed (fail-open on a security signal).
        None => CheckStatus::Warnings,
    }
}

/// Read `cargo geiger --output-format Ratio` output for unsafe usage.
///
/// Each ratio cell is `used/total=pct%` where `used` counts SAFE code out of
/// `total`; a cell with `total > used` means unsafe items were found. Legend
/// lines are prose (their literal `x/y=z%` is non-numeric) and are skipped.
///
/// Returns `Some(true)` if any cell reports unsafe, `Some(false)` if a table was
/// found and every cell is clean, and `None` if no ratio cell was parsed at all.
fn geiger_unsafe_found(output: &str) -> Option<bool> {
    let mut saw_row = false;
    let mut unsafe_found = false;
    for token in output.split_whitespace() {
        let Some((ratio, _pct)) = token.split_once('=') else {
            continue;
        };
        let Some((safe, total)) = ratio.split_once('/') else {
            continue;
        };
        let (Ok(safe), Ok(total)) = (safe.parse::<u64>(), total.parse::<u64>()) else {
            continue;
        };
        saw_row = true;
        if total > safe {
            unsafe_found = true;
        }
    }
    saw_row.then_some(unsafe_found)
}

/// Detect cargo's "virtual manifest" refusal, emitted when `cargo geiger` is
/// run at the root of a `[workspace]` whose manifest declares no package.
fn is_virtual_manifest_error(output: &str) -> bool {
    output.contains("virtual manifest")
        && output.contains("requires running against an actual package")
}

async fn cargo_metadata_is_virtual_manifest(cwd: &Path) -> bool {
    let Ok(workspace) = crate::checks::scope::read_cargo_workspace(cwd).await else {
        return false;
    };
    let directory = resolve_symlinks(cwd);
    workspace.member_count() > 0
        && !workspace
            .member_dirs()
            .any(|member| resolve_symlinks(member) == directory)
}

/// Canonicalise for comparison, keeping the original path when it cannot be
/// resolved (a manifest that is not on this filesystem still compares by name).
fn resolve_symlinks(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::ExecutionMode;
    use crate::config::{test_config_builder, test_rust_profile};
    #[cfg(unix)]
    use std::time::Duration;

    fn create_test_config(has_cargo: bool, run_lint: bool, run_tests: bool) -> Config {
        test_config_builder()
            .profile(test_rust_profile(has_cargo))
            .execution_mode(ExecutionMode::Standard)
            .run_lint(run_lint)
            .run_tests(run_tests)
            .do_fetch(false)
            .use_cache(false)
            .create_zip(false)
            .build()
    }

    #[test]
    fn test_cargo_check_name() {
        let check = CargoCheck;
        assert_eq!(check.name(), "Cargo check");
    }

    #[test]
    fn test_clippy_check_name() {
        let check = ClippyCheck;
        assert_eq!(check.name(), "Clippy");
    }

    #[test]
    fn test_cargo_check_can_run_with_cargo() {
        let config = create_test_config(true, false, false);
        let check = CargoCheck;
        assert_eq!(
            check.check_eligibility(&config),
            super::super::CheckEligibility::Run
        );
    }

    #[test]
    fn test_cargo_check_cannot_run_without_cargo() {
        let config = create_test_config(false, false, false);
        let check = CargoCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            super::super::CheckEligibility::Skip(_)
        ));
    }

    #[test]
    fn cargo_jobs_never_raises_a_stricter_operator_limit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().join("repo");
        let cargo_home = tmp.path().join("cargo-home");
        std::fs::create_dir_all(&cwd).unwrap();
        let value = |worker_limit, inherited: Option<&str>| {
            cargo_jobs_env_with(worker_limit, 8, &cwd, Some(&cargo_home), |_| {
                inherited.map(std::ffi::OsString::from)
            })
            .1
        };

        assert_eq!(value(4, Some("1")), "1");
        assert_eq!(value(4, Some("8")), "4");
        assert_eq!(value(4, Some("-7")), "1");
        assert_eq!(value(4, Some("default")), "4");
        assert_eq!(value(4, None), "4");
        assert_eq!(value(4, Some("0")), "1");
        assert_eq!(value(4, Some("2147483648")), "1");
        assert_eq!(value(4, Some("not-a-limit")), "1");
        assert_eq!(value(0, None), "1");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_cargo_jobs_limit_is_uncertain_not_unset() {
        use std::os::unix::ffi::OsStringExt;

        let value = std::ffi::OsString::from_vec(vec![0xff]);
        assert_eq!(
            cargo_jobs_directive_from_os(&value, 8),
            CargoJobsDirective::Uncertain
        );
    }

    #[test]
    fn cargo_home_resolution_matches_cargo_empty_and_relative_rules() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().join("reviewed");
        let operator_home = tmp.path().join("operator");

        assert_eq!(
            cargo_home_path(
                &cwd,
                Some(std::ffi::OsString::new()),
                Some(operator_home.clone())
            ),
            Some(operator_home.join(".cargo"))
        );
        assert_eq!(
            cargo_home_path(
                &cwd,
                Some(std::ffi::OsString::from("relative-cargo-home")),
                Some(operator_home)
            ),
            Some(cwd.join("relative-cargo-home"))
        );
        assert_eq!(
            cargo_home_path(&cwd, None, Some(PathBuf::new())),
            Some(cwd.join(".cargo"))
        );
    }

    fn write_cargo_config(root: &Path, name: &str, contents: &str) {
        let directory = root.join(".cargo");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(name), contents).unwrap();
    }

    fn resolved_jobs(
        worker_limit: u32,
        logical_cores: u32,
        cwd: &Path,
        cargo_home: &Path,
        inherited: Option<&str>,
    ) -> String {
        cargo_jobs_env_with(worker_limit, logical_cores, cwd, Some(cargo_home), |_| {
            inherited.map(std::ffi::OsString::from)
        })
        .1
    }

    #[test]
    fn cargo_jobs_preserves_reviewed_config_cap() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let cargo_home = tmp.path().join("cargo-home");
        std::fs::create_dir_all(&repo).unwrap();

        write_cargo_config(&repo, "config.toml", "[build]\njobs = 1\n");
        assert_eq!(resolved_jobs(4, 8, &repo, &cargo_home, None), "1");

        write_cargo_config(&repo, "config.toml", "[build]\njobs = 8\n");
        assert_eq!(resolved_jobs(4, 8, &repo, &cargo_home, None), "4");
        assert_eq!(resolved_jobs(4, 8, &repo, &cargo_home, Some("1")), "1");
    }

    #[test]
    fn cargo_jobs_matches_cargo_scalar_precedence() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let member = repo.join("member");
        let cargo_home = tmp.path().join("cargo-home");
        std::fs::create_dir_all(&member).unwrap();

        write_cargo_config(&repo, "config", "[build]\njobs = 1\n");
        write_cargo_config(&repo, "config.toml", "[build]\njobs = 4\n");
        assert_eq!(resolved_jobs(4, 8, &repo, &cargo_home, None), "1");

        write_cargo_config(&member, "config.toml", "[build]\njobs = 2\n");
        assert_eq!(resolved_jobs(4, 8, &member, &cargo_home, None), "2");

        write_cargo_config(&member, "config.toml", "[build]\njobs = \"default\"\n");
        assert_eq!(resolved_jobs(4, 8, &member, &cargo_home, None), "4");
    }

    #[cfg(unix)]
    #[test]
    fn cargo_jobs_refuses_a_symlinked_config_before_reading_it() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let cargo_home = tmp.path().join("cargo-home");
        let external = tmp.path().join("external-config.toml");
        std::fs::create_dir_all(repo.join(".cargo")).unwrap();
        std::fs::write(&external, "[build]\njobs = 7\n").unwrap();
        symlink(&external, repo.join(".cargo/config")).unwrap();
        std::fs::write(repo.join(".cargo/config.toml"), "[build]\njobs = 2\n").unwrap();

        assert_eq!(
            resolved_jobs(8, 8, &repo, &cargo_home, None),
            "1",
            "the higher-precedence symlink is uncertain and must not be followed or skipped",
        );
    }

    #[cfg(unix)]
    #[test]
    fn off_head_snapshot_refuses_a_tracked_config_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(root.join("external-config.toml"), "[build]\njobs = 7\n").unwrap();
        symlink("../external-config.toml", root.join(".cargo/config")).unwrap();
        init_repo_with_commit(root);
        let target = head_sha(root);
        std::fs::write(root.join("later.txt"), "make target off HEAD\n").unwrap();
        commit_all(root, "later");

        let snapshot = crate::git::create_worktree_snapshot(root, &target)
            .expect("materialize the reviewed commit");
        assert_eq!(
            cargo_jobs_directive_in(&snapshot.worktree_path.join(".cargo"), 8),
            CargoJobsDirective::Uncertain,
            "a revision-backed symlink must not escape the snapshot read boundary",
        );
    }

    #[cfg(unix)]
    #[test]
    fn cargo_jobs_refuses_a_symlinked_cargo_directory() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let external = tmp.path().join("external-cargo");
        let cargo_home = tmp.path().join("cargo-home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&external).unwrap();
        std::fs::write(external.join("config.toml"), "[build]\njobs = 7\n").unwrap();
        symlink(&external, repo.join(".cargo")).unwrap();

        assert_eq!(resolved_jobs(8, 8, &repo, &cargo_home, None), "1");
    }

    #[cfg(unix)]
    #[test]
    fn cargo_jobs_dangerous_config_helper() {
        let Ok(directory) = std::env::var("PRVIEW_TEST_CARGO_CONFIG_DIR") else {
            return;
        };
        assert_eq!(
            cargo_jobs_directive_in(Path::new(&directory), 8),
            CargoJobsDirective::Uncertain,
        );
        std::fs::write(
            std::env::var("PRVIEW_TEST_CARGO_CONFIG_DONE").expect("result path"),
            "done\n",
        )
        .expect("publish bounded result");
    }

    #[cfg(unix)]
    fn assert_dangerous_cargo_config_returns_promptly(prepare: impl FnOnce(&Path), label: &str) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cargo_dir = tmp.path().join(".cargo");
        let done = tmp.path().join("done");
        std::fs::create_dir_all(&cargo_dir).unwrap();
        prepare(&cargo_dir.join("config"));

        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "checks::cargo::tests::cargo_jobs_dangerous_config_helper",
                "--nocapture",
            ])
            .env("PRVIEW_TEST_CARGO_CONFIG_DIR", &cargo_dir)
            .env("PRVIEW_TEST_CARGO_CONFIG_DONE", &done)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn bounded config probe");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match child.try_wait().expect("poll config probe") {
                Some(status) => {
                    assert!(
                        status.success(),
                        "{label} must fail closed without blocking"
                    );
                    assert!(
                        done.is_file(),
                        "{label} probe did not execute its assertion"
                    );
                    break;
                }
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("{label} blocked the synchronous resource planner");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn cargo_jobs_never_reads_a_dev_zero_symlink() {
        use std::os::unix::fs::symlink;

        assert_dangerous_cargo_config_returns_promptly(
            |path| symlink("/dev/zero", path).expect("symlink /dev/zero"),
            "a /dev/zero config symlink",
        );
    }

    #[cfg(unix)]
    #[test]
    fn cargo_jobs_never_blocks_on_a_fifo() {
        use std::os::unix::ffi::OsStrExt as _;

        assert_dangerous_cargo_config_returns_promptly(
            |path| {
                let path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("fifo path");
                // SAFETY: the path is a NUL-terminated temporary pathname and
                // mkfifo creates only that fixture with owner read/write mode.
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            },
            "a FIFO Cargo config",
        );
    }

    #[test]
    fn cargo_jobs_refuses_an_oversized_config_before_parsing_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let cargo_home = tmp.path().join("cargo-home");
        std::fs::create_dir_all(repo.join(".cargo")).unwrap();
        std::fs::write(
            repo.join(".cargo/config.toml"),
            vec![b' '; MAX_CARGO_CONFIG_BYTES as usize + 1],
        )
        .unwrap();

        assert_eq!(resolved_jobs(8, 8, &repo, &cargo_home, None), "1");
    }

    #[test]
    fn cargo_jobs_reads_canonical_home_config_after_project_ancestors() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let cargo_home = tmp.path().join("cargo-home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&cargo_home).unwrap();
        std::fs::write(cargo_home.join("config.toml"), "[build]\njobs = 1\n").unwrap();

        assert_eq!(resolved_jobs(4, 8, &repo, &cargo_home, None), "1");

        write_cargo_config(&repo, "config.toml", "[build]\njobs = 2\n");
        assert_eq!(resolved_jobs(4, 8, &repo, &cargo_home, None), "2");
    }

    #[test]
    fn cargo_jobs_handles_negative_and_uncertain_config_fail_closed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let cargo_home = tmp.path().join("cargo-home");
        std::fs::create_dir_all(&repo).unwrap();

        write_cargo_config(&repo, "config.toml", "[build]\njobs = -7\n");
        assert_eq!(resolved_jobs(4, 8, &repo, &cargo_home, None), "1");

        for contents in [
            "[build]\njobs = 0\n",
            "[build]\njobs = true\n",
            "[build]\njobs = \"8\"\n",
            "[build]\njobs = 2147483648\n",
            "[build]\njobs = -2147483649\n",
            "[build\njobs = 2\n",
            "include = [\"shared.toml\"]\n[build]\njobs = 4\n",
        ] {
            write_cargo_config(&repo, "config.toml", contents);
            assert_eq!(
                resolved_jobs(4, 8, &repo, &cargo_home, None),
                "1",
                "uncertain config must fail closed: {contents:?}"
            );
        }
    }

    #[test]
    fn cargo_jobs_reads_only_config_visible_from_exact_cwd() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let member = repo.join("member");
        let cargo_home = tmp.path().join("cargo-home");
        std::fs::create_dir_all(&member).unwrap();
        write_cargo_config(&member, "config.toml", "[build]\njobs = 1\n");

        assert_eq!(resolved_jobs(4, 8, &repo, &cargo_home, None), "4");
        assert_eq!(resolved_jobs(4, 8, &member, &cargo_home, None), "1");
    }

    #[test]
    fn cargo_test_threads_never_raises_a_stricter_operator_limit() {
        let value = |worker_limit, inherited: Option<&str>| {
            cargo_test_thread_env_with(worker_limit, |_| inherited.map(str::to_owned)).1
        };

        assert_eq!(value(4, Some("1")), "1");
        assert_eq!(value(4, Some("8")), "4");
        assert_eq!(value(4, None), "4");
        assert_eq!(value(4, Some("0")), "4");
        assert_eq!(value(4, Some("not-a-limit")), "4");
        assert_eq!(value(0, None), "1");
    }

    #[test]
    fn test_clippy_check_can_run() {
        let config = create_test_config(true, true, false);
        let check = ClippyCheck;
        assert_eq!(
            check.check_eligibility(&config),
            super::super::CheckEligibility::Run
        );
    }

    #[test]
    fn test_clippy_check_cannot_run_without_lint() {
        let config = create_test_config(true, false, false);
        let check = ClippyCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            super::super::CheckEligibility::Skip(_)
        ));
    }

    #[test]
    fn test_clippy_check_cannot_run_without_cargo() {
        let config = create_test_config(false, true, false);
        let check = ClippyCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            super::super::CheckEligibility::Skip(_)
        ));
    }

    #[test]
    fn test_clippy_check_skips_fast_remote_only_by_default() {
        let mut config = create_test_config(true, true, false);
        config.remote_only = true;
        let check = ClippyCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            super::super::CheckEligibility::Skip(_)
        ));
    }

    #[test]
    fn test_clippy_check_can_run_fast_remote_only_when_forced() {
        let mut config = create_test_config(true, true, false);
        config.remote_only = true;
        config.lint_forced = true;
        let check = ClippyCheck;
        assert_eq!(
            check.check_eligibility(&config),
            super::super::CheckEligibility::Run
        );
    }

    #[test]
    fn test_cargo_test_check_can_run() {
        let config = create_test_config(true, false, true);
        let check = CargoTestCheck;
        assert_eq!(
            check.check_eligibility(&config),
            super::super::CheckEligibility::Run
        );
    }

    #[test]
    fn test_cargo_test_check_cannot_run_without_tests() {
        let config = create_test_config(true, false, false);
        let check = CargoTestCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            super::super::CheckEligibility::Skip(_)
        ));
    }

    #[test]
    fn cargo_test_args_do_not_forward_libtest_flags() {
        let mut config = create_test_config(true, false, true);
        config.resource_plan.worker_limit = 1;

        assert_eq!(
            cargo_test_args(&config, CargoSelection::CurrentPackage).unwrap(),
            vec!["test", "--all-targets", "--no-fail-fast"]
        );
        assert_eq!(
            cargo_test_thread_env_with(config.resource_plan.worker_limit, |_| None),
            ("RUST_TEST_THREADS".to_string(), "1".to_string())
        );
    }

    #[test]
    fn cargo_test_args_preserve_filter_without_harness_args() {
        let mut config = create_test_config(true, false, true);
        config.resource_plan.worker_limit = 3;
        config.tests_pattern = Some("critical path".to_string());

        assert_eq!(
            cargo_test_args(&config, CargoSelection::CurrentPackage).unwrap(),
            vec!["test", "--all-targets", "--no-fail-fast", "critical path"]
        );
        assert_eq!(
            cargo_test_thread_env_with(config.resource_plan.worker_limit, |_| None),
            ("RUST_TEST_THREADS".to_string(), "3".to_string())
        );
    }

    #[test]
    fn cargo_test_filter_rejects_regex_and_option_shapes_before_spawn() {
        for pattern in [
            "",
            "critical.*path",
            "^critical",
            "(critical|path)",
            "[ab]",
            r"foo\.bar",
            "--no-run",
            "-q",
            "line\nbreak",
        ] {
            let mut config = create_test_config(true, false, true);
            config.tests_pattern = Some(pattern.to_string());
            assert!(
                cargo_test_args(&config, CargoSelection::CurrentPackage).is_err(),
                "unsupported Cargo selector must fail before spawn: {pattern:?}"
            );
        }

        for pattern in ["critical_path", "module::critical_path", "critical path"] {
            let mut config = create_test_config(true, false, true);
            config.tests_pattern = Some(pattern.to_string());
            let args = cargo_test_args(&config, CargoSelection::CurrentPackage).unwrap();
            assert_eq!(args.last().map(String::as_str), Some(pattern));
        }
    }

    #[test]
    fn mixed_js_rust_test_filter_names_literal_intersection() {
        let mut config = create_test_config(true, false, true);
        config.profile.kind = crate::config::ProfileKind::Mixed;
        config.profile.has_package_json = true;
        config.tests_pattern = Some("critical.*path".to_string());

        let error = cargo_test_args(&config, CargoSelection::CurrentPackage)
            .expect_err("mixed regex must fail closed");
        let message = error.to_string();
        assert!(message.contains("Mixed JS/Rust"), "got: {message}");
        assert!(message.contains("common portable subset"), "got: {message}");
    }

    #[test]
    fn filtered_cargo_test_requires_positive_execution_evidence() {
        let zero = "test result: ok. 0 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out";
        let one = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out";

        assert_eq!(
            classify_cargo_test_status(true, Some("critical"), zero).0,
            CheckStatus::Error
        );
        assert_eq!(
            classify_cargo_test_status(true, Some("critical"), &format!("{zero}\n{one}")).0,
            CheckStatus::Passed
        );
        assert_eq!(
            classify_cargo_test_status(true, Some("critical"), "custom harness output").0,
            CheckStatus::Error
        );
        assert_eq!(
            classify_cargo_test_status(false, Some("critical"), one).0,
            CheckStatus::Failed
        );
        assert_eq!(
            classify_cargo_test_status(true, None, zero).0,
            CheckStatus::Passed
        );
    }

    #[test]
    fn test_cargo_geiger_requires_security_full() {
        // Without --security-full geiger is not eligible; it is opt-in and must
        // stay out of the default profile rather than fabricate a caveat.
        let mut config = create_test_config(true, true, false);
        config.run_security = true;
        assert!(!config.security_full);
        let check = CargoGeigerCheck;
        assert!(matches!(
            check.check_eligibility(&config),
            super::super::CheckEligibility::Skip(_)
        ));
    }

    #[test]
    fn test_cargo_geiger_skipped_when_security_disabled() {
        // Even with --security-full, an explicit global security-off
        // (`--skip-security`, or a fast preset without `--with-security`) leaves
        // `run_security = false`. The minutes-slow geiger scan must not run in
        // that state, and the skip reason must name the disable, not the flag.
        let mut config = create_test_config(true, true, false);
        config.run_security = false;
        config.security_full = true;
        let check = CargoGeigerCheck;
        match check.check_eligibility(&config) {
            super::super::CheckEligibility::Skip(reason) => {
                assert!(
                    reason.contains("security disabled"),
                    "unexpected skip reason: {reason}"
                );
            }
            super::super::CheckEligibility::Run => {
                panic!("geiger must not run when security is globally disabled")
            }
        }
    }

    #[test]
    fn test_cargo_check_cache_key() {
        let config = create_test_config(true, false, false);
        let check = CargoCheck;
        let key = check.cache_key(&config);
        assert!(key.is_some());
    }

    #[test]
    fn same_head_exact_and_ambient_cargo_cache_keys_are_disjoint() {
        let (repo, _) = repo_with_two_commits_containing(&["Cargo.toml"]);
        let root = repo.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn ambient_dirty() {}\n").unwrap();
        let head = head_sha(root);

        let mut ambient = create_test_config(true, false, false);
        ambient.repo_root = root.to_path_buf();
        ambient.profile.cargo_root = Some(root.to_path_buf());
        ambient.pinned_target = Some(crate::git::ResolvedRef {
            name: "main".to_string(),
            commit_id: head.clone(),
            is_remote: false,
        });

        let mut exact = ambient.clone();
        exact.target = Some("main".to_string());

        let ambient_key = CargoCheck.cache_key(&ambient).expect("ambient key");
        let exact_key = CargoCheck.cache_key(&exact).expect("exact key");
        assert_ne!(ambient_key, exact_key);
        assert!(
            exact_key.starts_with(&format!("commit-{head}-root-")),
            "exact key must name the immutable target substrate: {exact_key}",
        );
        assert!(
            !ambient_key.starts_with("commit-"),
            "ambient key must remain a dirty-tree content hash: {ambient_key}",
        );
    }

    #[test]
    fn cargo_preflight_reads_exact_same_head_commit_not_ambient_manifest() {
        use crate::git::cmd::git_cmd;

        let repo = tempfile::tempdir().expect("repo tempdir");
        let root = repo.path();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "prview@example.test"][..],
            &["config", "user.name", "prview test"][..],
        ] {
            assert!(
                git_cmd()
                    .args(args)
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(root.join("tracked.txt"), "committed non-Cargo tree\n").unwrap();
        assert!(
            git_cmd()
                .args(["add", "tracked.txt"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            git_cmd()
                .args(["commit", "-q", "-m", "initial"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        let head = head_sha(root);

        // Ambient checkout looks like Cargo only because of uncommitted files.
        write_crate(root, true);
        let mut ambient = create_test_config(true, false, false);
        ambient.repo_root = root.to_path_buf();
        ambient.profile.cargo_root = Some(root.to_path_buf());
        ambient.pinned_target = Some(crate::git::ResolvedRef {
            name: "main".to_string(),
            commit_id: head,
            is_remote: false,
        });
        assert_eq!(missing_reviewed_cargo_manifest(&ambient), None);

        let mut exact = ambient;
        exact.target = Some("main".to_string());
        let reason = missing_reviewed_cargo_manifest(&exact)
            .expect("committed target has no Cargo manifest");
        assert!(reason.contains("has no Cargo.toml"), "{reason}");
    }

    #[test]
    fn test_clippy_check_cache_key() {
        let config = create_test_config(true, true, false);
        let check = ClippyCheck;
        let key = check.cache_key(&config);
        assert!(key.is_some());
        assert!(key.unwrap().starts_with("clippy-"));
    }

    fn config_with_cargo_root(repo_root: &Path, cargo_root: &Path, run_lint: bool) -> Config {
        let mut profile = test_rust_profile(true);
        profile.cargo_root = Some(cargo_root.to_path_buf());
        test_config_builder()
            .repo_root(repo_root)
            .profile(profile)
            .run_lint(run_lint)
            .build()
    }

    fn assert_cache_key_changes_after_member_lock_bump(check: &dyn Check, run_lint: bool) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let member = root.join("member");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(root.join("Cargo.lock"), "# root lock\n").unwrap();
        std::fs::write(member.join("Cargo.toml"), "[package]\nname = \"m\"\n").unwrap();
        std::fs::write(member.join("Cargo.lock"), "# member lock v1\n").unwrap();
        std::fs::write(member.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();

        let config = config_with_cargo_root(root, &member, run_lint);
        let before = check.cache_key(&config).expect("cache key before");
        std::fs::write(member.join("Cargo.lock"), "# member lock v2\n").unwrap();
        let after = check.cache_key(&config).expect("cache key after");
        assert_ne!(
            before,
            after,
            "{} cache key must hash the configured cargo_root manifest set",
            check.name()
        );
    }

    /// A workspace member with no lockfile of its own must still invalidate its
    /// cache key when the workspace-root `Cargo.lock` is bumped — Cargo resolves
    /// deps from the root lock, so a root-only dependency change alters what is
    /// compiled even though no member file moved.
    fn assert_cache_key_changes_after_root_lock_bump(check: &dyn Check, run_lint: bool) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let member = root.join("member");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(root.join("Cargo.lock"), "# root lock v1\n").unwrap();
        // Member has NO Cargo.lock of its own (the realistic workspace shape).
        std::fs::write(member.join("Cargo.toml"), "[package]\nname = \"m\"\n").unwrap();
        std::fs::write(member.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();

        let config = config_with_cargo_root(root, &member, run_lint);
        let before = check.cache_key(&config).expect("cache key before");
        // Bump ONLY the workspace-root lockfile — no member file changes.
        std::fs::write(root.join("Cargo.lock"), "# root lock v2 bumped dep\n").unwrap();
        let after = check.cache_key(&config).expect("cache key after");
        assert_ne!(
            before,
            after,
            "{} cache key must fold the workspace-root lockfile for member cargo roots",
            check.name()
        );
    }

    #[test]
    fn test_cargo_check_cache_key_reflects_workspace_root_lock_bump() {
        assert_cache_key_changes_after_root_lock_bump(&CargoCheck, false);
    }

    #[test]
    fn test_clippy_cache_key_reflects_workspace_root_lock_bump() {
        assert_cache_key_changes_after_root_lock_bump(&ClippyCheck, true);
    }

    #[test]
    fn test_geiger_cache_key_reflects_workspace_root_lock_bump() {
        assert_cache_key_changes_after_root_lock_bump(&CargoGeigerCheck, false);
    }

    #[test]
    fn test_cargo_check_cache_key_follows_cargo_root_not_repo_root() {
        assert_cache_key_changes_after_member_lock_bump(&CargoCheck, false);
    }

    #[test]
    fn test_clippy_check_cache_key_follows_cargo_root_not_repo_root() {
        assert_cache_key_changes_after_member_lock_bump(&ClippyCheck, true);
    }

    #[test]
    fn test_rustfmt_cache_key_follows_cargo_root_not_repo_root() {
        assert_cache_key_changes_after_member_lock_bump(&RustfmtCheck, true);
    }

    #[test]
    fn test_cargo_geiger_cache_key_follows_cargo_root_not_repo_root() {
        assert_cache_key_changes_after_member_lock_bump(&CargoGeigerCheck, true);
    }

    #[test]
    fn test_rustfmt_missing_component_is_skipped_not_warnings() {
        let output =
            "error: 'rustfmt' is not installed for the toolchain 'stable-aarch64-apple-darwin'\n";
        assert_eq!(classify_rustfmt_status(false, output), CheckStatus::Skipped);
    }

    #[test]
    fn audit_policy_change_invalidates_a_cached_pass_without_lock_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join(".cargo")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let lock = "version = 4\n";
        std::fs::write(root.join("Cargo.lock"), lock).unwrap();
        let policy = root.join(".cargo/audit.toml");
        std::fs::write(&policy, "[advisories]\nignore = [\"RUSTSEC-2021-0145\"]\n").unwrap();
        let config = config_with_cargo_root(root, root, true);
        let cache = cache::Cache::with_dir(root.join("cache"), true);
        let check = CargoAuditCheck;
        let key = check.cache_key(&config).unwrap();
        cache
            .set(check.name(), &key, "passed", Some("clean report"), None)
            .unwrap();
        assert!(
            super::super::load_cached_result(&check, &config, &cache)
                .unwrap()
                .0
                .cached
        );
        std::fs::write(&policy, "[advisories]\nignore = []\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock")).unwrap(),
            lock
        );
        assert!(
            super::super::load_cached_result(&check, &config, &cache).is_none(),
            "removing an audit exception must not replay the earlier PASS"
        );
    }

    #[test]
    fn audit_policy_key_tracks_selection_creation_deletion_and_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::create_dir(&home).unwrap();
        let config = config_with_cargo_root(&root, &root, true);
        let key = || cargo_audit_policy_key_with_home(&config, Some(&home)).unwrap();
        let missing = key();
        std::fs::write(home.join("audit.toml"), "[advisories]\nignore = []\n").unwrap();
        let fallback = key();
        assert_ne!(missing, fallback);
        std::fs::write(
            root.join(".cargo/audit.toml"),
            "[output]\ndeny = [\"warnings\"]\n",
        )
        .unwrap();
        let local = key();
        assert_ne!(fallback, local);
        std::fs::write(home.join("audit.toml"), "[output]\nquiet = true\n").unwrap();
        assert_eq!(key(), local, "an overridden fallback is not an audit input");
        std::fs::remove_file(root.join(".cargo/audit.toml")).unwrap();
        assert_ne!(key(), local);
        assert_ne!(key(), fallback);
        std::fs::remove_file(home.join("audit.toml")).unwrap();
        assert_eq!(key(), missing);
        std::fs::create_dir(home.join("audit.toml")).unwrap();
        assert!(cargo_audit_policy_key_with_home(&config, Some(&home)).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn audit_policy_keys_follow_pinned_gitlinks_and_reject_unsafe_paths() {
        use crate::git::cmd::git_cmd;
        for layout in [
            "regular",
            "absent",
            "case-variant",
            "symlink",
            "symlink-dir",
        ] {
            let (sub, _) = repo_with_two_commits_containing(&["Cargo.toml"]);
            let policy = "[advisories]\nignore = []\n";
            let directory = if layout == "case-variant" {
                ".Cargo"
            } else {
                ".cargo"
            };
            let policy_dir = sub.path().join(directory);
            if layout != "absent" {
                #[cfg(unix)]
                if layout == "symlink-dir" {
                    std::os::unix::fs::symlink("missing-external-dir", &policy_dir).unwrap();
                }
                if layout != "symlink-dir" {
                    std::fs::create_dir(&policy_dir).unwrap();
                    #[cfg(unix)]
                    if layout == "symlink" {
                        std::os::unix::fs::symlink(
                            "missing-external-file",
                            policy_dir.join("audit.toml"),
                        )
                        .unwrap();
                    }
                    if layout != "symlink" {
                        std::fs::write(policy_dir.join("audit.toml"), policy).unwrap();
                    }
                }
                commit_all(sub.path(), "pinned audit policy");
            }
            let (super_repo, _) = repo_with_two_commits();
            let root = super_repo.path();
            let added = git_cmd()
                .args(["-c", "protocol.file.allow=always", "submodule", "add", "-q"])
                .arg(sub.path())
                .arg("backend")
                .current_dir(root)
                .output()
                .unwrap();
            assert!(
                added.status.success(),
                "{}",
                String::from_utf8_lossy(&added.stderr)
            );
            commit_all(root, "pin backend");
            let mut config = config_with_cargo_root(root, &root.join("backend"), true);
            config.target = Some(head_sha(root));
            let home = tempfile::tempdir().unwrap();
            let key = cargo_audit_policy_key_with_home(&config, Some(home.path()));
            if layout == "regular" {
                let blob =
                    git2::Oid::hash_object(git2::ObjectType::Blob, policy.as_bytes()).unwrap();
                assert_eq!(key, Some(format!("blob-{blob}")));
                assert!(CargoAuditCheck.cache_key(&config).is_some());
                std::fs::write(root.join("backend/.cargo/audit.toml"), "operator dirty\n").unwrap();
                assert_eq!(
                    cargo_audit_policy_key_with_home(&config, Some(home.path())),
                    key
                );
                let backend = root.join("backend");
                let advanced = git_cmd()
                    .args([
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.test",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "-qam",
                        "operator advanced",
                    ])
                    .current_dir(&backend)
                    .output()
                    .unwrap();
                assert!(advanced.status.success());
                assert_eq!(
                    cargo_audit_policy_key_with_home(&config, Some(home.path())),
                    key
                );
                std::fs::rename(
                    root.join(".git/modules/backend"),
                    root.join(".git/modules/missing-backend"),
                )
                .unwrap();
                assert!(cargo_audit_policy_key_with_home(&config, Some(home.path())).is_none());
            } else if layout == "absent" {
                assert!(
                    key.is_some(),
                    "absence inside a gitlink must permit stable fallback"
                );
                std::fs::write(home.path().join("audit.toml"), policy).unwrap();
                assert_ne!(
                    cargo_audit_policy_key_with_home(&config, Some(home.path())),
                    key
                );
                assert!(
                    cargo_audit_policy_key_with_home(&config, Some(Path::new("relative-home")))
                        .is_none()
                );
            } else {
                assert!(key.is_none(), "{layout} must disable replay");
            }
        }
    }

    #[test]
    fn audit_policy_key_uses_the_target_policy_and_live_external_fallback() {
        let (tmp, _) = repo_with_two_commits_containing(&["Cargo.toml"]);
        let root = tmp.path();
        std::fs::create_dir(root.join(".cargo")).unwrap();
        std::fs::write(
            root.join(".cargo/audit.toml"),
            "[advisories]\nignore = []\n",
        )
        .unwrap();
        commit_all(root, "policy");
        let mut config = config_with_cargo_root(root, root, true);
        config.target = Some(head_sha(root));
        let key =
            cargo_audit_policy_key_with_home(&config, Some(Path::new("relative-home"))).unwrap();
        std::fs::write(root.join(".cargo/audit.toml"), "[output]\nquiet = true\n").unwrap();
        assert_eq!(cargo_audit_policy_key_with_home(&config, None), Some(key));
        std::fs::remove_file(root.join(".cargo/audit.toml")).unwrap();
        commit_all(root, "remove policy");
        config.target = Some(head_sha(root));
        assert!(
            cargo_audit_policy_key_with_home(&config, Some(Path::new("relative-home"))).is_none()
        );
        let home = tempfile::tempdir().unwrap();
        let before = cargo_audit_policy_key_with_home(&config, Some(home.path())).unwrap();
        std::fs::write(
            home.path().join("audit.toml"),
            "[output]\ndeny = [\"warnings\"]\n",
        )
        .unwrap();
        assert_ne!(
            cargo_audit_policy_key_with_home(&config, Some(home.path())).unwrap(),
            before
        );
    }

    #[cfg(unix)]
    #[test]
    fn audit_policy_key_declines_target_case_variants_and_symlinks() {
        use std::os::unix::fs::symlink;
        for spelling in [".cargo", ".Cargo"] {
            let (tmp, _) = repo_with_two_commits_containing(&["Cargo.toml"]);
            let root = tmp.path();
            let external = tempfile::tempdir().unwrap();
            let policy = external.path().join("audit.toml");
            std::fs::write(&policy, "[advisories]\nignore = []\n").unwrap();
            std::fs::create_dir(root.join(spelling)).unwrap();
            symlink(&policy, root.join(spelling).join("audit.toml")).unwrap();
            commit_all(root, "linked policy");
            let mut config = config_with_cargo_root(root, root, true);
            config.target = Some(head_sha(root));
            assert!(
                cargo_audit_policy_key_with_home(&config, None).is_none(),
                "{spelling}"
            );
        }
    }

    #[test]
    fn test_cargo_audit_cache_key_is_day_scoped() {
        // The audit key must carry the current day so a freshly published
        // advisory invalidates a cached "passed" within a day, rather than being
        // pinned forever to an unchanged Cargo.lock.
        let config = create_test_config(true, true, false);
        let check = CargoAuditCheck;
        let key = check.cache_key(&config).expect("audit cache key");
        assert!(key.starts_with("audit-"), "unexpected key: {key}");
        let today = Local::now().format("%Y-%m-%d").to_string();
        assert!(
            key.ends_with(&today),
            "audit key must be scoped to the current day ({today}), got: {key}"
        );
    }

    #[test]
    fn cargo_audit_replays_only_a_clean_report_from_cache() {
        // The pre-existing downgrade requires this run's lock proof. Only a
        // clean report, which needs no downgrade, may come back from cache.
        let check = CargoAuditCheck;
        assert!(check.replays_cached(CheckStatus::Passed));
        for status in [
            CheckStatus::Failed,
            CheckStatus::Warnings,
            CheckStatus::Error,
            CheckStatus::Skipped,
        ] {
            assert!(!check.replays_cached(status), "{status:?} must run live");
        }
    }

    #[test]
    fn test_cargo_audit_cache_key_follows_cargo_root_not_repo_root() {
        // PR #12 review #22: the audit runs in cargo_root (which may be a
        // workspace member), so the cache key must hash THAT directory's
        // Cargo.lock. Keying on the repo root while executing in a member let a
        // member lock change go unnoticed and served a stale audit. Two configs
        // that differ ONLY in cargo_root (root vs member, with different locks)
        // must therefore produce different keys.
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let member = root.join("member");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(root.join("Cargo.lock"), "# root lock\n").unwrap();
        std::fs::write(member.join("Cargo.toml"), "[package]\nname = \"m\"\n").unwrap();
        std::fs::write(member.join("Cargo.lock"), "# member lock DIFFERENT\n").unwrap();

        let mut root_profile = test_rust_profile(true);
        root_profile.cargo_root = Some(root.to_path_buf());
        let config_root = test_config_builder()
            .repo_root(root)
            .profile(root_profile)
            .build();

        let mut member_profile = test_rust_profile(true);
        member_profile.cargo_root = Some(member.clone());
        let config_member = test_config_builder()
            .repo_root(root)
            .profile(member_profile)
            .build();

        let check = CargoAuditCheck;
        let key_root = check.cache_key(&config_root).expect("root key");
        let key_member = check.cache_key(&config_member).expect("member key");
        assert_ne!(
            key_root, key_member,
            "audit key must follow cargo_root, not the shared repo root"
        );
    }

    #[test]
    fn test_cargo_audit_vulnerabilities_are_failed() {
        let stdout = r#"{
  "vulnerabilities": {
    "found": true,
    "count": 2,
    "list": [
      {"advisory": {"id": "RUSTSEC-2023-0001"}},
      {"advisory": {"id": "RUSTSEC-2023-0002"}}
    ]
  }
}"#;

        let status = classify_cargo_audit_status(false, stdout, stdout);
        assert_eq!(status, CheckStatus::Failed);
    }

    #[test]
    fn test_cargo_audit_clean_report_is_passed() {
        let stdout = r#"{
  "vulnerabilities": {
    "found": false,
    "count": 0,
    "list": []
  }
}"#;

        let status = classify_cargo_audit_status(true, stdout, stdout);
        assert_eq!(status, CheckStatus::Passed);
    }

    #[test]
    fn test_cargo_audit_warning_only_is_warnings() {
        let stdout = r#"{
  "vulnerabilities": {
    "found": false,
    "count": 0,
    "list": []
  }
}"#;
        let stderr = "warning: advisory database is stale";
        let combined = format!("{}\n{}", stdout, stderr);

        let status = classify_cargo_audit_status(false, stdout, &combined);
        assert_eq!(status, CheckStatus::Warnings);
    }

    #[test]
    fn test_cargo_audit_informational_warning_exit_zero_is_warnings() {
        let stdout = r#"{
  "vulnerabilities": {
    "found": false,
    "count": 0,
    "list": []
  },
  "warnings": {
    "unmaintained": [
      {"advisory": {"id": "RUSTSEC-2024-0001"}}
    ],
    "yanked": [],
    "notice": []
  }
}"#;

        let status = classify_cargo_audit_status(true, stdout, stdout);
        assert_eq!(status, CheckStatus::Warnings);
    }

    #[test]
    fn test_cargo_audit_non_json_failure_is_failed() {
        let combined = "error: failed to fetch advisory db";
        let status = classify_cargo_audit_status(false, "not-json", combined);
        assert_eq!(status, CheckStatus::Failed);
    }

    #[test]
    fn test_cargo_audit_malformed_success_is_failed() {
        let malformed = r#"{"vulnerabilities":{"count":0}}"#;
        let status = classify_cargo_audit_status(true, malformed, malformed);
        assert_eq!(status, CheckStatus::Failed);
    }

    #[test]
    fn test_cargo_audit_inconsistent_count_is_failed() {
        let inconsistent = r#"{"vulnerabilities":{"count":1,"list":[]}}"#;
        let status = classify_cargo_audit_status(true, inconsistent, inconsistent);
        assert_eq!(status, CheckStatus::Failed);
    }

    #[test]
    fn test_cargo_audit_inconsistent_found_is_failed() {
        let inconsistent = r#"{"vulnerabilities":{"found":true,"count":0,"list":[]}}"#;
        let status = classify_cargo_audit_status(true, inconsistent, inconsistent);
        assert_eq!(status, CheckStatus::Failed);
    }

    #[test]
    fn test_cargo_audit_optional_found_preserves_older_valid_reports() {
        let valid = r#"{"vulnerabilities":{"count":0,"list":[]}}"#;
        let status = classify_cargo_audit_status(true, valid, valid);
        assert_eq!(status, CheckStatus::Passed);
    }

    #[test]
    fn test_cargo_geiger_warning_flood_is_non_blocking_warning() {
        let output = "\
WARNING: Dependency file was never scanned: /tmp/dep.rs
WARNING: Dependency file was never scanned: /tmp/dep2.rs
error: Found 2 warnings
";

        let status = classify_cargo_geiger_status(false, output);
        assert_eq!(status, CheckStatus::Warnings);
    }

    #[test]
    fn test_cargo_geiger_real_failures_stay_errors() {
        let output = "error: cargo-geiger panicked";
        let status = classify_cargo_geiger_status(false, output);
        assert_eq!(status, CheckStatus::Error);
    }

    #[test]
    fn test_cargo_geiger_virtual_manifest_degrades_to_skipped() {
        let output = "manifest path `/repo/Cargo.toml` is a virtual manifest, \
            but this command requires running against an actual package in this workspace";
        let status = classify_cargo_geiger_status(false, output);
        assert_eq!(status, CheckStatus::Skipped);
    }

    // Real `cargo geiger 0.13.0 --output-format Ratio` output for a crate that
    // uses unsafe (`!` marker, one Expressions cell at 1/2). Note it contains
    // BOTH "0/0" and the word "unsafe" (legend) — the exact input the old
    // `contains("0/0") || !contains("unsafe")` heuristic mis-classified as
    // Passed. The blind security signal must now surface as Warnings.
    const GEIGER_RATIO_WITH_UNSAFE: &str = "\
Metric output format: x/y=z%
    x = safe code found in the crate
    y = total code found in the crate
    z = percentage of safe ratio as defined by x/y

Symbols:
    :) = No `unsafe` usage found, declares #![forbid(unsafe_code)]
    ?  = No `unsafe` usage found, missing #![forbid(unsafe_code)]
    !  = `unsafe` usage found

Functions  Expressions  Impls  Traits  Methods  Dependency

    2/2=100.00%     1/2=50.00%         0/0=100.00%        0/0=100.00%     0/0=100.00%  !  geigertest 0.1.0

    2/2=100.00%     1/2=50.00%         0/0=100.00%        0/0=100.00%     0/0=100.00%
";

    // Same shape, but every category is fully safe (`?` marker, all n/n). Still
    // contains "0/0" and the legend word "unsafe" — must classify as Passed
    // without the legend tripping a false Warning.
    const GEIGER_RATIO_ALL_SAFE: &str = "\
Symbols:
    :) = No `unsafe` usage found, declares #![forbid(unsafe_code)]
    ?  = No `unsafe` usage found, missing #![forbid(unsafe_code)]
    !  = `unsafe` usage found

Functions  Expressions  Impls  Traits  Methods  Dependency

    5/5=100.00%     3/3=100.00%     0/0=100.00%     0/0=100.00%     1/1=100.00%  ?  safecrate 0.1.0

    5/5=100.00%     3/3=100.00%     0/0=100.00%     0/0=100.00%     1/1=100.00%
";

    #[test]
    fn cargo_geiger_unsafe_ratio_is_warnings_not_passed() {
        // Regression: blind != healthy. A crate that uses unsafe must never be
        // painted green just because "0/0" and "unsafe" appear in the output.
        let status = classify_cargo_geiger_status(true, GEIGER_RATIO_WITH_UNSAFE);
        assert_eq!(status, CheckStatus::Warnings);
    }

    #[test]
    fn cargo_geiger_all_safe_ratio_is_passed() {
        let status = classify_cargo_geiger_status(true, GEIGER_RATIO_ALL_SAFE);
        assert_eq!(status, CheckStatus::Passed);
    }

    #[test]
    fn cargo_geiger_success_without_ratio_table_is_not_green() {
        // Exit 0 but no ratio table at all — an unexpected shape that the old
        // heuristic would have painted Passed (no "unsafe", no "0/0"). Honesty
        // gate: do not fake a clean security result.
        let status = classify_cargo_geiger_status(true, "some unexpected geiger output\n");
        assert_eq!(status, CheckStatus::Warnings);
    }

    #[test]
    fn geiger_unsafe_found_reads_ratio_cells() {
        assert_eq!(geiger_unsafe_found(GEIGER_RATIO_WITH_UNSAFE), Some(true));
        assert_eq!(geiger_unsafe_found(GEIGER_RATIO_ALL_SAFE), Some(false));
        assert_eq!(geiger_unsafe_found("no ratios here"), None);
        // 0/0 must not count as unsafe (no code in that category).
        assert_eq!(geiger_unsafe_found("0/0=100.00%"), Some(false));
    }

    #[test]
    fn clippy_build_script_warnings_do_not_trip_warn_status() {
        // Real-world clippy log from a clean run where a dependency's build.rs
        // prints `cargo:warning=` lines. Clippy itself is clean (exit 0, no
        // lints), so the check must report Passed, not Warnings.
        let combined = "\n\
warning: codescribe-core@0.12.2: Embedding MiniLM model from: /Users/x/models\n\
warning: codescribe-core@0.12.2: Embedded models for codescribe: Whisper=runtime_load_from_cache\n   \
Compiling codescribe v0.12.2 (/repo)\n    \
Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.46s\n";
        assert!(!clippy_has_real_warnings(combined));
    }

    #[test]
    fn clippy_real_lint_warning_trips_warn_status() {
        let combined =
            "src/main.rs:10:5: warning: unused variable `x`\nwarning: 1 warning emitted\n";
        assert!(clippy_has_real_warnings(combined));
    }

    #[test]
    fn clippy_mixed_build_script_and_real_warning_is_real() {
        let combined = "\
warning: dep-crate@1.2.3: building native lib\n\
src/lib.rs:3:1: warning: function `foo` is never used\n";
        assert!(clippy_has_real_warnings(combined));
    }

    #[test]
    fn is_cargo_build_script_warning_detection() {
        assert!(is_cargo_build_script_warning(
            "warning: codescribe-core@0.12.2: Embedding MiniLM model from: /x"
        ));
        assert!(is_cargo_build_script_warning(
            "warning: some-crate@1.0.0-beta.1: doing native build work"
        ));
        // Real clippy lints are never build-script warnings.
        assert!(!is_cargo_build_script_warning(
            "src/main.rs:10:5: warning: unused variable `x`"
        ));
        assert!(!is_cargo_build_script_warning(
            "warning: unused import: `std::io`"
        ));
        assert!(!is_cargo_build_script_warning(
            "warning: 2 warnings emitted"
        ));
    }

    #[test]
    fn test_is_virtual_manifest_error_detection() {
        assert!(is_virtual_manifest_error(
            "Cargo.toml is a virtual manifest, but this command requires running against an actual package",
        ));
        assert!(!is_virtual_manifest_error("error: Found 3 warnings"));
        assert!(!is_virtual_manifest_error("a virtual manifest"));
    }

    /// Write a minimal, dependency-free binary crate whose `main.rs` is either
    /// rustfmt-clean or deliberately mangled.
    fn write_crate(dir: &Path, formatted: bool) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"substrate-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"substrate-fixture\"\npath = \"src/main.rs\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let main = if formatted {
            "fn main() {\n    println!(\"reviewed\");\n}\n"
        } else {
            "fn main(){let x=1;println!(\"stale{}\",x);}\n"
        };
        std::fs::write(dir.join("src/main.rs"), main).unwrap();
    }

    /// Write a virtual workspace manifest (no root package) with one member.
    fn write_virtual_workspace(dir: &Path) {
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"member\"]\n",
        )
        .unwrap();
        let member = dir.join("member");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"virtual-member\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(member.join("src/lib.rs"), "pub fn noop() {}\n").unwrap();
    }

    /// Turn `dir` into a git repository holding its current contents.
    fn init_repo_with_commit(dir: &Path) {
        use crate::git::cmd::git_cmd;

        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "prview@example.test"],
            vec!["config", "user.name", "prview test"],
            vec!["config", "commit.gpgsign", "false"],
        ] {
            let out = git_cmd()
                .args(&args)
                .current_dir(dir)
                .output()
                .expect("git command");
            assert!(out.status.success(), "git {args:?} failed");
        }
        commit_all(dir, "fixture");
    }

    /// Regression: the virtual-manifest pre-flight must actually fire.
    ///
    /// It read a `root_package` key that `cargo metadata --format-version 1`
    /// does not emit, so it was always false: every virtual workspace paid a
    /// full geiger run (minutes) only for cargo to refuse the manifest. The
    /// member directory is the control — a real package inside that same
    /// virtual workspace must still be scanned.
    #[tokio::test]
    async fn a_virtual_manifest_is_recognised_before_geiger_pays_for_it() {
        if which::which("cargo").is_err() {
            return;
        }

        let workspace = tempfile::tempdir().expect("workspace tempdir");
        write_virtual_workspace(workspace.path());
        assert!(
            cargo_metadata_is_virtual_manifest(workspace.path()).await,
            "a [workspace] root with no [package] has nothing for geiger to scan",
        );
        assert!(
            !cargo_metadata_is_virtual_manifest(&workspace.path().join("member")).await,
            "a member of a virtual workspace is a concrete package and must be scanned",
        );

        let package = tempfile::tempdir().expect("package tempdir");
        write_crate(package.path(), true);
        assert!(
            !cargo_metadata_is_virtual_manifest(package.path()).await,
            "a plain package must never be skipped as a virtual manifest",
        );
    }

    /// Regression: geiger's internal skips must still report their substrate.
    ///
    /// Both of them (the virtual-manifest pre-flight and the ten-minute
    /// timeout) happen AFTER a cargo command has read the reviewed snapshot,
    /// and both convert that into `Ok(Skipped)`. `execute_live_check`'s
    /// error-provenance fallback only covers the `Err` branch, so before the
    /// fix these rows reached PROVENANCE.json with null `cwd`, `target_sha`
    /// and `tree_state` — claiming nothing was scanned when the reviewed tree
    /// had just been read.
    #[tokio::test]
    async fn geiger_skipped_on_a_virtual_manifest_still_reports_its_substrate() {
        if which::which("cargo").is_err() {
            return;
        }

        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        write_crate(repo_root.path(), true);
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        write_virtual_workspace(scan_dir.path());
        // A real snapshot is a git worktree, so the substrate is classifiable —
        // the fixture has to be one too, or the assertion would only prove that
        // an unverifiable directory stays unverifiable.
        init_repo_with_commit(scan_dir.path());

        let mut config = create_test_config(true, false, false);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().to_path_buf());
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let result = CargoGeigerCheck.run(&config).await.expect("geiger run");
        if result.status != CheckStatus::Skipped {
            // `cargo metadata` could not classify the fixture (offline cargo
            // failure); nothing to assert about the skip's substrate.
            return;
        }

        let provenance = result
            .provenance
            .expect("a skip decided after reading the snapshot must carry its substrate");
        let scan_dir_name = scan_dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(
            provenance.cwd.contains(&scan_dir_name),
            "provenance cwd must name the directory cargo metadata read, got {}",
            provenance.cwd,
        );
        assert!(
            provenance.tree_state.is_some(),
            "the scanned substrate is knowable here, so it must be classified",
        );
        assert!(
            provenance.target_sha.is_some(),
            "the commit cargo metadata read is knowable here, so it must be recorded",
        );
        assert!(
            provenance.exit_code.is_none(),
            "geiger never ran, so no exit status may be claimed",
        );
        assert!(
            provenance.command.contains("metadata"),
            "the recorded command must be the one that read the tree, got {}",
            provenance.command,
        );
    }

    /// Regression: a cargo check must judge the REVIEWED snapshot, never the
    /// local checkout.
    ///
    /// With a `--pr`/`--remote` target, `repo_root` still holds whatever branch
    /// is checked out locally, so the pre-fix code ran build/clippy/test/fmt
    /// against a foreign tree and printed the result under the reviewed PR's
    /// name. The fixture makes the two directories disagree on purpose:
    /// `repo_root` is badly formatted and the scan dir is clean, so running in
    /// the wrong place does not merely show up in provenance — it flips the
    /// verdict.
    #[tokio::test]
    async fn test_cargo_check_runs_in_scan_dir_not_repo_root() {
        if which::which("cargo").is_err() {
            return;
        }

        // repo_root == the stale local checkout: `cargo fmt --check` complains.
        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        write_crate(repo_root.path(), false);

        // scan_dir == the reviewed target snapshot: formatting is clean.
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        write_crate(scan_dir.path(), true);

        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().to_path_buf());
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let result = RustfmtCheck.run(&config).await.expect("rustfmt run");
        if result.status == CheckStatus::Skipped {
            // rustfmt component missing — nothing to assert about the substrate.
            return;
        }

        assert_eq!(
            result.status,
            CheckStatus::Passed,
            "the cargo check must judge the reviewed snapshot's clean tree, not \
             repo_root's mangled one. Output: {}",
            result.output
        );

        // Provenance must name the directory the run actually used.
        let cwd = result.provenance.expect("provenance").cwd;
        let scan_dir_name = scan_dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(
            cwd.contains(&scan_dir_name),
            "provenance cwd must report the reviewed scan dir, got {cwd}",
        );
    }

    /// The reviewed snapshot is a throwaway temp dir, so its in-tree `target/`
    /// would force a full dependency rebuild on every run. `CARGO_TARGET_DIR`
    /// must therefore point at the per-repo shared build cache — outside both
    /// the snapshot and the operator's own tree.
    #[tokio::test]
    async fn test_cargo_run_uses_shared_build_cache_off_head() {
        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");

        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().to_path_buf());
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let run = plan_cargo_run(&config).await.expect("plan");

        assert_eq!(run.cwd, scan_dir.path());
        assert_eq!(
            run.env,
            vec![
                (
                    "CARGO_BUILD_JOBS".to_string(),
                    config.resource_plan.worker_limit.to_string()
                ),
                (
                    "CARGO_TARGET_DIR".to_string(),
                    config.cargo_build_cache_dir().display().to_string()
                )
            ],
            "cargo must build into the shared per-repo cache, not the snapshot",
        );
        let target_dir = config.cargo_build_cache_dir();
        assert!(
            !target_dir.starts_with(scan_dir.path()),
            "a build cache inside the throwaway snapshot caches nothing",
        );
        assert!(
            !target_dir.starts_with(repo_root.path()),
            "prview must not write into the operator's own tree",
        );
    }

    /// An ambient target-less local review is unchanged: the local cargo root,
    /// and no `CARGO_TARGET_DIR` redirect, so the operator's warm `target/` is
    /// used. The descendant job cap still applies.
    #[tokio::test]
    async fn test_cargo_run_local_target_is_unchanged() {
        let repo_root = tempfile::tempdir().expect("repo_root tempdir");

        let mut config = create_test_config(true, true, true);
        config.resource_plan.worker_limit = 1;
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().to_path_buf());
        // No scan_dir_override, and a non-git repo_root: plan_check_run resolves
        // back to the working tree — the ordinary local path.

        let run = plan_cargo_run(&config).await.expect("plan");

        assert_eq!(run.cwd, repo_root.path());
        assert_eq!(
            run.env,
            vec![("CARGO_BUILD_JOBS".to_string(), "1".to_string())]
        );
    }

    /// Commit everything in `root` under a fresh test identity.
    fn commit_all(root: &Path, message: &str) {
        use crate::git::cmd::git_cmd;

        for args in [
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", message, "--no-verify"],
        ] {
            let out = git_cmd()
                .args(&args)
                .current_dir(root)
                .output()
                .expect("git command");
            assert!(out.status.success(), "git {args:?} failed");
        }
    }

    fn repo_with_two_commits() -> (tempfile::TempDir, String) {
        repo_with_two_commits_containing(&[])
    }

    fn head_sha(root: &Path) -> String {
        use crate::git::cmd::git_cmd;

        String::from_utf8(
            git_cmd()
                .args(["rev-parse", "HEAD"])
                .current_dir(root)
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .expect("utf8")
        .trim()
        .to_string()
    }

    /// Two commits in a fresh repo, both carrying `manifests` (repo-relative
    /// paths, written as minimal `Cargo.toml`s); returns the temp dir and the
    /// FIRST commit, so a config targeting it is off-HEAD.
    fn repo_with_two_commits_containing(manifests: &[&str]) -> (tempfile::TempDir, String) {
        use crate::git::cmd::git_cmd;

        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let run_git = |args: &[&str]| {
            let out = git_cmd()
                .args(args)
                .current_dir(root)
                .output()
                .expect("git command");
            assert!(out.status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "prview@example.test"]);
        run_git(&["config", "user.name", "prview test"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        for manifest in manifests {
            let path = root.join(manifest);
            std::fs::create_dir_all(path.parent().expect("manifest parent")).unwrap();
            std::fs::write(path, "[package]\nname=\"x\"\nversion=\"0.0.0\"\n").unwrap();
        }
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "one"]);
        let first = String::from_utf8(
            git_cmd()
                .args(["rev-parse", "HEAD"])
                .current_dir(root)
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        std::fs::write(root.join("a.txt"), "two\n").unwrap();
        run_git(&["commit", "-qam", "two"]);
        (tmp, first)
    }

    /// A cargo root OUTSIDE the repository cannot be materialised from a
    /// snapshot of that repository. The pre-fix code silently ran cargo there
    /// anyway — scanning the operator's unrelated checkout and filing the result
    /// under the reviewed commit. No verdict beats a foreign tree's verdict.
    #[test]
    fn cargo_checks_skip_when_cargo_root_is_outside_the_repo() {
        let (repo, first) = repo_with_two_commits();
        let outside = tempfile::tempdir().expect("outside tempdir");
        std::fs::write(outside.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();

        let mut profile = test_rust_profile(true);
        profile.cargo_root = Some(outside.path().to_path_buf());
        let config = test_config_builder()
            .repo_root(repo.path())
            .profile(profile)
            .target(Some(&first))
            .run_lint(true)
            .run_tests(true)
            .build();

        assert!(
            unreachable_reviewed_cargo_root(&config).is_some(),
            "an external cargo root cannot host the reviewed commit",
        );
        for check in [
            &CargoCheck as &dyn Check,
            &ClippyCheck,
            &RustfmtCheck,
            &CargoTestCheck,
        ] {
            match check.check_eligibility(&config) {
                super::super::CheckEligibility::Skip(reason) => assert!(
                    reason.contains("outside the repo"),
                    "{} skip reason must name the unreachable root, got: {reason}",
                    check.name()
                ),
                super::super::CheckEligibility::Run => panic!(
                    "{} must not run against a tree the review does not describe",
                    check.name()
                ),
            }
        }
    }

    /// An in-repo cargo root keeps running off-HEAD — the skip above must be
    /// narrow, not a blanket disable of cargo checks in `--pr` mode.
    #[test]
    fn cargo_checks_still_run_off_head_for_an_in_repo_cargo_root() {
        let (repo, first) = repo_with_two_commits_containing(&["crates/core/Cargo.toml"]);
        let mut profile = test_rust_profile(true);
        profile.cargo_root = Some(repo.path().join("crates/core"));
        let config = test_config_builder()
            .repo_root(repo.path())
            .profile(profile)
            .target(Some(&first))
            .build();

        assert!(unreachable_reviewed_cargo_root(&config).is_none());
        assert!(missing_reviewed_cargo_manifest(&config).is_none());
        assert_eq!(
            CargoCheck.check_eligibility(&config),
            super::super::CheckEligibility::Run
        );
    }

    /// The local checkout is Rust, the reviewed commit is not: the branch under
    /// review dropped its last `Cargo.toml`. Eligibility read the LOCAL profile,
    /// so every cargo gate ran anyway and reported cargo's "could not find
    /// Cargo.toml" as the reviewed commit's verdict — a manufactured failure
    /// against a target that is simply not a cargo project.
    #[test]
    fn cargo_checks_skip_when_the_reviewed_commit_has_no_manifest() {
        // First commit: no manifest anywhere. Second (HEAD): the local Rust tree.
        let (repo, first) = repo_with_two_commits_containing(&[]);
        std::fs::create_dir_all(repo.path().join("crates/core")).unwrap();
        std::fs::write(repo.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        commit_all(repo.path(), "add cargo");

        let config = test_config_builder()
            .repo_root(repo.path())
            .profile(test_rust_profile(true))
            .target(Some(&first))
            .run_lint(true)
            .run_tests(true)
            .build();

        for check in [
            &CargoCheck as &dyn Check,
            &ClippyCheck,
            &RustfmtCheck,
            &CargoTestCheck,
        ] {
            match check.check_eligibility(&config) {
                super::super::CheckEligibility::Skip(reason) => assert!(
                    reason.contains("no Cargo.toml"),
                    "{} skip reason must name the missing manifest, got: {reason}",
                    check.name()
                ),
                super::super::CheckEligibility::Run => panic!(
                    "{} must not report a missing manifest as the reviewed commit's verdict",
                    check.name()
                ),
            }
        }
    }

    /// The reviewed commit may have moved the crate somewhere else entirely
    /// (root workspace pushed into `backend/`). Neither the mapped path nor the
    /// snapshot root has a manifest then, so the run had nowhere to go: the
    /// commit IS a cargo project, and reporting "not a cargo project" is as
    /// false as the missing-manifest failure that reporting replaced.
    #[test]
    fn a_cargo_root_moved_to_another_directory_is_rediscovered() {
        // Target commit: the only manifest lives in `backend/`.
        let (repo, target) = repo_with_two_commits_containing(&["backend/Cargo.toml"]);
        // HEAD (the local checkout): the crate is back at the repo root.
        std::fs::remove_file(repo.path().join("backend/Cargo.toml")).unwrap();
        std::fs::write(
            repo.path().join("Cargo.toml"),
            "[package]\nname=\"x\"\nversion=\"0.0.0\"\n",
        )
        .unwrap();
        commit_all(repo.path(), "move the crate back to the root");

        let config = test_config_builder()
            .repo_root(repo.path())
            .profile(test_rust_profile(true))
            .target(Some(&target))
            .build();

        assert!(
            missing_reviewed_cargo_manifest(&config).is_none(),
            "the reviewed commit is a cargo project — just not where it used to be",
        );
        assert_eq!(
            resolve_reviewed_cargo_root(&config),
            ReviewedCargoRoot::Resolved("backend".to_string()),
            "the run must go where the reviewed manifest actually is",
        );
        assert_eq!(
            CargoCheck.check_eligibility(&config),
            super::super::CheckEligibility::Run
        );
    }

    /// "Exactly one manifest is left" says nothing about whose it is. A commit
    /// that DELETES the Rust project while keeping an example crate within reach
    /// ran every cargo gate against the example and filed its green verdict for
    /// a project the reviewed commit no longer contains — a commit that, checked
    /// out normally, would not be detected as a Rust project at all.
    #[test]
    fn an_unrelated_lone_manifest_is_not_the_moved_crate() {
        // Target commit: the configured crate is gone, a demo crate remains.
        let (repo, target) = repo_with_two_commits_containing(&["examples/demo/Cargo.toml"]);
        // HEAD (the local checkout): the project this review is configured for.
        std::fs::write(
            repo.path().join("Cargo.toml"),
            "[package]\nname=\"app\"\nversion=\"0.0.0\"\n",
        )
        .unwrap();
        commit_all(repo.path(), "the project the review is about");

        let config = test_config_builder()
            .repo_root(repo.path())
            .profile(test_rust_profile(true))
            .target(Some(&target))
            .build();

        let reason = missing_reviewed_cargo_manifest(&config)
            .expect("an unrelated crate must not stand in for a deleted project");
        assert!(
            reason.contains("examples/demo") && reason.contains("`x`") && reason.contains("`app`"),
            "the skip reason must name the crate it found and the one it wanted: {reason}",
        );
    }

    /// A virtual workspace root defines no crate, so package names cannot
    /// identify it — its member list does. Moving one must keep working, or the
    /// evidence requirement would turn a legitimate layout into a permanent skip.
    #[test]
    fn a_moved_workspace_root_is_identified_by_its_members() {
        let workspace = "[workspace]\nmembers=[\"core\"]\nresolver=\"2\"\n";
        let (repo, _first) = repo_with_two_commits();
        let root = repo.path();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("backend/Cargo.toml"), workspace).unwrap();
        commit_all(root, "workspace root moved into backend");
        let target = head_sha(root);
        // HEAD (the local checkout): the same workspace, back at the repo root.
        std::fs::remove_file(root.join("backend/Cargo.toml")).unwrap();
        std::fs::write(root.join("Cargo.toml"), workspace).unwrap();
        commit_all(root, "workspace root back at the top");

        let config = test_config_builder()
            .repo_root(root)
            .profile(test_rust_profile(true))
            .target(Some(&target))
            .build();

        assert_eq!(
            resolve_reviewed_cargo_root(&config),
            ReviewedCargoRoot::Resolved("backend".to_string()),
            "the same workspace one level down is still the project under review",
        );
    }

    /// The lockfile proof withholds itself on a `true` here, so the answer must
    /// be the plan's own resolution: relocated for the moved commit, not for a
    /// commit that keeps the manifest where the configured root maps to.
    #[test]
    fn a_relocated_cargo_root_is_reported_for_the_moved_commit_only() {
        let workspace = "[workspace]\nmembers=[\"core\"]\nresolver=\"2\"\n";
        let (repo, _first) = repo_with_two_commits();
        let root = repo.path();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("backend/Cargo.toml"), workspace).unwrap();
        commit_all(root, "workspace root moved into backend");
        let moved = head_sha(root);
        std::fs::remove_file(root.join("backend/Cargo.toml")).unwrap();
        std::fs::write(root.join("Cargo.toml"), workspace).unwrap();
        commit_all(root, "workspace root back at the top");
        let stayed = head_sha(root);

        let config = test_config_builder()
            .repo_root(root)
            .profile(test_rust_profile(true))
            .target(Some(&moved))
            .build();

        assert!(reviewed_cargo_root_relocated(&config, &moved));
        assert!(
            !reviewed_cargo_root_relocated(&config, &stayed),
            "a manifest still at the configured root is no relocation",
        );
    }

    /// Discovery only helps when it has ONE answer. A tree with several
    /// candidate roots and no manifest where the run was aimed cannot be
    /// resolved by guessing which crate the review is about.
    #[test]
    fn an_ambiguous_moved_cargo_root_is_not_guessed() {
        let (repo, target) =
            repo_with_two_commits_containing(&["backend/Cargo.toml", "frontend/Cargo.toml"]);
        let config = test_config_builder()
            .repo_root(repo.path())
            .profile(test_rust_profile(true))
            .target(Some(&target))
            .build();

        let reason = missing_reviewed_cargo_manifest(&config).expect("ambiguity must not run");
        assert!(
            reason.contains("backend") && reason.contains("frontend"),
            "the skip reason must name what it could not choose between: {reason}",
        );
    }

    /// The reviewed commit can turn an in-repo cargo root into a symlink
    /// pointing outside the repository. The lexical component check accepts it
    /// (no `..` in the path), and following it runs cargo on the operator's
    /// unrelated tree while the verdict is cached under the reviewed commit —
    /// the external-root hole, reopened by a target-controlled symlink.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_cargo_root_never_escapes_the_snapshot() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        write_crate(scan_dir.path(), true);
        std::os::unix::fs::symlink(outside.path(), scan_dir.path().join("backend")).unwrap();

        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        write_crate(&repo_root.path().join("backend"), true);

        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().join("backend"));
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let cwd = match plan_cargo_run(&config).await {
            Ok(run) => run.cwd,
            // Refusing outright is equally honest — what must never happen is a
            // verdict earned outside the reviewed tree.
            Err(err) => {
                assert!(
                    err.to_string().contains("outside"),
                    "unexpected error: {err}"
                );
                return;
            }
        };
        let inside = cwd
            .canonicalize()
            .expect("cwd")
            .starts_with(scan_dir.path().canonicalize().expect("scan_dir"));
        assert!(
            inside,
            "cargo must not follow a symlink out of the reviewed tree, got {}",
            cwd.display(),
        );
    }

    /// Cargo follows a symlinked `Cargo.lock` even under `--locked`, so a
    /// reviewed commit tracking its lock as a link to an external file had the
    /// whole dependency graph resolved from another project's pins — under this
    /// commit's cache key and a `snapshot` provenance row.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_symlinked_lockfile_never_escapes_the_snapshot() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        std::fs::write(outside.path().join("Cargo.lock"), "version = 4\n").unwrap();
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        write_crate(scan_dir.path(), true);
        std::os::unix::fs::symlink(
            outside.path().join("Cargo.lock"),
            scan_dir.path().join("Cargo.lock"),
        )
        .unwrap();

        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        write_crate(repo_root.path(), true);
        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let Err(err) = plan_cargo_run(&config).await else {
            panic!("a lockfile pointing out of the reviewed tree must not pin this run");
        };
        let err = err.to_string();
        assert!(
            err.contains("Cargo.lock") && err.contains("outside the reviewed snapshot"),
            "the refusal must name the escaping lockfile: {err}",
        );
    }

    /// The root and its manifest being contained says nothing about what that
    /// manifest DECLARES. An absolute `path` dependency (or one that climbs out
    /// of the snapshot) has cargo compile a directory the reviewed commit does
    /// not contain, while provenance reports a `snapshot` scan and the verdict is
    /// cached under the reviewed commit.
    #[tokio::test]

    async fn a_path_dependency_outside_the_snapshot_is_refused() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        write_crate(scan_dir.path(), true);
        std::fs::write(
            scan_dir.path().join("Cargo.toml"),
            format!(
                "[package]\nname=\"x\"\nversion=\"0.0.0\"\n\n[dependencies]\n\
                 foreign = {{ path = \"{}\" }}\n",
                outside.path().display(),
            ),
        )
        .unwrap();

        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        write_crate(repo_root.path(), true);
        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let Err(err) = plan_cargo_run(&config).await else {
            panic!("a dependency outside the reviewed tree must not be compiled as its own");
        };
        let err = err.to_string();
        assert!(
            err.contains("outside the reviewed snapshot") && err.contains("foreign"),
            "the refusal must name the escaping dependency: {err}",
        );
    }

    /// `cargo check` at a workspace root builds its MEMBERS, and a member
    /// declares its own dependencies. Reading only the root manifest left a
    /// member free to point cargo at an absolute path outside the snapshot,
    /// under an exact `snapshot` provenance row.
    #[tokio::test]

    async fn a_member_path_dependency_outside_the_snapshot_is_refused() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        std::fs::create_dir_all(scan_dir.path().join("crates/member/src")).unwrap();
        std::fs::write(scan_dir.path().join("crates/member/src/lib.rs"), "").unwrap();
        std::fs::write(
            scan_dir.path().join("Cargo.toml"),
            "[workspace]\nmembers=[\"crates/member\"]\nresolver=\"2\"\n",
        )
        .unwrap();
        std::fs::write(
            scan_dir.path().join("crates/member/Cargo.toml"),
            format!(
                "[package]\nname=\"member\"\nversion=\"0.0.0\"\n\n[dependencies]\n\
                 foreign = {{ path = \"{}\" }}\n",
                outside.path().display(),
            ),
        )
        .unwrap();

        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        write_crate(repo_root.path(), true);
        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let Err(err) = plan_cargo_run(&config).await else {
            panic!("a member may not point the workspace build at a foreign directory");
        };
        let err = err.to_string();
        assert!(
            err.contains("crates/member") && err.contains("outside the reviewed snapshot"),
            "the refusal must name the member manifest that declares it: {err}",
        );
    }

    /// A snapshot workspace whose manifests are under test: each member a
    /// library crate whose manifest carries the given dependencies.
    fn snapshot_workspace(
        members: &[(&str, &str)],
        root_manifest: &str,
    ) -> (tempfile::TempDir, tempfile::TempDir, Config) {
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        for (member, deps) in members {
            let dir = scan_dir.path().join(member);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("src/lib.rs"), "").unwrap();
            let name = member.rsplit('/').next().unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname=\"{name}\"\nversion=\"0.0.0\"\n\n[dependencies]\n{deps}"),
            )
            .unwrap();
        }
        std::fs::write(scan_dir.path().join("Cargo.toml"), root_manifest).unwrap();
        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        write_crate(repo_root.path(), true);
        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());
        (scan_dir, repo_root, config)
    }

    /// `--workspace` builds every member cargo reports, however deep. A member
    /// four levels down was past the old fixed-depth walk, so its escaping
    /// dependency was compiled under the reviewed commit's provenance.
    #[tokio::test]
    async fn a_deep_member_path_dependency_outside_the_snapshot_is_refused() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let foreign = format!("foreign = {{ path = \"{}\" }}\n", outside.path().display());
        let (_scan_dir, _repo_root, config) = snapshot_workspace(
            &[("a/b/c/deep", &foreign)],
            "[workspace]\nmembers=[\"a/b/c/*\"]\nresolver=\"2\"\n",
        );
        let Err(err) = plan_cargo_run(&config).await else {
            panic!("a deep member may not point the workspace build at a foreign directory");
        };
        let err = err.to_string();
        assert!(
            err.contains("a/b/c/deep") && err.contains("outside the reviewed snapshot"),
            "the refusal must name the member manifest that declares it: {err}",
        );
    }

    #[tokio::test]
    async fn a_large_manifest_is_reviewed_even_when_its_cache_key_is_skipped() {
        let manifest = format!(
            "[package]\nname=\"big\"\nversion=\"0.0.0\"\n#{}\n",
            "x".repeat(cache::MAX_CARGO_INPUT_BYTES as usize),
        );
        let (scan_dir, _repo_root, config) = snapshot_workspace(&[], &manifest);
        std::fs::create_dir_all(scan_dir.path().join("src")).unwrap();
        std::fs::write(scan_dir.path().join("src/lib.rs"), "").unwrap();
        assert!(cache::checked_rust_hash(scan_dir.path(), |_, _| Some(())).is_none());
        plan_cargo_run(&config)
            .await
            .expect("regular manifest is valid");
    }

    #[tokio::test]
    async fn an_oversized_root_manifest_cannot_hide_a_foreign_member_dependency() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let foreign = format!("foreign = {{ path = \"{}\" }}\n", outside.path().display());
        let root_manifest = format!(
            "[package]\nname=\"root\"\nversion=\"0.0.0\"\n[workspace]\nmembers=[\"crates/member\"]\nresolver=\"2\"\n#{}\n",
            "x".repeat(MAX_CARGO_CONFIG_BYTES as usize),
        );
        let (scan_dir, _repo_root, config) =
            snapshot_workspace(&[("crates/member", &foreign)], &root_manifest);
        std::fs::create_dir_all(scan_dir.path().join("src")).unwrap();
        std::fs::write(scan_dir.path().join("src/lib.rs"), "").unwrap();
        let Err(error) = plan_cargo_run(&config).await else {
            panic!("a bounded manifest read cannot silently bypass member containment");
        };
        assert!(
            error.to_string().contains("outside the reviewed snapshot"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_configured_member_cannot_inherit_a_foreign_workspace_dependency() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let root_manifest = format!(
            "[workspace]\nmembers=[\"crates/member\"]\nresolver=\"2\"\n[workspace.dependencies]\nforeign={{package=\"substrate-fixture\",path=\"{}\"}}\n",
            outside.path().display(),
        );
        let (scan_dir, repo_root, mut config) = snapshot_workspace(
            &[("crates/member", "foreign.workspace = true\n")],
            &root_manifest,
        );
        config.profile.cargo_root = Some(repo_root.path().join("crates/member"));
        assert!(scan_dir.path().join("crates/member/Cargo.toml").is_file());
        let Err(error) = plan_cargo_run(&config).await else {
            panic!("a configured member must not bypass its enclosing workspace manifest");
        };
        assert!(
            error.to_string().contains("outside the reviewed snapshot"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_excluded_legacy_build_dependency_cannot_hide_a_foreign_dependency() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let foreign = format!(
            "foreign = {{ package = \"substrate-fixture\", path = \"{}\" }}\n",
            outside.path().display(),
        );
        let (scan_dir, _repo_root, config) = snapshot_workspace(
            &[("app", ""), ("vendor/helper", &foreign)],
            "[workspace]\nmembers=[\"app\"]\nexclude=[\"vendor/helper\"]\nresolver=\"2\"\n",
        );
        std::fs::write(
            scan_dir.path().join("app/Cargo.toml"),
            "[package]\nname=\"app\"\nversion=\"0.0.0\"\nedition=\"2021\"\n[build_dependencies]\nhelper={path=\"../vendor/helper\"}\n",
        ).unwrap();
        std::fs::write(scan_dir.path().join("app/build.rs"), "fn main() {}\n").unwrap();
        let Err(error) = plan_cargo_run(&config).await else {
            panic!("a build dependency outside the member list still contributes source");
        };
        let error = error.to_string();
        assert!(
            error.contains("vendor/helper")
                && error.contains("foreign")
                && error.contains("outside the reviewed snapshot"),
            "{error}"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_configured_member_cannot_use_an_external_workspace_lockfile() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        let foreign_lock = outside.path().join("Cargo.lock");
        std::fs::write(&foreign_lock, "version = 4\n").unwrap();
        let (scan_dir, repo_root, mut config) = snapshot_workspace(
            &[("crates/member", "")],
            "[workspace]\nmembers=[\"crates/member\"]\nresolver=\"2\"\n",
        );
        std::os::unix::fs::symlink(&foreign_lock, scan_dir.path().join("Cargo.lock")).unwrap();
        config.profile.cargo_root = Some(repo_root.path().join("crates/member"));
        let Err(error) = plan_cargo_run(&config).await else {
            panic!("the effective workspace lockfile must be contained too");
        };
        let error = error.to_string();
        assert!(
            error.contains("Cargo.lock") && error.contains("outside the reviewed snapshot"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_excluded_standalone_cargo_root_does_not_inherit_the_outer_workspace() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let root_manifest = format!(
            "[workspace]\nmembers=[\"app\"]\nexclude=[\"tools/demo\"]\nresolver=\"2\"\n[workspace.dependencies]\nforeign={{package=\"substrate-fixture\",path=\"{}\"}}\n",
            outside.path().display(),
        );
        let (scan_dir, repo_root, mut config) = snapshot_workspace(
            &[("app", "foreign.workspace=true\n"), ("tools/demo", "")],
            &root_manifest,
        );
        config.profile.cargo_root = Some(repo_root.path().join("tools/demo"));
        let run = plan_cargo_run(&config)
            .await
            .expect("Cargo reports demo as an independent workspace");
        assert_eq!(run.cwd, scan_dir.path().join("tools/demo"));
    }

    #[tokio::test]
    async fn a_path_dependency_can_inherit_from_its_own_workspace() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let (scan_dir, _repo_root, config) = snapshot_workspace(
            &[
                ("app", "member={path=\"../vendor/isolated/member\"}\n"),
                ("vendor/isolated/member", "foreign.workspace=true\n"),
            ],
            "[workspace]\nmembers=[\"app\"]\nexclude=[\"vendor/isolated\",\"vendor/isolated/member\"]\nresolver=\"2\"\n",
        );
        std::fs::write(
            scan_dir.path().join("vendor/isolated/Cargo.toml"),
            format!(
                "[workspace]\nmembers=[\"member\"]\nresolver=\"2\"\n[workspace.dependencies]\nforeign={{package=\"substrate-fixture\",path=\"{}\"}}\n",
                outside.path().display(),
            ),
        ).unwrap();
        let Err(error) = plan_cargo_run(&config).await else {
            panic!("the path dependency inherits foreign source from its own workspace");
        };
        let error = error.to_string();
        assert!(
            error.contains("vendor/isolated/Cargo.toml")
                && error.contains("foreign")
                && error.contains("outside the reviewed snapshot"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn workspace_metadata_is_shared_only_for_the_same_root_and_run() {
        use crate::checks::scope::{read_cargo_workspace, with_cargo_workspace_cache};
        let (first, _, _) = snapshot_workspace(
            &[("member", "")],
            "[workspace]\nmembers=[\"member\"]\nresolver=\"2\"\n",
        );
        let (second, _, _) = snapshot_workspace(
            &[("member", ""), ("other", "")],
            "[workspace]\nmembers=[\"member\",\"other\"]\nresolver=\"2\"\n",
        );
        with_cargo_workspace_cache(async {
            let original = read_cargo_workspace(first.path()).await.unwrap();
            assert_eq!(original.member_count(), 1);
            let other = read_cargo_workspace(second.path()).await.unwrap();
            assert_eq!(other.member_count(), 2);
            std::fs::write(
                first.path().join("Cargo.toml"),
                "[workspace]\nmembers=[\"missing\"]\n",
            )
            .unwrap();
            assert_eq!(read_cargo_workspace(first.path()).await.unwrap(), original);
        })
        .await;
        with_cargo_workspace_cache(async {
            assert!(read_cargo_workspace(first.path()).await.is_err());
            std::fs::write(
                first.path().join("Cargo.toml"),
                "[workspace]\nmembers=[\"member\"]\nresolver=\"2\"\n",
            )
            .unwrap();
            assert!(read_cargo_workspace(first.path()).await.is_err());
        })
        .await;
        assert_eq!(
            read_cargo_workspace(first.path())
                .await
                .unwrap()
                .member_count(),
            1
        );
    }

    /// A path dependency is compiled too: what it declares is held to the same
    /// rule, however deep it sits in the snapshot.
    #[tokio::test]
    async fn a_path_dependency_of_a_path_dependency_outside_the_snapshot_is_refused() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let foreign = format!("foreign = {{ path = \"{}\" }}\n", outside.path().display());
        let (scan_dir, _repo_root, config) = snapshot_workspace(
            &[("vendor/x/y/inner", &foreign)],
            "[package]\nname=\"x\"\nversion=\"0.0.0\"\n\n[dependencies]\n\
             inner = { path = \"vendor/x/y/inner\" }\n",
        );
        std::fs::create_dir_all(scan_dir.path().join("src")).unwrap();
        std::fs::write(scan_dir.path().join("src/lib.rs"), "").unwrap();
        let Err(err) = plan_cargo_run(&config).await else {
            panic!("a dependency's escaping dependency must not be compiled as reviewed source");
        };
        let err = err.to_string();
        assert!(
            err.contains("foreign") && err.contains("outside the reviewed snapshot"),
            "{err}",
        );
    }

    /// When cargo cannot say which members it would build, nothing vouches that
    /// they stay in the snapshot: the run is refused, never passed.
    #[tokio::test]
    async fn unestablished_workspace_members_refuse_the_snapshot_run() {
        let (_scan_dir, _repo_root, config) =
            snapshot_workspace(&[], "[workspace]\nmembers=[\"missing\"]\nresolver=\"2\"\n");
        let Err(err) = plan_cargo_run(&config).await else {
            panic!("a workspace whose members cannot be read must not be built as reviewed");
        };
        assert!(
            err.to_string().contains("could not be established"),
            "{err}"
        );
    }

    /// The members are read without a resolve: a workspace with a registry
    /// dependency and no `Cargo.lock` plans exactly as before, offline.
    #[tokio::test]
    async fn a_workspace_without_a_lockfile_still_plans() {
        let (scan_dir, _repo_root, config) = snapshot_workspace(
            &[
                ("crates/core", "serde = \"1\"\n"),
                ("crates/app", "core = { path = \"../core\" }\n"),
            ],
            "[workspace]\nmembers=[\"crates/*\"]\nresolver=\"2\"\n",
        );
        assert!(!scan_dir.path().join("Cargo.lock").exists());
        assert_eq!(
            plan_cargo_run(&config)
                .await
                .expect("an in-tree workspace without a lockfile is not an escape")
                .cwd,
            scan_dir.path(),
        );
    }

    /// The everyday case must survive: a workspace member depending on a sibling
    /// by relative path stays inside the snapshot and still runs.
    #[tokio::test]

    async fn a_path_dependency_inside_the_snapshot_still_runs() {
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        write_crate(&scan_dir.path().join("sibling"), true);
        write_crate(scan_dir.path(), true);
        std::fs::write(
            scan_dir.path().join("Cargo.toml"),
            "[package]\nname=\"x\"\nversion=\"0.0.0\"\n\n[dependencies]\n\
             sibling = { path = \"sibling\" }\n",
        )
        .unwrap();

        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        write_crate(repo_root.path(), true);
        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        assert_eq!(
            plan_cargo_run(&config)
                .await
                .expect("an in-tree dependency is not an escape")
                .cwd,
            scan_dir.path(),
        );
    }

    /// A directory symlink is not the only escape the reviewed commit controls.
    /// It can keep the expected cargo root and replace `Cargo.toml` ITSELF with a
    /// link to an external manifest: the tree lookup finds an entry (git stores a
    /// symlink as a blob), and cargo then builds whatever that manifest points
    /// at, under the reviewed commit's cache key.
    #[test]
    #[cfg(unix)]
    fn a_symlinked_reviewed_manifest_is_not_a_cargo_project() {
        use crate::git::cmd::git_cmd;

        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);

        let (repo, _first) = repo_with_two_commits();
        let root = repo.path();
        std::os::unix::fs::symlink(outside.path().join("Cargo.toml"), root.join("Cargo.toml"))
            .expect("symlink");
        commit_all(root, "manifest replaced by a link");
        let target = String::from_utf8(
            git_cmd()
                .args(["rev-parse", "HEAD"])
                .current_dir(root)
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .expect("utf8")
        .trim()
        .to_string();
        // Move HEAD past the reviewed commit so the review is off-HEAD.
        std::fs::write(root.join("later.txt"), "after\n").expect("write");
        commit_all(root, "after");

        let config = test_config_builder()
            .repo_root(root)
            .profile(test_rust_profile(true))
            .target(Some(&target))
            .build();

        let reason = missing_reviewed_cargo_manifest(&config)
            .expect("a manifest that is a link out of the tree must not resolve to a project");
        assert!(
            reason.contains("not a cargo project"),
            "the skip must say the reviewed commit carries no manifest: {reason}",
        );
    }

    /// The same refusal on materialised bytes, for the paths the tree guard does
    /// not cover: the cargo root itself stays inside the snapshot, so only
    /// resolving the manifest catches the escape.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_symlinked_manifest_inside_the_snapshot_is_still_refused() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);

        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        std::fs::create_dir_all(scan_dir.path().join("src")).expect("src");
        std::fs::write(scan_dir.path().join("src/main.rs"), "fn main() {}\n").expect("main");
        std::os::unix::fs::symlink(
            outside.path().join("Cargo.toml"),
            scan_dir.path().join("Cargo.toml"),
        )
        .expect("symlink");

        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        write_crate(repo_root.path(), true);

        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().to_path_buf());
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let Err(err) = plan_cargo_run(&config).await else {
            panic!("a manifest resolving outside the snapshot must not be built");
        };
        assert!(
            err.to_string().contains("outside the reviewed snapshot"),
            "unexpected error: {err}",
        );
    }

    /// A LOCAL review reaches none of the reviewed-tree guards: `plan_cargo_run`
    /// returns before them. A checkout tracking `Cargo.toml` as a link to an
    /// external manifest therefore had cargo build a foreign project while
    /// provenance recorded the cwd as the local checkout.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_local_manifest_link_out_of_the_root_is_refused() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);

        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        std::fs::create_dir_all(repo_root.path().join("src")).expect("src");
        std::fs::write(repo_root.path().join("src/main.rs"), "fn main() {}\n").expect("main");
        std::os::unix::fs::symlink(
            outside.path().join("Cargo.toml"),
            repo_root.path().join("Cargo.toml"),
        )
        .expect("symlink");

        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().to_path_buf());

        let Err(err) = plan_cargo_run(&config).await else {
            panic!("a local manifest resolving outside its root must not be built");
        };
        assert!(
            err.to_string().contains("outside the cargo root"),
            "unexpected error: {err}",
        );
    }

    /// The guard must not refuse an ordinary local project, nor an externally
    /// configured `cargo_root` whose own manifest sits inside it — that is a
    /// legitimate local setup, recorded as a `foreign` substrate.
    #[tokio::test]
    async fn a_local_manifest_inside_its_root_is_accepted() {
        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        write_crate(repo_root.path(), true);
        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().to_path_buf());
        assert_eq!(
            plan_cargo_run(&config).await.expect("plan").cwd,
            repo_root.path()
        );

        let external = tempfile::tempdir().expect("external tempdir");
        write_crate(external.path(), true);
        config.profile.cargo_root = Some(external.path().to_path_buf());
        assert_eq!(
            plan_cargo_run(&config).await.expect("plan").cwd,
            external.path()
        );
    }

    /// A member root that the reviewed commit does not have still counts as a
    /// cargo project when the commit carries a workspace manifest at its root:
    /// that is exactly the fallback `reviewed_cargo_root` performs.
    #[test]
    fn a_moved_cargo_root_is_still_a_cargo_project() {
        let (repo, first) = repo_with_two_commits_containing(&["Cargo.toml"]);
        let mut profile = test_rust_profile(true);
        profile.cargo_root = Some(repo.path().join("backend"));
        let config = test_config_builder()
            .repo_root(repo.path())
            .profile(profile)
            .target(Some(&first))
            .build();

        assert!(
            missing_reviewed_cargo_manifest(&config).is_none(),
            "the snapshot root carries a manifest, so the run has somewhere to go",
        );
    }

    /// The same commit checked from the workspace root and from a configured
    /// member produces different results, so the cargo root must travel in the
    /// cache key beside the commit. Keying on the commit alone let a later run
    /// serve the other root's verdict.
    #[test]
    fn reviewed_substrate_key_discriminates_the_cargo_root() {
        let repo_root = Path::new("/repo");
        let commit = "abc123";

        let root_key = reviewed_substrate_key_for(commit, repo_root, repo_root).expect("root key");
        let member_key =
            reviewed_substrate_key_for(commit, Path::new("/repo/crates/core"), repo_root)
                .expect("member key");

        assert_ne!(
            root_key, member_key,
            "workspace root and member must not share one reviewed-substrate key",
        );
        assert!(root_key.contains(commit) && member_key.contains(commit));
        assert_eq!(
            member_key,
            format!(
                "commit-{commit}-root-{}-guard-v3",
                cache::key_token("crates/core")
            ),
            "the member key must name exactly its own root",
        );
        assert!(
            root_key.ends_with("-root-self-guard-v3"),
            "the repo root must be named, not hashed away: {root_key}",
        );
        // Two different roots must never collide onto one key.
        assert_ne!(
            reviewed_substrate_key_for(commit, Path::new("/repo/crates/core"), repo_root),
            reviewed_substrate_key_for(commit, Path::new("/repo/crates/cli"), repo_root),
        );
        // A relative `.` root is the repo root itself — same substrate, same key.
        assert_eq!(
            reviewed_substrate_key_for(commit, Path::new("."), repo_root),
            Some(root_key),
        );
    }

    /// A cache key is a FILE NAME. `crates/core` used to travel into it
    /// verbatim, so the key named a file inside a directory `Cache::set` never
    /// creates: every write failed silently and the most expensive checks in the
    /// tool recomputed on every single review of a workspace member.
    #[test]
    fn reviewed_substrate_key_is_usable_as_a_file_name() {
        let key = reviewed_substrate_key_for(
            "abc123",
            Path::new("/repo/crates/core"),
            Path::new("/repo"),
        )
        .expect("member key");
        assert!(
            !key.contains('/') && !key.contains('\\') && !key.contains(':'),
            "a cache key must be a single path component, got: {key}",
        );

        // End to end: the key a nested root produces must survive a real cache
        // round-trip, which is what the embedded separator broke.
        let dir = tempfile::tempdir().expect("cache tempdir");
        let cache = crate::cache::Cache::with_dir(dir.path().to_path_buf(), true);
        cache
            .set("Clippy", &key, "passed", Some("out"), None)
            .expect("a nested-root key must be storable");
        assert_eq!(
            cache.get("Clippy", &key).expect("cache hit").status,
            "passed",
        );
    }

    /// The ambient check and Clippy keys follow every member manifest a
    /// `--workspace` build reads, and a member outside the cargo root, which
    /// the fingerprint cannot see, leaves no key at all.
    #[test]
    fn ambient_workspace_keys_follow_member_manifests() {
        let repo_root = tempfile::tempdir().expect("repo tempdir");
        write_crate(repo_root.path(), true);
        let root_manifest = std::fs::read_to_string(repo_root.path().join("Cargo.toml")).unwrap();
        std::fs::write(
            repo_root.path().join("Cargo.toml"),
            format!("{root_manifest}\n[workspace]\nmembers = [\"crates/member\"]\n"),
        )
        .unwrap();
        write_crate(&repo_root.path().join("crates/member"), true);

        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().to_path_buf());
        let keys = |config: &Config| (CargoCheck.cache_key(config), ClippyCheck.cache_key(config));
        let before = keys(&config);
        assert!(before.0.is_some() && before.1.is_some());
        let member = repo_root.path().join("crates/member/Cargo.toml");
        let manifest = std::fs::read_to_string(&member).unwrap();
        std::fs::write(&member, format!("{manifest}\n[features]\ndefault = []\n")).unwrap();
        let after = keys(&config);
        assert_ne!(
            before.0, after.0,
            "a member manifest change invalidates check"
        );
        assert_ne!(
            before.1, after.1,
            "a member manifest change invalidates Clippy"
        );

        std::fs::write(
            repo_root.path().join("Cargo.toml"),
            format!("{root_manifest}\n[workspace]\nmembers = [\"../elsewhere\"]\n"),
        )
        .unwrap();
        assert_eq!(keys(&config), (None, None));
    }

    #[test]
    fn ambient_legacy_dependency_sections_cannot_replay_foreign_source() {
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_crate(outside.path(), true);
        let root = tempfile::tempdir().expect("cargo root");
        write_crate(root.path(), true);
        let manifest = root.path().join("Cargo.toml");
        let base = std::fs::read_to_string(&manifest).unwrap();
        let config = config_with_cargo_root(root.path(), root.path(), true);
        for section in [
            "build_dependencies",
            "dev_dependencies",
            "target.'cfg(unix)'.dev_dependencies",
        ] {
            std::fs::write(
                &manifest,
                format!(
                    "{base}\n[{section}]\nforeign={{package=\"substrate-fixture\",path=\"{}\"}}\n",
                    outside.path().display()
                ),
            )
            .unwrap();
            assert_eq!(CargoCheck.cache_key(&config), None, "{section}");
            assert_eq!(ClippyCheck.cache_key(&config), None, "{section}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn ambient_cache_refuses_nonregular_manifest_without_blocking() {
        const CHILD_ROOT: &str = "PRVIEW_TEST_FIFO_CACHE_ROOT";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            let config = config_with_cargo_root(&root, &root, true);
            assert_eq!(CargoCheck.cache_key(&config), None);
            assert_eq!(ClippyCheck.cache_key(&config), None);
            return;
        }
        let root = tempfile::tempdir().unwrap();
        write_crate(root.path(), true);
        let fixtures = root.path().join("fixtures");
        std::fs::create_dir(&fixtures).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(fixtures.join("Cargo.toml"))
                .status()
                .unwrap()
                .success()
        );
        // A subprocess lets this test detect the old synchronous FIFO read
        // without hanging the rest of the test suite or leaking a thread.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "checks::cargo::tests::ambient_cache_refuses_nonregular_manifest_without_blocking",
            ])
            .env(CHILD_ROOT, root.path())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(
                    status.success(),
                    "the cache must refuse a key for unknown inputs"
                );
                break;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("cache fingerprint blocked on a nonregular manifest");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn an_ambient_dependency_outside_the_fingerprint_disables_cache() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write_crate(root.path(), true);
        write_crate(outside.path(), true);
        let manifest = root.path().join("Cargo.toml");
        let contents = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(
            &manifest,
            format!(
                "{contents}\n[dependencies]\nforeign={{path=\"{}\"}}\n",
                outside.path().display()
            ),
        )
        .unwrap();
        let config = config_with_cargo_root(root.path(), root.path(), true);
        assert_eq!(CargoCheck.cache_key(&config), None);
        assert_eq!(ClippyCheck.cache_key(&config), None);
    }

    #[test]
    fn a_configured_member_cache_key_tracks_its_sibling_dependency() {
        let root = tempfile::tempdir().unwrap();
        let member = root.path().join("crates/consumer");
        let sibling = root.path().join("crates/sibling");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::create_dir_all(sibling.join("src")).unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nmembers=[\"crates/*\"]\nresolver=\"2\"\n",
        )
        .unwrap();
        std::fs::write(member.join("Cargo.toml"), "[package]\nname=\"consumer\"\nversion=\"0.0.0\"\n[dependencies]\nsibling={path=\"../sibling\"}\n").unwrap();
        std::fs::write(
            sibling.join("Cargo.toml"),
            "[package]\nname=\"sibling\"\nversion=\"0.0.0\"\n",
        )
        .unwrap();
        std::fs::write(member.join("src/lib.rs"), "").unwrap();
        std::fs::write(sibling.join("src/lib.rs"), "").unwrap();
        let config = config_with_cargo_root(root.path(), &member, true);
        let previous = CargoCheck.cache_key(&config).expect("initial key");
        std::fs::write(sibling.join("src/lib.rs"), "compile_error!(\"changed\");\n").unwrap();
        assert_ne!(
            previous,
            CargoCheck.cache_key(&config).expect("changed key")
        );
    }

    #[test]
    fn exact_cargo_cache_does_not_replay_the_old_containment_contract() {
        let (repo, first) = repo_with_two_commits_containing(&["Cargo.toml"]);
        let config = test_config_builder()
            .repo_root(repo.path())
            .profile(test_rust_profile(true))
            .target(Some(&first))
            .build();
        let day = Local::now().format("%Y-%m-%d");
        let old_key = format!("commit-{first}-root-self-unlocked-{day}-sel-workspace-v1");
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = cache::Cache::with_dir(cache_dir.path().to_path_buf(), true);
        for key in [
            old_key,
            format!("commit-{first}-root-self-guard-v2-unlocked-{day}-sel-workspace-v2"),
        ] {
            cache
                .set(CargoCheck.name(), &key, "passed", Some("old verdict"), None)
                .unwrap();
        }
        assert!(super::super::load_cached_result(&CargoCheck, &config, &cache).is_none());
    }

    /// The local (non-reviewed) member key carried the same colon, which is an
    /// illegal file-name character on Windows. Both key paths are file names and
    /// both must stay portable.
    #[test]
    fn local_member_cache_key_is_usable_as_a_file_name() {
        let repo_root = tempfile::tempdir().expect("repo tempdir");
        write_crate(&repo_root.path().join("crates/core"), true);

        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().join("crates/core"));

        let key = cargo_content_hash(&config).expect("local cache key");
        assert!(
            !key.contains('/') && !key.contains('\\') && !key.contains(':'),
            "a cache key must be a single path component, got: {key}",
        );
    }

    /// A commit only pins its dependencies if it carries a `Cargo.lock`.
    /// Without one, cargo resolves afresh in the throwaway snapshot, so a
    /// semver-compatible release published after the first review changes what
    /// builds — while the cached verdict, keyed on the commit alone, is replayed
    /// until eviction.
    #[test]
    fn an_unlocked_reviewed_target_is_not_cached_indefinitely() {
        let (unlocked, unlocked_target) = repo_with_two_commits_containing(&["Cargo.toml"]);
        let config = test_config_builder()
            .repo_root(unlocked.path())
            .profile(test_rust_profile(true))
            .target(Some(&unlocked_target))
            .build();
        let key = cargo_content_hash(&config).expect("reviewed cache key");
        assert!(
            key.contains("-unlocked-"),
            "an unresolved dependency set must not be keyed on the commit alone: {key}",
        );
        assert!(
            key.starts_with(&reviewed_substrate_key(&config).expect("reviewed key")),
            "the substrate must still identify the entry: {key}",
        );

        // A committed lock pins the dependency set: the commit IS the substrate,
        // and the key stays permanent.
        let (locked, locked_target) =
            repo_with_two_commits_containing(&["Cargo.toml", "Cargo.lock"]);
        let config = test_config_builder()
            .repo_root(locked.path())
            .profile(test_rust_profile(true))
            .target(Some(&locked_target))
            .build();
        assert_eq!(
            cargo_content_hash(&config).expect("reviewed cache key"),
            reviewed_substrate_key(&config).expect("reviewed key"),
            "a locked target must keep its permanent, content-addressed key",
        );
    }

    /// A lockfile that is present but out of date pins nothing: cargo updates it
    /// while it runs — none of the commands pass `--locked` — so the commit alone
    /// does not describe the result, exactly as when no lock exists at all.
    #[test]
    fn a_lockfile_the_manifest_outgrew_is_not_a_pin() {
        let (repo, _first) = repo_with_two_commits();
        let root = repo.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname=\"x\"\nversion=\"0.0.0\"\n\n[dependencies]\nserde = \"1\"\n",
        )
        .unwrap();
        // The lock still describes the crate as it was before the dependency.
        std::fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"x\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        commit_all(root, "add a dependency without regenerating the lock");
        let stale = head_sha(root);

        // A later commit regenerates the lock: the dependency set is pinned again.
        std::fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n\n\
             [[package]]\nname = \"x\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        commit_all(root, "regenerate the lock");
        let fresh = head_sha(root);
        // Move HEAD past both so each review is off-`HEAD`.
        std::fs::write(root.join("later.txt"), "after\n").unwrap();
        commit_all(root, "after");

        let config_for = |target: &str| {
            test_config_builder()
                .repo_root(root)
                .profile(test_rust_profile(true))
                .target(Some(target))
                .build()
        };

        let key = cargo_content_hash(&config_for(&stale)).expect("stale cache key");
        assert!(
            key.contains("-unlocked-"),
            "a lock cargo must update does not make the commit a complete key: {key}",
        );
        let config = config_for(&fresh);
        assert_eq!(
            cargo_content_hash(&config).expect("fresh cache key"),
            reviewed_substrate_key(&config).expect("reviewed key"),
            "a lock that covers the manifest keeps the permanent, content-addressed key",
        );
    }

    /// The name being locked is not the same as the requirement being met. A
    /// commit that bumps `serde = "1"` to `"2"` over a lock still pinning 1.x
    /// leaves cargo to resolve that dependency from the registry, exactly as a
    /// dependency the lock had never heard of.
    #[test]
    fn a_locked_version_the_manifest_no_longer_accepts_is_not_a_pin() {
        let lock = "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n\n\
                    [[package]]\nname = \"x\"\nversion = \"0.0.0\"\n";
        let manifest = |requirement: &str| {
            format!(
                "[package]\nname=\"x\"\nversion=\"0.0.0\"\n\n[dependencies]\n\
                 serde = {{ version = \"{requirement}\", features = [\"derive\"] }}\n"
            )
        };

        assert!(
            !lock_covers_manifest(&manifest("2"), lock),
            "a requirement the locked version cannot satisfy sends cargo to the registry",
        );
        assert!(
            lock_covers_manifest(&manifest("1"), lock),
            "a requirement the lock already satisfies keeps the commit a complete key",
        );
        assert!(
            lock_covers_manifest(&manifest("not a requirement"), lock),
            "an unreadable requirement answers nothing and must not churn the key",
        );
    }

    /// The same reasoning applies to a local review: an unlocked working tree's
    /// source hash does not describe the dependency set cargo will resolve.
    #[test]
    fn an_unlocked_local_tree_is_not_cached_indefinitely() {
        let repo_root = tempfile::tempdir().expect("repo tempdir");
        write_crate(repo_root.path(), true);
        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();

        assert!(
            cargo_content_hash(&config)
                .expect("local cache key")
                .contains("-unlocked-"),
            "a working tree with no Cargo.lock resolves dependencies at run time",
        );

        std::fs::write(repo_root.path().join("Cargo.lock"), "version = 4\n").unwrap();
        assert!(
            !cargo_content_hash(&config)
                .expect("local cache key")
                .contains("-unlocked-"),
            "a locked working tree is fully described by its files",
        );
    }

    /// An external cargo root scans no reviewed tree at all, so it must not
    /// produce a commit-shaped key promising a result about that commit.
    #[test]
    fn reviewed_substrate_key_is_absent_for_an_external_cargo_root() {
        assert_eq!(
            reviewed_substrate_key_for("abc123", Path::new("/elsewhere/crate"), Path::new("/repo")),
            None,
        );
    }

    /// The reviewed branch may have moved the crate (root crate pushed into
    /// `backend/`, member renamed). The locally detected root does not exist in
    /// the snapshot then, and running cargo in a missing directory reports an
    /// execution error as the reviewed crate's verdict.
    #[tokio::test]
    async fn cargo_run_falls_back_to_the_snapshot_root_when_the_manifest_moved() {
        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        // Local layout: the crate lives in crates/core.
        write_crate(&repo_root.path().join("crates/core"), true);
        // Reviewed layout: the crate moved back to the repo root.
        write_crate(scan_dir.path(), true);

        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(repo_root.path().join("crates/core"));
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let run = plan_cargo_run(&config).await.expect("plan");
        assert_eq!(
            run.cwd,
            scan_dir.path(),
            "a stale member path must not be projected into the snapshot verbatim",
        );

        // When the mapped root DOES exist in the snapshot, it still wins.
        write_crate(&scan_dir.path().join("crates/core"), true);
        let run = plan_cargo_run(&config).await.expect("plan");
        assert_eq!(run.cwd, scan_dir.path().join("crates/core"));
    }

    /// Defence in depth for the eligibility skip: if a cargo check is ever run
    /// directly with an external root off-HEAD, it must fail loudly instead of
    /// quietly analysing the operator's own tree.
    #[tokio::test]
    async fn cargo_run_refuses_an_external_cargo_root_off_head() {
        let repo_root = tempfile::tempdir().expect("repo_root tempdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        let scan_dir = tempfile::tempdir().expect("scan_dir tempdir");
        write_crate(outside.path(), true);

        let mut config = create_test_config(true, true, true);
        config.repo_root = repo_root.path().to_path_buf();
        config.profile.cargo_root = Some(outside.path().to_path_buf());
        config.scan_dir_override = Some(scan_dir.path().to_path_buf());

        let err = match plan_cargo_run(&config).await {
            Ok(run) => panic!(
                "external root off-HEAD must not resolve, got cwd {}",
                run.cwd.display()
            ),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("outside the repository"),
            "unexpected error: {err}",
        );
    }

    #[test]
    fn test_snapshot_cargo_root_maps_workspace_member() {
        let repo_root = Path::new("/repo");
        let scan_dir = Path::new("/tmp/snap");

        assert_eq!(
            snapshot_cargo_root(Path::new("/repo/crates/core"), repo_root, scan_dir),
            Some(PathBuf::from("/tmp/snap/crates/core")),
        );
        assert_eq!(
            snapshot_cargo_root(repo_root, repo_root, scan_dir),
            Some(PathBuf::from("/tmp/snap")),
        );
        // A relative cargo root is repo-root-relative by construction.
        assert_eq!(
            snapshot_cargo_root(Path::new("."), repo_root, scan_dir),
            Some(PathBuf::from("/tmp/snap")),
        );
        // Outside the repo: a snapshot of that repo can never contain it.
        assert_eq!(
            snapshot_cargo_root(Path::new("/elsewhere/crate"), repo_root, scan_dir),
            None,
        );
    }
    // -----------------------------------------------------------------------
    // Change-scoped execution
    // -----------------------------------------------------------------------

    use crate::checks::scope::{
        CargoWorkspace, ChangeSet, Ecosystem, ExecutedScope, PathClassifier, ReviewedTree,
        ScopeDecision, ScopeDecisions, ScopeInputs, decide,
    };
    use crate::git::{ChangedPath, FileStatus};

    /// A config whose Cargo decision is exactly `decision`; Vitest is pinned to
    /// full so a stray read of the wrong ecosystem would be visible.
    fn config_with_cargo_scope(decision: ScopeDecision) -> Config {
        let mut config = create_test_config(true, false, true);
        config.test_scope = Some(ScopeDecisions {
            cargo: decision,
            vitest: ScopeDecision::Full {
                reason: "not under test".to_string(),
                inputs: None,
            },
            non_participating: Vec::new(),
        });
        config
    }

    fn scoped(packages: &[&str]) -> ScopeDecision {
        ScopeDecision::ChangeScoped {
            inputs: packages.len(),
            selected: packages.iter().map(|p| (*p).to_string()).collect(),
            universe: Some(4),
            selector_inputs: Vec::new(),
        }
    }

    /// Plans against `tree_dir`, the root the decision's `selector_inputs` are
    /// resolved against — the same directory `CargoRun::scan_dir` names at
    /// runtime.
    fn planned_in(config: &Config, tree_dir: &Path) -> CargoTestPlan {
        plan_cargo_test(config, tree_dir, CargoSelection::CurrentPackage)
            .expect("planning a cargo test run")
    }

    /// For decisions with no selector inputs, where the tree is irrelevant.
    fn planned(config: &Config) -> CargoTestPlan {
        planned_in(config, &config.repo_root)
    }

    fn run_args(plan: &CargoTestPlan) -> &[String] {
        match plan {
            CargoTestPlan::Run { args, .. } => args,
            CargoTestPlan::Skip => panic!("expected a run, got a skip"),
        }
    }

    fn executed(plan: &CargoTestPlan) -> Option<&ExecutedScope> {
        match plan {
            CargoTestPlan::Run { executed, .. } => executed.as_ref(),
            CargoTestPlan::Skip => panic!("expected a run, got a skip"),
        }
    }

    #[test]
    fn a_scoped_cargo_decision_narrows_the_run_to_its_packages() {
        let plan = planned(&config_with_cargo_scope(scoped(&["app", "core"])));

        assert_eq!(
            run_args(&plan),
            [
                "test",
                "--all-targets",
                "--no-fail-fast",
                "-p",
                "app",
                "-p",
                "core"
            ],
        );
        assert_eq!(
            executed(&plan),
            Some(&ExecutedScope::ChangeScoped {
                selected: 2,
                selector: "-p app -p core".to_string(),
            }),
        );
    }

    #[test]
    fn the_cargo_selector_is_a_verbatim_fragment_of_the_command_line() {
        let plan = planned(&config_with_cargo_scope(scoped(&["app", "core"])));
        let command_line = run_args(&plan).join(" ");

        let Some(ExecutedScope::ChangeScoped { selector, .. }) = executed(&plan) else {
            panic!("a narrowed run reports a narrowed scope");
        };
        assert!(
            command_line.contains(selector.as_str()),
            "selector {selector:?} is not a substring of {command_line:?}",
        );
    }

    #[test]
    fn a_full_cargo_decision_runs_todays_command_unchanged() {
        let plan = planned(&config_with_cargo_scope(ScopeDecision::Full {
            reason: "unsupported input".to_string(),
            inputs: Some(3),
        }));

        assert_eq!(run_args(&plan), ["test", "--all-targets", "--no-fail-fast"]);
        // The DECISION's reason is the honest report; the check does not
        // duplicate it as execution evidence.
        assert_eq!(executed(&plan), None);
    }

    #[test]
    fn no_decision_at_all_runs_todays_command_unchanged() {
        let mut config = create_test_config(true, false, true);
        config.test_scope = None;

        assert_eq!(
            run_args(&planned(&config)),
            ["test", "--all-targets", "--no-fail-fast"],
        );
    }

    #[test]
    fn the_tests_pattern_stays_the_last_argument_when_the_run_narrows() {
        let mut config = config_with_cargo_scope(scoped(&["core"]));
        config.tests_pattern = Some("parses".to_string());

        // `cargo test` reads the filter as a positional argument: anything
        // after it belongs to the test binary, not to cargo.
        assert_eq!(
            run_args(&planned(&config)),
            [
                "test",
                "--all-targets",
                "--no-fail-fast",
                "-p",
                "core",
                "parses"
            ],
        );
    }

    #[test]
    fn an_empty_cargo_selection_plans_no_run_at_all() {
        let plan = planned(&config_with_cargo_scope(ScopeDecision::ChangeScoped {
            inputs: 2,
            selected: Vec::new(),
            universe: Some(4),
            selector_inputs: Vec::new(),
        }));

        assert!(matches!(plan, CargoTestPlan::Skip));
    }

    #[test]
    fn a_package_name_that_cannot_be_spelled_widens_the_run() {
        let plan = planned(&config_with_cargo_scope(scoped(&["core", "two words"])));

        assert_eq!(run_args(&plan), ["test", "--all-targets", "--no-fail-fast"]);
        let Some(ExecutedScope::Full { reason }) = executed(&plan) else {
            panic!("an unusable selector must widen the run, loudly");
        };
        assert!(
            reason.contains("two words"),
            "the reason must name the fact that widened the run: {reason}",
        );
    }

    /// A narrowed decision that also names the paths it was drawn from.
    fn scoped_with_inputs(packages: &[&str], inputs: &[&str]) -> ScopeDecision {
        ScopeDecision::ChangeScoped {
            inputs: inputs.len(),
            selected: packages.iter().map(|p| (*p).to_string()).collect(),
            universe: Some(4),
            selector_inputs: inputs.iter().map(|p| (*p).to_string()).collect(),
        }
    }

    #[test]
    fn a_selector_input_missing_from_the_reviewed_tree_widens_the_run() {
        // The decision was taken against some tree; this run reads another one.
        // A `-p` list drawn from paths that are not here narrows to the wrong
        // set, so the run widens and says which path it could not find.
        let tree = tempfile::tempdir().expect("tempdir");
        let config = config_with_cargo_scope(scoped_with_inputs(&["core"], &["src/gone.rs"]));

        let plan = planned_in(&config, tree.path());

        assert_eq!(run_args(&plan), ["test", "--all-targets", "--no-fail-fast"]);
        let Some(ExecutedScope::Full { reason }) = executed(&plan) else {
            panic!("a selector input that is not in the tree must widen the run");
        };
        assert!(
            reason.contains("src/gone.rs") && reason.contains("missing from the reviewed tree"),
            "the reason must name the path that widened the run: {reason}",
        );
    }

    #[test]
    fn a_selector_input_present_in_the_reviewed_tree_keeps_the_run_narrow() {
        let tree = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tree.path().join("src")).expect("fixture dirs");
        std::fs::write(tree.path().join("src/there.rs"), "").expect("fixture file");
        let config = config_with_cargo_scope(scoped_with_inputs(&["core"], &["src/there.rs"]));

        let plan = planned_in(&config, tree.path());

        assert_eq!(
            run_args(&plan),
            ["test", "--all-targets", "--no-fail-fast", "-p", "core"],
        );
        assert_eq!(
            executed(&plan),
            Some(&ExecutedScope::ChangeScoped {
                selected: 1,
                selector: "-p core".to_string(),
            }),
        );
    }

    #[test]
    fn a_dependent_package_is_tested_when_only_its_dependency_changed() {
        // app -> core. Changing core must run app's tests too: the reverse
        // path-dependency closure is what makes narrowing safe.
        let metadata = br#"{"packages":[
            {"name":"app","manifest_path":"/w/crates/app/Cargo.toml",
             "targets":[{"kind":["lib"],"name":"app"}],
             "dependencies":[{"name":"core","path":"/w/crates/core"}]},
            {"name":"core","manifest_path":"/w/crates/core/Cargo.toml",
             "targets":[{"kind":["lib"],"name":"core"}],
             "dependencies":[]},
            {"name":"unrelated","manifest_path":"/w/crates/unrelated/Cargo.toml",
             "targets":[{"kind":["lib"],"name":"unrelated"}],
             "dependencies":[]}
        ],"workspace_root":"/w"}"#;
        let workspace = Ok(CargoWorkspace::from_metadata_json(metadata).expect("metadata parses"));
        let mut profile = test_rust_profile(true);
        profile.cargo_root = Some(PathBuf::from("/w"));
        profile.is_workspace = true;
        let change_set = ChangeSet::new(
            vec![ChangedPath {
                path: "crates/core/src/lib.rs".to_string(),
                status: FileStatus::Modified,
                old_path: None,
            }],
            true,
        );
        let never_generated = |_: &str| false;
        let decisions = decide(
            Some(&change_set),
            &ScopeInputs {
                reviewed_tree: &ReviewedTree::Snapshot(PathBuf::from("/w")),
                profile: &profile,
                cargo_workspace: Some(&workspace),
                is_generated: &never_generated,
                classifier: &PathClassifier::strict(),
            },
        );

        let mut config = create_test_config(true, false, true);
        config.test_scope = Some(decisions.clone());
        assert!(
            matches!(
                decisions.get(Ecosystem::Cargo),
                ScopeDecision::ChangeScoped { .. }
            ),
            "a plain source edit inside a member is scopeable: {:?}",
            decisions.cargo,
        );
        // The decision carries a real selector input, so it is planned against
        // a tree that actually holds it.
        let tree = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tree.path().join("crates/core/src")).expect("fixture dirs");
        std::fs::write(tree.path().join("crates/core/src/lib.rs"), "").expect("fixture file");

        assert_eq!(
            run_args(&planned_in(&config, tree.path())),
            [
                "test",
                "--all-targets",
                "--no-fail-fast",
                "-p",
                "app",
                "-p",
                "core"
            ],
            "the dependent package must run, and `unrelated` must not",
        );
    }

    // -----------------------------------------------------------------------
    // Workspace coverage: a green check must not hide an uncovered member
    // -----------------------------------------------------------------------

    const MEMBER_FAILING_TEST: &str = "pub fn value() -> u8 {\n    1\n}\n\n#[test]\nfn member_value_is_two() {\n    assert_eq!(value(), 2);\n}\n";
    const MEMBER_CLIPPY_WARNING: &str =
        "pub fn value() -> u8 {\n    let x = 1;\n    return x;\n}\n";
    const MEMBER_COMPILE_ERROR: &str = "pub fn value() -> u8 {\n    \"not a number\"\n}\n";

    /// A workspace whose member `fixture-member` is NOT a dependency of the
    /// root package. With `virtual_root` there is no root package at all.
    fn write_split_workspace(dir: &Path, virtual_root: bool, member_lib: &str) {
        let workspace = "[workspace]\nresolver = \"2\"\nmembers = [\"crates/fixture-member\"]\n";
        let manifest = if virtual_root {
            workspace.to_string()
        } else {
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(
                dir.join("src/lib.rs"),
                "pub fn root() -> u8 {\n    1\n}\n\n#[test]\nfn root_is_one() {\n    assert_eq!(root(), 1);\n}\n",
            )
            .unwrap();
            format!(
                "[package]\nname = \"fixture-root\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n{workspace}"
            )
        };
        std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
        let member = dir.join("crates/fixture-member");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"fixture-member\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(member.join("src/lib.rs"), member_lib).unwrap();
    }

    /// A local, target-less review of `dir`: the checks run cargo right there.
    fn local_review_of(dir: &Path) -> Config {
        let mut config = create_test_config(true, true, true);
        config.allow_project_execution = true;
        config.resource_plan.worker_limit = 2;
        config.repo_root = dir.to_path_buf();
        config.profile.cargo_root = Some(dir.to_path_buf());
        config.profile.is_workspace = true;
        config
    }

    fn cargo_available() -> bool {
        which::which("cargo").is_ok()
    }

    fn clippy_available() -> bool {
        std::process::Command::new("cargo")
            .args(["clippy", "--version"])
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn recorded_command(result: &CheckResult) -> String {
        result
            .provenance
            .as_ref()
            .expect("an executed cargo check records provenance")
            .command
            .clone()
    }

    #[test]
    fn the_selection_follows_the_manifest_cargo_will_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // No manifest, or one that does not parse: unproven, so widen.
        assert_eq!(cargo_selection(root), CargoSelection::Workspace);
        std::fs::write(root.join("Cargo.toml"), "[package\nname = ").unwrap();
        assert_eq!(cargo_selection(root), CargoSelection::Workspace);

        // A plain package keeps today's command.
        write_crate(root, true);
        assert_eq!(cargo_selection(root), CargoSelection::CurrentPackage);

        // A member pointing at its workspace keeps the operator's scoping.
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"m\"\nversion = \"0.0.0\"\nworkspace = \"..\"\n",
        )
        .unwrap();
        assert_eq!(cargo_selection(root), CargoSelection::CurrentPackage);

        // Root package + workspace, a virtual workspace, and the single-package
        // `[workspace]` marker all run the whole workspace.
        write_split_workspace(root, false, MEMBER_FAILING_TEST);
        assert_eq!(cargo_selection(root), CargoSelection::Workspace);
        write_split_workspace(root, true, MEMBER_FAILING_TEST);
        assert_eq!(cargo_selection(root), CargoSelection::Workspace);
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"solo\"\nversion = \"0.0.0\"\n\n[workspace]\n",
        )
        .unwrap();
        assert_eq!(cargo_selection(root), CargoSelection::Workspace);
    }

    #[test]
    fn a_full_workspace_run_selects_every_member_before_the_filter() {
        let mut config = config_with_cargo_scope(ScopeDecision::Full {
            reason: "manifest or lockfile changed: Cargo.lock".to_string(),
            inputs: Some(2),
        });
        config.tests_pattern = Some("parses".to_string());

        let plan = plan_cargo_test(&config, &config.repo_root, CargoSelection::Workspace)
            .expect("planning a cargo test run");

        assert_eq!(
            run_args(&plan),
            [
                "test",
                "--workspace",
                "--all-targets",
                "--no-fail-fast",
                "parses"
            ],
        );
    }

    #[test]
    fn a_narrowed_run_never_carries_the_workspace_flag() {
        // cargo lets `--workspace` override `-p`, so carrying both would
        // silently undo the narrowing.
        let plan = plan_cargo_test(
            &config_with_cargo_scope(scoped(&["core"])),
            &PathBuf::from("."),
            CargoSelection::Workspace,
        )
        .expect("planning a cargo test run");

        assert_eq!(
            run_args(&plan),
            ["test", "--all-targets", "--no-fail-fast", "-p", "core"],
        );
    }

    #[test]
    fn check_and_clippy_cache_keys_name_the_workspace_coverage() {
        // A green cached before the selection widened covered less than the
        // command that now runs; it must not be replayed under the new one.
        let config = create_test_config(true, true, false);
        for key in [
            CargoCheck.cache_key(&config).expect("check key"),
            ClippyCheck.cache_key(&config).expect("clippy key"),
        ] {
            assert!(
                key.ends_with(CARGO_SELECTION_KEY),
                "the key must carry the selection contract: {key}",
            );
        }
    }

    #[tokio::test]
    async fn cargo_check_compiles_a_member_the_root_package_does_not_depend_on() {
        if !cargo_available() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        write_split_workspace(dir.path(), false, MEMBER_COMPILE_ERROR);

        let result = CargoCheck
            .run(&local_review_of(dir.path()))
            .await
            .expect("cargo check run");

        assert_eq!(
            result.status,
            CheckStatus::Failed,
            "the member's compile error must fail the check. Output: {}",
            result.output
        );
        assert!(
            result.output.contains("fixture-member"),
            "{}",
            result.output
        );
        assert!(recorded_command(&result).contains("--workspace"));
    }

    #[tokio::test]
    async fn clippy_lints_a_member_the_root_package_does_not_depend_on() {
        if !cargo_available() || !clippy_available() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        write_split_workspace(dir.path(), false, MEMBER_CLIPPY_WARNING);

        let result = ClippyCheck
            .run(&local_review_of(dir.path()))
            .await
            .expect("clippy run");

        assert_eq!(
            result.status,
            CheckStatus::Failed,
            "the member's lint must fail `-D warnings`. Output: {}",
            result.output
        );
        assert!(
            result.output.contains("fixture-member"),
            "{}",
            result.output
        );
        let command = recorded_command(&result);
        assert!(
            command.contains("clippy --workspace") && command.ends_with("-- -D warnings"),
            "the selection must reach cargo, not the linter: {command}",
        );
    }

    #[tokio::test]
    async fn cargo_test_runs_a_member_the_root_package_does_not_depend_on() {
        if !cargo_available() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        write_split_workspace(dir.path(), false, MEMBER_FAILING_TEST);
        let mut config = local_review_of(dir.path());
        // The real decision for a change that touched the lockfile.
        let metadata = br#"{"packages":[
            {"name":"fixture-root","manifest_path":"/w/Cargo.toml",
             "targets":[{"kind":["lib"],"name":"fixture-root"}],"dependencies":[]},
            {"name":"fixture-member","manifest_path":"/w/crates/fixture-member/Cargo.toml",
             "targets":[{"kind":["lib"],"name":"fixture-member"}],"dependencies":[]}
        ],"workspace_root":"/w"}"#;
        let workspace = Ok(CargoWorkspace::from_metadata_json(metadata).expect("metadata parses"));
        let change_set = ChangeSet::new(
            vec![
                ChangedPath {
                    path: "Cargo.lock".to_string(),
                    status: FileStatus::Modified,
                    old_path: None,
                },
                ChangedPath {
                    path: "crates/fixture-member/src/lib.rs".to_string(),
                    status: FileStatus::Added,
                    old_path: None,
                },
            ],
            true,
        );
        let never_generated = |_: &str| false;
        let decisions = decide(
            Some(&change_set),
            &ScopeInputs {
                reviewed_tree: &ReviewedTree::Snapshot(PathBuf::from("/w")),
                profile: &config.profile,
                cargo_workspace: Some(&workspace),
                is_generated: &never_generated,
                classifier: &PathClassifier::strict(),
            },
        );
        let ScopeDecision::Full { reason, .. } = decisions.get(Ecosystem::Cargo) else {
            panic!("a lockfile change must widen the cargo run");
        };
        assert!(reason.contains("Cargo.lock"), "{reason}");
        config.test_scope = Some(decisions);

        let result = CargoTestCheck.run(&config).await.expect("cargo test run");

        assert_eq!(
            result.status,
            CheckStatus::Failed,
            "the full run must execute the member's failing test. Output: {}",
            result.output
        );
        assert!(
            result.output.contains("member_value_is_two"),
            "{}",
            result.output
        );
        assert!(recorded_command(&result).contains("test --workspace --all-targets"));
    }

    #[tokio::test]
    async fn a_virtual_workspace_runs_every_member_explicitly() {
        if !cargo_available() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        write_split_workspace(dir.path(), true, MEMBER_FAILING_TEST);

        let result = CargoTestCheck
            .run(&local_review_of(dir.path()))
            .await
            .expect("cargo test run");

        assert_eq!(result.status, CheckStatus::Failed, "{}", result.output);
        assert!(recorded_command(&result).contains("--workspace"));
    }

    #[tokio::test]
    async fn a_single_package_keeps_todays_commands() {
        if !cargo_available() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        write_crate(dir.path(), true);
        let mut config = local_review_of(dir.path());
        config.profile.is_workspace = false;

        let check = CargoCheck.run(&config).await.expect("cargo check run");
        let test = CargoTestCheck.run(&config).await.expect("cargo test run");

        assert_eq!(check.status, CheckStatus::Passed, "{}", check.output);
        assert_eq!(
            recorded_command(&check),
            "cargo check --message-format=short"
        );
        assert_eq!(test.status, CheckStatus::Passed, "{}", test.output);
        assert_eq!(
            recorded_command(&test),
            "cargo test --all-targets --no-fail-fast"
        );
    }

    #[tokio::test]
    async fn a_narrowed_run_still_tests_only_the_selected_member() {
        if !cargo_available() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        write_split_workspace(dir.path(), false, MEMBER_FAILING_TEST);

        // Narrowed to the root package: the member's failure is out of scope.
        let mut config = local_review_of(dir.path());
        config.test_scope = config_with_cargo_scope(scoped(&["fixture-root"])).test_scope;
        let root_only = CargoTestCheck.run(&config).await.expect("cargo test run");
        assert_eq!(
            root_only.status,
            CheckStatus::Passed,
            "{}",
            root_only.output
        );
        assert!(!recorded_command(&root_only).contains("--workspace"));

        // Narrowed to the member: its failure is found.
        config.test_scope = config_with_cargo_scope(scoped(&["fixture-member"])).test_scope;
        let member = CargoTestCheck.run(&config).await.expect("cargo test run");
        assert_eq!(member.status, CheckStatus::Failed, "{}", member.output);
        assert!(recorded_command(&member).ends_with("-p fixture-member"));
    }
}
