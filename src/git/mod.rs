//! Git operations using libgit2
//!
//! Provides repository access, diff generation, and commit analysis.

pub mod cmd;
pub use cmd::git_cmd;
#[cfg(all(test, unix))]
pub(crate) use cmd::override_test_git_program;

mod snapshot;
pub(crate) mod transport;
pub use snapshot::AnalysisSnapshot;
#[cfg(all(test, unix))]
pub(crate) use snapshot::override_test_tar_program;

mod worktree;
pub(crate) use worktree::{
    ClosureProof, CommitPathResolution, commit_path_resolution, path_uses_prview_borrow,
};
pub use worktree::{WorktreeSnapshot, create_worktree_snapshot};

use crate::Config;
use anyhow::{Context, Result};
use git2::{DiffOptions, Repository as Git2Repo};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Minimum similarity percentage for rename/copy detection (like `git diff -M50`).
const RENAME_SIMILARITY_THRESHOLD: u16 = 50;

/// Diff options shared by every tree-to-tree diff that produces line counts or
/// a patch: [`Repository::diff_refs`], [`Repository::full_diff`],
/// [`Repository::file_diff`] and [`Repository::scoped_full_diff`].
///
/// One algorithm (libgit2's default Myers, the one `git diff --numstat` and the
/// GitHub PR statistics use) and one hunk context for all of them, so per-file
/// additions/deletions, the totals and the shipped patches describe the same
/// hunks. `diff_refs` alone used to ask for patience, which aligns repeated
/// lines (braces, blank separators, key/value pairs) differently and reported
/// line counts the pack's own `full.patch` did not contain.
///
/// Callers add only what is local to them (a pathspec); rename/copy detection
/// stays in `DiffFindOptions` at each call site.
fn canonical_diff_options() -> DiffOptions {
    let mut opts = DiffOptions::new();
    opts.context_lines(3);
    // Review-pack patches are a machine contract, not a reflection of a
    // repository's display preference. libgit2 otherwise consults
    // diff.mnemonicPrefix and diff.noprefix when it constructs a diff, which
    // lets local configuration change the path identities consumers parse.
    // Keep the conventional Git prefixes at this producer boundary; readers
    // still accept externally supplied patches with other header shapes.
    opts.old_prefix("a/");
    opts.new_prefix("b/");
    opts
}

/// Maximum number of commits loaded by `commits_between()`.
/// PRs with more commits are truncated: first and last commits are always preserved.
/// Aligned with `MAX_COMMITS_FOR_PER_COMMIT_DIFFS` in artifacts (50 << 500).
pub const MAX_COMMITS: usize = 500;

const TRUNCATED_COMMIT_SENTINEL_ID: &str = "0000000000000000000000000000000000000000";
const TRUNCATED_COMMIT_SENTINEL_SHORT_ID: &str = "0000000";

/// Truncate a SHA to 7 chars safely (returns full string if shorter).
pub fn short_sha(sha: &str) -> &str {
    if sha.len() >= 7 { &sha[..7] } else { sha }
}

/// Parse a strict 40-character hexadecimal Git object ID.
///
/// `git2::Oid::from_str` delegates to `git_oid_fromstrn` and accepts any
/// 1..=40 hex prefix (zero-padding the tail), which would misclassify short
/// SHAs or hex-only branch names such as `deadbeef` as full OIDs.
pub(crate) fn parse_full_oid(spec: &str) -> Option<git2::Oid> {
    if spec.len() != 40 || !spec.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    git2::Oid::from_str(spec).ok()
}

fn hex_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        write!(&mut encoded, "{byte:02x}").expect("writing to a String cannot fail");
    }
    encoded
}

/// Wrapper around git2::Repository with prview-specific operations
pub struct Repository {
    inner: Git2Repo,
    path: PathBuf,
}

/// A resolved git reference (branch/tag/commit)
#[derive(Debug, Clone)]
pub struct ResolvedRef {
    pub name: String,
    pub commit_id: String,
    pub is_remote: bool,
}

/// A base the caller named explicitly, pinned to a commit before the run
/// ([`Config::required_base`]), that is missing from the bases the run actually
/// resolved.
///
/// The run starts with `git fetch --prune`, so a remote-tracking ref the caller
/// named can cease to exist between the caller's own resolution and the run's
/// (`--base origin/feature` after the branch is deleted upstream). Lenient
/// resolution would drop it, the review would have no base, and a review of
/// nothing passes. This stops the run instead, so no verdict is ever computed
/// over a change the caller never asked to review.
///
/// Typed rather than a bare message so the CLI's error hints, which are keyed on
/// words in the error text, cannot be triggered by words inside the ref name the
/// caller typed.
#[derive(Debug, Clone)]
pub struct MissingRequiredBase {
    /// The ref as the caller wrote it.
    pub requested: String,
    /// The commit it resolved to before the run.
    pub commit_id: String,
}

impl std::fmt::Display for MissingRequiredBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "requested review base '{}' ({}) is not among the bases this run resolved; \
             refusing to review an empty change",
            self.requested,
            short_sha(&self.commit_id),
        )
    }
}

impl std::error::Error for MissingRequiredBase {}

/// Whether the repository containing `path` is a partial clone, i.e. may lack
/// objects that only its promisor remote holds.
///
/// libgit2 never fetches on demand, so reading such an object fails with a bare
/// "object not found". The CLI uses this to explain that failure instead of
/// leaving the caller to suspect a damaged repository. Any inspection error
/// answers `false`: this only selects a hint, it never gates a review.
pub fn is_partial_clone_checkout(path: &Path) -> bool {
    git2::Repository::discover(path)
        .ok()
        .and_then(|repo| crate::review_workspace::is_partial_clone(&repo).ok())
        .unwrap_or(false)
}

/// Diff between two refs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diff {
    pub base: String,
    pub target: String,
    pub base_commit_id: String,
    pub target_commit_id: String,
    pub files: Vec<FileChange>,
    pub stats: DiffStats,
    pub commits: Vec<CommitInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub status: FileStatus,
    pub additions: usize,
    pub deletions: usize,
}

/// One path touched between two exact revisions, carrying the rename/copy
/// source when there is one.
///
/// Deliberately separate from [`FileChange`]. `FileChange` is the pack's
/// per-file diff row — line stats, serialized into artifacts — while this is
/// the rename-aware *path set* a test-scope decision is made from. Both come
/// from the same pinned base/target with the same rename detection, so they
/// describe the same change; they differ only in what they carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedPath {
    pub path: String,
    pub status: FileStatus,
    /// The pre-rename/pre-copy path. `Some` only for `Renamed`/`Copied`, and
    /// only when it actually differs from `path`.
    pub old_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
}

/// File mode carried by an entry in an exact Git tree.
///
/// This is intentionally separate from [`FileStatus`]: it describes what an
/// object *is*, not how it changed between two revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitTreeEntryKind {
    RegularFile,
    Symlink,
    Tree,
    Gitlink,
    Unsupported,
}

/// Internal prefix for a deterministic surrogate of a Git path component that
/// cannot be represented as UTF-8. Git forbids NUL in pathnames, so the NUL
/// sentinel makes this inventory key impossible to forge with a legal UTF-8
/// name even when the component is nested. Strip sentinels only at an output
/// boundary; never use the printable suffix as an identity key.
pub(crate) const NON_UTF8_GIT_PATH_PREFIX: &str = "\0<git-path-bytes:";

pub(crate) fn display_git_path(path: &str) -> String {
    // A surrogate for a nested component has the shape
    // `valid/dir/\0<git-path-bytes:...>`, so stripping only a leading NUL would
    // leak the sentinel into artifact JSON. Git forbids NUL anywhere in a real
    // pathname, which makes removing every internal sentinel unambiguous.
    path.replace('\0', "")
}

/// One entry from an exact commit tree, including non-regular entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitTreeEntry {
    pub path: String,
    pub object_id: String,
    pub mode: u32,
    pub kind: GitTreeEntryKind,
}

/// A tracked working-tree change relative to one exact target commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitWorktreeChange {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub status: git2::Delta,
    pub new_mode_raw: u32,
    pub new_mode: GitTreeEntryKind,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiffStats {
    pub files_changed: usize,
    pub additions: usize,
    pub deletions: usize,
    pub copied: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitInfo {
    pub id: String,
    pub short_id: String,
    pub author: String,
    pub email: String,
    pub date: String,
    pub message: String,
}

/// Information about a single branch
#[derive(Debug, Clone)]
pub struct BranchInfo {
    pub name: String,
    pub is_current: bool,
    pub is_remote: bool,
    pub remote_name: Option<String>,
}

/// List of branches in a repository
#[derive(Debug, Clone)]
pub struct BranchList {
    pub local: Vec<BranchInfo>,
    pub remote: Vec<BranchInfo>,
    pub current: Option<String>,
}

impl Repository {
    /// Open repository at path
    pub fn open(path: &Path) -> Result<Self> {
        let inner = Git2Repo::open(path)
            .with_context(|| format!("Failed to open git repository at {}", path.display()))?;

        Ok(Self {
            inner,
            path: path.to_path_buf(),
        })
    }

    /// Refresh refs needed for the current run when fetch is enabled.
    pub fn prepare_refs(&self, config: &Config) -> Result<()> {
        self.prepare_refs_with_transport(config, None)
    }

    pub(crate) fn prepare_refs_with_transport(
        &self,
        config: &Config,
        transport: Option<&transport::Transport>,
    ) -> Result<()> {
        self.prepare_refs_inner(config, transport, false)
    }

    pub(crate) fn refetch_partial_origin(
        &self,
        config: &Config,
        transport: Option<&transport::Transport>,
    ) -> Result<()> {
        self.prepare_refs_inner(config, transport, true)
            .context("partial review origin refetch failed; Git 2.36 or newer with --refetch and an accessible origin are required")
    }

    fn prepare_refs_inner(
        &self,
        config: &Config,
        transport: Option<&transport::Transport>,
        refetch: bool,
    ) -> Result<()> {
        if !config.do_fetch || self.inner.find_remote("origin").is_err() {
            return Ok(());
        }
        let transport = transport.map(transport::Transport::begin).transpose()?;
        let configure = |command: &mut std::process::Command| {
            if let Some(transport) = &transport {
                transport.configure(command, &self.path);
            } else {
                command.current_dir(&self.path);
            }
        };

        let mut fetch_origin = git_cmd();
        configure(&mut fetch_origin);
        fetch_origin.args([
            "-c",
            "core.hooksPath=",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "fetch",
            "--no-recurse-submodules",
            "--quiet",
            "--prune",
        ]);
        if refetch {
            fetch_origin.arg("--refetch");
        }
        fetch_origin.arg("origin");
        let fetch_origin = if let Some(transport) = &transport {
            transport.run(fetch_origin, "git fetch origin")?
        } else {
            crate::proc::spawn_wait_governed(fetch_origin, "git fetch origin")
                .context("Failed to run git fetch origin")?
        };

        if !fetch_origin.success() {
            anyhow::bail!("git fetch origin failed with status {}", fetch_origin);
        }

        if let Some(pr_number) = config.pr_number {
            let pr_ref = format!("pull/{pr_number}/head:refs/remotes/origin/pr/{pr_number}");
            let mut fetch_pr = git_cmd();
            configure(&mut fetch_pr);
            fetch_pr.args([
                "-c",
                "core.hooksPath=",
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "fetch",
                "--no-recurse-submodules",
                "--quiet",
            ]);
            if refetch {
                fetch_pr.arg("--refetch");
            }
            fetch_pr.args(["origin", &pr_ref]);
            let label = format!("git fetch PR #{pr_number}");
            let fetch_pr = if let Some(transport) = &transport {
                transport.run(fetch_pr, &label)?
            } else {
                crate::proc::spawn_wait_governed(fetch_pr, &label)
                    .with_context(|| format!("Failed to fetch PR ref for #{pr_number}"))?
            };

            if !fetch_pr.success() {
                anyhow::bail!("git fetch PR ref failed with status {}", fetch_pr);
            }
        }

        Ok(())
    }

    /// Commit id currently checked out (`HEAD`).
    ///
    /// Used to decide whether a diff-scoped tool that reads the working tree
    /// (e.g. semgrep `--baseline-commit`) may trust that tree as the analysed
    /// target: baseline scans only make sense when the analysed target is the
    /// commit actually checked out.
    pub fn head_commit_id(&self) -> Result<String> {
        let commit = self.inner.head()?.peel_to_commit()?;
        Ok(commit.id().to_string())
    }

    /// Resolve target branch/ref
    pub fn resolve_target(&self, config: &Config) -> Result<ResolvedRef> {
        if let Some(target) = &config.pinned_target {
            // A captured commit is an object identity, never a symbolic ref.
            // A legal branch name can itself be a forty-character hex string.
            let oid = git2::Oid::from_str(&target.commit_id)
                .context("the pinned review target is not a full object id")?;
            let commit_id = self
                .inner
                .find_commit(oid)
                .context("the pinned review target is unavailable")?;
            return Ok(ResolvedRef {
                commit_id: commit_id.id().to_string(),
                ..target.clone()
            });
        }
        let name = config.target.clone().unwrap_or_else(|| {
            self.inner
                .head()
                .ok()
                .and_then(|h| h.shorthand().map(String::from))
                .unwrap_or_else(|| "HEAD".to_string())
        });

        if let Some(pr_number) = config.pr_number {
            if let Some(commit_id) = config.pr_head_oid.as_deref()
                && self.resolve_ref(commit_id).is_ok()
            {
                return Ok(ResolvedRef {
                    name,
                    commit_id: commit_id.to_string(),
                    is_remote: true,
                });
            }

            let pr_ref = format!("origin/pr/{pr_number}");
            if let Ok(commit_id) = self.resolve_ref(&pr_ref) {
                return Ok(ResolvedRef {
                    name,
                    commit_id,
                    is_remote: true,
                });
            }
        }

        let (commit_id, is_remote) = if config.remote_mode {
            let remote_name = format!("origin/{}", name);
            let oid = self.resolve_ref(&remote_name)?;
            (oid, true)
        } else {
            let oid = self.resolve_ref(&name)?;
            (oid, false)
        };

        Ok(ResolvedRef {
            name,
            commit_id,
            is_remote,
        })
    }

    /// Resolve base branches.
    ///
    /// Resolution is lenient by design: a base this cannot resolve is reported
    /// and dropped, because an auto-detected base list is a set of guesses and a
    /// wrong guess must not abort the review. A base the caller *asked* for is
    /// not a guess, so [`Config::required_base`] turns that leniency off for it
    /// — see [`MissingRequiredBase`].
    pub fn resolve_bases(&self, config: &Config) -> Result<Vec<ResolvedRef>> {
        let mut resolved = Vec::new();

        for base in &config.bases {
            if let Some(pr_base_oid) = config.pr_base_oid.as_deref()
                && self.resolve_ref(pr_base_oid).is_ok()
            {
                resolved.push(ResolvedRef {
                    name: base.clone(),
                    commit_id: pr_base_oid.to_string(),
                    is_remote: true,
                });
                continue;
            }

            // Try local first, then remote
            let result = if config.remote_only {
                self.resolve_remote_only_base(base)
            } else if config.local_only {
                self.resolve_ref(base).map(|id| (id, false))
            } else {
                // Auto-fallback: try local, then remote
                self.resolve_ref(base)
                    .map(|id| (id, false))
                    .or_else(|_| self.resolve_remote_ref(base))
            };

            match result {
                Ok((commit_id, is_remote)) => {
                    resolved.push(ResolvedRef {
                        name: base.clone(),
                        commit_id,
                        is_remote,
                    });
                }
                Err(e) => {
                    if !config.quiet {
                        eprintln!("Warning: Could not resolve base '{}': {}", base, e);
                    }
                }
            }
        }

        if let Some(required) = &config.required_base {
            let Some(pinned) = resolved
                .iter_mut()
                .find(|base| base.commit_id == required.commit_id)
            else {
                return Err(MissingRequiredBase {
                    requested: required.name.clone(),
                    commit_id: required.commit_id.clone(),
                }
                .into());
            };
            // Resolution is finished, and it was done against the commit id so a
            // mid-run prune could not take the base away. What remains is the
            // display name every pack header carries (`Diff::base`): a reader
            // wants the ref they asked for, not the forty characters it was
            // pinned to. The id stays in `commit_id`, which is what every range
            // computation from here on actually uses.
            pinned.name.clone_from(&required.name);
        }

        Ok(resolved)
    }

    /// Generate diffs between target and all bases
    /// Skips bases that have the same commit as target (would produce empty diff)
    pub fn generate_diffs(
        &self,
        target: &ResolvedRef,
        bases: &[ResolvedRef],
        quiet: bool,
    ) -> Result<Vec<Diff>> {
        use colored::Colorize;
        let mut diffs = Vec::new();

        for base in bases {
            // Skip if base and target point to same commit (empty diff)
            if base.commit_id == target.commit_id {
                if !quiet {
                    eprintln!(
                        "  {} Skipping '{}' - same commit as target ({})",
                        "ℹ".blue(),
                        base.name,
                        short_sha(&base.commit_id)
                    );
                }
                continue;
            }
            let diff = self.diff_refs(base, target)?;
            diffs.push(diff);
        }

        Ok(diffs)
    }

    /// Resolve the commits that should anchor target diffs.
    ///
    /// Base display metadata stays intact, but `commit_id` is moved from the
    /// base tip to the merge-base with the target. When histories are unrelated,
    /// fall back to the original base tip so callers still get the best local
    /// comparison available.
    ///
    /// [`Config::required_base_exact`] opts the one requested base out of that
    /// normalization, so its pinned `commit_id` anchors the diff verbatim and
    /// the review covers `base..target` literally. Auto-detected bases, and
    /// every base of a run that did not ask for it, are untouched.
    pub fn resolve_diff_bases(
        &self,
        config: &Config,
        target: &ResolvedRef,
        bases: &[ResolvedRef],
    ) -> Vec<ResolvedRef> {
        use colored::Colorize;

        let quiet = config.quiet;
        // Matched on the commit id, the same identity `resolve_bases` pinned the
        // requested base to — a ref name could have been re-pointed since.
        let exact_base_commit = config
            .required_base_exact
            .then_some(config.required_base.as_ref())
            .flatten()
            .map(|required| required.commit_id.as_str());

        bases
            .iter()
            .map(|base| {
                if base.commit_id == target.commit_id {
                    return base.clone();
                }

                if exact_base_commit == Some(base.commit_id.as_str()) {
                    return base.clone();
                }

                match self.merge_base(&base.commit_id, &target.commit_id) {
                    Ok(merge_base) => {
                        let mut diff_base = base.clone();
                        diff_base.commit_id = merge_base;
                        diff_base
                    }
                    Err(err) => {
                        if !quiet {
                            eprintln!(
                                "  {} Could not resolve merge-base for '{}' and target {}; using base tip ({})",
                                "⚠".yellow(),
                                base.name,
                                short_sha(&target.commit_id),
                                err
                            );
                        }
                        base.clone()
                    }
                }
            })
            .collect()
    }

    /// Generate diff between two refs
    pub(crate) fn diff_refs(&self, base: &ResolvedRef, target: &ResolvedRef) -> Result<Diff> {
        let base_commit = self
            .inner
            .find_commit(git2::Oid::from_str(&base.commit_id)?)?;
        let target_commit = self
            .inner
            .find_commit(git2::Oid::from_str(&target.commit_id)?)?;

        let base_tree = base_commit.tree()?;
        let target_tree = target_commit.tree()?;

        let mut opts = canonical_diff_options();

        let mut diff =
            self.inner
                .diff_tree_to_tree(Some(&base_tree), Some(&target_tree), Some(&mut opts))?;

        // Enable rename/copy detection (like git diff -M -C)
        let mut find_opts = git2::DiffFindOptions::new();
        find_opts.renames(true);
        find_opts.copies(true);
        find_opts.rename_threshold(RENAME_SIMILARITY_THRESHOLD);
        diff.find_similar(Some(&mut find_opts))?;

        // Collect file changes with per-file line stats
        let mut files = Vec::new();
        let num_deltas = diff.deltas().len();
        for i in 0..num_deltas {
            let Some(delta) = diff.get_delta(i) else {
                continue;
            };
            let path = delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();

            let status = match delta.status() {
                git2::Delta::Added => FileStatus::Added,
                git2::Delta::Deleted => FileStatus::Deleted,
                git2::Delta::Modified => FileStatus::Modified,
                git2::Delta::Renamed => FileStatus::Renamed,
                git2::Delta::Copied => FileStatus::Copied,
                _ => FileStatus::Modified,
            };

            // Extract per-file additions/deletions from patch
            let (additions, deletions) = match git2::Patch::from_diff(&diff, i) {
                Ok(Some(patch)) => {
                    let (_, adds, dels) = patch.line_stats().unwrap_or((0, 0, 0));
                    (adds, dels)
                }
                _ => (0, 0),
            };

            files.push(FileChange {
                path,
                status,
                additions,
                deletions,
            });
        }

        // Get stats
        let diff_stats = diff.stats()?;
        let copied_count = files
            .iter()
            .filter(|f| f.status == FileStatus::Copied)
            .count();
        let stats = DiffStats {
            files_changed: diff_stats.files_changed(),
            additions: diff_stats.insertions(),
            deletions: diff_stats.deletions(),
            copied: copied_count,
        };

        // Get commits in range
        let commits = self.commits_between(&base.commit_id, &target.commit_id)?;

        Ok(Diff {
            base: base.name.clone(),
            target: target.name.clone(),
            base_commit_id: base.commit_id.clone(),
            target_commit_id: target.commit_id.clone(),
            files,
            stats,
            commits,
        })
    }

    /// Rename-aware path set for one base→target range.
    ///
    /// Same two commits and the same rename/copy detection [`diff_refs`] uses,
    /// so the two cannot describe different changes. What it deliberately does
    /// NOT do is build a [`git2::Patch`] per file — computing hunks for every
    /// delta is the expensive half of `diff_refs`, and a scope decision needs
    /// paths and statuses, not hunks.
    pub(crate) fn changed_paths(
        &self,
        base: &ResolvedRef,
        target: &ResolvedRef,
    ) -> Result<Vec<ChangedPath>> {
        let base_commit = self
            .inner
            .find_commit(git2::Oid::from_str(&base.commit_id)?)?;
        let target_commit = self
            .inner
            .find_commit(git2::Oid::from_str(&target.commit_id)?)?;

        let mut opts = DiffOptions::new();
        // No context lines and no patch generation: only the delta list is read.
        opts.context_lines(0);
        let mut diff = self.inner.diff_tree_to_tree(
            Some(&base_commit.tree()?),
            Some(&target_commit.tree()?),
            Some(&mut opts),
        )?;

        let mut find_opts = git2::DiffFindOptions::new();
        find_opts.renames(true);
        find_opts.copies(true);
        find_opts.rename_threshold(RENAME_SIMILARITY_THRESHOLD);
        diff.find_similar(Some(&mut find_opts))?;

        let mut paths = Vec::new();
        for delta in diff.deltas() {
            let new_path = delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let status = match delta.status() {
                git2::Delta::Added => FileStatus::Added,
                git2::Delta::Deleted => FileStatus::Deleted,
                git2::Delta::Modified => FileStatus::Modified,
                git2::Delta::Renamed => FileStatus::Renamed,
                git2::Delta::Copied => FileStatus::Copied,
                _ => FileStatus::Modified,
            };
            // The pre-rename side is the whole reason this method exists: which
            // ecosystem owns a rename is decided by where the content came
            // from, and `FileChange` (the pack's diff row) never carried it.
            let old_path = matches!(status, FileStatus::Renamed | FileStatus::Copied)
                .then(|| {
                    delta
                        .old_file()
                        .path()
                        .map(|p| p.to_string_lossy().to_string())
                })
                .flatten()
                .filter(|old| old != &new_path);
            paths.push(ChangedPath {
                path: new_path,
                status,
                old_path,
            });
        }
        Ok(paths)
    }

    /// Get commits between two refs.
    ///
    /// At most `MAX_COMMITS` entries are returned. When the real commit count exceeds
    /// that limit the list is truncated to the first `MAX_COMMITS - 2` commits plus a
    /// sentinel entry and the very last commit, so callers always have both ends of the
    /// range and a visible note about the omitted middle section.
    pub(crate) fn commits_between(
        &self,
        base_id: &str,
        target_id: &str,
    ) -> Result<Vec<CommitInfo>> {
        let mut revwalk = self.inner.revwalk()?;

        let target_oid = git2::Oid::from_str(target_id)?;
        let base_oid = git2::Oid::from_str(base_id)?;

        revwalk.push(target_oid)?;
        revwalk.hide(base_oid)?;
        revwalk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::REVERSE)?;

        let mut commits = Vec::new();

        for oid in revwalk {
            let oid = oid?;
            let commit = self.inner.find_commit(oid)?;

            let info = CommitInfo {
                id: oid.to_string(),
                short_id: {
                    let full = oid.to_string();
                    short_sha(&full).to_string()
                },
                author: commit.author().name().unwrap_or("Unknown").to_string(),
                email: commit.author().email().unwrap_or("").to_string(),
                date: chrono::DateTime::from_timestamp(commit.time().seconds(), 0)
                    .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S").to_string())
                    .unwrap_or_default(),
                message: commit.summary().unwrap_or("").to_string(),
            };

            commits.push(info);
        }

        truncate_commit_list(&mut commits);

        Ok(commits)
    }

    /// Resolve a ref name to commit ID
    fn resolve_ref(&self, name: &str) -> Result<String> {
        // Try as branch
        if let Ok(branch) = self.inner.find_branch(name, git2::BranchType::Local)
            && let Some(target) = branch.get().target()
        {
            return self.peel_to_commit_id(target, name);
        }

        // Try as reference
        if let Ok(reference) = self.inner.find_reference(name)
            && let Some(target) = reference.target()
        {
            return self.peel_to_commit_id(target, name);
        }

        // Try as commit
        if let Ok(obj) = self.inner.revparse_single(name) {
            return self.peel_to_commit_id(obj.id(), name);
        }

        anyhow::bail!("Could not resolve ref: {}", name)
    }

    /// Every resolved ref is later used as a commit (merge-base, `find_commit`).
    /// An annotated tag names a tag object, so peel it to the tagged commit; an
    /// object that is not a commit-ish (a tree or blob) is not a reviewable ref.
    fn peel_to_commit_id(&self, oid: git2::Oid, name: &str) -> Result<String> {
        let commit = self
            .inner
            .find_object(oid, None)
            .and_then(|object| object.peel_to_commit())
            .with_context(|| format!("ref '{name}' does not point to a commit"))?;
        Ok(commit.id().to_string())
    }

    /// Resolve a base under `--remote-only`: check `origin/<base>` first, and
    /// fall back to an explicit full 40-character commit OID without masking
    /// missing remote-ref errors for non-OID or hex-only branch names.
    fn resolve_remote_only_base(&self, base: &str) -> Result<(String, bool)> {
        self.resolve_remote_ref(base).or_else(|remote_err| {
            if parse_full_oid(base).is_some() {
                self.resolve_explicit_commit_oid(base).map(|id| (id, false))
            } else {
                Err(remote_err)
            }
        })
    }

    /// Resolve an explicit full commit OID (e.g. a SHA passed on the CLI or
    /// pinned by `prview gate`) without falling back to local branch names.
    fn resolve_explicit_commit_oid(&self, spec: &str) -> Result<String> {
        let oid = parse_full_oid(spec)
            .with_context(|| format!("'{}' is not a full commit object id", spec))?;
        self.peel_to_commit_id(oid, spec)
    }

    /// Resolve a remote ref
    fn resolve_remote_ref(&self, name: &str) -> Result<(String, bool)> {
        let remote_name = if name.starts_with("origin/") {
            name.to_string()
        } else {
            format!("origin/{}", name)
        };

        // Try as remote branch
        if let Ok(branch) = self
            .inner
            .find_branch(&remote_name, git2::BranchType::Remote)
            && let Some(target) = branch.get().target()
        {
            return Ok((self.peel_to_commit_id(target, &remote_name)?, true));
        }

        // Try refs/remotes/
        let ref_name = format!("refs/remotes/{}", remote_name);
        if let Ok(reference) = self.inner.find_reference(&ref_name)
            && let Some(target) = reference.target()
        {
            return Ok((self.peel_to_commit_id(target, &remote_name)?, true));
        }

        anyhow::bail!("Could not resolve remote ref: {}", remote_name)
    }

    /// Generate patch for a single commit
    pub fn commit_patch(&self, commit_id: &str) -> Result<String> {
        let oid = git2::Oid::from_str(commit_id)?;
        let commit = self.inner.find_commit(oid)?;

        let parent = commit.parent(0).ok();
        let parent_tree = parent.as_ref().map(|p| p.tree()).transpose()?;
        let commit_tree = commit.tree()?;

        let mut opts = canonical_diff_options();
        let diff = self.inner.diff_tree_to_tree(
            parent_tree.as_ref(),
            Some(&commit_tree),
            Some(&mut opts),
        )?;

        Ok(Self::diff_to_patch(&diff))
    }

    /// Compute the merge-base (best common ancestor) of two commits.
    ///
    /// Diffing from the merge-base — rather than the base tip — is what keeps a
    /// review pack showing only the target's own changes when the base branch
    /// has moved on independently after divergence.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<String> {
        let a_oid = git2::Oid::from_str(a)?;
        let b_oid = git2::Oid::from_str(b)?;
        Ok(self.inner.merge_base(a_oid, b_oid)?.to_string())
    }

    /// Whether `ancestor` is an ancestor of `descendant`.
    ///
    /// A commit is its own ancestor, matching `git merge-base --is-ancestor`.
    /// `graph_descendant_of` answers the strict question, so equality is
    /// handled here rather than left to differ from the shell equivalent.
    pub(crate) fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        let ancestor_oid = git2::Oid::from_str(ancestor)?;
        let descendant_oid = git2::Oid::from_str(descendant)?;
        if ancestor_oid == descendant_oid {
            return Ok(true);
        }
        Ok(self
            .inner
            .graph_descendant_of(descendant_oid, ancestor_oid)?)
    }

    /// True if the commit is a merge commit (more than one parent).
    pub fn is_merge_commit(&self, commit_id: &str) -> Result<bool> {
        let oid = git2::Oid::from_str(commit_id)?;
        let commit = self.inner.find_commit(oid)?;
        Ok(commit.parent_count() > 1)
    }

    /// Generate patch for a single commit, filtered to specific file paths.
    pub fn commit_patch_scoped(&self, commit_id: &str, paths: &[&str]) -> Result<String> {
        let oid = git2::Oid::from_str(commit_id)?;
        let commit = self.inner.find_commit(oid)?;

        let parent = commit.parent(0).ok();
        let parent_tree = parent.as_ref().map(|p| p.tree()).transpose()?;
        let commit_tree = commit.tree()?;

        let mut opts = canonical_diff_options();
        for path in paths {
            opts.pathspec(path);
        }

        let diff = self.inner.diff_tree_to_tree(
            parent_tree.as_ref(),
            Some(&commit_tree),
            Some(&mut opts),
        )?;

        Ok(Self::diff_to_patch(&diff))
    }

    /// True if the commit's first-parent diff touches at least one of `paths`.
    ///
    /// Lightweight membership test: it inspects the delta count only and never
    /// formats a patch, so it is far cheaper than calling [`commit_patch_scoped`]
    /// just to check emptiness. With an empty `paths` slice no pathspec is set,
    /// so any non-empty commit is reported as touching (mirrors the pathspec
    /// semantics of `commit_patch_scoped`).
    pub fn commit_touches_paths(&self, commit_id: &str, paths: &[&str]) -> Result<bool> {
        let oid = git2::Oid::from_str(commit_id)?;
        let commit = self.inner.find_commit(oid)?;

        let parent = commit.parent(0).ok();
        let parent_tree = parent.as_ref().map(|p| p.tree()).transpose()?;
        let commit_tree = commit.tree()?;

        let mut opts = DiffOptions::new();
        for path in paths {
            opts.pathspec(path);
        }

        let diff = self.inner.diff_tree_to_tree(
            parent_tree.as_ref(),
            Some(&commit_tree),
            Some(&mut opts),
        )?;

        Ok(diff.deltas().len() > 0)
    }

    /// Generate WIP diff (HEAD vs working tree including staged + unstaged), filtered to paths.
    /// Returns empty string if no WIP changes match the given paths.
    pub fn wip_diff_scoped(&self, paths: &[&str]) -> Result<String> {
        let head = self.inner.head()?.peel_to_tree()?;

        let mut opts = canonical_diff_options();
        for path in paths {
            opts.pathspec(path);
        }

        // HEAD → index (staged changes)
        let staged = self
            .inner
            .diff_tree_to_index(Some(&head), None, Some(&mut opts))?;

        // index → workdir (unstaged changes). Include untracked files — and
        // their content — so a brand-new, never-added file shows up under --wip
        // with its full added lines, not just a bare header.
        let mut opts2 = canonical_diff_options();
        opts2.include_untracked(true);
        opts2.recurse_untracked_dirs(true);
        opts2.show_untracked_content(true);
        for path in paths {
            opts2.pathspec(path);
        }
        let unstaged = self.inner.diff_index_to_workdir(None, Some(&mut opts2))?;

        let mut patch = Self::diff_to_patch(&staged);
        let unstaged_patch = Self::diff_to_patch(&unstaged);
        if !unstaged_patch.is_empty() {
            if !patch.is_empty() {
                patch.push('\n');
            }
            patch.push_str(&unstaged_patch);
        }

        Ok(patch)
    }

    /// List files with WIP changes (staged + unstaged), filtered to given paths.
    pub fn wip_files_scoped(&self, paths: &[&str]) -> Result<Vec<String>> {
        let head = self.inner.head()?.peel_to_tree()?;

        let mut opts = DiffOptions::new();
        for path in paths {
            opts.pathspec(path);
        }
        let staged = self
            .inner
            .diff_tree_to_index(Some(&head), None, Some(&mut opts))?;

        let mut opts2 = DiffOptions::new();
        opts2.include_untracked(true);
        opts2.recurse_untracked_dirs(true);
        for path in paths {
            opts2.pathspec(path);
        }
        let unstaged = self.inner.diff_index_to_workdir(None, Some(&mut opts2))?;

        let mut files: Vec<String> = Vec::new();
        for diff in [&staged, &unstaged] {
            for i in 0..diff.deltas().len() {
                if let Some(delta) = diff.get_delta(i) {
                    let path = delta
                        .new_file()
                        .path()
                        .or_else(|| delta.old_file().path())
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if !files.contains(&path) {
                        files.push(path);
                    }
                }
            }
        }

        Ok(files)
    }

    /// Get the repository path
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Working directory resolved by libgit2 for this repository.
    ///
    /// Unlike [`Self::path`], this remains the checkout root when the repository
    /// was opened through its `.git` directory. Bare repositories return None.
    pub(crate) fn workdir(&self) -> Option<&Path> {
        self.inner.workdir()
    }

    /// Enumerate every entry in one exact commit tree.
    ///
    /// The input must be a full object id. Branch names, abbreviated ids and
    /// implicit `HEAD` are deliberately rejected so callers cannot label bytes
    /// with a revision other than the one that was actually opened.
    pub(crate) fn tree_entries_at_oid(&self, commit_oid: &str) -> Result<Vec<GitTreeEntry>> {
        let tree = self.exact_commit_tree(commit_oid)?;
        let mut entries = Vec::new();
        let walked = tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            let Some(name) = entry.name() else {
                let path = format!(
                    "{dir}{NON_UTF8_GIT_PATH_PREFIX}{}>",
                    hex_bytes(entry.name_bytes())
                );
                entries.push(GitTreeEntry {
                    path,
                    object_id: entry.id().to_string(),
                    mode: entry.filemode_raw() as u32,
                    kind: GitTreeEntryKind::Unsupported,
                });
                return if entry.kind() == Some(git2::ObjectType::Tree) {
                    // libgit2 cannot provide a UTF-8 prefix for descendants of
                    // this tree. The surrogate entry preserves provenance and
                    // Skip keeps valid siblings analyzable.
                    git2::TreeWalkResult::Skip
                } else {
                    git2::TreeWalkResult::Ok
                };
            };
            let path = format!("{dir}{name}");
            entries.push(GitTreeEntry {
                path,
                object_id: entry.id().to_string(),
                mode: entry.filemode_raw() as u32,
                kind: git_tree_entry_kind(entry.filemode()),
            });
            git2::TreeWalkResult::Ok
        });
        walked?;
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(entries)
    }

    /// Enumerate the logical target tree, expanding gitlinks at their pinned
    /// OIDs from local object stores. Symlinks remain entries, never traversed
    /// paths. Use this for project detection and Cargo planning; raw tree
    /// consumers keep [`Self::tree_entries_at_oid`]'s superproject-only view.
    pub(crate) fn tree_entries_with_gitlinks_at_oid(
        &self,
        commit_oid: &str,
    ) -> Result<Vec<GitTreeEntry>> {
        fn expand(repo: &Repository, oid: &str, depth: usize) -> Result<Vec<GitTreeEntry>> {
            anyhow::ensure!(
                depth < 16,
                "nested submodule depth exceeds offline snapshot limit"
            );
            let mut entries = repo.tree_entries_at_oid(oid)?;
            let mut children = Vec::new();
            for link in entries
                .iter()
                .filter(|entry| entry.kind == GitTreeEntryKind::Gitlink)
            {
                let relative = crate::paths::validate_repo_relative_str(&link.path)?;
                let operator_root = repo.inner.workdir().unwrap_or(&repo.path);
                let pinned_oid = git2::Oid::from_str(&link.object_id)?;
                let sub_repo = worktree::open_pinned_gitlink(
                    &repo.inner,
                    operator_root,
                    relative,
                    pinned_oid,
                )?;
                let sub = Repository {
                    inner: sub_repo,
                    path: operator_root.join(relative),
                };
                for mut entry in expand(&sub, &link.object_id, depth + 1)
                    .with_context(|| format!("expanding pinned submodule {}", link.path))?
                {
                    entry.path = format!("{}/{}", link.path, entry.path);
                    children.push(entry);
                }
            }
            entries.extend(children);
            entries.sort_by(|left, right| left.path.cmp(&right.path));
            Ok(entries)
        }

        expand(self, commit_oid, 0)
    }

    /// Return exact bytes for a regular blob in one exact commit tree.
    ///
    /// `Ok(None)` means the path is absent. Non-regular entries are rejected;
    /// callers that need their mode should use [`Self::tree_entries_at_oid`].
    pub(crate) fn regular_blob_bytes_at_oid(
        &self,
        commit_oid: &str,
        file_path: &str,
    ) -> Result<Option<Vec<u8>>> {
        let safe_path = crate::paths::validate_repo_relative_str(file_path)?;
        let tree = self.exact_commit_tree(commit_oid)?;
        let entry = match tree.get_path(safe_path) {
            Ok(entry) => entry,
            Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if git_tree_entry_kind(entry.filemode()) != GitTreeEntryKind::RegularFile {
            anyhow::bail!("Git tree path is not a regular file: {file_path}");
        }
        let blob = self.inner.find_blob(entry.id())?;
        Ok(Some(blob.content().to_vec()))
    }

    /// Tracked changes between an exact target commit and the current index /
    /// working directory, with rename detection enabled.
    ///
    /// Untracked files are excluded at diff construction time. The caller
    /// supplies provenance separately; this helper never computes or relabels
    /// a worktree digest.
    pub(crate) fn worktree_changes_from_oid(
        &self,
        target_oid: &str,
    ) -> Result<Vec<GitWorktreeChange>> {
        let tree = self.exact_commit_tree(target_oid)?;
        let mut options = DiffOptions::new();
        options
            .include_untracked(false)
            .include_typechange(true)
            .include_unreadable(true);
        let mut diff = self
            .inner
            .diff_tree_to_workdir_with_index(Some(&tree), Some(&mut options))?;
        let mut find = git2::DiffFindOptions::new();
        find.renames(true)
            .renames_from_rewrites(true)
            .rename_threshold(RENAME_SIMILARITY_THRESHOLD);
        diff.find_similar(Some(&mut find))?;

        let mut changes = Vec::new();
        for delta in diff.deltas() {
            let old_path = diff_path_to_string(delta.old_file().path())?;
            let new_path = diff_path_to_string(delta.new_file().path())?;
            changes.push(GitWorktreeChange {
                old_path,
                new_path,
                status: delta.status(),
                new_mode_raw: i32::from(delta.new_file().mode()) as u32,
                new_mode: git_tree_entry_kind(i32::from(delta.new_file().mode())),
            });
        }
        changes.sort_by(|left, right| {
            left.old_path
                .as_deref()
                .or(left.new_path.as_deref())
                .cmp(&right.old_path.as_deref().or(right.new_path.as_deref()))
        });
        Ok(changes)
    }

    /// Whether one tracked path differs between an exact target commit and the
    /// current index / working directory.
    ///
    /// The diff is narrowed to `path` at construction time (a literal path,
    /// never a glob) and needs no rename detection, so the caller does not pay
    /// for a whole tree to ask about one file. Untracked content is excluded.
    ///
    /// The target-to-index and index-to-working-tree axes are read apart, as
    /// the snapshot-integrity check does: a change staged and then reverted in
    /// the working file cancels out in one combined tree-to-workdir diff. Both
    /// diffs load the index from disk rather than a copy cached before the
    /// checks ran.
    ///
    /// The target is also read against the working directory with no index
    /// in between. An index entry flagged `--skip-worktree` or
    /// `--assume-unchanged` reads as unchanged on the index-to-working-tree
    /// axis whatever the working file holds (libgit2's `maybe_modified` trusts
    /// both flags, as the status read does), yet a tool reads the working file.
    /// A tree entry carries no flags, and the working file is hashed through
    /// libgit2's built-in filters, so a line-ending conversion is not a change.
    /// Those are `crlf` and `ident` alone: libgit2 runs no clean driver a
    /// repository configures. `ident` folds whatever lies between `$Id` and the
    /// next `$` into `$Id$`, so bytes placed there on purpose read as unchanged;
    /// only code running during the checks writes such bytes, and that code can
    /// edit the Cargo home's configuration just as well, which no comparison of
    /// the reviewed tree can speak for.
    pub(crate) fn tracked_path_differs_from_oid(
        &self,
        target_oid: &str,
        path: &str,
    ) -> Result<bool> {
        let tree = self.exact_commit_tree(target_oid)?;
        let mut options = DiffOptions::new();
        options
            .include_untracked(false)
            .include_typechange(true)
            .include_unreadable(true)
            .disable_pathspec_match(true)
            .pathspec(path);
        let staged = self
            .inner
            .diff_tree_to_index(Some(&tree), None, Some(&mut options))?;
        if staged.deltas().next().is_some() {
            return Ok(true);
        }
        let working = self.inner.diff_index_to_workdir(None, Some(&mut options))?;
        if working.deltas().next().is_some() {
            return Ok(true);
        }
        let on_disk = self
            .inner
            .diff_tree_to_workdir(Some(&tree), Some(&mut options))?;
        Ok(on_disk.deltas().next().is_some())
    }

    /// Whether an exact commit holds an entry that names `file_path` only
    /// under ASCII case folding: the path, or the path through a parent,
    /// spelled in another case, such as `.cargo/Audit.toml` or
    /// `.Cargo/audit.toml`.
    ///
    /// A checkout on a case-insensitive filesystem, the default on macOS and
    /// Windows, resolves such an entry where a tool asks for `file_path`. An
    /// exact tree lookup that finds nothing there therefore does not show the
    /// tool read nothing. A symlink or submodule spelled in another case on
    /// the way counts too, since it resolves to content the tree does not
    /// describe.
    pub(crate) fn case_variant_at_commit(&self, commit_oid: &str, file_path: &str) -> Result<bool> {
        let safe_path = crate::paths::validate_repo_relative_str(file_path)?;
        let components = safe_path
            .components()
            .map(|component| component.as_os_str().to_str())
            .collect::<Option<Vec<_>>>()
            .with_context(|| format!("Path is not UTF-8: {file_path}"))?;
        let tree = self.exact_commit_tree(commit_oid)?;
        self.case_variant_below(&tree, &components, false)
    }

    fn case_variant_below(
        &self,
        tree: &git2::Tree<'_>,
        components: &[&str],
        varied: bool,
    ) -> Result<bool> {
        let Some((first, rest)) = components.split_first() else {
            return Ok(false);
        };
        for entry in tree.iter() {
            let Some(name) = entry.name() else {
                continue;
            };
            if !name.eq_ignore_ascii_case(first) {
                continue;
            }
            let varied = varied || name != *first;
            if rest.is_empty() {
                if varied {
                    return Ok(true);
                }
                continue;
            }
            if entry.kind() == Some(git2::ObjectType::Tree) {
                let subtree = self.inner.find_tree(entry.id())?;
                if self.case_variant_below(&subtree, rest, varied)? {
                    return Ok(true);
                }
            } else if varied {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn exact_commit_tree(&self, commit_oid: &str) -> Result<git2::Tree<'_>> {
        if commit_oid.len() != 40 {
            anyhow::bail!("Expected a full 40-character commit OID: {commit_oid}");
        }
        let oid = git2::Oid::from_str(commit_oid)
            .with_context(|| format!("Invalid commit OID: {commit_oid}"))?;
        let commit = self
            .inner
            .find_commit(oid)
            .with_context(|| format!("Commit object is unavailable: {commit_oid}"))?;
        Ok(commit.tree()?)
    }

    /// Whether `file_path` is a REGULAR FILE in the tree of `commit_ref`.
    ///
    /// Answers "does the REVIEWED commit contain this file" without materialising
    /// a worktree — the snapshot carries exactly this tree, so the tree lookup is
    /// the same answer for a fraction of the cost. An `Err` means the question
    /// could not be asked (unreadable repo, unknown ref), which callers must not
    /// confuse with a confirmed absence.
    ///
    /// A symlink answers `false`. Git stores one as a blob whose bytes are the
    /// link target, so mere existence in the tree says nothing about what a tool
    /// would end up reading: a `Cargo.toml` the reviewed commit replaced with a
    /// link to an external manifest exists here, yet cargo would follow it out of
    /// the snapshot and earn a foreign tree's verdict under the reviewed commit.
    /// Callers ask this to decide whether the reviewed tree really carries a file
    /// they can trust, and only a regular file answers that. This matches
    /// [`Self::dirs_containing_at_commit`], which ignores symlink entries for the
    /// same reason.
    pub fn regular_file_at_commit(&self, commit_ref: &str, file_path: &str) -> Result<bool> {
        let safe_path = crate::paths::validate_repo_relative_str(file_path)?;
        let tree = self.inner.revparse_single(commit_ref)?.peel_to_tree()?;
        let Ok(entry) = tree.get_path(safe_path) else {
            return Ok(false);
        };
        Ok(entry.kind() == Some(git2::ObjectType::Blob)
            && entry.filemode() != i32::from(git2::FileMode::Link))
    }

    /// The blob an exact commit holds as a regular file at `file_path`, or
    /// `None` when the commit has no entry there. This is the identity of what
    /// a checkout of the commit would let a tool read at that path.
    ///
    /// Anything else is an error, not an absence. That covers a symlink or
    /// submodule at the path, and a nearest existing parent that is not a
    /// directory, such as a symlinked `.cargo`. A checkout resolves those to
    /// content this tree does not describe. Callers that compare two commits
    /// must therefore treat an error as "may differ".
    pub(crate) fn regular_blob_at_commit(
        &self,
        commit_oid: &str,
        file_path: &str,
    ) -> Result<Option<git2::Oid>> {
        let safe_path = crate::paths::validate_repo_relative_str(file_path)?;
        let tree = self.exact_commit_tree(commit_oid)?;
        match tree.get_path(safe_path) {
            Ok(entry)
                if entry.kind() == Some(git2::ObjectType::Blob)
                    && entry.filemode() != i32::from(git2::FileMode::Link) =>
            {
                return Ok(Some(entry.id()));
            }
            Ok(_) => anyhow::bail!("{file_path} is not a regular file in {commit_oid}"),
            Err(error) if error.code() == git2::ErrorCode::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        for parent in safe_path.ancestors().skip(1) {
            if parent.as_os_str().is_empty() {
                break;
            }
            if let Ok(entry) = tree.get_path(parent) {
                anyhow::ensure!(
                    entry.kind() == Some(git2::ObjectType::Tree),
                    "{} is not a directory in {commit_oid}",
                    parent.display()
                );
                break;
            }
        }
        Ok(None)
    }

    /// Directories of `commit_ref` that contain `file_name`, repo-relative and
    /// sorted, searching at most `max_depth` levels below the root (the root
    /// itself is depth 0, reported as an empty string).
    ///
    /// Used to find where the reviewed commit keeps a manifest the local
    /// checkout has somewhere else. Walking the TREE rather than a materialised
    /// worktree is what makes this safe: git trees are not traversed through
    /// symlinks, so a directory the reviewed commit replaced with a symlink to
    /// somewhere outside the repository simply has no entries here.
    pub fn dirs_containing_at_commit(
        &self,
        commit_ref: &str,
        file_name: &str,
        max_depth: usize,
    ) -> Result<Vec<String>> {
        let tree = self.inner.revparse_single(commit_ref)?.peel_to_tree()?;
        let mut found = Vec::new();
        self.collect_dirs_containing(&tree, "", file_name, max_depth, &mut found)?;
        found.sort();
        Ok(found)
    }

    fn collect_dirs_containing(
        &self,
        tree: &git2::Tree<'_>,
        prefix: &str,
        file_name: &str,
        depth_left: usize,
        found: &mut Vec<String>,
    ) -> Result<()> {
        for entry in tree.iter() {
            let Some(name) = entry.name() else { continue };
            match entry.kind() {
                // A symlink is stored as a blob with a link filemode; it names a
                // file only in the checkout, never in the tree.
                Some(git2::ObjectType::Blob)
                    if name == file_name && entry.filemode() != i32::from(git2::FileMode::Link) =>
                {
                    found.push(prefix.to_string());
                }
                Some(git2::ObjectType::Tree) if depth_left > 0 => {
                    let child = entry.to_object(&self.inner)?.peel_to_tree()?;
                    let child_prefix = if prefix.is_empty() {
                        name.to_string()
                    } else {
                        format!("{prefix}/{name}")
                    };
                    self.collect_dirs_containing(
                        &child,
                        &child_prefix,
                        file_name,
                        depth_left - 1,
                        found,
                    )?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Whether ANY regular file in the tree of `commit_ref` satisfies `matches`,
    /// stopping at the first hit. The predicate receives the repo-relative path.
    ///
    /// Symlinks and gitlinks are skipped, as in [`Self::regular_file_at_commit`]:
    /// only bytes the reviewed commit actually carries count as its content.
    ///
    /// Unlike [`Self::dirs_containing_at_commit`] this walk is deliberately NOT
    /// depth-bounded. Callers use it to conclude ABSENCE ("the reviewed commit
    /// has no Python source anywhere"), and a bounded search cannot prove that —
    /// it would only manufacture confident false skips for deep layouts.
    pub fn any_file_at_commit(
        &self,
        commit_ref: &str,
        matches: impl Fn(&Path) -> bool,
    ) -> Result<bool> {
        let tree = self.inner.revparse_single(commit_ref)?.peel_to_tree()?;
        let mut found = false;
        let walked = tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if entry.kind() != Some(git2::ObjectType::Blob)
                || entry.filemode() == i32::from(git2::FileMode::Link)
            {
                return git2::TreeWalkResult::Ok;
            }
            let Some(name) = entry.name() else {
                return git2::TreeWalkResult::Ok;
            };
            if matches(Path::new(&format!("{dir}{name}"))) {
                found = true;
                return git2::TreeWalkResult::Abort;
            }
            git2::TreeWalkResult::Ok
        });
        // A hit is an answer even if aborting the walk surfaced as an error;
        // only an EMPTY result depends on the walk having completed, and
        // concluding absence from a failed walk is what callers must not do.
        if found {
            return Ok(true);
        }
        walked?;
        Ok(false)
    }

    /// Read file content at a specific commit/ref
    pub fn file_at_commit(&self, commit_ref: &str, file_path: &str) -> Result<String> {
        let obj = self.inner.revparse_single(commit_ref)?;
        let tree = obj.peel_to_tree()?;
        let safe_path = crate::paths::validate_repo_relative_str(file_path)?;
        let entry = tree.get_path(safe_path)?;
        let blob = self.inner.find_blob(entry.id())?;
        Ok(String::from_utf8_lossy(blob.content()).to_string())
    }

    /// Get diff for a specific file between two refs
    pub fn file_diff(&self, base: &str, target: &str, file_path: &str) -> Result<String> {
        let base_obj = self.inner.revparse_single(base)?;
        let target_obj = self.inner.revparse_single(target)?;
        let safe_path = crate::paths::validate_repo_relative_str(file_path)?;

        let base_tree = base_obj.peel_to_tree()?;
        let target_tree = target_obj.peel_to_tree()?;

        // Shared options plus the one path filter local to this call
        let mut opts = canonical_diff_options();
        opts.pathspec(safe_path);

        let diff =
            self.inner
                .diff_tree_to_tree(Some(&base_tree), Some(&target_tree), Some(&mut opts))?;

        Ok(Self::diff_to_patch(&diff))
    }

    /// Get full diff between two refs
    pub fn full_diff(&self, base: &str, target: &str) -> Result<String> {
        let base_obj = self.inner.revparse_single(base)?;
        let target_obj = self.inner.revparse_single(target)?;

        let base_tree = base_obj.peel_to_tree()?;
        let target_tree = target_obj.peel_to_tree()?;

        let mut opts = canonical_diff_options();
        let mut diff =
            self.inner
                .diff_tree_to_tree(Some(&base_tree), Some(&target_tree), Some(&mut opts))?;

        // Enable rename/copy detection (like git diff -M -C)
        let mut find_opts = git2::DiffFindOptions::new();
        find_opts.renames(true);
        find_opts.copies(true);
        find_opts.rename_threshold(RENAME_SIMILARITY_THRESHOLD);
        diff.find_similar(Some(&mut find_opts))?;

        Ok(Self::diff_to_patch(&diff))
    }

    /// Full diff between two refs restricted to `paths`, with rename/copy
    /// detection.
    ///
    /// Unlike per-path [`file_diff`](Self::file_diff), this keeps a rename's
    /// old-path side visible: a rename `old -> new` where `new` is in scope is
    /// emitted as a single rename/delete delta carrying `old`, instead of a bare
    /// addition of `new`. A delta is kept when *either* end is in `paths`, so the
    /// scoped patch never drops the deletion of the pre-rename path.
    pub fn scoped_full_diff(&self, base: &str, target: &str, paths: &[&str]) -> Result<String> {
        let base_obj = self.inner.revparse_single(base)?;
        let target_obj = self.inner.revparse_single(target)?;
        let base_tree = base_obj.peel_to_tree()?;
        let target_tree = target_obj.peel_to_tree()?;

        // No pathspec here: rename detection needs both ends of the diff, and a
        // pathspec on the new path alone would hide the old-path delete before
        // find_similar can pair them. We filter by scope membership afterwards.
        let mut opts = canonical_diff_options();
        let mut diff =
            self.inner
                .diff_tree_to_tree(Some(&base_tree), Some(&target_tree), Some(&mut opts))?;
        let mut find_opts = git2::DiffFindOptions::new();
        find_opts.renames(true);
        find_opts.copies(true);
        find_opts.rename_threshold(RENAME_SIMILARITY_THRESHOLD);
        diff.find_similar(Some(&mut find_opts))?;

        let scope: std::collections::HashSet<&str> = paths.iter().copied().collect();
        let in_scope = |p: Option<&Path>| {
            p.map(|p| scope.contains(p.to_string_lossy().as_ref()))
                .unwrap_or(false)
        };

        let mut patch = Vec::new();
        if let Err(e) = diff.print(git2::DiffFormat::Patch, |delta, _hunk, line| {
            if !in_scope(delta.new_file().path()) && !in_scope(delta.old_file().path()) {
                return true; // skip every line of an out-of-scope delta
            }
            push_patch_line(&mut patch, &delta, &line);
            true
        }) {
            eprintln!("[prview] warning: scoped diff patch formatting failed: {e}");
        }
        Ok(String::from_utf8_lossy(&patch).to_string())
    }

    /// Convert a git2 Diff to a unified patch string (see [`push_patch_line`]).
    fn diff_to_patch(diff: &git2::Diff<'_>) -> String {
        let mut patch = Vec::new();
        if let Err(e) = diff.print(git2::DiffFormat::Patch, |delta, _hunk, line| {
            push_patch_line(&mut patch, &delta, &line);
            true
        }) {
            eprintln!("[prview] warning: diff patch formatting failed: {e}");
        }
        String::from_utf8_lossy(&patch).to_string()
    }

    /// List all branches (local and remote)
    pub fn list_branches(&self) -> Result<BranchList> {
        let mut local = Vec::new();
        let mut remote = Vec::new();

        // Get current branch name
        let current = self
            .inner
            .head()
            .ok()
            .and_then(|h| h.shorthand().map(String::from));

        // List local branches
        for branch_result in self.inner.branches(Some(git2::BranchType::Local))? {
            let (branch, _) = branch_result?;
            if let Some(name) = branch.name()? {
                local.push(BranchInfo {
                    name: name.to_string(),
                    is_current: current.as_deref() == Some(name),
                    is_remote: false,
                    remote_name: None,
                });
            }
        }

        // List remote branches
        for branch_result in self.inner.branches(Some(git2::BranchType::Remote))? {
            let (branch, _) = branch_result?;
            if let Some(name) = branch.name()? {
                // Skip HEAD refs like origin/HEAD
                if name.ends_with("/HEAD") {
                    continue;
                }
                // Extract remote name (e.g., "origin" from "origin/main")
                let remote_name = name.split('/').next().map(String::from);
                // Get the branch name without remote prefix
                let short_name = name.split('/').skip(1).collect::<Vec<_>>().join("/");

                remote.push(BranchInfo {
                    name: short_name,
                    is_current: false,
                    is_remote: true,
                    remote_name,
                });
            }
        }

        // Sort branches alphabetically
        local.sort_by(|a, b| a.name.cmp(&b.name));
        remote.sort_by(|a, b| a.name.cmp(&b.name));

        Ok(BranchList {
            local,
            remote,
            current,
        })
    }

    /// Get the current branch name
    pub fn current_branch(&self) -> Option<String> {
        self.inner
            .head()
            .ok()
            .and_then(|h| h.shorthand().map(String::from))
    }
}

fn git_tree_entry_kind(mode: i32) -> GitTreeEntryKind {
    match mode {
        mode if mode == i32::from(git2::FileMode::Blob)
            || mode == i32::from(git2::FileMode::BlobExecutable)
            || mode == i32::from(git2::FileMode::BlobGroupWritable) =>
        {
            GitTreeEntryKind::RegularFile
        }
        mode if mode == i32::from(git2::FileMode::Link) => GitTreeEntryKind::Symlink,
        mode if mode == i32::from(git2::FileMode::Tree) => GitTreeEntryKind::Tree,
        mode if mode == i32::from(git2::FileMode::Commit) => GitTreeEntryKind::Gitlink,
        _ => GitTreeEntryKind::Unsupported,
    }
}

fn diff_path_to_string(path: Option<&Path>) -> Result<Option<String>> {
    path.map(|path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("Git diff contains a non-UTF-8 path"))
    })
    .transpose()
}

/// Append one line printed by [`git2::Diff::print`] to a unified patch.
///
/// git2's `line.content()` does not include the origin character (+/-/space),
/// so it is prepended for content lines. A copy's file header gets the
/// `copy from`/`copy to` lines Git prints for every copy: libgit2 prints them
/// only when the copy is unchanged, and without them a copy that also changes
/// cannot be told from a rename of a file that still exists.
fn push_patch_line(patch: &mut Vec<u8>, delta: &git2::DiffDelta<'_>, line: &git2::DiffLine<'_>) {
    let origin = line.origin();
    if origin == '+' || origin == '-' || origin == ' ' {
        patch.push(origin as u8);
    }
    let content = line.content();
    if origin == 'F'
        && delta.status() == git2::Delta::Copied
        && !content.windows(11).any(|window| window == b"\ncopy from ")
        && let (Some(old), Some(new)) =
            (delta.old_file().path_bytes(), delta.new_file().path_bytes())
        && let Some(first_line) = content.iter().position(|&byte| byte == b'\n')
    {
        let (diff_git, rest) = content.split_at(first_line + 1);
        patch.extend_from_slice(diff_git);
        for (label, path) in [("copy from ", old), ("copy to ", new)] {
            patch.extend_from_slice(label.as_bytes());
            patch.extend_from_slice(&quote_patch_path(path));
            patch.push(b'\n');
        }
        patch.extend_from_slice(rest);
        return;
    }
    patch.extend_from_slice(content);
}

/// Quote a path for a patch header line the way Git and libgit2 do.
fn quote_patch_path(path: &[u8]) -> Vec<u8> {
    let plain = |byte: &u8| (b' '..=b'~').contains(byte) && !matches!(byte, b'"' | b'\\');
    if path.first() != Some(&b'!') && path.iter().all(plain) {
        return path.to_vec();
    }
    let mut quoted = vec![b'"'];
    for &byte in path {
        match byte {
            0x07..=0x0d => quoted.extend_from_slice(&[b'\\', b"abtnvfr"[usize::from(byte - 0x07)]]),
            b'"' | b'\\' => quoted.extend_from_slice(&[b'\\', byte]),
            b' '..=b'~' => quoted.push(byte),
            _ => quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
        }
    }
    quoted.push(b'"');
    quoted
}

fn truncate_commit_list(commits: &mut Vec<CommitInfo>) {
    if commits.len() <= MAX_COMMITS {
        return;
    }

    let total_before = commits.len();
    let last = commits.pop().expect("len > MAX_COMMITS implies non-empty");
    commits.truncate(MAX_COMMITS - 2);
    let omitted = total_before.saturating_sub(commits.len() + 1);
    commits.push(CommitInfo {
        id: String::from(TRUNCATED_COMMIT_SENTINEL_ID),
        short_id: String::from(TRUNCATED_COMMIT_SENTINEL_SHORT_ID),
        author: String::from("[prview]"),
        email: String::new(),
        date: String::new(),
        message: format!(
            "[commit list truncated: omitted {} commit{} beyond the {} entry limit; last commit follows]",
            omitted,
            if omitted == 1 { "" } else { "s" },
            MAX_COMMITS
        ),
    });
    commits.push(last);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{test_config_builder, test_generic_profile};
    use std::fs;
    use std::io::Write;
    use std::process::Stdio;

    fn run_git(repo: &Path, args: &[&str]) {
        let status = git_cmd()
            .args(args)
            .current_dir(repo)
            .status()
            .expect("git command");
        assert!(status.success(), "git {:?} failed with {status}", args);
    }

    fn git_with_input(repo: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
        let mut child = git_cmd()
            .args(args)
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "prview test")
            .env("GIT_AUTHOR_EMAIL", "prview@example.test")
            .env("GIT_COMMITTER_NAME", "prview test")
            .env("GIT_COMMITTER_EMAIL", "prview@example.test")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git object command");
        child
            .stdin
            .take()
            .expect("git stdin")
            .write_all(input)
            .expect("write git object input");
        let output = child
            .wait_with_output()
            .expect("wait for git object command");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn nested_non_utf8_git_path_has_no_nul_at_the_output_boundary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let blob = String::from_utf8(git_with_input(
            tmp.path(),
            &["hash-object", "-w", "--stdin"],
            b"raw path fixture\n",
        ))
        .expect("blob oid")
        .trim()
        .to_owned();
        let mut subtree_record = format!("100644 blob {blob}\t").into_bytes();
        subtree_record.extend_from_slice(b"\xff\0");
        let subtree = String::from_utf8(git_with_input(
            tmp.path(),
            &["mktree", "-z"],
            &subtree_record,
        ))
        .expect("subtree oid")
        .trim()
        .to_owned();
        let root_record = format!("040000 tree {subtree}\tdir\0");
        let root = String::from_utf8(git_with_input(
            tmp.path(),
            &["mktree", "-z"],
            root_record.as_bytes(),
        ))
        .expect("root tree oid")
        .trim()
        .to_owned();
        let commit = String::from_utf8(git_with_input(
            tmp.path(),
            &["commit-tree", &root],
            b"nested non-UTF-8 path\n",
        ))
        .expect("commit oid")
        .trim()
        .to_owned();

        let repo = Repository::open(tmp.path()).expect("open fixture repository");
        let entry = repo
            .tree_entries_at_oid(&commit)
            .expect("walk exact tree")
            .into_iter()
            .find(|entry| entry.kind == GitTreeEntryKind::Unsupported)
            .expect("nested non-UTF-8 entry");
        assert_eq!(entry.path, format!("dir/{NON_UTF8_GIT_PATH_PREFIX}ff>"));
        let display = display_git_path(&entry.path);
        assert_eq!(display, "dir/<git-path-bytes:ff>");
        assert!(
            !display.contains('\0'),
            "artifact-facing paths must never contain the internal NUL sentinel"
        );
    }

    fn write_commit(repo: &Path, name: &str, body: &str) -> String {
        fs::write(repo.join(name), body).expect("write fixture");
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

    #[test]
    fn resolve_ref_peels_tags_to_the_tagged_commit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let tagged = write_commit(tmp.path(), "file.txt", "tagged\n");
        run_git(
            tmp.path(),
            &[
                "-c",
                "user.name=prview test",
                "-c",
                "user.email=prview@example.test",
                "-c",
                "tag.gpgsign=false",
                "tag",
                "-a",
                "v1.0.0",
                "-m",
                "annotated",
            ],
        );
        run_git(tmp.path(), &["tag", "light"]);
        let head = write_commit(tmp.path(), "file.txt", "after tag\n");
        assert_ne!(tagged, head);

        let repo = Repository::open(tmp.path()).expect("repo");
        let tag_object = repo
            .inner
            .revparse_single("v1.0.0")
            .expect("annotated tag")
            .id()
            .to_string();
        assert_ne!(
            tag_object, tagged,
            "fixture must be an annotated tag object"
        );

        for name in ["v1.0.0", "refs/tags/v1.0.0", tag_object.as_str(), "light"] {
            assert_eq!(repo.resolve_ref(name).expect(name), tagged, "{name}");
        }
        // Branches and commits keep their own id.
        assert_eq!(repo.resolve_ref("main").expect("main"), head);
        assert_eq!(repo.resolve_ref(&head).expect("commit sha"), head);
        // A tree is not a reviewable ref.
        assert!(repo.resolve_ref("HEAD^{tree}").is_err());
    }

    /// Minimal text pair on which patience and Myers disagree: Myers reports
    /// +3/-2, patience +5/-4 (same +N/-N signature as the eleven Codescribe
    /// PR225 files whose `report.json` counts did not match `full.patch`).
    const NUMSTAT_FIXTURE_BEFORE: &str = "a {\n  x: 0;\n}\n\nb {\n  x: 0;\n}\n";
    const NUMSTAT_FIXTURE_AFTER: &str = "b {\n  x: 0;\n}\n\na {\n  x: 0;\n  y: 1;\n}\n";

    /// `git apply --numstat` over a unified patch, reduced to what these
    /// tests need: added and removed content lines, file headers excluded.
    fn numstat_of_patch(patch: &str) -> (usize, usize) {
        let mut added = 0;
        let mut removed = 0;
        for line in patch.lines() {
            if line.starts_with("+++ ") || line.starts_with("--- ") {
                continue;
            }
            if line.starts_with('+') {
                added += 1;
            } else if line.starts_with('-') {
                removed += 1;
            }
        }
        (added, removed)
    }

    fn resolved(name: &str, commit_id: &str) -> ResolvedRef {
        ResolvedRef {
            name: name.to_string(),
            commit_id: commit_id.to_string(),
            is_remote: false,
        }
    }

    fn init_numstat_fixture_repo() -> (tempfile::TempDir, String, String) {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let base = write_commit(tmp.path(), "f.txt", NUMSTAT_FIXTURE_BEFORE);
        let head = write_commit(tmp.path(), "f.txt", NUMSTAT_FIXTURE_AFTER);
        (tmp, base, head)
    }

    fn assert_standard_prefixes(patch: &str, path: &str) {
        assert!(
            patch.contains(&format!("diff --git a/{path} b/{path}\n")),
            "missing canonical diff header in:\n{patch}"
        );
        assert!(
            patch.contains(&format!("--- a/{path}\n+++ b/{path}\n")),
            "missing canonical hunk headers in:\n{patch}"
        );
    }

    /// Patch artifacts are a prview contract, so display-only repository Git
    /// configuration cannot change the path-prefix format their consumers see.
    #[test]
    fn patch_generators_ignore_mnemonic_and_no_prefix_configuration() {
        for config in [None, Some("diff.mnemonicPrefix"), Some("diff.noprefix")] {
            let (tmp, base, head) = init_numstat_fixture_repo();
            if let Some(config) = config {
                run_git(tmp.path(), &["config", config, "true"]);
            }
            let repo = Repository::open(tmp.path()).expect("repo");

            for patch in [
                repo.full_diff(&base, &head).expect("full diff"),
                repo.file_diff(&base, &head, "f.txt").expect("file diff"),
                repo.scoped_full_diff(&base, &head, &["f.txt"])
                    .expect("scoped full diff"),
                repo.commit_patch(&head).expect("commit patch"),
                repo.commit_patch_scoped(&head, &["f.txt"])
                    .expect("scoped commit patch"),
            ] {
                assert_standard_prefixes(&patch, "f.txt");
            }

            fs::write(tmp.path().join("f.txt"), "working tree change\n")
                .expect("write working tree change");
            let wip = repo.wip_diff_scoped(&["f.txt"]).expect("wip diff");
            assert_standard_prefixes(&wip, "f.txt");
        }
    }

    /// Per-file counts and totals come from the same hunks as every patch the
    /// pack ships: `full.patch`, the per-file patch and the scoped patch all
    /// agree with `diff_refs` on a fixture where the algorithm choice matters.
    #[test]
    fn diff_refs_numstat_matches_the_patches_on_a_patience_divergent_fixture() {
        let (tmp, base, head) = init_numstat_fixture_repo();
        let repo = Repository::open(tmp.path()).expect("repo");

        let diff = repo
            .diff_refs(&resolved("main", &base), &resolved("head", &head))
            .expect("diff refs");
        assert_eq!(diff.files.len(), 1, "{:?}", diff.files);
        let file = &diff.files[0];
        assert_eq!(file.path, "f.txt");

        let full = repo.full_diff(&base, &head).expect("full diff");
        let expected = numstat_of_patch(&full);
        assert_eq!((file.additions, file.deletions), expected, "{full}");
        assert_eq!((diff.stats.additions, diff.stats.deletions), expected);
        assert_eq!(diff.stats.files_changed, 1);

        let single = repo.file_diff(&base, &head, "f.txt").expect("file diff");
        assert_eq!(numstat_of_patch(&single), expected, "{single}");
        let scoped = repo
            .scoped_full_diff(&base, &head, &["f.txt"])
            .expect("scoped diff");
        assert_eq!(numstat_of_patch(&scoped), expected, "{scoped}");
    }

    /// The canonical algorithm is Myers, as `git diff --numstat` and GitHub
    /// count it: this fixture is +3/-2 everywhere. Patience would say +5/-4.
    #[test]
    fn diff_refs_counts_lines_the_way_native_git_numstat_does() {
        let (tmp, base, head) = init_numstat_fixture_repo();
        let repo = Repository::open(tmp.path()).expect("repo");

        let diff = repo
            .diff_refs(&resolved("main", &base), &resolved("head", &head))
            .expect("diff refs");
        assert_eq!((diff.files[0].additions, diff.files[0].deletions), (3, 2));
        assert_eq!((diff.stats.additions, diff.stats.deletions), (3, 2));

        let full = repo.full_diff(&base, &head).expect("full diff");
        assert_eq!(numstat_of_patch(&full), (3, 2), "{full}");
    }

    /// Unchanged content stays invisible on every path: a file the range does
    /// not touch has no `diff_refs` entry, no line counts and an empty patch.
    #[test]
    fn unchanged_file_has_no_numstat_and_no_patch_on_any_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let base = write_commit(tmp.path(), "f.txt", NUMSTAT_FIXTURE_BEFORE);
        let head = write_commit(tmp.path(), "other.txt", "other\n");
        let repo = Repository::open(tmp.path()).expect("repo");

        let diff = repo
            .diff_refs(&resolved("main", &base), &resolved("head", &head))
            .expect("diff refs");
        assert!(
            diff.files.iter().all(|file| file.path != "f.txt"),
            "{:?}",
            diff.files
        );
        assert_eq!((diff.stats.additions, diff.stats.deletions), (1, 0));
        assert_eq!(
            repo.file_diff(&base, &head, "f.txt").expect("file diff"),
            ""
        );
        assert_eq!(
            repo.scoped_full_diff(&base, &head, &["f.txt"])
                .expect("scoped diff"),
            ""
        );
    }

    /// The API signals read a copy from its section header: a patch must
    /// carry `copy from` for every copy it detects, exactly once, whether or
    /// not the copy changes (libgit2 prints it only for an unchanged one).
    #[test]
    fn patches_name_a_detected_copy_in_its_section_header() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let body: String = (0..20)
            .map(|index| format!("export const value{index} = {index};\n"))
            .collect();
        let base = write_commit(tmp.path(), "base.ts", &body);
        // Copies are looked for among the files the same diff modifies.
        fs::write(
            tmp.path().join("copy.ts"),
            body.replace("value3 = 3", "value3 = 30"),
        )
        .expect("write copy");
        fs::write(tmp.path().join("same.ts"), &body).expect("write exact copy");
        run_git(tmp.path(), &["add", "copy.ts", "same.ts"]);
        let head = write_commit(
            tmp.path(),
            "base.ts",
            &body.replace("value19 = 19", "value19 = 190"),
        );

        let repo = Repository::open(tmp.path()).expect("repo");
        for patch in [
            repo.full_diff(&base, &head).expect("full diff"),
            repo.scoped_full_diff(&base, &head, &["copy.ts", "same.ts"])
                .expect("scoped diff"),
        ] {
            assert!(
                patch.contains(
                    "diff --git a/base.ts b/copy.ts\ncopy from base.ts\ncopy to copy.ts\nindex "
                ),
                "{patch}"
            );
            assert_eq!(patch.matches("copy to same.ts\n").count(), 1, "{patch}");
            assert_eq!(patch.matches("copy from ").count(), 2, "{patch}");
        }
    }

    /// End to end, as the review pack reads it: a copy that changes an
    /// export's signature leaves the export of its source in place.
    #[test]
    fn a_changed_copy_removes_nothing_from_its_source_in_the_js_ts_signals() {
        use crate::artifacts::signal;

        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let mut body: String = (0..18)
            .map(|index| format!("export const value{index} = {index};\n"))
            .collect();
        body.push_str("export function api(value: number): number { return value; }\n");
        body.push_str("// revision 1\n");
        let base = write_commit(tmp.path(), "base.ts", &body);
        fs::write(
            tmp.path().join("copy.ts"),
            body.replace("value: number): number", "value: string): string"),
        )
        .expect("write copy");
        run_git(tmp.path(), &["add", "copy.ts"]);
        let head = write_commit(
            tmp.path(),
            "base.ts",
            &body.replace("revision 1", "revision 2"),
        );

        let repo = Repository::open(tmp.path()).expect("repo");
        let patch = repo.full_diff(&base, &head).expect("full diff");
        assert!(patch.contains("copy from base.ts\n"), "{patch}");

        let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
        assert!(public.removed.is_empty(), "{:?}", public.removed);
        assert!(public.changed.is_empty(), "{:?}", public.changed);
        let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
        assert!(
            breaking.iter().all(|finding| finding.file != "base.ts"),
            "{breaking:?}"
        );
    }

    #[test]
    fn quote_patch_path_quotes_like_git() {
        assert_eq!(quote_patch_path(b"src/a b.ts"), b"src/a b.ts");
        assert_eq!(quote_patch_path(b"!bang.ts"), b"\"!bang.ts\"");
        assert_eq!(
            quote_patch_path(b"a\tb\"c\\d.ts"),
            b"\"a\\tb\\\"c\\\\d.ts\""
        );
        assert_eq!(
            quote_patch_path("za\u{17c}\u{f3}\u{142}\u{107}.ts".as_bytes()),
            b"\"za\\305\\274\\303\\263\\305\\202\\304\\207.ts\""
        );
    }

    fn init_repo_with_diverged_local_base() -> (tempfile::TempDir, String, String) {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let _initial_oid = write_commit(tmp.path(), "file.txt", "initial\n");
        run_git(tmp.path(), &["checkout", "-q", "-b", "base"]);
        let local_base_oid = write_commit(tmp.path(), "base.txt", "local base\n");
        run_git(tmp.path(), &["checkout", "-q", "-b", "feature"]);
        let head_oid = write_commit(tmp.path(), "feature.txt", "feature\n");
        run_git(tmp.path(), &["checkout", "-q", "base"]);
        let github_base_oid = write_commit(tmp.path(), "base.txt", "github base\n");
        assert_ne!(local_base_oid, github_base_oid);
        (tmp, head_oid, github_base_oid)
    }

    /// One exact path: `a[1].lock` is a file name, not a pattern matching
    /// `a1.lock`. Untracked content and other paths do not count; a change to
    /// the asked path does, restoring it clears it, and deleting it counts.
    #[test]
    fn tracked_path_differs_from_oid_asks_about_one_literal_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        write_commit(tmp.path(), "a1.lock", "one\n");
        write_commit(tmp.path(), "a[1].lock", "bracket\n");
        let target = write_commit(tmp.path(), "other.txt", "other\n");
        let repo = Repository::open(tmp.path()).expect("open repo");
        let differs = |path: &str| {
            repo.tracked_path_differs_from_oid(&target, path)
                .expect("status")
        };

        assert!(!differs("a1.lock"));
        fs::write(tmp.path().join("untracked.lock"), "new\n").expect("untracked");
        fs::write(tmp.path().join("other.txt"), "edited\n").expect("edit other");
        assert!(
            !differs("a1.lock"),
            "untracked and other paths do not count"
        );

        fs::write(tmp.path().join("a1.lock"), "one\ntwo\n").expect("edit lock");
        assert!(differs("a1.lock"));
        assert!(
            !differs("a[1].lock"),
            "the asked path is literal, never a glob"
        );

        fs::write(tmp.path().join("a1.lock"), "one\n").expect("restore lock");
        assert!(!differs("a1.lock"));
        fs::remove_file(tmp.path().join("a1.lock")).expect("delete lock");
        assert!(differs("a1.lock"), "a deleted lock differs too");
    }

    /// A lock rewritten and staged, then restored in the working file: the
    /// combined tree-to-workdir diff is empty (`git diff HEAD` shows nothing),
    /// but the index still differs from the target, so the path differs. The
    /// handle is opened before the index changes, so this also proves the index
    /// is read from disk, not from a copy cached when the handle was opened.
    #[test]
    fn tracked_path_differs_from_oid_keeps_a_staged_change_the_worktree_restored() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let target = write_commit(tmp.path(), "Cargo.lock", "target\n");
        let repo = Repository::open(tmp.path()).expect("open repo");
        assert!(
            !repo
                .tracked_path_differs_from_oid(&target, "Cargo.lock")
                .expect("status")
        );

        fs::write(tmp.path().join("Cargo.lock"), "rewritten\n").expect("rewrite lock");
        run_git(tmp.path(), &["add", "Cargo.lock"]);
        fs::write(tmp.path().join("Cargo.lock"), "target\n").expect("restore lock");

        assert!(
            repo.tracked_path_differs_from_oid(&target, "Cargo.lock")
                .expect("status"),
            "a staged rewrite hidden by restored working bytes still differs"
        );
    }

    /// A lock flagged `--skip-worktree` or `--assume-unchanged`, then rewritten
    /// on disk as cargo rewrites a lock its manifest outgrew. The status read
    /// and the index-to-worktree diff both trust the flag and see nothing, yet
    /// cargo reads the working file. The target-to-worktree read carries no
    /// index flags.
    #[test]
    fn tracked_path_differs_from_oid_sees_through_index_skip_flags() {
        for flag in ["--skip-worktree", "--assume-unchanged"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            run_git(tmp.path(), &["init", "-q", "-b", "main"]);
            let target = write_commit(tmp.path(), "Cargo.lock", "target\n");
            run_git(tmp.path(), &["update-index", flag, "Cargo.lock"]);
            fs::write(tmp.path().join("Cargo.lock"), "rewritten by cargo\n").expect("rewrite lock");
            let repo = Repository::open(tmp.path()).expect("open repo");
            assert!(
                repo.inner.statuses(None).expect("status").is_empty(),
                "{flag} hides the rewrite from the status read"
            );
            assert!(
                repo.tracked_path_differs_from_oid(&target, "Cargo.lock")
                    .expect("status"),
                "{flag} does not hide the rewrite from the target-to-worktree read"
            );

            fs::write(tmp.path().join("Cargo.lock"), "target\n").expect("restore lock");
            assert!(
                !repo
                    .tracked_path_differs_from_oid(&target, "Cargo.lock")
                    .expect("status"),
                "{flag}: restoring the target's bytes clears it"
            );
        }
    }

    /// A clean filter driver the repository configures is Git's, not
    /// libgit2's. libgit2 registers only its built-in `crlf` and `ident`
    /// filters (`filter.c`) and runs no `filter.<name>.clean` command, so a
    /// driver that cleans a rewritten lock back to the target's bytes, and
    /// hides the rewrite from `git status`, hides nothing from this read.
    #[cfg(unix)]
    #[test]
    fn tracked_path_differs_from_oid_runs_no_configured_clean_filter() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let target = write_commit(tmp.path(), "Cargo.lock", "target\n");
        let git_dir = tmp.path().join(".git");
        fs::write(git_dir.join("pristine.lock"), "target\n").expect("pristine copy");
        fs::create_dir_all(git_dir.join("info")).expect("info dir");
        fs::write(
            git_dir.join("info").join("attributes"),
            "Cargo.lock filter=pristine\n",
        )
        .expect("attributes");
        run_git(
            tmp.path(),
            &[
                "config",
                "filter.pristine.clean",
                "cat >/dev/null; cat .git/pristine.lock",
            ],
        );
        // The same size as the target's bytes: Git trusts a size change in
        // the index without running the driver, so only an equal-size
        // rewrite reaches it.
        fs::write(tmp.path().join("Cargo.lock"), "hidden\n").expect("rewrite lock");

        let status = git_cmd()
            .args(["status", "--porcelain"])
            .current_dir(tmp.path())
            .output()
            .expect("git status");
        assert!(status.status.success(), "git status failed");
        assert!(
            status.stdout.is_empty(),
            "Git's driver cleans the rewrite away: {}",
            String::from_utf8_lossy(&status.stdout)
        );
        let repo = Repository::open(tmp.path()).expect("open repo");
        assert!(
            repo.tracked_path_differs_from_oid(&target, "Cargo.lock")
                .expect("status"),
            "libgit2 runs no configured driver, so the rewrite still differs"
        );
    }

    /// Commit a tree built in the object database, with each file's path as
    /// its content. Entries that a case-insensitive filesystem would merge
    /// stay apart here.
    fn object_commit(repo: &git2::Repository, entries: &[(&str, git2::FileMode)]) -> String {
        let empty = repo
            .find_tree(
                repo.treebuilder(None)
                    .expect("builder")
                    .write()
                    .expect("empty tree"),
            )
            .expect("find empty tree");
        let mut update = git2::build::TreeUpdateBuilder::new();
        for (path, mode) in entries {
            let blob = repo.blob(path.as_bytes()).expect("blob");
            update.upsert(*path, blob, *mode);
        }
        let tree = repo
            .find_tree(update.create_updated(repo, &empty).expect("tree"))
            .expect("find tree");
        let signature = git2::Signature::now("Test", "test@example.com").expect("signature");
        repo.commit(None, &signature, &signature, "tree", &tree, &[])
            .expect("commit")
            .to_string()
    }

    /// On a case-insensitive filesystem, `.cargo/Audit.toml` or
    /// `.Cargo/audit.toml` is the file a tool asking for `.cargo/audit.toml`
    /// reads. Every component is folded. A differently cased parent that does
    /// not lead to the file, and neighbours that only share a prefix, are not
    /// variants.
    #[test]
    fn case_variant_at_commit_folds_every_component() {
        use git2::FileMode::{Blob, Link};
        let tmp = tempfile::tempdir().expect("tempdir");
        let raw = git2::Repository::init(tmp.path()).expect("init");
        let repo = Repository::open(tmp.path()).expect("open repo");
        let variant = |entries: &[(&str, git2::FileMode)]| {
            repo.case_variant_at_commit(&object_commit(&raw, entries), ".cargo/audit.toml")
                .expect("tree")
        };

        assert!(!variant(&[]), "an empty tree has no variant");
        assert!(
            !variant(&[(".cargo/audit.toml", Blob)]),
            "the exact spelling is not a variant"
        );
        assert!(
            !variant(&[
                (".cargo/audit.toml.off", Blob),
                (".cargo/config.toml", Blob),
                ("audit.toml", Blob),
            ]),
            "neighbours are not variants"
        );
        assert!(
            !variant(&[(".Cargo/config.toml", Blob)]),
            "a differently cased parent without the file is not one"
        );
        assert!(variant(&[(".cargo/Audit.toml", Blob)]));
        assert!(variant(&[(".CARGO/audit.toml", Blob)]));
        assert!(
            variant(&[(".cargo/audit.toml", Blob), (".Cargo/AUDIT.TOML", Blob)]),
            "a variant beside the exact file still counts"
        );
        assert!(
            variant(&[(".Cargo", Link)]),
            "a differently cased symlink on the way counts"
        );
        assert!(variant(&[(".cargo/AUDIT.toml", Link)]));
    }

    fn init_repo_with_advanced_base() -> (tempfile::TempDir, String, String, String) {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git(tmp.path(), &["init", "-q", "-b", "main"]);
        let merge_base = write_commit(tmp.path(), "own.rs", "pub fn own() -> u8 { 1 }\n");
        run_git(tmp.path(), &["checkout", "-q", "-b", "feature"]);
        let target = write_commit(tmp.path(), "own.rs", "pub fn own() -> u8 { 2 }\n");
        run_git(tmp.path(), &["checkout", "-q", "main"]);
        let _advance_one = write_commit(
            tmp.path(),
            "unrelated.rs",
            "pub fn unrelated_one() -> u8 { 1 }\n",
        );
        let base_tip = write_commit(
            tmp.path(),
            "unrelated.rs",
            "pub fn unrelated_one() -> u8 { 1 }\npub fn unrelated_two() -> u8 { 2 }\n",
        );
        run_git(tmp.path(), &["checkout", "-q", "feature"]);
        (tmp, merge_base, target, base_tip)
    }

    fn commit(id_suffix: usize) -> CommitInfo {
        let full_id = format!("{id_suffix:040x}");
        CommitInfo {
            short_id: short_sha(&full_id).to_string(),
            id: full_id,
            author: format!("Author {id_suffix}"),
            email: format!("author{id_suffix}@example.com"),
            date: format!("2024-01-{day:02}T00:00:00", day = (id_suffix % 28) + 1),
            message: format!("commit {id_suffix}"),
        }
    }

    #[test]
    fn test_resolved_ref_creation() {
        let resolved = ResolvedRef {
            name: "feature/test".to_string(),
            commit_id: "abc123def456".to_string(),
            is_remote: false,
        };
        assert_eq!(resolved.name, "feature/test");
        assert_eq!(resolved.commit_id, "abc123def456");
        assert!(!resolved.is_remote);
    }

    #[test]
    fn resolve_diff_bases_uses_merge_base_and_preserves_display_base() {
        let (tmp, merge_base, _target, base_tip) = init_repo_with_advanced_base();
        let config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["main"])
            .profile(test_generic_profile())
            .build();

        let repo = Repository::open(tmp.path()).expect("open repo");
        let resolved_target = repo.resolve_target(&config).expect("resolve target");
        let resolved_bases = repo.resolve_bases(&config).expect("resolve bases");
        assert_eq!(resolved_bases[0].commit_id, base_tip);

        let diff_bases = repo.resolve_diff_bases(&config, &resolved_target, &resolved_bases);

        assert_eq!(diff_bases[0].name, "main");
        assert_eq!(diff_bases[0].commit_id, merge_base);
        let diffs = repo
            .generate_diffs(&resolved_target, &diff_bases, true)
            .expect("generate diffs");
        let files: Vec<_> = diffs
            .iter()
            .flat_map(|diff| diff.files.iter().map(|file| file.path.as_str()))
            .collect();
        assert_eq!(files, vec!["own.rs"]);
    }

    /// The push path's one question is "what did this push deliver?", and
    /// merge-base normalization answers a different one as soon as the pre-push
    /// commit stops being an ancestor of the new tip — a force-push. The fixture
    /// is that shape: `main` and `feature` diverged, so `main` is not an
    /// ancestor of the target. With `Config::required_base_exact` the pinned
    /// base anchors the diff verbatim and the review is `base..target` literally,
    /// which includes `unrelated.rs` disappearing — content the force-push
    /// removed, and part of what it delivered. Without it the same run reviews
    /// `merge-base..target`, a different and larger range.
    #[test]
    fn resolve_diff_bases_keeps_a_pinned_exact_base_verbatim() {
        let (tmp, merge_base, target, base_tip) = init_repo_with_advanced_base();
        let repo = Repository::open(tmp.path()).expect("open repo");
        let mut config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["main"])
            .profile(test_generic_profile())
            .build();
        config.quiet = true;

        let resolved_target = repo.resolve_target(&config).expect("resolve target");
        let resolved_bases = repo.resolve_bases(&config).expect("resolve bases");
        assert_eq!(resolved_bases[0].commit_id, base_tip);
        assert_ne!(
            merge_base, base_tip,
            "fixture: the base tip is not the merge base, i.e. not an ancestor of the target"
        );

        config.required_base = Some(resolved_bases[0].clone());
        config.required_base_exact = true;

        let diff_bases = repo.resolve_diff_bases(&config, &resolved_target, &resolved_bases);
        assert_eq!(
            diff_bases[0].commit_id, base_tip,
            "an exact base must anchor the diff at the commit it was pinned to"
        );
        assert_eq!(
            diff_bases[0].name, "main",
            "exact mode changes the anchor commit, never the displayed base name"
        );

        let diff = repo
            .diff_refs(&diff_bases[0], &resolved_target)
            .expect("diff refs");
        let files: Vec<_> = diff.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            files,
            vec!["own.rs", "unrelated.rs"],
            "the literal range must include what the force-push removed"
        );
        // A non-ancestor base degrades honestly rather than inventing history:
        // the commit list is `base..target` in the revwalk sense, so it names
        // exactly the commits the new tip added and omits the ones only the base
        // had — it never reports a commit that is not in the reviewed history.
        let commit_ids: Vec<_> = diff.commits.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(commit_ids, vec![target.as_str()]);
    }

    /// An auto-detected base is a guess, so a ref that will not resolve is
    /// dropped and the review continues. That leniency is the silent-empty-review
    /// hole for a base the caller *asked* for: `App::run` starts with
    /// `git fetch --prune`, which can delete the remote-tracking ref the caller
    /// named after it was already accepted, and the review is then left with no
    /// base at all — an empty change that passes. `Config::required_base` turns
    /// the leniency off for that one base. Injected here rather than reproduced
    /// through a real prune: the contract is "the pinned base survived
    /// resolution", and losing the ref is the only thing a prune contributes.
    #[test]
    fn resolve_bases_fails_when_a_required_base_did_not_survive_resolution() {
        let (tmp, _merge_base, _target, base_tip) = init_repo_with_advanced_base();
        let repo = Repository::open(tmp.path()).expect("open repo");
        let required = ResolvedRef {
            name: "origin/gone".to_string(),
            commit_id: base_tip.clone(),
            is_remote: true,
        };

        // Control: the requested base is among the resolved bases, so the run
        // proceeds exactly as it did before.
        let mut survives = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["main"])
            .profile(test_generic_profile())
            .build();
        survives.quiet = true;
        survives.required_base = Some(required.clone());
        let resolved = repo.resolve_bases(&survives).expect("resolve bases");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].commit_id, base_tip);
        assert_eq!(
            resolved[0].name, "origin/gone",
            "the caller's spelling is what pack headers display; the pin stays in commit_id"
        );

        // The hole: the requested base no longer resolves, so lenient resolution
        // drops it and leaves nothing to review.
        let mut dropped = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["origin/gone"])
            .profile(test_generic_profile())
            .build();
        dropped.quiet = true;
        dropped.required_base = Some(required);
        let err = repo
            .resolve_bases(&dropped)
            .expect_err("a dropped required base must stop the run");
        assert!(
            err.downcast_ref::<MissingRequiredBase>().is_some(),
            "the failure must be typed so the CLI cannot derive a hint from the \
             caller's ref name: {err:?}"
        );
        let message = err.to_string();
        assert!(
            message.contains("origin/gone") && message.contains(short_sha(&base_tip)),
            "the error must name what the caller typed and what it was pinned to: {message}"
        );
    }

    /// An auto-detected base list keeps its leniency: nothing was requested, so
    /// a base that will not resolve is still a dropped guess, not a failure.
    #[test]
    fn resolve_bases_still_drops_an_unresolvable_auto_detected_base() {
        let (tmp, _merge_base, _target, _base_tip) = init_repo_with_advanced_base();
        let repo = Repository::open(tmp.path()).expect("open repo");
        let mut config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["origin/gone"])
            .profile(test_generic_profile())
            .build();
        config.quiet = true;

        let resolved = repo.resolve_bases(&config).expect("lenient resolution");
        assert!(resolved.is_empty());
    }

    #[test]
    fn remote_only_resolve_bases_accepts_full_commit_oid_without_falling_back_to_local_branch() {
        let (tmp, merge_base, _target, _base_tip) = init_repo_with_advanced_base();
        let repo = Repository::open(tmp.path()).expect("open repo");
        let mut config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&[&merge_base, "main"])
            .profile(test_generic_profile())
            .build();
        config.remote_only = true;
        config.quiet = true;

        let resolved = repo.resolve_bases(&config).expect("resolve bases");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, merge_base);
        assert_eq!(resolved[0].commit_id, merge_base);
    }

    #[test]
    fn parse_full_oid_requires_exact_40_hex_chars() {
        let full = "0123456789abcdef0123456789abcdef01234567";
        let full_upper = "0123456789ABCDEF0123456789ABCDEF01234567";
        assert_eq!(
            parse_full_oid(full).map(|oid| oid.to_string()),
            Some(full.to_string())
        );
        assert_eq!(
            parse_full_oid(full_upper).map(|oid| oid.to_string()),
            Some(full.to_string())
        );
        assert!(parse_full_oid("deadbeef").is_none());
        assert!(parse_full_oid("cafe").is_none());
        assert!(parse_full_oid("").is_none());
        assert!(parse_full_oid(&full[..39]).is_none());
        assert!(parse_full_oid(&format!("{full}0")).is_none());
        assert!(parse_full_oid("0123456789abcdef0123456789abcdef0123456g").is_none());
    }

    #[test]
    fn remote_only_resolve_base_preserves_remote_ref_error_for_hex_only_branch_name() {
        let (tmp, merge_base, _target, _base_tip) = init_repo_with_advanced_base();
        let repo = Repository::open(tmp.path()).expect("open repo");
        let short_prefix = &merge_base[..8];

        let hex_branch_err = repo
            .resolve_remote_only_base("deadbeef")
            .expect_err("missing hex-only branch must fail");
        assert_eq!(
            hex_branch_err.to_string(),
            "Could not resolve remote ref: origin/deadbeef"
        );

        let short_sha_err = repo
            .resolve_remote_only_base(short_prefix)
            .expect_err("short commit prefix must not bypass remote ref lookup");
        assert_eq!(
            short_sha_err.to_string(),
            format!("Could not resolve remote ref: origin/{short_prefix}")
        );

        let explicit_err = repo
            .resolve_explicit_commit_oid("deadbeef")
            .expect_err("short hex string is not a full commit OID");
        assert!(
            explicit_err
                .to_string()
                .contains("'deadbeef' is not a full commit object id"),
            "unexpected error: {explicit_err:#}"
        );
    }

    #[test]
    fn test_resolved_ref_remote() {
        let resolved = ResolvedRef {
            name: "main".to_string(),
            commit_id: "deadbeef".to_string(),
            is_remote: true,
        };
        assert_eq!(resolved.name, "main");
        assert!(resolved.is_remote);
    }

    #[test]
    fn pr_mode_resolves_target_and_base_by_github_oids() {
        let (tmp, head_oid, github_base_oid) = init_repo_with_diverged_local_base();
        let repo = Repository::open(tmp.path()).expect("repo");
        let mut config = test_config_builder()
            .repo_root(tmp.path())
            .target(Some("feature"))
            .bases(&["base"])
            .profile(test_generic_profile())
            .build();
        config.pr_number = Some(6);
        config.pr_head_oid = Some(head_oid.clone());
        config.pr_base_oid = Some(github_base_oid.clone());

        let target = repo.resolve_target(&config).expect("target");
        let bases = repo.resolve_bases(&config).expect("bases");

        assert_eq!(target.name, "feature");
        assert_eq!(target.commit_id, head_oid);
        assert!(target.is_remote);
        assert_eq!(bases.len(), 1);
        assert_eq!(bases[0].name, "base");
        assert_eq!(bases[0].commit_id, github_base_oid);
        assert!(bases[0].is_remote);
    }

    #[test]
    fn test_file_status_equality() {
        assert_eq!(FileStatus::Added, FileStatus::Added);
        assert_ne!(FileStatus::Added, FileStatus::Modified);
        assert_ne!(FileStatus::Deleted, FileStatus::Renamed);
    }

    #[test]
    fn test_file_status_variants() {
        let statuses = [
            FileStatus::Added,
            FileStatus::Modified,
            FileStatus::Deleted,
            FileStatus::Renamed,
            FileStatus::Copied,
        ];
        assert_eq!(statuses.len(), 5);
    }

    #[test]
    fn test_file_change_creation() {
        let change = FileChange {
            path: "src/main.rs".to_string(),
            status: FileStatus::Modified,
            additions: 10,
            deletions: 5,
        };
        assert_eq!(change.path, "src/main.rs");
        assert_eq!(change.status, FileStatus::Modified);
        assert_eq!(change.additions, 10);
        assert_eq!(change.deletions, 5);
    }

    #[test]
    fn test_file_change_added() {
        let change = FileChange {
            path: "new_file.rs".to_string(),
            status: FileStatus::Added,
            additions: 100,
            deletions: 0,
        };
        assert_eq!(change.status, FileStatus::Added);
        assert_eq!(change.deletions, 0);
    }

    #[test]
    fn test_file_change_deleted() {
        let change = FileChange {
            path: "old_file.rs".to_string(),
            status: FileStatus::Deleted,
            additions: 0,
            deletions: 50,
        };
        assert_eq!(change.status, FileStatus::Deleted);
        assert_eq!(change.additions, 0);
    }

    #[test]
    fn test_diff_stats_default() {
        let stats = DiffStats::default();
        assert_eq!(stats.files_changed, 0);
        assert_eq!(stats.additions, 0);
        assert_eq!(stats.deletions, 0);
    }

    #[test]
    fn test_diff_stats_creation() {
        let stats = DiffStats {
            files_changed: 5,
            additions: 100,
            deletions: 50,
            copied: 0,
        };
        assert_eq!(stats.files_changed, 5);
        assert_eq!(stats.additions, 100);
        assert_eq!(stats.deletions, 50);
        assert_eq!(stats.copied, 0);
    }

    #[test]
    fn test_commit_info_creation() {
        let commit = CommitInfo {
            id: "abc123def456789".to_string(),
            short_id: "abc123d".to_string(),
            author: "Test Author".to_string(),
            email: "test@example.com".to_string(),
            date: "2024-01-15T10:30:00".to_string(),
            message: "Test commit message".to_string(),
        };
        assert_eq!(commit.id, "abc123def456789");
        assert_eq!(commit.short_id, "abc123d");
        assert_eq!(commit.author, "Test Author");
        assert_eq!(commit.email, "test@example.com");
        assert_eq!(commit.message, "Test commit message");
    }

    #[test]
    fn test_commit_info_empty_email() {
        let commit = CommitInfo {
            id: "abc123".to_string(),
            short_id: "abc".to_string(),
            author: "Unknown".to_string(),
            email: String::new(),
            date: "2024-01-01T00:00:00".to_string(),
            message: "Initial commit".to_string(),
        };
        assert!(commit.email.is_empty());
    }

    #[test]
    fn test_diff_creation() {
        let diff = Diff {
            base: "main".to_string(),
            target: "feature/test".to_string(),
            base_commit_id: "abc123".to_string(),
            target_commit_id: "def456".to_string(),
            files: vec![FileChange {
                path: "src/lib.rs".to_string(),
                status: FileStatus::Modified,
                additions: 10,
                deletions: 5,
            }],
            stats: DiffStats {
                files_changed: 1,
                additions: 10,
                deletions: 5,
                copied: 0,
            },
            commits: vec![],
        };
        assert_eq!(diff.base, "main");
        assert_eq!(diff.target, "feature/test");
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.stats.files_changed, 1);
    }

    #[test]
    fn test_diff_with_multiple_files() {
        let diff = Diff {
            base: "develop".to_string(),
            target: "feature/multi".to_string(),
            base_commit_id: "aaa111".to_string(),
            target_commit_id: "bbb222".to_string(),
            files: vec![
                FileChange {
                    path: "file1.rs".to_string(),
                    status: FileStatus::Added,
                    additions: 50,
                    deletions: 0,
                },
                FileChange {
                    path: "file2.rs".to_string(),
                    status: FileStatus::Modified,
                    additions: 30,
                    deletions: 10,
                },
                FileChange {
                    path: "file3.rs".to_string(),
                    status: FileStatus::Deleted,
                    additions: 0,
                    deletions: 100,
                },
            ],
            stats: DiffStats {
                files_changed: 3,
                additions: 80,
                deletions: 110,
                copied: 0,
            },
            commits: vec![],
        };
        assert_eq!(diff.files.len(), 3);
        assert_eq!(diff.stats.files_changed, 3);
    }

    #[test]
    fn test_diff_with_commits() {
        let diff = Diff {
            base: "main".to_string(),
            target: "feature/commits".to_string(),
            base_commit_id: "base123".to_string(),
            target_commit_id: "target456".to_string(),
            files: vec![],
            stats: DiffStats::default(),
            commits: vec![
                CommitInfo {
                    id: "commit1".to_string(),
                    short_id: "c1".to_string(),
                    author: "Author1".to_string(),
                    email: "a1@test.com".to_string(),
                    date: "2024-01-01T00:00:00".to_string(),
                    message: "First commit".to_string(),
                },
                CommitInfo {
                    id: "commit2".to_string(),
                    short_id: "c2".to_string(),
                    author: "Author2".to_string(),
                    email: "a2@test.com".to_string(),
                    date: "2024-01-02T00:00:00".to_string(),
                    message: "Second commit".to_string(),
                },
            ],
        };
        assert_eq!(diff.commits.len(), 2);
        assert_eq!(diff.commits[0].message, "First commit");
        assert_eq!(diff.commits[1].message, "Second commit");
    }

    #[test]
    fn test_file_status_serialization() {
        let status = FileStatus::Added;
        let serialized = serde_json::to_string(&status).unwrap();
        assert_eq!(serialized, "\"added\"");
    }

    #[test]
    fn test_file_status_deserialization() {
        let deserialized: FileStatus = serde_json::from_str("\"modified\"").unwrap();
        assert_eq!(deserialized, FileStatus::Modified);
    }

    #[test]
    fn test_diff_stats_serialization() {
        let stats = DiffStats {
            files_changed: 10,
            additions: 200,
            deletions: 50,
            copied: 0,
        };
        let json = serde_json::to_string(&stats).unwrap();
        assert!(json.contains("\"files_changed\":10"));
        assert!(json.contains("\"additions\":200"));
        assert!(json.contains("\"deletions\":50"));
    }

    #[test]
    fn test_diff_clone() {
        let original = Diff {
            base: "main".to_string(),
            target: "feature".to_string(),
            base_commit_id: "clone1".to_string(),
            target_commit_id: "clone2".to_string(),
            files: vec![],
            stats: DiffStats::default(),
            commits: vec![],
        };
        let cloned = original.clone();
        assert_eq!(original.base, cloned.base);
        assert_eq!(original.target, cloned.target);
    }

    #[test]
    fn test_truncate_commit_list_preserves_last_commit_and_reports_omitted_count() {
        let mut commits: Vec<CommitInfo> = (1..=MAX_COMMITS + 3).map(commit).collect();
        let expected_last = commits.last().cloned().expect("last commit");

        truncate_commit_list(&mut commits);

        assert_eq!(commits.len(), MAX_COMMITS);
        assert_eq!(commits[MAX_COMMITS - 2].id, TRUNCATED_COMMIT_SENTINEL_ID);
        assert_eq!(
            commits[MAX_COMMITS - 2].short_id,
            TRUNCATED_COMMIT_SENTINEL_SHORT_ID
        );
        assert!(
            commits[MAX_COMMITS - 2]
                .message
                .contains("omitted 4 commits beyond the 500 entry limit"),
            "unexpected sentinel message: {}",
            commits[MAX_COMMITS - 2].message
        );
        assert_eq!(
            commits.last().map(|commit| &commit.id),
            Some(&expected_last.id)
        );
        assert_eq!(
            commits.last().map(|commit| &commit.message),
            Some(&expected_last.message)
        );
    }

    #[test]
    fn test_file_change_clone() {
        let original = FileChange {
            path: "test.rs".to_string(),
            status: FileStatus::Added,
            additions: 10,
            deletions: 0,
        };
        let cloned = original.clone();
        assert_eq!(original.path, cloned.path);
        assert_eq!(original.status, cloned.status);
    }

    #[test]
    fn test_commit_info_clone() {
        let original = CommitInfo {
            id: "abc123".to_string(),
            short_id: "abc".to_string(),
            author: "Author".to_string(),
            email: "email@test.com".to_string(),
            date: "2024-01-01".to_string(),
            message: "Test".to_string(),
        };
        let cloned = original.clone();
        assert_eq!(original.id, cloned.id);
        assert_eq!(original.author, cloned.author);
    }
}
