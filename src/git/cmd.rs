//! Isolated git command builder.
//!
//! Every `Command::new("git")` in this codebase should use [`git_cmd`] instead.
//! It strips inherited `GIT_*` environment variables that leak repo context
//! from parent processes (hooks, worktrees, editors). Without this, a `git init`
//! in a temp directory can silently commit to the real repository.

use std::process::Command;

#[cfg(all(test, unix))]
thread_local! {
    static TEST_GIT_PROGRAM: std::cell::RefCell<Option<std::ffi::OsString>> = const {
        std::cell::RefCell::new(None)
    };
}

#[cfg(all(test, unix))]
pub(crate) struct TestGitOverride(Option<std::ffi::OsString>);

#[cfg(all(test, unix))]
impl Drop for TestGitOverride {
    fn drop(&mut self) {
        TEST_GIT_PROGRAM.with(|program| *program.borrow_mut() = self.0.take());
    }
}

#[cfg(all(test, unix))]
pub(crate) fn override_test_git_program(program: impl Into<std::ffi::OsString>) -> TestGitOverride {
    let previous = TEST_GIT_PROGRAM.with(|slot| slot.borrow_mut().replace(program.into()));
    TestGitOverride(previous)
}

/// Environment variables that leak parent repo context into child git processes.
const GIT_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
];

/// Strip repository selectors from one child command, including tools such as
/// Semgrep that invoke Git internally. The parent environment is unchanged.
pub(crate) fn remove_git_context(command: &mut Command) {
    for var in GIT_ENV_VARS {
        command.env_remove(var);
    }
}

/// Create a `Command` for git with inherited repo context stripped.
///
/// Use this instead of `Command::new("git")` everywhere — production and test code alike.
/// The caller still needs to set `.current_dir()` and `.args()` as usual.
///
/// ```ignore
/// use crate::git::cmd::git_cmd;
///
/// let output = git_cmd()
///     .args(["diff", "HEAD", "--stat"])
///     .current_dir(&repo_root)
///     .output()?;
/// ```
pub fn git_cmd() -> Command {
    #[cfg(all(test, unix))]
    let mut cmd = Command::new(
        TEST_GIT_PROGRAM
            .with(|program| program.borrow().clone())
            .unwrap_or_else(|| "git".into()),
    );
    #[cfg(not(all(test, unix)))]
    let mut cmd = Command::new("git");
    remove_git_context(&mut cmd);
    // prview is a non-interactive tool: git must fail fast instead of
    // prompting for credentials (fetch/ls-remote over https on a repo the
    // operator is not authenticated for would otherwise hang the run on an
    // invisible prompt). Stdin is detached for the same reason; nothing in
    // this codebase feeds stdin to git.
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.stdin(std::process::Stdio::null());
    for (key, value) in no_auto_maintenance_env(std::env::var("GIT_CONFIG_COUNT").ok().as_deref()) {
        cmd.env(key, value);
    }
    cmd
}

/// Configuration every git prview runs carries, for that invocation only.
///
/// A writing command (`commit`, `fetch`, `merge`, …) ends with
/// `git maintenance run --auto` (older git: `git gc --auto`), which by default
/// detaches into the background. The detached process leaves prview's process
/// group, outlives the command and can keep its stdout/stderr open, so the
/// reader waits on a process prview does not own. prview must not do
/// housekeeping on the repository it reviews either. `maintenance.auto=false`
/// stops the maintenance run, and `gc.auto=0` the direct `gc --auto` of older
/// git and the gc task of a maintenance run.
const NO_AUTO_MAINTENANCE: &[(&str, &str)] = &[("maintenance.auto", "false"), ("gc.auto", "0")];

/// Environment entries that add [`NO_AUTO_MAINTENANCE`] through git's
/// `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_<n>` / `GIT_CONFIG_VALUE_<n>`
/// (git 2.31+), after any entries the caller's environment already declares,
/// so those keep their meaning. The repository's own config files are never
/// touched. A declared count git itself would reject is left alone, so git
/// still reports it.
pub(crate) fn no_auto_maintenance_env(existing_count: Option<&str>) -> Vec<(String, String)> {
    let first = match existing_count {
        None => 0,
        Some(count) => match count.trim().parse::<usize>() {
            Ok(count) => count,
            Err(_) => return Vec::new(),
        },
    };
    let mut env = Vec::with_capacity(NO_AUTO_MAINTENANCE.len() * 2 + 1);
    for (offset, (key, value)) in NO_AUTO_MAINTENANCE.iter().enumerate() {
        env.push((
            format!("GIT_CONFIG_KEY_{}", first + offset),
            (*key).to_string(),
        ));
        env.push((
            format!("GIT_CONFIG_VALUE_{}", first + offset),
            (*value).to_string(),
        ));
    }
    env.push((
        "GIT_CONFIG_COUNT".to_string(),
        (first + NO_AUTO_MAINTENANCE.len()).to_string(),
    ));
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_auto_maintenance_follows_the_callers_own_config_entries() {
        assert_eq!(
            no_auto_maintenance_env(None),
            vec![
                (
                    "GIT_CONFIG_KEY_0".to_string(),
                    "maintenance.auto".to_string()
                ),
                ("GIT_CONFIG_VALUE_0".to_string(), "false".to_string()),
                ("GIT_CONFIG_KEY_1".to_string(), "gc.auto".to_string()),
                ("GIT_CONFIG_VALUE_1".to_string(), "0".to_string()),
                ("GIT_CONFIG_COUNT".to_string(), "2".to_string()),
            ]
        );
        let after_two = no_auto_maintenance_env(Some("2"));
        assert_eq!(after_two[0].0, "GIT_CONFIG_KEY_2");
        assert_eq!(after_two.last().unwrap().1, "4");
        assert!(no_auto_maintenance_env(Some("bogus")).is_empty());
    }

    /// The real git sees the configuration for prview's invocation, while the
    /// repository's config file stays as it was.
    #[test]
    fn git_cmd_disables_auto_maintenance_without_touching_the_repository() {
        let repo = tempfile::tempdir().expect("repo");
        let status = git_cmd()
            .args(["init", "-q"])
            .current_dir(repo.path())
            .status()
            .expect("git init");
        assert!(status.success());
        let config_before = std::fs::read(repo.path().join(".git/config")).expect("config");
        for (key, expected) in [("maintenance.auto", "false"), ("gc.auto", "0")] {
            let output = git_cmd()
                .args(["config", "--get", key])
                .current_dir(repo.path())
                .output()
                .expect("git config --get");
            assert!(output.status.success(), "{key} is not set for prview's git");
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
            let file_only = git_cmd()
                .args(["config", "--file", ".git/config", "--get", key])
                .current_dir(repo.path())
                .output()
                .expect("git config --file");
            assert!(
                !file_only.status.success(),
                "{key} written to the repository"
            );
        }
        assert_eq!(
            std::fs::read(repo.path().join(".git/config")).expect("config"),
            config_before
        );
    }
}
