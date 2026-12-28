# prview architecture (repo prview-rs)

This document is the system map.
For CLI usage, see `docs/usage.md`.
For the contributor workflow, see `docs/development.md`.

## Overview

`prview` is a CLI tool for PR analysis, developed in the `prview-rs` repo. Its
main properties:
- single binary (easy distribution)
- fast git operations (git2/libgit2)
- typed code (easier maintenance)
- parallel checks (rayon/tokio)

## Project execution authority

`Cli::allow_project_execution` and `Config::allow_project_execution` carry one
per-invocation acknowledgement, default false. Project manifests and merge policy
cannot set it. MCP `allow_project_execution` is an optional boolean, defaults
false, and explicitly forwards the flag to both quick and detached deep children.
The public Rust structs gained this field; exhaustive constructors/destructures
must add it. This is a source compatibility change, with no artifact schema
version bump: RUN.json's `project_execution` object is additive.
The command-backed `read_cargo_workspace` helper is now private; library callers
use the consent-aware `resolve_run_scope` entrypoint instead.

Both check dispatchers gate before cache replay, scope discovery and Python
presync. Each concrete `Check::run` also refuses independently. The artifact
context planner, audit baseline and version probes use the same authority.
Watch/direct artifact generation supplies NOT_RUN check rows even when no
dispatcher ran. Update reuse requires current consent and an authorized prior
RUN.json; consent is never recovered from an old result. PolicyEngine projects
suppression to incomplete/review-required through the existing decision pipeline.

Snapshot preparation precedes check dispatch. Native worktree registration uses
`--no-checkout`, disabled hooks and disabled fsmonitor; libgit2 materializes the
checkout/index without executing external Git filters. State and watch diff
reads also use libgit2. PrView's fetches disable hooks, automatic maintenance and
submodule recursion. Operator-supplied Git/gh/tar executables and transport helpers
remain trusted infrastructure; Rust API source parsing and owned Loctree workers
are static analysis, not project builds.

The acknowledgement does not claim isolation. `host_write_confinement` stays
false. Low-level explicit command utilities are execution APIs, not a review
authorization boundary; Config-driven review and concrete check entrypoints
enforce the default. Existing internal test fixture builders explicitly opt in
to retain coverage of the authorized lane.

## Directory structure

```
prview-rs/
├── Cargo.toml           # Dependencies and metadata
├── src/
│   ├── main.rs          # Entry point, CLI parsing
│   ├── lib.rs           # App struct, top-level orchestration
│   ├── cli/
│   │   └── mod.rs       # Clap derive structs
│   ├── config/
│   │   └── mod.rs       # Config, profile detection
│   ├── policy/
│   │   └── mod.rs       # Policy parser + blocking semantics
│   ├── git/
│   │   └── mod.rs       # Git operations (git2), per-file stats via Patch API
│   ├── checks/
│   │   ├── mod.rs       # Check trait, runner
│   │   ├── typescript.rs
│   │   ├── cargo.rs
│   │   └── python.rs
│   ├── ledger/
│   │   └── mod.rs       # Task ledger: one record per unit of work in a run
│   ├── governor/
│   │   └── mod.rs       # Bounded execution: weighted budget + child registry
│   ├── heuristics/
│   │   ├── mod.rs       # HeuristicsResult, runner
│   │   └── loctree.rs   # Loctree heuristic (universal)
│   ├── artifacts/
│   │   ├── mod.rs         # Core: layout, patches, merge gate, ZIP
│   │   ├── report.rs      # ReportJson struct + serialization
│   │   ├── parsers/       # Tool output parsers producing LintFinding
│   │   │   ├── mod.rs         # LintFinding struct, is_generated_path
│   │   │   ├── cargo_test.rs  # cargo test output parser
│   │   │   ├── clippy.rs      # cargo clippy JSON parser
│   │   │   ├── eslint.rs      # ESLint JSON parser
│   │   │   └── stylelint.rs   # Stylelint JSON parser
│   │   ├── signal/        # Domain-specific signal generators (16 modules)
│   │   └── dashboard/     # HTML dashboard generation (mod.rs, sections.rs, assets.rs, tests)
│   ├── mcp/               # MCP server over stdio (agent integrations)
│   │   ├── mod.rs         # Tool router + tool handlers
│   │   ├── run.rs         # run_review: spawn prview subprocess, quick/deep
│   │   ├── read.rs        # Run resolution, decision normalization, artifact reads
│   │   └── types.rs       # Schema version, error classes, fail-loud helpers
│   ├── scope/             # Scoped review packs (filter by files/commits)
│   ├── paths.rs           # Repo-bounded path validation utilities
│   ├── proc.rs            # Subprocess hardening (process groups, timeout kill)
│   ├── check_id.rs        # Stable check identifiers
│   ├── regression/        # Regression detection (diff, perf, deps, score)
│   │   └── mod.rs         # (+ diff.rs, perf.rs, deps.rs, score.rs, tests.rs)
│   ├── storage/
│   │   └── mod.rs         # Persistent run storage ($PRVIEW_HOME, default: $HOME/.prview)
│   ├── state/             # Incremental state (hot reload, repo tree, diffs)
│   │   └── mod.rs         # (+ diff.rs, hot.rs, repo.rs, tree.rs)
│   ├── cache/
│   │   └── mod.rs       # Hash-based caching
│   ├── tui/
│   │   ├── mod.rs       # TUI mode entry
│   │   ├── types.rs     # TUI state types
│   │   ├── keys.rs      # Keybindings
│   │   └── ui.rs        # Rendering
│   └── output/
│       └── mod.rs       # Terminal output formatting
├── tools/
│   ├── validate_merge_gate.py  # CI validator for MERGE_GATE.json
│   └── shell/
│       └── prview-aliases.zsh  # zsh aliases
└── docs/
    ├── architecture.md  # This file
    ├── usage.md         # Usage guide
    ├── development.md    # Developer guide
    ├── mcp.md           # MCP server reference
    └── contracts/
        └── merge_gate.md # MERGE_GATE contract
```

## Execution flow

```
main.rs
    │
    ▼
Cli::parse()              ─── clap parses arguments
    │
    ▼
supervise_startup_stage(…) ─── temporary startup governor owns Config probes
    │
    ▼
Config::from_cli(&cli)    ─── resolves PR metadata and builds Config
    │
    ▼
App::from_config(config)  ─── opens Repository + creates the run governor
    │
    ▼
with_cancellation(app.run(), run governor)
    │
    ├─► resolve_target()       ─── resolves the target branch
    ├─► resolve_bases()        ─── resolves bases (repo default plus tool fallbacks)
    ├─► generate_diffs()       ─── git2 diff with per-file stats (Patch API)
    ├─► checks::run_all()      ─── parallel checks (tsc, cargo, ruff...), bounded
    │                              by the run's ResourceGovernor
    ├─► heuristics::run()      ─── loctree (universal structural signals)
    └─► artifacts::generate()  ─── numbered layout + signal generators
```

`main.rs` is a synchronous entrypoint: it spawns a `prview-main` thread with a
64 MiB stack, builds the multi-threaded Tokio runtime there and `block_on`s the
pipeline, then resumes any panic from that thread so the exit code is unchanged.
Everything above is one composed future polled by that `block_on`, and Tokio
cannot size the thread that runs it, so the whole pipeline would otherwise be
held by the platform's main-thread stack — 1 MiB on Windows, which a debug build
overflows.

## Modules

### cli/mod.rs

Uses `clap` with derive macros:

```rust
#[derive(Parser)]
pub struct Cli {
    pub target: Option<String>,
    pub bases: Vec<String>,
    #[arg(long)]
    pub quick: bool,
    // ...
}
```

### config/mod.rs

Converts CLI → Config and detects the project profile:

```rust
pub struct Config {
    pub repo_root: PathBuf,
    pub profile: DetectedProfile,
    pub requested_profile: Option<Profile>,
    pub execution_mode: ExecutionMode,
    pub run_tests: bool,
    pub run_lint: bool,
    // ...
}

pub struct DetectedProfile {
    pub kind: ProfileKind,  // Js, Rust, Python, Mixed, Generic
    pub has_package_json: bool,
    pub has_cargo: bool,
    pub has_pyproject: bool,
    // ...
}
```

Profile detection inspects the **actual source files**, not just the presence of
manifests:
- `has_js_source` = `.ts/.tsx/.js/.jsx` files under `src/`
- root or nested `tsconfig*.json` declares a JS/TS product component, except
  under fixture, `node_modules`, `target`, or `vendor`; generic directory names
  such as `build` and `dist` remain valid package names when they contain a
  project config
- `Cargo.toml` → Rust (also checks `src-tauri/`, `*_rs/`)
- `pyproject.toml` → Python
- combinations → Mixed

A Rust project with a `package.json` for tooling (e.g. pnpm for dev tools) is
detected as `Rust`, not `Mixed`.

`Config::from_cli` first detects the operator checkout for startup. After the
target ref is pinned, the review refreshes one profile before selecting checks
or building profile-dependent artifacts. Exact reviews derive markers, the
manifest and Cargo paths from regular entries and blobs in the pinned Git tree;
they do not follow snapshot symlinks into the operator's filesystem. They also
materialize one target snapshot, which the run ledger keeps alive through checks
and artifact generation. The TUI sends the refreshed profile to its display
state before check events, replacing the header profile and check rows; it
keeps the refresh baseline for another analysis in the same session. Ordinary target-less reviews
refresh from the live checkout, including its uncommitted changes; an external
manifest-configured Cargo root keeps its original path there. The
requested `--profile` kind remains explicit, while marker fields and detected
Cargo paths come from the reviewed tree. Exact-target Cargo paths stay anchored
to the logical repository root for consumers that map them into a scan directory.
Manifest Cargo roots in an exact review normalize harmless dot and trailing
separator components before Git-tree lookup, while paths escaping the tree are
rejected for profile detection.
`Config::from_cli` records `Some(Auto)` or the explicit CLI selection to opt into
that refresh. A programmatic `Config` passed to `App::from_config` starts with
`requested_profile: None`, so its supplied `profile` remains authoritative;
callers can opt into target-derived detection with `Some(Profile::Auto)`.
If a caller changes the public `profile` field after `Config::from_cli`, that
override also remains authoritative: the startup profile is retained only to
recognize this edit before the run refreshes its profile.

### git/mod.rs

A wrapper over `git2` (libgit2 bindings):

```rust
pub struct Repository {
    inner: git2::Repository,
}

impl Repository {
    pub fn resolve_target(&self, config: &Config) -> Result<ResolvedRef>;
    pub fn resolve_bases(&self, config: &Config) -> Result<Vec<ResolvedRef>>;
    pub fn resolve_diff_bases(&self, config: &Config, target: &ResolvedRef, bases: &[ResolvedRef]) -> Vec<ResolvedRef>;
    pub fn generate_diffs(&self, target: &ResolvedRef, bases: &[ResolvedRef], quiet: bool) -> Result<Vec<Diff>>;
    pub fn commit_patch(&self, commit_id: &str) -> Result<String>;
}
```

Artifact diffs use `resolve_diff_bases()` before `generate_diffs()`, so the
review pack matches GitHub's three-dot "Files changed" model: branch names stay
displayable as bases, while each diff is anchored at the target/base merge-base.

The four diffs behind the review pack's line counts and patches — `diff_refs`
(per-file additions/deletions and totals), `full_diff`, `file_diff` and
`scoped_full_diff` — are built from one `canonical_diff_options()`: libgit2's
default Myers algorithm with three context lines pinned explicitly (a
`diff.context` git setting no longer changes them), the same hunks
`git diff --numstat` and GitHub count. Only the pathspec of a single-file diff
and rename/copy detection are added per call. `changed_paths` deliberately uses
zero context because it reads deltas, not hunks; the per-commit patches
(`commit_patch`, `commit_patch_scoped`) are separate Myers diffs that do not feed
the numstat.

`Config::required_base_exact` is the single opt-out, set by `prview gate --base
<REF> --exact-base`. It keeps the one requested base pinned at the commit it
resolved to, so the review is `<REF>..target` literally — the range a push
delivered, which stops being the merge-base range as soon as the push was a
force-push. Every other base in that run, and every base of every other run,
keeps merge-base normalization.

Advantages of git2 over the `git` CLI:
- much faster for batch operations
- no subprocess spawning
- better error handling

### checks/mod.rs

A trait-based system:

```rust
#[async_trait]
pub trait Check: Send + Sync {
    fn name(&self) -> &str;
    fn can_run(&self, config: &Config) -> bool;
    async fn run(&self, config: &Config) -> Result<CheckResult>;
    fn cache_key(&self, config: &Config) -> Option<String>;
}
```

Implementations:
- `TypeScriptCheck` - `tsc --noEmit`
- `VitestCheck` - `vitest`
- `CargoCheck` - `cargo check [--workspace]`
- `ClippyCheck` - `cargo clippy [--workspace] -- -D warnings`
- `CargoTestCheck` - `cargo test [--workspace] --all-targets --no-fail-fast`
- `CargoAuditCheck` - `cargo audit`
- `SemgrepCheck` - Semgrep JSON scan; default is diff-scoped with
  `--baseline-commit <merge-base>` when the git baseline is clean and available,
  while `--security-full` keeps a full-tree scan. Explicit `--skip-security`
  is carried separately from the heavy-security opt-in and disables this check
  before tool discovery. The shared `security disabled` mode-skip reason keeps
  policy evaluation `skipped` and review-required when the scanner is required.
- `CargoGeigerCheck` - `cargo geiger`
- `RuffCheck` - `ruff check`
- `MypyCheck` - `mypy`
- `PytestCheck` - `pytest`

**Cargo workspace coverage.** Without a package flag, cargo selects only the
package in the directory it runs in — at a workspace root whose manifest also
has a `[package]`, that is the root package alone, and `default-members` narrows
any root the same way. A changed member the root package does not depend on was
then never compiled, linted or tested while all three checks reported green.
`CargoCheck`, `ClippyCheck` and a full `CargoTestCheck` therefore read the
manifest in the directory cargo runs in (`checks::cargo::cargo_selection`) and
add `--workspace` whenever it declares `[workspace]` or cannot be read and
parsed. A plain package (no `[workspace]` table) keeps the unchanged command,
and so does a configured `cargo_root` that is a member of a larger workspace:
the operator scoped the review to it. `--workspace` selects every member
(`exclude`d paths are not members) and deliberately ignores `default-members`,
so a member that does not build on the host or with default features now fails
these checks; the failure is reported as it is, and cargo check, clippy and
cargo test are not baseline signals, so the gate does not discount it as
pre-existing. A change-scoped test run never carries the flag — cargo lets
`--workspace` override `-p`. The check and clippy cache keys carry the
selection contract (`CARGO_SELECTION_KEY`), so a green cached under the
narrower command is never replayed. `cargo fmt --check` already covers every
member from the workspace root and `cargo audit` reads the shared
`Cargo.lock`, so neither changed.

Cargo-audit baseline comparison covers vulnerability findings and the
informational warning families (`unmaintained`, `unsound`, `yanked`, `notice`,
and future warning keys). Its identity is `(advisory id, package, locked
version)`; a yanked release carries no advisory (`"advisory": null`), so its id
is the category, `yanked`. The key set is total over the report: every
vulnerability entry is keyed, and exactly as many `warnings` items as the check
status counts. An item it cannot key (no locked package name or version, or no
advisory id outside `yanked`) or a counted shape with no entries (a `count`
field, a nested object) makes the report unreadable, instead of silently
leaving that item out of the comparison or keying it by a placeholder that
would match an unrelated malformed item in the base. An
unchanged lock makes current advisories pre-existing without another tool run;
a changed lock is compared against `cargo audit` over the base revision's copy
of the lockfile the live audit READ — `Cargo.lock` in the same Cargo root. The
workspace-root fallback (a member lock if present, otherwise the root lock)
only decides whether the relevant lock changed: a root lock holds every
member's resolution, so a member whose own lock is new in the target has no
comparable base, and its baseline is unavailable. If that base audit is
unavailable, current vulnerability findings remain unclassified rather than
being inferred from manifest deltas. A multi-base run with more than one changed effective
lockfile is likewise left unavailable rather than choosing a favorable base. A
malformed current report fails its check, has the distinct
`current-unavailable` baseline status, and cannot manufacture a clean or
resolved result.
The decision caveat always enumerates counts for `new`, `pre-existing`,
`resolved`, and `unknown-baseline`, plus an explicit baseline status
(`not-required`, `available`, `unavailable`, or `current-unavailable`).

Those counts also travel to the gate as structured data
(`InlineFindingsSummary::cargo_audit`), not as the rendered caveat string. The
caveat and the decision are one value rendered twice, so the pack cannot state
`new=0, pre-existing=2` in `review_caveats` while blocking on an unexplained
`Cargo audit (Failed)` — which is exactly what it did before the counts reached
the decision path.

**Lock-based pre-existing proof.** Whether an all-out-of-diff cargo-audit
failure may be downgraded to pre-existing is decided by `CargoAuditLockProof`,
not by the whole-tree cleanliness rule (R2-9) that governs every other
baseline-signal check. R2-9 exists because uncommitted *source* bytes can make a
finding look out-of-diff; a cargo-audit advisory has no source location to
forge, since it lives in `Cargo.lock` × the advisory database. The proof that is
load-bearing is therefore lockfile provenance: the audited `Cargo.lock` is the
analysed target's — which first requires that the target HAVE one. `cargo audit`
generates a lockfile from the registry when the crate has none and audits that,
so the proof asks the target commit's tree before anything else — for the one
lockfile the audit reads, `Cargo.lock` in the cargo root itself. `cargo audit`
opens that file relative to its working directory and never falls back to a
workspace root's (cargo-audit 0.22, `lockfile::locate_or_generate`), so a root
lock beside a lock-less member proves nothing, and neither does a symlink
committed in the lockfile's place. No such lockfile, or no readable answer, and
the proof is withheld in every run shape. Given the file, the proof holds when
the run scanned a target snapshot (`cargo audit` executes inside the
materialised snapshot via `plan_cargo_run`) at the cargo root the proof asked
about. A reviewed commit that moved its crate (`crates/core` → `backend`, the
case `resolve_reviewed_cargo_root` follows) has cargo run in the new directory
while the lockfile and lock-changed questions still concern the configured one —
possibly a stale lock left behind — so that shape withholds the proof
(`RelocatedCargoRoot`). For a local run the proof holds when the audited
lockfile carried no uncommitted change — read from the dirty-path set frozen
before the checks ran (R4-19). Dirt anywhere else in the tree is not evidence
about that lockfile and no longer suppresses the downgrade; dirt in it is, and
does.

Where the tree starts is only half of the proof. Cargo check, clippy, test and
audit run in the same tree one after another, none of them passes `--locked`,
and cargo rewrites a lockfile its manifest has outgrown — so a target that adds
a dependency without regenerating `Cargo.lock` has the lock updated by the first
cargo command, the audit reads the updated lock, and the lock-changed
classification still compares the committed, untouched one. Both shapes
therefore also require that the audited lock did not change while the checks
ran. A snapshot run reads that off the shared snapshot's check-boundary
observations (the ones `20_quality/SNAPSHOT_INTEGRITY.*` publishes); a boundary
that saw the audited lock change withholds the proof as `DirtyLock`, and an
unreadable boundary or a snapshot with no observation as `UnknownProvenance`.
Each boundary diffs the target against the index and the index against the
working tree, and then reads every index entry flagged skip-worktree or
assume-unchanged once more straight from the target tree to disk, for the
reason the local reading below gives; libgit2 also drops a deleted
assume-unchanged entry from the index-to-worktree diff (`diff_delta__from_one`).
The boundaries are unioned over the whole run rather than cut at the audit, so
a rewrite by a later check withholds the proof too — deliberately conservative.
A same-`HEAD` exact review also uses this snapshot observation. Equality between
the operator's `HEAD` and target SHA does not make cargo-audit read the operator
checkout when the run materialized a target snapshot.
A local run reads the audited lock once more after the checks, with a diff
narrowed to that one path against the target commit and untracked files excluded — the in-repo output and check caches
R4-19 guards against cannot reach that one tracked file — and a lock that
differs withholds the proof as `DirtyLock`. That reading compares the target
with the index and the index with the working tree separately, as the
snapshot-integrity check does: a change staged and then reverted in the
working file cancels out in one combined target-to-worktree diff. A third,
index-free diff from the target tree to the working directory covers the
entries the index hides: libgit2 reports an entry flagged skip-worktree or
assume-unchanged as unmodified in both the index-to-worktree diff and status,
whatever is on disk (`maybe_modified` in `diff_generate.c`), and a tree-side
entry carries no such flag. A withheld proof names its gap
(`CargoAuditLockProof::Unproven(LockProofGap)`), and the merge gate states that
gap rather than blocking on a bare `Cargo audit (Failed)`.

The lockfile is not the audit's only in-tree input. `cargo audit` reads
`.cargo/audit.toml` in its working directory, without walking up, and otherwise
`$CARGO_HOME/audit.toml` (`CargoAuditCommand::config_path` upstream). That
file's `ignore` list, `informational_warnings` and `[output] deny` decide which
advisories fail. No audit reads the base's configuration: the audit runs in the
reviewed tree (the checkout, or the target snapshot), and the baseline audit
reads the base's lockfile but runs in the repository's checkout. A change that
only drops an ignored advisory therefore fails the audit with the lockfile
untouched and every finding out-of-diff. `CleanComparison::resolve` compares
`.cargo/audit.toml` in the cargo root by blob identity in the base and the
target of every diff, and any difference withholds the proof as
`AuditConfigChanged`. The comparison is by path, not by the changed-file rows,
so a rename or deletion counts even though those rows keep only a rename's new
path. Anything a checkout could resolve differently (a symlink at the path or
at a parent, an unreadable tree) counts as a change. A configuration elsewhere,
such as the repository root's for a member cargo root, is not the file the
audit read and does not count. The committed comparison speaks only for the
commits, so the file the audit read must also be the target's
(`scanned_audit_config_is_target`). A local review audits the checkout, where a
staged, unstaged, untracked or ignored configuration can ignore the advisory
the change introduced while pre-existing ones still fail. The local shape
mirrors the lockfile's two observations. Before the checks, the frozen dirty
set must not list the file or a parent of it, such as an untracked symlinked
`.cargo`. After the checks, the tracked file is read against the target on the
index and working-tree axes and on disk past any skip flag, and where the
target has no configuration, any file at the path counts. That last test
catches an ignored configuration, which no status read lists. A snapshot run
audits a tree materialised from the target, so only a check can make the file
differ there: a boundary that saw the tracked file rewritten withholds the
proof, and where the target has no configuration, so does any file at the path
in the snapshot's working tree (`LockEvidence::snapshot_root`), because no
boundary lists an untracked or ignored file. That probe catches a configuration
a check leaves behind; one that code run during the checks writes and removes
again is beyond the proof (see below), and since non-Cargo checks run alongside
`cargo audit` (PV-17), no capture at the audit's boundaries could close that
race. A case-insensitive filesystem also reads `.cargo/Audit.toml` or
`.CARGO/audit.toml` as the configuration, which a comparison by exact path never
sees, and with two spellings committed the checkout picks which one is on disk.
`cargo_audit_config_gap` therefore withholds the proof as
`AuditConfigCaseVariant` when the target, or either side of any diff, commits a
path that matches `.cargo/audit.toml` only when case is ignored
(`Repository::case_variant_at_commit`), and the dirty-set match
(`path_or_parent_is`) ignores case too. The fallback `audit.toml` in the
Cargo home is the environment's policy only while that home is absolute and
outside the reviewed trees. The home is `CARGO_HOME` when set and non-empty,
and otherwise `$HOME/.cargo` (`home::cargo_home`, which cargo-audit and
rustsec use). prview sets neither variable for its checks, so they inherit the
operator's values. A relative home resolves against the directory the audit
ran in, which puts the fallback configuration and the advisory database inside
the scanned tree. An absolute one can point into the checkout or the snapshot
just the same, through `CARGO_HOME=$PWD/.cargo-home` or through a `HOME`
inside the tree with `CARGO_HOME` unset. For a member cargo root without its
own configuration, the latter makes the repository root's `.cargo/audit.toml`
the fallback. `cargo_audit_config_gap` resolves the home the same way
(`LockEvidence::cargo_home` and `LockEvidence::operator_home`, both read from
this process's environment, the latter through `checks::cargo_operator_home`),
and withholds the proof as `RelativeCargoHome` for a relative home and as
`InTreeCargoHome` for an absolute one that is, or lies inside, the repository
root or the snapshot root, before any other question. With no home at all,
cargo-audit reads no fallback, and rustsec's `Repository::default_path` cannot
place the database, so unless a configuration names one there is no report to
downgrade.
Containment (`cargo_home_inside_trees`) compares every pairing of a lexical
reading and a link-resolved reading of both paths, the latter through the
deepest existing ancestor, and ignores ASCII case, so a spelling through `..`,
a symbolic link or another case cannot place an in-tree home outside.
An external home still lets the audit read inside a tree through what lies
under it. `audit.toml` or `advisory-db` there may be a link into the checkout,
and the configuration the audit applied (the target's `.cargo/audit.toml`, or
else the fallback) may name the advisory database itself with
`[database] path`, which cargo-audit opens as written, so a relative one lies
under the directory the audit ran in. That database decides which advisories
exist at all, and a configured one lets the audit run even with no home.
Once the committed comparisons hold, `audit_inputs_outside_trees` follows both
inputs to where they lead with the same containment test, and withholds the
proof as `AuditInputInTree` when either is inside a tree, or when a fallback
configuration that exists cannot be read. A dangling link reads as absent, to
cargo-audit as to the proof. `[database] url` is not followed: rustsec's
`Repository::fetch` accepts only an `https://` address, and on any other
cargo-audit exits without a report, which leaves nothing to downgrade. The lock and configuration re-reads hash the
working file through libgit2's built-in filters (`crlf`, `ident`), not through
a clean driver the repository configures, which libgit2 never runs; `ident`
can hide bytes placed between `$Id` and `$` on purpose, which only code running
during the checks writes, and such code can edit the Cargo home's configuration
just as well, beyond any comparison of the reviewed tree.

`cargo_audit_report_advisory_keys` keys each report item by advisory id,
package name and locked version, without the package source. rustsec reports
vulnerabilities and warnings for default-registry packages only, so two genuine
items never share a key through different sources, but its yanked check
accepts both spellings of the crates.io index. A key two items share would make
the set smaller than the report, so it makes the report unreadable instead.

One proof covers every branch of the comparison, because `in_diff` already
carries the rest: an untouched lock makes every advisory `in_diff = false`; a
changed lock with a base audit makes `in_diff` a real `current ∖ base`
comparison over the full advisory set — rows exist only for
`vulnerabilities.list`, so each `warnings`-category advisory (`unmaintained`,
`unsound`, `yanked`) gets a dashboard note row with the origin the counts give
it, from the same `cargo_audit_finding_in_diff` the vulnerability rows use (a
note: never a SARIF result, never counted in `findings_count`). The rows the
classifier reads therefore carry exactly the counts' `new` / `pre-existing` /
`unknown` split: an audit that introduced a warning classifies Mixed or
Introduced instead of pre-existing, an audit with only pre-existing warnings
classifies Preexisting instead of rowless Unclassified, and a changed lock with
no base audit leaves every row `in_diff = null`, which R5-23 keeps Unclassified
whatever the lockfile proof says.

The proof reads the files as they are when the gate is written, so it describes
only an audit executed in this run. `CargoAuditCheck` declines every cached
status except `Passed` (`Check::replays_cached`, asked on both the write and the
lookup, so an entry an older prview stored is not replayed either): a clean
report has nothing to downgrade, and a failing or warning one runs live. The
audit's versioned key binds the lockfile, day, and effective audit policy: the
cargo root's `.cargo/audit.toml`, or Cargo home's `audit.toml` when the former
is absent. Exact-target reviews use the target's policy blob and still hash an
external fallback live. Case-variant target policy paths, unreadable or
non-regular policies disable replay;
relative Cargo homes without a target-local policy also disable replay because
they resolve inside an ephemeral snapshot. This changes cache identity only,
not advisory classification, freshness windows, or downgrade policy. R3-14
(`--current-only`) and R4-20 (no resolvable base diff) still veto the downgrade
upstream of the proof. A newly published advisory against an unchanged lock is
therefore reported as pre-existing debt newly revealed, not as debt this change
introduced — the correct reading, because the change touched no dependency; the
advisory database moved, the lockfile did not.

The gate says which of these it applied. A downgraded audit carries
`reason: "pre-existing: Cargo.lock unchanged by this PR (N advisories)"` or
`"pre-existing: unchanged vs base audit (N advisories)"`; a blocking one names
what it blocks on — `Cargo audit (Failed): N new advisories introduced
(RUSTSEC-… in <crate> <version>), M pre-existing`, or `N advisories with no base
comparison (baseline unavailable)` when nothing could be compared. "Introduced"
is what the proof licenses: under a withheld proof the same count reads `N new
advisories vs the base audit (…), M pre-existing; provenance proof unavailable:
<gap>`, because an audited lock not shown to be the target's cannot say the
target introduced anything.

Semgrep's `errors[]` remains a completeness signal independently of findings.
Path-like `path`, `location.path`, and span `file` fields are collected into a
stable deduplicated list and emitted in decision caveats. A partial parser run
therefore cannot look like a complete clean scan merely because `results[]` is
empty. The operator-facing caveat shows at most ten paths and reports the
remaining count; this display bound does not truncate the underlying error set.

In standard execution mode, tests and lint are enabled by default, unless a
preset (`--quick`, `--update`, `--ai-only`) or an explicit `--skip-*` disables them.

#### How much of a test suite must run (`checks/scope/`)

Review is proportional to the change, not to the size of the repository. A PR
touching three files should not pay for a thousand unrelated test files — but
**change-scoped is not minimal-scoped**: the goal is the full, honest review the
change demands, minus only the work prview can *prove* is irrelevant to it.

Three separate mechanisms, deliberately never mixed:

| Mechanism | Question it answers |
|---|---|
| Scope (`checks/scope/`) | how much MUST run to review this properly |
| Governor (`governor/`) | how to run that work without frying the machine |
| Deadline | what happens when the necessary work does not fit |

The governor may not turn a thousand necessary tests into a hundred; it runs
them more calmly. A deadline may not call a hundred of a thousand a PASS; it
reports a typed incompleteness.

**The seam.** Diffs exist before the checks run (`lib.rs` step 4), and a check
only ever sees a `Config`. So `Config::changed_paths` carries an optional
`ChangeSet` — internal runtime state, never a CLI or manifest override, set once
on the cloned check configuration beside `pinned_target` / `pinned_diff_bases`.
`None` means today's behaviour: run everything. The set carries each path, its
`FileStatus`, the pre-rename path for renames, and one trust fact: it came from
exactly one diff base.

**The substrate.** Whether a selection can be trusted also depends on which tree
the checks actually read, and that is a separate fact decided later, inside
`run_all` (`share_target_snapshot`). An exact-target review uses a snapshot even
when the reviewed commit equals the checked-out `HEAD`; target equality is not
permission to read untracked operator files. The one exception is the ordinary
local invocation with no explicit target or automation/remote mode: it
intentionally reviews the live working tree so a developer can inspect
uncommitted work. `ReviewedTree` names the four cases
— `Snapshot`, `LocalClean`, `LocalDirty`, `Unknown` — and is resolved from what
the ledger recorded plus the operator cleanliness frozen before the run. A
snapshot the ledger reports as `SnapshotDirty`, or one whose substrate cannot be
identified, is `Unknown`: the bytes on disk are then not the reviewed commit, and
a selection drawn from a diff that does not describe them would be a silent
narrowing. `SnapshotBorrowedDeps` stays a snapshot — the borrowed half is
`node_modules` / `.venv`, while the SOURCE is still the target commit.

**Where the decision is made.** `install_run_scope` (`checks/mod.rs`), called
from both dispatchers immediately after `share_target_snapshot` and before any
check runs. That is the earliest point where the substrate is settled, and the
latest point that is still before execution. It resolves nothing at all unless a
gate that owns a test scope (`Cargo test`, `Vitest`) is in the runnable set, so a
run that will not use the answer never pays for the `cargo metadata` that
produces it. The result is installed in two places on purpose: `Config::test_scope`,
because a check receives nothing but a `Config`, and the ledger, because the
cloned check config dies with that frame while the artifacts are written later.
The headless and TUI entry points read the ledger's copy; neither resolves its
own.

**The decision** (`checks::scope::decide`) is pure and returns, per ecosystem,
either `Full { reason }` or `ChangeScoped { .. }`. Every doubt resolves to
`Full`, and the reason is always published. Escalations:

| Class | Escalates |
|---|---|
| Manifests and lockfiles (`Cargo.toml`, `Cargo.lock`, `package.json`, lockfiles, `pyproject.toml`) | both ecosystems |
| Vitest tooling config (`vitest.config.*`, `vite.config.*`, `tsconfig*.json`, conventionally named setup files) | Vitest |
| Rust build config (`build.rs`, `.cargo/config.toml`, `rust-toolchain.toml`) | Cargo |
| A proc-macro crate | Cargo (whole workspace) |
| Deletions, and renames by the path the content left | the ecosystem that owned that path |
| More than one diff base, or no change set at all | both |
| The checks read the operator checkout and it carries uncommitted work, or the substrate is unknown | both |
| Shared tooling, fixtures and test helpers — any path SEGMENT named `tools`, `fixtures`, `__fixtures__`, `__mocks__`, `test-helpers`, `test_helpers`, `testutils`, at the repository root or nested | the owning ecosystem, or both when no single ecosystem owns the file |
| Any changed path classified `unknown` — neither recognised Rust/JS source, nor one of the classes above, nor a named non-participating rule (see below) | both |
| Any `cargo metadata` failure, a cargo root that cannot be placed inside the reviewed tree, or a Rust file inside no workspace member | Cargo |

Escalation is one-directional: once an ecosystem is widened, no later file
narrows it again.

**Not an escalation:** a dirty operator checkout, *when the checks read a
snapshot*. A `--pr` review is about the pinned target and the canonical PR diff;
the gates never open the operator's tree, so escalating on it would make the
feature useless during exactly the work it exists for.

The mirror of that rule: when an ambient local run reads the operator checkout
itself, the same uncommitted work IS what the tools compile, while
the commit-range change set cannot list it. Selecting from a set that is missing
files the tools will read is the silent narrowing the contract forbids, so that
case escalates. The fact that decides which of the two applies is never "is the
checkout dirty" on its own; it is *which tree the checks read*.

**Three states, not an ignore list (contract §6a).** The strict reading of §2 —
an unknown file ends in a full run — made almost every real pull request
escalate, because almost every pull request also touches a CHANGELOG, a document
or a workflow file. The answer is an explicit third state, so that "we know this
is not an input" is recorded as a different fact from "we do not know what this
is":

| State | Meaning | Effect on test selection |
|---|---|---|
| `relevant` | recognised Rust / JS-TS source | participates in selection |
| `non-participating` | a narrow, NAMED class we can say is not an input to test selection | skipped for selection, does **not** escalate |
| `unknown` | everything else | **escalates to FULL** |

`unknown` keeps escalating: the third state does not weaken "doubt ⇒ FULL", it
only separates it from the cases we can actually name. And the classification
decides **one** thing — whether a path participates in choosing which tests to
run. A non-participating file still appears in the diff, the artifacts, the
signals and the verdict, exactly as before.

The built-in list is deliberately tiny. Everything on it is something whose
content no test runner loads, in any ecosystem, by any mechanism we know of; a
rule that needs a "usually" belongs in `unknown` instead.

| Rule | Matches |
|---|---|
| `root-changelog` | `CHANGELOG*` at the repository root |
| `root-license` | `LICENSE*` / `LICENCE*` at the repository root |
| `docs-directory` | a top-level `docs/` or `doc/` directory, restricted to prose extensions (`.md`, `.mdx`, `.rst`, `.txt`, `.adoc`) |
| `ci-workflow` | `.github/workflows/*.yml` and `*.yaml` |

What is deliberately **not** on it, because these are real runtime or test
inputs often enough that "probably fine" is not good enough: translations and
locale files, fixtures, `tools/`, the root `README`, and Markdown wholesale. A
`.md` outside a documentation directory stays `unknown`. The named
shared-tooling directories from the escalation table are checked FIRST, so
`tools/README.md` is a shared tooling change, not a document.

Two of those exclusions have concrete, checkable reasons rather than cautious
ones. Translations are compiled into binaries: *this* repository does exactly
that, with `include_str!("../../../locales/en.json")` in
`artifacts/dashboard/assets.rs`, so a locale change really can break a test. And
a Rust crate can pull its own front page into the build with
`#![doc = include_str!("../README.md")]`, which puts `README.md` in front of
`cargo test --doc` — a built-in rule calling it neutral would be a false
neutral, and a false neutral is a silently missed test. A repository whose tests
demonstrably never read its README can opt it in through
`[scope] non_participating`, which is precisely what the override exists for.

Build output classified by `is_generated_artifact_path` is separate again: it is
a known non-source that no tool reads as an input, so it neither selects nor
escalates.

A repository can extend or disable the list in `prview.toml`:

```toml
[scope]
non_participating = ["design/**", "*.drawio"]   # additive, glob over repo-relative paths
non_participating_builtins = false               # restores strictly escalating behaviour
```

Recognised source always wins over every neutral rule, so a repository cannot
declare its own `src/**` neutral and quietly stop testing it. An unparsable
pattern is dropped with a warning rather than applied loosely.

**The classification is published.** Every neutral path is reported with the
rule that named it — in the `scope` object on the check rows that carry one, and
as a `## Test scope` table in `MERGE_GATE.md` — so a reviewer who disagrees that
a path is neutral can argue with the named rule instead of reading this code.

**An empty selection is a skip, never a pass.** When nothing relevant remains
after classification (the ordinary documentation-only pull request), the outcome
is `selected = 0` and a `Skipped` carrying `no tests related to the change`
(§8.1). Calling that `passed` would claim evidence the run never produced.

The skip is PUBLISHED, not inferred. The check writes provenance with no command
(`<no command recorded>`, the literal the task ledger already reads as "no
process") and `executed_scope: {"mode": "nothing-selected"}`. That record is
what the ledger, the `scope` object and the merge policy key on, so an empty
selection cannot be confused with a check that was skipped by a preset, lost its
tool, or died before it built a command. Absence of provenance is absence of
evidence, and buys no exception anywhere.

**Rust workspace resolution.** The selector and checks share one
`cargo metadata --format-version 1 --no-deps --frozen` result per canonical
Cargo root **inside the reviewed tree**. Each run owns its lookup table,
including any failed lookups. A stopped metadata command keeps its bounded
output alongside the lookup for that root. A timeout also retains the
observed command and its limit. Scope selection uses the escalation reason,
while the snapshot guard passes a typed timeout to the dispatcher. Each
affected check can report `timed_out_after_secs`, the command and its
diagnostic log without another invocation.
A dependency that inherits from a separate
workspace may require a separate lookup. An exact review detects
`profile.cargo_root` in the pinned
target tree and expresses it relative to the logical repository root. Profile
markers and Cargo-root eligibility include gitlinks recursively at each pinned
commit, using the same offline object-store resolver as snapshot materialization.
Only regular Git blobs count as manifests; symlinks are not followed. The
operator submodule checkout supplies objects, never marker bytes or `HEAD`.
Reading
metadata from the operator checkout could describe another revision's members
and path edges. The detected root is rebased onto the reviewed tree, and a root
that cannot be placed inside it escalates with that stated reason. This is not
the network-capable full resolve `cargo.rs` refuses: `--no-deps` returns the
members' own manifests without resolving the dependency graph, and `--frozen`
guarantees no network access and no lockfile write. Files map to members by
longest matching member directory (no arbitrary depth walk), and
`packages[].dependencies[].path` gives the transitive reverse graph inside the
workspace. Registry dependencies create no edge. Inherited dependencies
(`dep = { workspace = true }`) need no special case: cargo resolves the
inheritance before emitting metadata, so they carry `path` exactly like a
directly declared path dependency (falsified on cargo 1.93.1, 2026-09-15). The call is skipped entirely
when the change set is missing or untrustworthy, because the answer is already
"run everything".

**Known blind spots**, stated rather than hidden. Vitest selects by the static
import graph, so dynamic imports with computed paths, files read through `fs`,
templates, JSON assets and env-driven branches are invisible to it. A setup file
referenced from `setupFiles` under an unconventional name is not recognised by
the escalation table either — changing the config that names it does escalate.
A full run stays available locally and remains the recipe in CI.

**Reporting.** Every decision is published as the additive `scope` object on the
owning check's row in `RUN.json`, `report.json` (schema 3.1) and
`MERGE_GATE.json` (schema 3.1), and — once a run is really narrowed — as an
advisory review caveat that never moves the verdict. See
`docs/contracts/merge_gate.md`.

**What the checks execute.**

| Decision | `Cargo test` | `Vitest` |
|---|---|---|
| `Full { reason }`, or no decision at all | `cargo test [--workspace] --all-targets --no-fail-fast [<literal filter>]` — `--workspace` whenever the manifest the command reads declares `[workspace]` (see *Cargo workspace coverage*), so a full run covers every member | `vitest run --maxWorkers 1 [--testNamePattern <p>]` — today's command, unchanged |
| `ChangeScoped`, non-empty selection | the same command plus `-p <pkg>` per selected package, inserted **before** the positional filter | `vitest related --run --maxWorkers 1 --passWithNoTests [--testNamePattern <p>] <selector inputs>`, followed by `--reporter=default --reporter=json --outputFile.json=<temp>/vitest-scope.json` |
| `ChangeScoped`, empty selection | nothing is spawned: `Skipped` with `no tests related to the change`, and provenance whose `command` is `<no command recorded>` and whose `executed_scope` is `nothing-selected` | the same |

`--tests-pattern` filters INSIDE the selection; it never replaces it. Every
existing cap is untouched: the scope decides how much to run, the governor
decides how to run it.

**Escalation continues at runtime, one-directionally.** A selector input that is
not present in the tree about to be read (checked by BOTH checks, against
`CargoRun::scan_dir` and the Vitest run directory respectively), or a package
name that cannot be spelled on a command line, runs the full suite and says why
— handing a runner a path that is not there would silently shrink the selection
instead of failing it. A tool failure on a narrowed command stays a typed
failure.

**How a narrowed Vitest run is judged.** Not by its exit code, which
`--passWithNoTests` makes 0 whether everything related passed or nothing ran,
and not by its prose: stdout carries the reviewed code's own output, so a test
that prints Vitest's empty-set sentence could otherwise spoof a skip. The
narrowed command therefore carries the JSON reporter, written to a temporary
file (a check is handed a `Config`, whose `artifacts_dir()` is only a prediction
of the pack path, and writing into the reviewed tree would mutate the tree under
review), and the counters in it are the witness:

| Reporter says | Verdict |
|---|---|
| `numTotalTestSuites == 0` and `testResults` empty | `Skipped` with `no tests related to the change` |
| `numTotalTests > 0` | the run's own exit code: `Passed` or `Failed` |
| files collected, no test executed, non-zero exit | `Failed` |
| files collected, no test executed, zero exit | `Error` |
| missing or unreadable | `Error`: `could not verify that the narrowed Vitest run executed any test` |

Zero executed tests is never green, and an unverified run is never green either.
A full `vitest run` is unchanged and still classified by its exit code alone.

The same report settles the published `selected` count. Each ecosystem counts in
its own unit — Cargo in workspace packages, Vitest in TEST FILES the reporter
collected — and only Vitest's is unknowable before the run: the plan can name the
changed sources it hands to `vitest related`, but which test files those pull in
is a property of the import graph the tool resolves at run time. So the planned
count is replaced by the reporter's (`testResults.len()`) once the run is over,
and an unreadable report publishes `0` rather than the input count. The selector
is never rewritten: it is what was asked for.

**The report describes what ran, not what was decided.** `CheckProvenance`
carries an additive `executed_scope`, written by the check itself, and
`mode: "change-scoped"` is published only against that evidence. A scopeable
decision from a check that left none is reported as `full` with
`scoped execution not confirmed by the check`, and a runtime escalation
overrides the decision in the report. The published `selector` is a verbatim
fragment of `provenance.command` (`-p a -p b` for Cargo, the whole `related …`
argument line for Vitest), so a reader can hold the reported scope against the
command that produced it without trusting either alone.

**The human artifacts say it too** (contract §7). `PR_REVIEW.md` renders a
`## Test Scope` section — one sentence per scope-owning check that produced a
result. The sentences come from
`ScopeDecisions::review_sentences`, which renders the same `ScopeReport` the gate
rows carry: the prose is a view of the report, never a second count, and each
sentence uses the ecosystem's own unit (packages for Cargo, test files for
Vitest).

**Policy.** A `Skipped` whose reason is prview's own
`no tests related to the change` is `Satisfied / Complete / Approve` — a sibling
of the profile-mismatch branch, and as narrow. The check applies to the
repository but not to this change, and the classification that proved it
escalates everything it does not recognise. The row still reads `skipped` with
`outcome: skipped`; a suite that never ran is never relabelled `passed`.

That exception is keyed on evidence rather than on the sentence. Three facts
must hold together (`proved_empty_test_scope`): the row belongs to a check that
OWNS an ecosystem's test scope (`Ecosystem::owning_check`, so a lint printing
the same words is not eligible), the skip came out of a real execution
(`evaluate_run`; a pre-flight `SkippedCheck` never qualifies, because a check
that was never dispatched cannot have resolved a selection), and the check's own
provenance says what it did — `nothing-selected` for an empty selection, or an
`executed_scope` that records a narrowed run. A row with no provenance at all
proves nothing and gets no exception. A test check that
ran the FULL suite and then reported this reason contradicts itself, and the
contradiction is resolved against the claim: it blocks wherever policy requires
the gate. The same proof drives the execution-state classification, so the two
cannot disagree about what the skip was.

**The escape hatch.** `--full-tests` pins both ecosystems to `Full` before any
metadata call, with `full test run requested (--full-tests)` as the published
reason. The run is then wider than the change requires, on purpose, and the pack
says so.

The `--ci` preset pins the same thing for a different reason, so the two are one
`Option<FullTestsRequest>` on `Config` rather than two booleans: `Flag` for the
operator's request, `CiPreset` for the automation recipe, resolved once in
`Config::from_cli` and rendered by `reason::full_tests_requested` as
`full test run requested (--ci)`. The distinction is not cosmetic — a reader who
finds a full suite behind a one-line diff has to be able to tell a human's
escape hatch from a job's policy. An explicit `--full-tests` outranks the
preset, because naming the operator is the more specific truth.

#### Where checks run

Checks must judge the *reviewed* commit, not whatever happens to be checked out
locally. `plan_check_run()` resolves the working directory for every language
check. An explicit target, PR/MCP, remote/remote-only, or CI review materialises
a detached `git worktree` at the target commit even when that commit equals
`HEAD`. Only the default local invocation with no target keeps `repo_root`,
because that mode intentionally reviews the developer's live, possibly dirty
tree. On Unix, an unowned `node_modules` and `.venv` are symlinked into snapshots,
so tests and linters keep their installed environment without a reinstall. If
the target commit already owns a `node_modules` directory, prview preserves its
contents and links only the operator's missing top-level dependency entries
inside it instead. If the target also owns `.bin` as a directory, missing tool
entries are linked inside that directory as well; sibling packages are still
linked at the top level because npm/pnpm shims commonly resolve `../<package>`.

JS eligibility, execution, and provenance use one resolution model rooted at
`node_modules/.bin/<tool>`. Exact preflight classifies the target entry as
missing, runnable, or present-but-unresolved. The last class is admitted only so
the finished snapshot can resolve absolute/case-sensitive filesystem semantics;
a directory, broken link, or vanished target is rejected
before spawn. A missing target entry may use the operator checkout only as a
borrow candidate. Execution never falls back to a package-manager launcher.

The finished-snapshot resolver follows the invocation path to its canonical
filesystem identity and publishes one of **three** provenance states. The rule
is intentionally asymmetric, and the asymmetry runs in both directions:

- `Snapshot` requires the JS-tree closure to be **proved** target-owned: no
  bytes the proof can see the tool read — the invocation, and a recognized
  wrapper's payload — come from outside the snapshot. The **ambient runtime is
  outside the proof**, and always was: `exec node "$basedir/<payload>"` resolves
  `node` through `PATH`, and a validated platform header says nothing about
  `ld.so`/`dyld`, libc, or any shared object the loader maps. Requiring the
  interpreter would not strengthen the claim, it would make it unobtainable —
  prview ships no `node`, so every JS tool on every platform would be unproven
  and the state would mean nothing. The promise is therefore the narrower one:
  the scanned tree is exactly the reviewed commit's; the machine it ran on is
  the operator's.
- `SnapshotBorrowedDeps` requires **positive evidence** of borrowed bytes: a
  prview-created link inside the closure, a canonical identity resolving outside
  the snapshot root, or a case-ambiguous creator identity.
- `SnapshotUnprovenDeps` is everything in between — a genuine snapshot of
  exactly `target_sha` whose dependency closure the resolver could not read in
  either direction: an unreadable, non-UTF-8 or oversized executable whose
  bounded kind cannot be proved, a text file with no interpreter directive, or a
  shebang script matching no recognized grammar.

Unknown is not evidence. Certifying ambient or host-local executable bytes as
`Snapshot` is forbidden — and so is asserting a borrow nobody observed, because
that turns `snapshot-borrowed-deps` into a bag for unread files and destroys the
one state that carries a claim. Both wrong answers are excluded by naming the
uncertainty instead of resolving it by default. `snapshot-unproven-deps` must be
read exactly as cautiously as `snapshot-borrowed-deps`: it is **not** an exact
scan.

The proof boundary has three structural sources. A symlink is resolved by
canonical filesystem identity. A regular executable is proved target-only either
by a **fully validated platform header** or by an **anchored grammar**; anything
else is unproven.

The native test is whether the kernel's own image loader **claims** the file,
not whether prview recognises its opening bytes. The distinction is the whole
proof. What no loader claims returns `ENOEXEC`, and `ENOEXEC` has two different
futures depending on how the spawn was made. POSIX requires `execvp` to retry
such a file through `/bin/sh`, and prview reaches `execvp` on Rust's
`fork`+`exec` spawn path (which prview forces with `pre_exec` on the MCP
child-group path); on the **default `posix_spawn` path there is no such retry** —
glibc hands `ENOEXEC` straight back to the parent. Measured: the same
shebangless launcher ran under `/bin/sh` on macOS and failed to spawn at all on
Linux CI with `Exec format error (os error 8)`.

So the header proof is justified by **caution, not by a universal law**. One
world executes bytes nobody read; the other refuses to start and is fail-closed.
Only the first can publish a false `snapshot`, and refusing the unclaimed image
is correct in both — which is why the classifier, not the spawn, decides the
provenance state.

Validating a header is not the same as predicting that verdict, and the proof is
stated in those terms: it holds where the loader claims the file **and** the
accepted set has been narrowed to shapes a kernel probe measured with **zero**
fallback. The gap is real, not theoretical. macOS grades fat slices — `arm64e`
outranks `arm64`, `x86_64h` outranks `x86_64`, under one and the same
`cputype` — so an image in which merely *some* host slice validates can still be
handed to `/bin/sh` through the slice the grader picks; measured on macOS/arm64,
a real `arm64` binary beside a bogus `arm64e` entry ran under the shell (exit
126), and so did every `FAT_MAGIC_64` image, real slice included. Inside the
narrowed set a file has two futures, and both keep the closure target-only — the
kernel executes the committed bytes, or the loader rejects the image outright
(`EBADMACHO`, `EBADARCH`, `EBADEXEC`) with no shell in the path. Outside it there
is a third, which is the one this proof exists to exclude.

Nothing in that argument leans on the shell declining to interpret the accepted
bytes. bash refuses a file carrying a NUL before the first newline, and every
header macOS accepts happens to carry one, so today no accepted file executes as
a script even where the loader drops it — but that is an accident of the binary
formats, not a defence prview chose, and `dash` promises nothing of the kind. It
is named here so nobody mistakes it for part of the contract.

A recognised **prefix** buys no future at all: a host-format magic on a
truncated or non-executable header is claimed by nothing, returns `ENOEXEC`, and
`/bin/sh` then runs the remaining bytes as a script with the full indirection a
shell allows. Four bytes are a hope about a file's kind; the loader settles the
kind after the whole header.

Validation is therefore per platform, and a format the running kernel has no
loader for is never a proof — ELF on macOS and Mach-O on Linux are recognisable
but not executable, so they are the fallback vector rather than evidence:

- **macOS** accepts only Mach-O. A thin image must carry a complete
  `mach_header`/`mach_header_64` in host byte order (`MH_MAGIC`/`MH_MAGIC_64`)
  whose `cputype` is the host's, whose `filetype` is `MH_EXECUTE`, and whose
  load-command table fits inside the file. A fat/universal image (`FAT_MAGIC`,
  big-endian by definition) is claimed only when **every** `fat_arch` entry
  carrying the host `cputype` has an in-bounds extent and a claimable slice
  header, and at least one such entry exists — "some entry validates" is not
  enough, because the grader picks and this code cannot rank grades for it.
  `cpusubtype` is deliberately not matched, because Apple ships `/bin/ls` as an
  `arm64e` slice a plain `arm64` host runs, and the all-host rule already covers
  the grade that subtype encodes. `FAT_MAGIC_64` is recognised and **refused**:
  this platform's `exec` does not claim a 64-bit fat image even when the slice
  it advertises is a real, working host binary.
- **Linux** accepts only ELF: a complete 64-bit header with valid `e_ident`
  (class, data, version), `e_type` of `ET_EXEC` or `ET_DYN` (every PIE
  executable is `ET_DYN`), `e_machine` equal to the host's, `e_phentsize`
  **equal** to `sizeof(Elf64_Phdr)`, a program-header table whose total size
  `sizeof(Elf64_Phdr) * e_phnum` is neither zero nor greater than **65536**,
  and that table inside the file. `binfmt_elf` rejects a foreign `e_machine`
  with `ENOEXEC`, which is precisely the code that reaches `/bin/sh`, and
  `load_elf_phdrs()` turns any other entry size — and any table outside that
  size bound — into the same code, in one `goto out` chain. With a 56-byte
  entry the bound is `e_phnum <= 1170`; `e_phnum = 0xffff` (`PN_XNUM`) needs no
  special case, because extended numbering exists only in the kernel's
  core-dump writer and the load path simply multiplies. This branch models
  fewer fields than `binfmt_elf`'s full triage, and the gap is **not**
  uniformly conservative. The validator checks each `PT_INTERP` size against
  `[2, PATH_MAX]`, its in-file extent and terminating NUL; malformed entries
  return `ENOEXEC` and would reach `/bin/sh`. So does `!can_mmap_file()` — which
  is not a header field at all, so no header
  validator models it. An image with **no `PT_LOAD` segment is not** such a
  path: by then the loader is already past `begin_new_exec()`, so it either
  execs and dies on its entry point or fails `EINVAL`, and `execvp` retries
  only on `ENOEXEC`. Unlike the macOS set, this one carries no kernel
  measurement behind it yet.
- **Any other Unix** has no proof path, so every header is unproven.

Several of these fields are load-bearing rather than hygienic, measured on
macOS/arm64: a header valid in every other respect but declaring `MH_DYLIB` is
not claimed and reaches `/bin/sh`; so is a fat header advertising a host slice
whose bytes are not a Mach-O image; so is one whose graded-higher host entry is
unclaimable while a real binary sits beside it; and so is any `FAT_MAGIC_64`
image. The bounds checks are the conservative half — an overflowing table
already fails `EBADMACHO` without a fallback — and only narrow an acceptance set
that is safe without them.

The **absence of `#!` is not native recognition** and must never stand in for
it: a file with no interpreter directive is a shell script with unbounded
indirection. The header proof runs before the script size bound, because it
reads a bounded header window rather than content, so file size neither grants
nor withholds it and a large compiled tool still proves its own kind. An
oversized file that fails the header proof falls through to that bound and stays
unproved.

The recognized content grammars are two, both narrow, and both able only to
RAISE confidence: the strict pnpm-shaped shell skeleton (a shell shebang, a
`basedir=$(dirname "$0")` assignment, and `exec node "$basedir/<payload>"
"$@"`), and the proved-direct script of terminal shell builtins used by direct
launchers. `<payload>` must be a **literal** path — only
`[A-Za-z0-9._@+/-]`, so nothing the shell would expand, split or glob (`$`,
backtick, backslash, quotes, whitespace, `~`, `*`, `?`, `[`, `{`, `(`, `;`,
`|`, `&`) can appear in it. The proof records the file the wrapper executes, and
it may do that only where the recorded text and the executed text are the same
string: a grammar admitting `exec node "$basedir/$HOME/x" "$@"` matched a
wrapper whose payload is chosen by the shell at run time. The payload is
extracted from the very match that recognized the grammar, so the recognizer and
the recorded closure cannot disagree — the earlier second, looser scan could
silently record nothing while the closure stayed "proved". Real `npm`/`pnpm`/`yarn` shims do **not** match: a current pnpm shim
is ~18 active lines with a `sed`-normalised `basedir`, a `case uname` block, a
`NODE_PATH` export and an `if [ -x "$basedir/node" ]` fork. Matching a grammar
can prove a closure; failing to match proves nothing and publishes
`SnapshotUnprovenDeps`. npm/yarn's ordinary Unix symlink shape is covered by
canonical symlink resolution. Comments, string literals, dead code, and the mere
occurrence of `require(`, `import(`, `NODE_PATH=`, or a path fragment are never
wrapper evidence.

For a recognized wrapper, the resolver follows its `$basedir` payload. The
snapshot builder records every link it creates in a sidecar outside the reviewed
tree. Sidecar entries are compared by canonical filesystem identity rather than
byte-exact spelling, and any final payload outside the canonical snapshot root
is borrowed even when a tracked absolute symlink led there. A recognized
package wrapper can resolve plugins, types, or transitive modules dynamically,
so any prview-created entry in its `node_modules` is conservatively part of that
command's substrate. Only a file whose platform header the loader claims, or a
proved-direct shell script (the intentionally small grammar of terminal shell
builtins used by direct launchers), can remain `Snapshot` without
wrapper-payload traversal.

The entry/creator matrix is:

| `.bin/<tool>` entry | Target-owned | Prview-created | Ambient/untracked only |
|---|---|---|---|
| missing | ineligible unless a borrow candidate can be exposed | link creation failure aborts the snapshot | never executed directly; becomes prview-created when borrowed |
| executable regular file | `Snapshot` only with proved target-owned closure; `SnapshotBorrowedDeps` on positive borrow evidence; otherwise `SnapshotUnprovenDeps` | `SnapshotBorrowedDeps` | same borrow rule |
| directory | explicit pre-spawn failure | not a valid created tool | not a borrow candidate |
| relative symlink | `Snapshot` when the final payload stays in-tree and its closure is proved; borrowed when it crosses a created link; `SnapshotUnprovenDeps` when the in-tree final file's closure is unreadable | `SnapshotBorrowedDeps` | same borrow rule |
| absolute symlink | `SnapshotBorrowedDeps` when it resolves outside the snapshot; explicit pre-spawn failure when broken | `SnapshotBorrowedDeps` | same borrow rule |
| broken symlink | explicit pre-spawn failure | explicit pre-spawn failure after a source race | not executable |
| case variant | on case-insensitive filesystems, classify the actual target/creator identity; on case-sensitive filesystems the differently-cased name is missing | same, with `SnapshotBorrowedDeps` on a case-folded created link | same borrow rule |

The executable/layout matrix composes with every row above:

| Executable | Flat `node_modules` | `.pnpm` store | Nested `node_modules` |
|---|---|---|---|
| native object file (fully validated platform header) | invocation bytes only | invocation bytes only | invocation bytes only |
| proved-direct shell script (terminal-builtin grammar) | invocation bytes only | invocation bytes only | invocation bytes only |
| npm shim | canonical Unix symlink target; a real shell shim matches no grammar and is `SnapshotUnprovenDeps` | follow package links into the store | follow the canonical target, else unproven |
| strict pnpm-shaped shell shim | follow the anchored `$basedir/<payload>` grammar and dynamic `node_modules` dependencies | follow sibling links into `.pnpm`; any created dependency makes the closure borrowed | follow the wrapper-relative nested payload; an unmatched grammar is unproven |
| yarn shim | canonical Unix symlink target; a real shell shim is `SnapshotUnprovenDeps` | follow any store link | follow the canonical target, else unproven |

Unix permissions are an independent, final-resolution axis. The
executable/layout axis grew from 12 to 15 cells with the third provenance state:
`native object file` and `proved-direct shell script` are no longer one row,
because they are now two structurally different proofs — a validated platform
header and a line grammar — and only the first is available to a file with no
`#!`. The row count is unchanged: validating the whole header instead of a
four-byte prefix narrows which files land in that row, not how many rows exist. So the
entry/creator (28 logical cells) and executable/layout (5 × 3 = 15 cells) axes
compose with two permission states: **28 × 15 × 2 = 840 logical cells**.

| Permission at the resolved file | Target-owned identity | Prview-created / external identity | Result |
|---|---|---|---|
| executable (`mode & 0o111 != 0`) | apply the closure-proof rule above | `SnapshotBorrowedDeps` | spawn only after proof/classification |
| non-executable (`mode & 0o111 == 0`) | `Snapshot` provenance for the unexecuted target tree | borrowed provenance when resolution crossed a created/external identity | explicit pre-spawn `ERROR`; the OS is never asked to spawn it |

Thus every one of the 420 non-executable cells terminates before spawn. Every
executable cell applies the same three-way closure rule: proved target-only is
`Snapshot`; created, external or case-ambiguous identity is
`SnapshotBorrowedDeps`; unreadable, oversized, shebang-less or
unrecognized-script closure is `SnapshotUnprovenDeps`. The three cells missed
at `4bd02645` are pinned by regression tests: alternate-variable wrapper
(`exact_eslint_unrecognized_wrapper_closure_is_unproven`), wrapper text
in a comment (`exact_eslint_direct_script_ignores_wrapper_text_in_comments`),
and mode `100644` (`exact_eslint_non_executable_file_fails_before_spawn`).

**Target entries always win collisions**, and that rule has three faces, all of
which must hold at once: prview never overwrites a target entry, never writes
*through* one, and never aborts a review *over* one. The decision is made with
`symlink_metadata`, never `exists()`, so the reviewed commit's own entry is read
and not followed:

- the target committed **nothing** at `node_modules`/`.venv` — the operator's
  whole directory is exposed as one borrowed link;
- the target committed a **real directory** — only the top-level entries it does
  not own are linked inside it, including missing packages under target-owned
  `@scope` directories; `.bin` entries are merged when the target owns `.bin` as a
  real directory too. The top-level merge is independent of whether the operator
  has a `.bin` at all: packages are what a shim resolves (`../<package>`), and
  when the target owns no `.bin`, `.bin` is simply one of the entries this merge
  exposes;
- the target committed **anything else** — a symlink (resolving anywhere, or
  broken) or a file — it is left exactly as the commit spelled it. No merge, no
  borrow, no failure. `exists()` used to follow that symlink, so a commit
  carrying `node_modules -> /somewhere/writable` opened the merge path and every
  "missing" entry was created **inside the operator's own filesystem**; and a
  commit carrying a *broken* `node_modules` link made the borrow fail `EEXIST`
  and aborted the whole review.

`create_borrowed_link` re-proves containment per link — the created link's
parent, canonicalized, must stay inside the canonical snapshot root — so a
future caller cannot reintroduce a write that leaves the snapshot through a path
the reviewed commit chose. `strip_prefix` alone compares spelling, not identity,
and does not catch that.
Borrowed-link paths are also captured in process-owned memory before checks run.
Provenance uses that copy even if a check deletes a borrowed link or its sidecar;
the sidecar remains a diagnostic record, not mutable authority for a live run.

A proved-direct target-owned shell script does not become borrowed merely
because unrelated ambient packages were exposed elsewhere in `node_modules`; an
unrecognized script is `SnapshotUnprovenDeps`, because its closure is not
proved in either direction.

This remains a static proof, not a syscall trace. A proved-direct target script
can read a runtime path without syntactic indirection that the classifier can
see. That residual limitation is accepted here; expanding the direct grammar
requires a new regression and cannot weaken the rule that an **unknown wrapper
is unproven** — not borrowed, because nothing observed a borrow, and not
`snapshot`, because nothing proved one.

A failed required link aborts snapshot creation instead of leaving eligibility
and execution on different toolchains. Non-Unix exact-target JS checks may run a
tool already present in the target; a tool requiring ambient borrowing is
skipped with an explicit unsupported-borrow reason. That platform has neither
the header proof nor the script grammars, so its closure answer is drawn from
canonical identity alone: nothing resolving at the invocation path is
`Snapshot` (nothing will execute), an invocation resolving outside the snapshot
root is `SnapshotBorrowedDeps`, and anything else is `SnapshotUnprovenDeps` —
never an exact claim for a file this build cannot read. Ambient JS checks remain
unchanged. Snapshot creation uses an empty per-snapshot `core.hooksPath`;
checkout hooks belong to the operator's workflow and must not mutate or block
exact-SHA review input.

The Python and JS checks (`Ruff`, `Mypy`, `Pytest`, `TypeScript`, `ESLint`,
`Vitest`, `Stylelint`) share **one** run-wide snapshot rather than each creating
its own — see `uses_shared_scan_dir()`. Semgrep has its own baseline planner but
uses the same `ReviewSubstrate` discriminator and reuses `scan_dir_override`
when the dispatcher already owns the exact-target snapshot.

`share_target_snapshot()` decides whether that snapshot is materialised at all,
and the condition is **not** "some gate needs it". It is:

> a runnable check is in `uses_shared_scan_dir()`, **or** `ReviewSubstrate`
> classifies the invocation as exact-target.

The second arm exists because the gates are not the only stage that reads the
tree: the context stage plans and produces the whole of `30_context` from
`ledger.scan_dir()`. An exact-target run can have nothing snapshot-backed to run —
for example, the fast remote-only preset, where those gates skip and only
semgrep remains, or a profile whose complete runnable set has sound cache hits.
TypeScript, ESLint, Stylelint, Ruff and Mypy do not currently take that path:
they opt out of persistent replay and remain runnable. Tying materialisation to
the runnable set left an empty-run case with no scan dir, so
`cargo tree`, the SBOMs, `tauri info` and the entry-point probes read the
operator's local checkout while the diffs and `MERGE_GATE.json` described the PR's
commit, and `RUN.json` looked identical either way
(`PRV-CONTEXT-SNAPSHOT-PROVENANCE`). A warm all-cacheable `--pr` run therefore
pays for one `git worktree` its gates do not need: a correct pack outranks a
saved checkout.

When an ambient local target is the checked-out `HEAD` and no runnable check
wants a snapshot, nothing is materialised — there the repo root genuinely is
the reviewed tree, and the artifact stage's fallback to `config.repo_root` is
the right answer. Exact-target runs do not use that equivalence: a runnable
shared-scan check materialises the same-`HEAD` snapshot so untracked operator
files cannot enter its input.
The call therefore sits *outside* the dispatcher's "anything to run" guard, since
a run with an empty runnable set is exactly the case it exists to cover.

Once either arm requires a snapshot, materialisation failure aborts the run.
Letting each check create an independent temporary tree would not give the
later context and artifact stages a verified root; their fallback to
`config.repo_root` could then combine the target commit's gate results with the
operator checkout's context in one pack. A missing snapshot is therefore a
provenance failure, not an optimization failure.

Materialising also resolves the run-wide substrate
(`ledger.set_substrate_keyed`), which adopts the first pass's skips and cache
replays off the unknown substrate they were necessarily recorded under. That is
the quiet half of the same bug: a warm `--pr` run used to report its own
decisions as being about no particular tree. The run-wide substrate is resolved
with an **empty** consumable-scaffolding list, so it reports `snapshot` and never
`snapshot-borrowed-deps` or `snapshot-unproven-deps` — with no command to name,
there is no closure to prove and nothing at that point can
consume the linked `node_modules`; a command that does resolve through the link
reports that for itself.

The adopted ENTRIES are keyed differently, and must be: they each name a tool,
and the substrate a later stage computes for that tool is that tool's own reading
of the tree. `adopted_substrate` re-keys each one through
`consumable_scaffolding(entry.key.tool)`, caching one `git status` per distinct
consumable set (there are two, and the run-wide resolution seeds the first).
Filing them all under the run-wide key instead put a JS repo's ESLint skip under
`snapshot` while the context stage went on to resolve `snapshot-borrowed-deps`
for the same directory: the exact-key lookup missed, `lookup_tool`'s
unknown-substrate fallback had just been spent by this very adoption, and the
context stage read `Uncovered` and re-ran the gate's work in full — on both
scenarios the shared snapshot exists for. `consumable_scaffolding` therefore
normalises its argument through `check_id_from_name`, since a ledger entry
carries only the id (`tsc`, `tests`) and never the display name.

The same table covers context commands that can consume the link. `tauri_info`
and `esbuild_meta` prefer binaries from `node_modules/.bin`, while `npm_sbom`
walks the linked dependency tree; their ledger rows therefore report
`snapshot-borrowed-deps` whenever that link exists, rather than certifying the
context artifact as an exact target-only snapshot.

The Python checks add one step on top of that symlink. `uv run` synchronises the
project environment before executing, so a reviewed commit whose dependencies
differ from the local branch would install into — and remove packages from — the
operator's active `.venv` through the snapshot symlink. `plan_python_run()`
therefore sets `UV_PROJECT_ENVIRONMENT` to `Config::uv_env_dir_for()`
(`~/.prview/uv-env/<repo>/<target-sha>`) for exact-target runs: the reviewed
dependency set is still installed and judged, in a prview-owned environment kept
warm across runs. A local review sets no override and uses the checkout's own
environment exactly as before.

Pytest adds `SnapshotPytestHome` for a snapshot run. A per-run temporary module
loaded via `-p` in a neutral outer invocation redirects HOME, USERPROFILE, XDG
and Windows application-data selectors. The outer invocation uses a null config,
`--noconftest`, no plugin autoload and empty pytest plugin/addopts environment.
Its command hook restores the original pytest environment and invokes the public
`pytest.main` API with the bounded arguments carried after `--`. This keeps
pytest in charge of configuration precedence while ensuring even plugins in ini
or environment addopts load after the home redirect. Redirection happens
inside pytest: the uv launcher and Python startup still find their existing
interpreter, dependencies and user-installed pytest. The plugin pins Python's
original user package base for child/xdist bootstraps, preserving an explicit
`PYTHONUSERBASE` when present. Its directory is prepended to the existing
`PYTHONPATH`; each run uses a unique module name and private home. The owner
retains the module, JSON environment description and directories through the
check, then removes them together. The pytest header and command provenance
identify the isolation. It is a default home/config view, not OS-level access
control or a claim that all explicit host paths have been removed. Local
checkout tests retain their environment. The version probe uses the same
plugin in snapshot mode and always passes `--noconftest` to prevent conftest
execution during version discovery.


The cold `uv sync` pre-step is resolved only after the run-wide target snapshot
exists, through that same `plan_python_run()`. Its cwd and
`UV_PROJECT_ENVIRONMENT` are therefore identical to the later gates; it never
syncs an off-HEAD dependency set into the operator checkout. uv download/build/
install pools and Cargo-backed PEP 517 builds inherit the run's child limit.
`CARGO_BUILD_JOBS` is then resolved through the direct Cargo gate's exact-cwd
configuration path, so a reviewed repository `[build].jobs` value remains a
ceiling for both uv and directly launched Python tools.
Before exporting higher-precedence `UV_CONCURRENT_*` values, the plan reads the
project-scoped authority selected by uv's explicit/discovery precedence: an
in-tree `UV_CONFIG_FILE`; otherwise, when boolish `UV_NO_CONFIG` is enabled, no
discovered uv configuration; otherwise `uv.toml`, then `[tool.uv]` from
`pyproject.toml`. An explicit config remains authoritative together with
`UV_NO_CONFIG`, matching uv. Each pool takes the
minimum of that project ceiling, inherited environment, and the run plan;
malformed, unreadable, non-UTF-8, wrong-type, or non-positive authority fails
closed. Because this inspection precedes the governed uv child, the selected
project-scoped authority is opened non-blocking on Unix, must resolve to a
regular file, and is read through a 1 MiB cap. FIFOs, devices, and oversized
`uv.toml`/`pyproject.toml` inputs fail closed without hanging or exhausting the
planner; an in-tree metadata symlink is bounded at its resolved regular target.
User- and system-level uv config remains outside this deliberately
project-scoped resolver. The cap remains on every later `uv run`, so an
unsuccessful pre-sync cannot retry outside the envelope. A direct Ruff, Mypy,
or Pytest fallback selected because uv is unavailable skips uv-only files and
environment selectors altogether; it still contains the generic Python
metadata it reads and retains the Cargo descendant cap. Before collection, a
plugin-disabled, null-config `--version` probe uses the same pytest launcher,
reviewed cwd, and bounded environment as the real check. Its actual major and
minor select the pytest 6.0-7.1, 7.2-8.0, 8.1-8.x, or 9.x discovery contract;
unsupported versions fail closed instead of guessing.
Pytest is then explicitly bound to the one highest-precedence config inside the
reviewed root (including pytest 9 TOML and hidden variants), or to an empty
config when the root has none, so it never walks into an ambient parent project.
Pytest 7.2-8.x recognizes `.pytest.ini` as a candidate but does not select an
empty hidden file unconditionally; that behavior begins with pytest 9. The
versioned discovery model preserves this distinction instead of treating every
recognized basename as an automatic winner.
Pytest and uv share a 1 MiB read cap checked against the opened regular file,
with at most one extra byte read to detect growth. Pytest retains its existing
regular-file symlink discovery; non-file candidates remain ignored. Existing
but oversized, unreadable, non-UTF-8, malformed, or conflicting recognized config
is an execution error, not absence. Pytest-xdist gets the same upper bound
through its auto-worker environment and a final CLI override only when the
effective shell-tokenized config/environment request exceeds that bound or is
dynamic; an explicit smaller count or zero remains unchanged. A standalone
`--` in config or inherited addopts fails closed because it would turn the
later isolation and worker-cap arguments into positional values. Xdist's custom
and proxy gateway options (`--tx` and `--px`) also fail closed: those paths can
create execution environments independently of `-n`, so a numeric override
cannot prove the run-wide child bound. Unknown build
backends remain one serialized Exclusive parent; the governor does not claim to
discover every third-party backend's private thread knob. Pytest itself also
remains Exclusive: arbitrary project `conftest.py` code and third-party plugins
can create private processes or mutate xdist hooks, which a portable parent
cannot infer or truthfully claim to cap.

That environment is per reviewed **commit**, not per repository. `uv run` syncs
before executing and releases the environment lock while the child command runs,
so two concurrent prview processes reviewing different commits of one repo would
take turns installing incompatible dependency sets into a shared directory, each
resynchronising under the other's running pytest. Runs of the *same* commit still
share, which is the reuse that pays for the cache.

Per-commit directories are bounded, or a busy repository would leave a
virtualenv behind for every commit ever reviewed. Each run refreshes a
`.prview-used` marker inside the environment it uses (reuse only writes deep
inside, so directory mtime alone would understate activity), and
`prune_uv_envs()` drops what is outside the working set: the three most recently
used always survive, and nothing used within the last 24 hours is removed, so a
concurrent or slow review cannot have its environment deleted mid-run.

Age alone would not be enough, because the reviews are concurrent: one process
can read an environment's timestamp just before another refreshes it and then
delete the directory once that other review's `uv run` has begun. Marking and
pruning are therefore a single critical section, serialised across processes by
a `.prview-prune.lock` file at the root (the same atomic
create-new-plus-liveness lock the run index uses). The lock is opportunistic —
pruning is housekeeping, so a root held by another live review is left to it,
and this run only records its own use. A mark that lands outside the lock still
wins: each candidate is re-read immediately before it is removed.

One window stays open deliberately. Because the losing review marks outside the
lock, its mark can land between the sweeper's final re-read and its
`remove_dir_all`. Closing it would mean marking under the lock, i.e. every
off-`HEAD` Python review waiting on another process's housekeeping. The window
is one `remove_dir_all` wide, opens only for an environment that is idle for a
day, outside the working set, and being started at that instant, and its
consequence is a loud `uv` failure on one gate — never a verdict attributed to
the wrong substrate. Marking under a bounded-wait acquisition is the fix if that
failure is ever observed.

Nothing is pre-created — uv rejects an existing directory that is not a valid
environment, so the directory tree only ever comes from uv itself.

The tools read the project **files**, not the directory, so `plan_python_run()`
also refuses a `pyproject.toml`, discovered `uv.toml`, or `uv.lock` that resolves
outside the tree being judged — the Python counterpart of the Cargo manifest
guards. A reviewed commit
that tracks either as a link to an external file would have ruff, mypy and pytest
configure themselves, and uv resolve dependencies, from another project, while
provenance recorded an exact `snapshot` scan and the cache filed the verdict
under the reviewed commit (`uv run` is given neither `--no-project` nor
`--locked`, so nothing downstream re-asks). Metadata linked to a real file inside
the tree resolves back inside and passes: escape is the target, not symlinks.
An enabled `UV_NO_CONFIG` removes only discovered `uv.toml` from that boundary;
`pyproject.toml` and `uv.lock` remain independently consumed metadata. Invalid
or non-UTF-8 boolish values fail loud, as uv would. Ambient `UV_CONFIG_FILE`,
`UV_PROJECT`, `UV_WORKING_DIR`, and legacy
`UV_WORKING_DIRECTORY` are checked at the same boundary. A config file may stay
inside the tree, but a project or working-directory redirect must resolve to the
exact reviewed root; prview reports a planning error instead of silently
neutralizing an operator setting and certifying a different execution.

The cargo checks (`Cargo check`, `Clippy`, `Rustfmt`, `Cargo test`,
`Cargo audit`, `Cargo geiger`) run in the snapshot as well, but with one extra
step. A snapshot is a throwaway temp dir, so its in-tree `target/` would force a
full dependency rebuild on every run — the reason these checks were originally
pinned to the local checkout. `plan_cargo_run()` instead points
`CARGO_TARGET_DIR` at `Config::cargo_build_cache_dir()`
(`~/.prview/cargo-target/<repo>`), a per-repo build cache shared across runs and
kept out of the operator's own `target/`. The variable is passed to the cargo
child process only; a local review sets no override at all and uses the working
tree's `target/` exactly as before. Cargo checks are already serialized on a
single-permit semaphore (`is_cargo_target_check()`), so they never contend for
that cache within a run; two concurrent prview runs on different commits rely on
cargo's own build-directory locking.

Which directory inside the snapshot is resolved from the **reviewed commit's
tree**, not from the local layout. `config.profile.cargo_root` describes the
LOCAL checkout, so `resolve_reviewed_cargo_root()` takes it only as the first
candidate and tries three in order: the mapped root, the repo root (a workspace
root still checks its members), and — for a crate the reviewed branch moved (a
root crate pushed into `backend/`, a member renamed) — exactly one directory
within two levels that carries a manifest of its own. Several such directories
resolve to nothing, with a reason naming what could not be chosen between: which
crate a review is about is not something to guess. Without this, a moved crate
left the run with nowhere to go and cargo's "could not find `Cargo.toml`" became
the reviewed crate's verdict.

The lone survivor of that third step must also **prove it is the configured
project**: its `[package] name` — or, for a virtual workspace root that defines
no crate, its member list — has to match the manifest at the local cargo root.
Being the last manifest standing is not evidence of having moved. A commit that
deletes the Rust project while keeping an `examples/demo` crate within two levels
otherwise had every cargo gate run against the demo and file a green verdict for
a project that commit no longer contains — a commit that, checked out normally,
profile detection would not call a Rust project at all. No identity to compare
against (no local manifest, one that does not parse, one that defines neither)
is a skip with a reason, not a guess.

A `cargo_root` configured **outside** the repository has no such mapping — a
snapshot of this repo can never contain it. Off-`HEAD` runs then **skip** the
cargo checks with a reason naming the unreachable root
(`unreachable_reviewed_cargo_root()`), instead of quietly analysing the
operator's unrelated checkout and filing the result under the reviewed commit.
The rebase rejects `..` components even if the unnormalized path starts with
the repository spelling, so a programmatic root such as `repo/../outside`
cannot escape the snapshot through `Path::join`.
No verdict is the honest answer where a foreign tree's verdict was the bug.

That refusal is lexical, and the reviewed commit controls the tree: it can turn
an in-repo root such as `backend/` into a **symlink** to an external directory,
which carries no `..` and passes the component check. Resolving from the git
tree closes that by construction — trees are not traversed through symlinks, so
such a root simply has no entries to find — and `contained_in_snapshot()` settles
containment on the resolved paths for the cases git cannot answer (an injected
scan dir, an unreadable repo), refusing rather than earning a verdict outside
the reviewed tree. It resolves three paths, not one: the directory, its
`Cargo.toml`, and its `Cargo.lock`. Cargo follows a symlinked lockfile even
under `--locked`, so a reviewed commit tracking its lock as a link to an
external file had the entire dependency graph resolved from another project's
pins while the pack reported an exact `snapshot` scan. Canonicalisation is the test only; the path itself is passed
through unchanged, so provenance keeps reporting the directory as the run saw it.

What the contained manifest *declares* is the next step out.
`dependency_paths_stay_in_snapshot()` reads the resolved cargo root's manifest
and resolves every local `path` it names — dependencies, dev- and
build-dependencies, `[workspace.dependencies]`, `[target.*]`, `[patch]` and
`[replace]` — against the snapshot. An absolute path dependency, or a relative
one that climbs out or passes through a symlink, has cargo compile source the
reviewed commit does not contain while provenance reports `snapshot`, so the run
is refused with the dependency named. Exact-target runs are held to this: an
ordinary target-less local review is about the working tree as it stands, where
a path dependency on a sibling checkout is an ordinary setup and no claim is
made about a commit's contents.

Cargo metadata selects the effective workspace root and members, including
glob matches and automatic path members. A standalone package in `exclude`
keeps its own root. A configured member uses the effective root's lockfile,
whose resolved location must also stay in the snapshot. The guard follows
local dependencies, patches and replacements transitively, including legacy
`dev_dependencies` and `build_dependencies` sections and local paths reported
by Cargo outside the member list. An unresolved member list, missing dependency
or path outside the snapshot prevents the check from certifying the commit.
The metadata command uses `--no-deps --frozen` so workspace discovery works
offline without writing a lockfile. The guard covers manifest declarations.
It cannot establish what a build script does or account for a `[patch]` in
`.cargo/config.toml`.

Whether cargo applies at all is decided by the **reviewed** commit. The run
profile now comes from that tree before check selection. Cargo eligibility also
checks the pinned Git tree before execution and skips with a reason when no
candidate resolves. This second check preserves a fail-closed answer if a
profile is supplied programmatically or a target becomes unavailable. When git cannot answer at all
(unreadable repo, unresolvable ref) nothing is skipped: an unverifiable claim
may no more become a skip than a verdict.

A manifest must also be a **regular file**. Git stores a symlink as a blob, so a
`Cargo.toml` the reviewed commit replaced with a link to an external manifest
satisfied a plain tree lookup, resolved as a cargo root, and let cargo build a
foreign crate under the reviewed commit's cache key — the directory-symlink hole
one path component deeper. `regular_file_at_commit()` answers `false` for a
symlink, matching what manifest discovery already did, and the containment check
resolves the manifest alongside the directory for the paths git cannot reach.

Python eligibility follows the same rule. The run profile is selected from the
reviewed tree; `missing_reviewed_python_project()` checks the pinned Git tree
again before execution. A `pyproject.toml`
settles it alone, otherwise the tree is walked for runtime Python source. That
walk is deliberately unbounded, unlike depth-limited cargo root discovery,
because it concludes *absence* — a bounded search cannot prove absence, only
manufacture confident false skips for deep layouts. Every step fails open.

Cache keys follow the same substrate. Cached results are looked up **before**
the shared snapshot exists, so cargo cache keys resolve the target commit
through `ReviewSubstrate` and key on the commit id for every exact-target run,
including exact same-`HEAD` — otherwise an exact run could hit an entry a
previous ambient run stored under a working-tree hash and serve the local
checkout's verdict. The
commit is not the whole substrate, though: the same commit checked from the
workspace root and from a configured member yields different results, so the
repo-relative cargo root travels in the key beside it — the discriminator the
local hash path already carried.

A commit is a permanent key only for what the commit CONTAINS. When the
reviewed tree carries no `Cargo.lock`, cargo resolves the dependency graph as it
runs, against a registry that keeps moving, so a semver-compatible release can
change what builds while an entry keyed on the commit alone replays the old
verdict until eviction. `unlocked_substrate_stamp()` appends the day whenever no
lockfile is proven present (in the reviewed tree via git, in the working tree via
the filesystem) — the shape `Cargo audit` already uses for advisories, which age
the same way. Repeated runs within a session still hit; tomorrow's run resolves
again. A lookup git cannot answer counts as locked, so an unrelated failure does
not churn the key.

Existence is not a pin, so the lockfile is also checked against the manifest:
every dependency the cargo root's `Cargo.toml` declares must already appear in
the lock's package list — renames (`package = "..."`) followed to the name the
lock records — **and** the locked version must still satisfy the requirement the
manifest asks for, parsed with `semver`, cargo's own parser. A target that adds
a dependency without regenerating `Cargo.lock`, or bumps `serde = "1"` to `"2"`
over a lock still pinning 1.x, sends cargo to the registry exactly as a missing
lock does — no cargo command here passes `--locked`, which is what would assert
otherwise — and now gets the same day stamp. The test deliberately
under-reports: it does not read a workspace member's own manifest. It can also
over-report, when a `[patch]` or `[replace]` redirects a dependency outside its
stated requirement. Under-reporting is the behaviour that was there before;
over-reporting costs one extra cache miss a day, so anything that does not parse
— manifest, lock, requirement or locked version — counts as covered.

A cache key is a **file name**: `Cache::set` writes `<cache_dir>/<check>/<key>`
and creates only the check-level directory. The root therefore travels hashed
(`commit-<sha>-root-<hash>`, `-root-self` for the repo root) rather than
verbatim. A nested root such as `crates/core` used to put a separator straight
into the key, so every store targeted a directory nothing had created: the write
failed, the lookup missed, and the most expensive gates in the tool recomputed
on every review of a workspace member. The same encoding removes the colon these
keys carried, which is an illegal file-name character on Windows.

**Pinned submodules.** After `git worktree add`, an exact snapshot expands each
gitlink at its committed object ID by writing raw Git blobs from an initialized local
submodule or its local module store. Nested gitlinks use the same rule, with a
depth bound. It never fetches or copies uncommitted submodule worktree bytes.
Before writing, tree entries must be repository-relative and cannot
descend through a symlink or write Git administrative paths. Raw blobs preserve
committed files even when `export-ignore` or `export-subst` attributes would alter
an archive. Each recursive
layer uses that layer's pinned gitlink object ID, never its symbolic `HEAD`.
If a pinned object is unavailable locally, snapshot creation fails with the
submodule path and object ID instead of publishing an empty directory as the
reviewed tree.

#### Check provenance

Heuristic `AnalysisSnapshot`s contain only the selected `git archive` output.
They do not borrow the operator's `node_modules`: a local dependency can change
Loctree import resolution even when both reviewed SHAs are unchanged. Dependency
files committed to the selected revision remain in the archive. This source-only
boundary applies to both CLI and TUI target/base heuristics; executable checks
use the separate worktree/dependency mechanism described below.

Every check records a `CheckProvenance` alongside its result: `command`,
`tool_version`, `cwd`, `exit_code`, `started_at`/`finished_at`,
`hard_fail_signatures`, `cache_key`, plus the substrate it read:

- `target_sha` — commit whose tree the check scanned (the snapshot's detached
  commit, or the repo `HEAD` for an in-place scan).
- `tree_state` — which tree, and whether it still matches its commit:
  - `snapshot` — a tree materialised **from this repository's objects** at the
    reviewed commit, unmodified: the ephemeral worktree the language checks
    share, or the `git archive` extraction the Loctree heuristics scan;
  - `snapshot-dirty` — the same worktree after the run wrote into it (a
    generated `Cargo.lock`, a tool writing into the checkout), so the scanned
    bytes are **not** exactly `target_sha`. The dependency symlinks prview
    itself creates (`node_modules`, `.venv`) are excluded — they are the tool's
    scaffolding, not a change to the reviewed tree;
  - `snapshot-borrowed-deps` — the reviewed commit's tree, unmodified, but with
    its dependencies borrowed. `create_worktree_snapshot()` links the operator's
    `node_modules`/`.venv` into the snapshot instead of installing what the
    target's lockfile pins, so the reviewed **source** is exactly `target_sha`
    while the compiler, plugins, type definitions and runtime the tools loaded
    came from the local checkout. A dependency-changing PR is where those
    differ, so such a run is not reported as an exact snapshot scan. Reported
    only when the links actually exist **and the check reads them** — a repo with
    no local dependency tree links nothing and stays `snapshot`, and so does a
    cargo or Semgrep run in a mixed repository that merely happens to have
    `node_modules` linked. The JS checks (TypeScript, ESLint, Vitest, Stylelint)
    resolve their toolchain through `node_modules`; the Python checks resolve
    theirs through the per-commit `UV_PROJECT_ENVIRONMENT` prview points uv at,
    never the linked `.venv`. Installing the target's own dependencies instead is
    a network operation of unbounded cost and is not attempted. Reported only on
    **positive** evidence of borrowed bytes — a prview-created link inside the
    closure, or a canonical identity outside the snapshot root;
  - `snapshot-unproven-deps` — the reviewed commit's tree, unmodified and
    materialised from exactly `target_sha`, but the executable closure of the
    tool the check ran could not be proved in either direction. The **source** is
    the reviewed commit; which dependency bytes the tool executed is unknown.
    This is what an unreadable, non-UTF-8 or oversized executable, a text file
    with no `#!`, or a shebang script matching no recognized wrapper grammar
    publishes — and that last case covers every real `npm`/`pnpm`/`yarn` shim.
    It exists so `snapshot-borrowed-deps` can stay a claim with evidence instead
    of a bag for files nobody could read. Read it as cautiously as
    `snapshot-borrowed-deps`: it is **not** an exact scan;
  - `local-clean` — repo working tree, nothing uncommitted;
  - `local-dirty` — repo working tree with uncommitted changes — the scanned
    bytes are **not** exactly `target_sha`;
  - `foreign` — a directory that is neither this repository's working tree nor
    one of its worktrees. Being outside `repo_root` is not proof of a snapshot,
    and labelling a different checkout `snapshot` would certify its verdict as
    the reviewed commit's. Position does not settle it in the other direction
    either: repository identity is checked **first**, so a vendored checkout, a
    submodule or an in-repo symlink to another clone is `foreign` even though it
    sits below `repo_root` — `target_sha` there is the other project's `HEAD`.

Both are resolved from the directory the command actually ran in, by the single
`resolve_scan_substrate(cwd, repo_root)` helper, so a change in where a check
runs is reflected in its provenance without per-check bookkeeping. Both are
optional and additive: they are absent from packs generated before they existed,
and when the scan directory is not inside a git repository. `tree_state` is also
absent when the working-tree status cannot be read at all (an index lock, a
permissions error, a malformed repository) — an unverifiable tree stays visibly
unknown instead of being recorded as clean. They surface in
`20_quality/<gate>.result.json`, `20_quality/full-checks.log`,
`00_summary/RUN.json` (`checks[]`), `00_summary/PROVENANCE.json` and
`report.json` (`checks[]`).

`hard_fail_signatures` (a panic, segfault, sanitizer report, stack overflow…) are
searched only in the text a tool prints outside its structured output. A JSON
document on stdout — `cargo audit --json`, `semgrep --json` — is data about the
reviewed project: an advisory titled "Stack overflow in …" is not a crash of the
auditor. A real crash is printed as plain text beside or after the document, and
a document cut short by one fails to parse at that point, so the crash text
stays searched.

**A check that errors keeps its substrate.** A command that times out or crashes
returns an error, and that row used to carry no provenance at all — null `cwd`,
`target_sha` and `tree_state` for exactly the rows a reviewer most needs to
place. The error path now reconstructs the directory the check was about to read
without materialising anything: the run-wide shared snapshot is already on disk,
and only an ambient local review reads the repo root. Two
absences stay absences rather than being filled: `command` is an explicit
`<no command recorded>` (except after a timeout, whose error carries the
command line that was stopped and the limit it hit), and an off-`HEAD` check with no shared snapshot keeps a
`None` provenance, because its own worktree is gone by then and naming the local
checkout would name the one tree it was *not* reading.

**A check that skips itself after reading keeps its substrate too.** The error
fallback above covers the `Err` branch only, so a check that *handles* its own
failure and returns `Skipped` bypasses it. Cargo geiger does exactly that twice:
its ten-minute timeout is degraded to a skip rather than a gate error, and a
virtual workspace manifest is detected up front by a `cargo metadata` probe. In
both cases a cargo command has already read the reviewed tree, so the rows are
built from the directory it ran in — only `exit_code` stays `null`, because that
is the one thing genuinely unknown. A `null` substrate is reserved for the case
where nothing was read at all (semgrep, when the snapshot could not be
materialised).

**Cache hits carry provenance too.** When a check result is cached, its status,
output and provenance are stored as **one JSON entry** (`<key>` under the
check's cache directory) and replayed together on the next hit. The replayed
record describes the run that *populated* the entry — its `cwd`, `started_at`,
`target_sha` and `tree_state` — and `cached: true` on the result is what marks
it as a replay rather than a fresh execution. Without this the fastest runs
(all-cache-hit) were the only ones with no audit trail at all.

A check returns no cache key when its complete effective input set cannot be
proved. TypeScript, ESLint, Stylelint, Ruff and Mypy currently opt out: their
answers depend on config, ignore rules, plugins and installed tool/dependency
state beyond the former source-only hashes. They still participate in same-run
`Run` to `Reused` context dedup; only persistent cross-run replay is disabled.

Cargo cache keys use the same `ReviewSubstrate` decision before snapshot
materialisation. Ambient runs hash the live Cargo tree; exact-target runs use a
`commit-<sha>-root-<token>` component even when the target equals checked-out
`HEAD`. An exact target that cannot be resolved returns no cache key, so lookup
cannot fall back to an ambient entry. Cargo and Python preflight reads use that
same exact commit identity; dirty manifests or source files in the operator
checkout cannot make an exact same-`HEAD` gate runnable or applicable.

The entry is written to a `<key>.tmp-<pid>-<nanos>` staging file and published
with a single `fs::rename`, so a concurrent reader sees either the old entry or
the new one — never a result paired with another run's provenance. Staging files
are excluded from lookups and from `cleanup()`. Older packs wrote the status,
the `.log` output and the `.prov.json` provenance as three separate files; those
legacy triples are still read (so a warm cache survives the upgrade) and are
removed the first time the key is rewritten. An entry whose blob no longer
parses replays with no provenance instead of failing the run.

#### Shared snapshot integrity at check boundaries

Headless and TUI pipelines copy the resolved diff target into the run's
`Config.pinned_target` and the resolved diff bases into `Config.pinned_diff_bases`
before dispatching checks; update-mode clones preserve both. The whole review
range — base and target — is therefore resolved exactly once, at diff capture.
Both are runtime-only state, not CLI/manifest settings. `Repository::resolve_target`
then parses the captured SHA as an object ID and requires that exact commit,
preserving its original display name and remote classification. A branch whose
name is the forty-character SHA cannot shadow it. A deleted ref
does not invalidate an available commit. An unavailable pinned commit or
repository is a planning error, including runs with no snapshot-backed gates;
it cannot fall back to the operator checkout. The independent Semgrep planner
enforces the same rule; only unpinned scans retain in-place fallback behavior.
Its `--baseline-commit` range comes from `pinned_diff_bases` verbatim — the same
commit the pack diff was computed from — and is never re-derived from
a symbolic base ref, which a base branch advancing past the target mid-run would
collapse onto the target and reduce the scanned delta to nothing while the pack
diff stays non-empty. A pinned target carrying no captured base is the same class
of planning refusal as an unavailable pinned commit, never a symbolic fallback.
Multi-base and `--current-only` runs still fall back to a full scan (R3-15).
An Ambient local invocation with an allowed baseline now owns a detached
snapshot of the target captured by the baseline decision. Semgrep's baseline
handler may temporarily reset its cwd to the base; neither normal completion nor
cancellation requires restoring the operator checkout. A write made in that
checkout after planning remains outside the scanner's reset scope. Snapshot
creation failure retains the reason-carrying planning refusal; it never falls
back to a baseline scan in the operator tree. Ambient scans without a baseline
(including dirty, `--security-full`, and `--current-only` runs) still scan the live
working tree. An explicit local target matching `HEAD` uses the exact snapshot.
Each new watch iteration resolves its target anew.

The Semgrep child also removes the same six inherited Git repository selectors
as `git_cmd` (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`,
`GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_COMMON_DIR`).
A detached cwd alone cannot isolate a baseline handler if inherited selectors
redirect its nested Git commands to the caller. Removal is child-only; ordinary
environment, caller environment, and other checks' command behavior are retained.

Semgrep execution errors capture provenance before its private snapshot is
dropped, preserving the actual cwd and observed SHA, including a baseline SHA
left behind by a timeout. They retain the existing `Error` status and error
reason. Nonzero process outputs retain the scanner's existing classification.
The proposed caller boundary guard below is separate from the shared snapshot
observations: those observations continue to govern snapshot cache reuse.

#### Caller boundary guard — exact owned output leaves

The task ledger retains the caller repository’s first identity: canonical
worktree/Git/common directories, symbolic HEAD and resolved commit, raw HEAD/index
hashes, and streaming hashes/modes of tracked and nonignored untracked source.
Initial dirty source is a valid baseline. Symlink content is its link bytes,
not the target. Unix regular-file reads use anchored no-follow opens and stop
after the initial file size plus one byte; unstable or unreadable evidence is
fatal. Owned worktree registrations are outside the source walk. Gitlink paths
are taken from both HEAD and the index. Initialized gitlinks recursively observe
their actual checkout's Git identity and tracked/nonignored untracked sources,
including regular `.git` pointer bytes; their initial HEAD and dirty state need
not match the pinned commit. Missing and empty uninitialized paths are distinct
observed states. Nonempty directories without a repository and ambiguous Git
markers fail closed; source symlinks retain link bytes without walking targets.
Recursion is limited to 16 gitlink levels. Gitlink roots and descendants cannot
be admitted as owned outputs, and pre-open alias checks include nested tracked
leaves. This does not fetch, initialize, reset or restore operator submodules.

Quality dispatchers observe before/after live checks, after budget admission and
before cache writes. Python pre-sync, context admission/completion and publication
use the same baseline; quick reviews initialize it without replacing an existing
quality baseline. Observation errors and source mismatches latch permanently,
even after restoration. Queued work stops and active futures/owned context
children use existing cleanup rails. Context admission rechecks its existing
deadline after observation and immediately before spawn. Errors use the existing
fatal Result path, without changing verdicts, statuses or cancellation reasons.

Internal nonignored `PRVIEW_HOME` and `--output-dir` remain supported. Only exact
leaves created by the run’s concrete writers are excluded; no directory prefix,
WalkDir result or final manifest grants ownership. An exclusive new-file open and
registration are serialized with observations. Literal tracked HEAD/index paths
and existing filesystem aliases are refused before writes, including aliases
whose spelling lies outside the caller prefix. Existing identity uses Unix
device/inode or Windows volume/file-index values, without changing Git keys or
guessing case-folding rules. This is not a resolver for differently spelled
missing leaves. An unclaimed preexisting pack leaf is refused before writing;
a disappeared baseline leaf or newly observed foreign collision latches drift.
Foreign siblings remain visible, including inside the allocated pack.

The synchronous writer scope exists only around artifact generation and cache
publication, never external Check::run or an await. Shared cache/index/latest and
journal leaves require their explicit writer role and a preimage matching the
baseline or last own state. Known-byte writes retain the observation lock through
preimage checking, a nontruncating opened-handle check and the write, and record
the supplied content’s hash rather than adopting a fresh pathname read. Atomic
replacements carry the staged writer intent. Each exact leaf has an explicit
ActiveProducer, Complete or Absent state. All completed postimages, including
pack files, are checked before exclusion, overwrite, rename and removal. Removed
leaves must remain absent; a successful own recreation starts a new producer.
Growing raw captures and esbuild’s exact metafile are claimed before spawn and
remain active while their writers run. After the whole owned tree is reaped,
the original claimed handles are boundedly hashed and sealed, then closed before
collection or unlink. ZIP and streamed valid JSON use the same completion seam.
On Windows, claimed handles deny delete-sharing until closed; the held v2
publication lock is read and written through its original mutex-protected handle,
including guard observations, without reopening the locked region. Once the
run releases that lock, a lock file outside the checkout is no longer held to
the run's last token: every prview run writes its own there, so another run
taking the lock (between two attempts of this one, or after its publication)
is not caller drift. MCP nonce/sentinel validation seeds only the reservation’s
exact control/log leaves before the first observation, preserving its existing
one-shot handoff and rejecting tracked collisions or foreign reservation files.

Unknown caller-visible old cache/retention payloads are retained rather than
adopted from an old manifest. Cache remains best effort; unrecognized current
entries are not overwritten. Retention uses the existing unpruned-index fallback
when old predecessors or prune storage are caller-visible. Existing validated
non-source retention cleanup remains available; tracked descendants defeat an
ignore-based non-source decision.

Configured Cargo/uv getters and ambient target/.venv behavior stay unchanged.
Only snapshot-managed cargo-target/uv-env scratch whose real namespace is
caller-visible or redirects into caller source is relocated into repository-
namespaced temporary scratch outside the caller. Its actual path remains in the
command environment/provenance, and a diagnostic explains relocation and the
separate warm cache. Old scratch is neither migrated nor pruned. An effective
temporary namespace inside the caller produces a targeted planning error. This
is not absolute child-write confinement; custom pytest/Vitest temporary paths
and preexisting writer redirects remain separate boundaries.

First-mismatch evidence is an exclusive immutable CALLER_DRIFT.json outside normal
pack allocation, latest and history. The configured diagnostics parent is used
when external; an internal parent uses external temporary diagnostics instead.
If that fallback is also inside caller, retention is honestly unconfirmed in the
fatal error. Late artifact drift removes only already-owned success surfaces,
writes an exact INCOMPLETE marker and retains raw
`.context-cmd-*.{stdout,stderr}.tmp` bytes after owned process cleanup. The fatal
reason and marker name the partial directory; raw bytes are diagnostics, never
completed gates. Existing uncommitted latest rollback remains in use. After a
sticky failure, only that transaction’s registered alias/journal may be undone,
and only while their current postimages still match the run’s recorded intent;
foreign replacements are preserved. Drift detected after an index commit revokes
only this run’s still-owned index row and latest alias under the publication
lock. Other index rows retain their bytes; pruned predecessors are never restored.
Foreign journals, index contents and aliases are preserved, and any inability to
confirm revocation remains a fatal unconfirmed outcome. The exact own legacy lock
sentinel can be released without clearing the fatal source observation.

These are boundary observations, not a continuous watcher. Mutation/restoration
entirely between boundaries may escape. Raw-index identity is deliberately
strict, including Git stat-cache refreshes. Hashing costs source bytes per
boundary with bounded content buffers, not a fixed repository-wide time bound.
Exact output accounting is not a cryptographic claim of every later writer’s
authorship. It does not establish confinement of all existing writer descendants;
a partial pack or writer damage may precede a detected fatal boundary. Historical
Semgrep runtime evidence and its interrupted additional repeat are not new
runtime proof of this guard.

`checks::snapshot_integrity::SnapshotObservation` compares the ledger-owned
worktree with the immutable commit resolved before worktree creation. The shared
`execute_live_check` path (headless and TUI) observes before and after every live
check, including errors. The ledger retains non-clean observations even when a
later check restores the checkout. Artifact generation adds a final observation
before context commands run, using the same ledger-owned creation SHA. If that SHA
differs from the resolved diff target, publication fails before output allocation
instead of combining two review identities. The absence of an observation is
checked independently of the ledger: an off-`HEAD` target — or a target whose
operator checkout could not be captured at all, an unborn `HEAD` or a checkout
that moved during capture — that reaches artifact generation with no shared
snapshot fails at the same seam, so a dispatcher that
failed to materialise the reviewed tree cannot publish the operator checkout as
the target. Only a review of the captured `HEAD`, or a run whose operator `HEAD`
is unreadable, keeps the snapshot-free path. Comparisons union target-tree→index and
index→worktree paths: staged changes and test-created commits remain visible.
Newly untracked files are excluded; tracked lockfile changes, deletions and type
changes remain. A changed HEAD or unreadable/foreign/raced observation cannot
certify clean. Check-boundary Git reads run in a blocking worker, outside ledger
data locks. Async admission limits a run to one observation at a time without
blocking the dispatcher, even on a current-thread runtime. Both boundaries are
awaited before the result can be cached; worker failure retains `unknown`
evidence. Native libgit2 walks already running are not preemptible, and retain
their observation permit until completion if the async waiter is cancelled.

Modified or unknown observations emit `20_quality/SNAPSHOT_INTEGRITY.json/.md`;
clean runs and runs without a shared snapshot emit no extra file. JSON schema 1.0
carries `observation: shared-snapshot-check-boundaries`, `expected_target_sha`,
final `observed_head_sha`, aggregate `status` (`modified` or `unknown`), the union
of `changed_paths` (null if any comparison is unknown), nullable `error`, and
`observations`. The latter retains non-clean boundaries plus the final observation,
each with its own SHA, paths, status, error, `phase` and nullable `check_name`.
Known paths remain in individual observations even when the aggregate is unknown.
The human HEAD-change caveat inspects all retained observations, so restoring
HEAD after an empty commit does not leave an unexplained zero-path review signal.
Non-UTF8 Git path bytes are hex-escaped. A failed evidence write aborts publication.
AI_INDEX and the dashboard artifact explorer link only published evidence.
The same typed report raises both merge-gate and dashboard analysis to at least
degraded and merge recommendation to at least review_required without lowering
BLOCK. Report and HTML consume that decision; check results and exit codes are
preserved, and no check is added. Existing gate/provenance schemas keep their shape.

A live result is not written to cache when a non-clean observation occurs before,
after, or during its execution (including observations from concurrent checks).
Existing cache entries are not retroactively revalidated by this guard.
Check names identify observation boundaries, not the writer: checks can overlap.
Observation is not atomic; mutations restored between observations, including
within one check, are not guaranteed to be detected. Writes by later context tools
are outside this observation window. Per-check `snapshot-dirty` remains a separate
record and can still reflect a harmless untracked lockfile.

#### Pack-level provenance — `00_summary/PROVENANCE.json`

The current schema is **2.0**, independently versioned from `RUN.json`,
`report.json`, and `MERGE_GATE.json`. It separates the reviewed revision from
operator checkout observations:

| Schema 1.0 | Schema 2.0 | Meaning |
|---|---|---|
| `target_sha` | `target_sha` | The reviewed commit, unchanged |
| `head_sha` | `worktree_head_sha` | Operator checkout HEAD; 1.0 read it during artifact generation, 2.0 captures it before checks |
| `worktree` | `operator_worktree` | Operator cleanliness and status digest, captured before checks |

Readers supporting both versions must select the documented shape using
`schema_version`. Neither version's operator HEAD is a substitute for
`target_sha`. Old 1.0 records retain their original meaning and observation
phase; new records omit the ambiguous `head_sha` and `worktree` aliases.

The per-check rows answer "what did *this gate* read". `PROVENANCE.json` answers
"what did *this pack* judge", once, for a reviewer holding only the artifacts:

- `target_sha` — commit whose tree the pack judges;
- `bases[]` — every baseline the pack's patches were generated from, as
  `{name, sha, effective_base_sha, requested_base_sha}` in diff order. Each `sha`
  (`effective_base_sha`) is the anchor commit taken from its diff
  (`Diff.base_commit_id`) — normally the **merge base**, or the pinned base
  itself under `--exact-base` — while `requested_base_sha` preserves the resolved
  tip of the requested base branch. Root `requested_base_sha` and
  `effective_base_sha` mirror the primary comparison across `PROVENANCE.json`,
  `RUN.json`, and `report.json` (`meta.range`). The two differ whenever the base
  moved ahead of the branch point, and the patch, the changed-file list and every
  diff-scoped gate are all computed against the merge base — so recording only
  the tip would describe a comparison the pack never made. A multi-base run
  (`--base a --base b`) produces one patch per base, so it gets one row per base;
  with no diff at all the resolved base refs are the only baselines there are and
  fill the array instead;
- `base_sha` — the first entry's `sha`, kept for consumers that predate
  `bases[]`. It is derived from that array, so the two cannot disagree;
- `checks_summary` — canonical `{executed, passed, failed, warned, skipped, total}`
  check-count summary shared across `PROVENANCE.json`, `RUN.json`,
  `MERGE_GATE.json`, and `report.json`; runtime-skipped checks (`CheckStatus::Skipped`)
  are counted under `skipped` (never `executed`) and carry a non-empty `skipped`
  reason string;
- `worktree_head_sha` — operator checkout commit captured before checks,
  during the same capture phase as `operator_worktree`. It can differ from
  `target_sha` under `--pr`/`--remote`. A later checkout or commit cannot replace
  this observation when artifacts are written. An unborn or unreadable HEAD
  remains `null`, even when the reviewed target is known;
- `operator_worktree.clean` — whether the local tree had uncommitted changes, frozen
  **before** any check ran or artifact was written (R4-19). `null` when the
  status could not be read at all (an unreadable or malformed index): the two
  failure modes are not the same, and only one of them is safe to answer
  permissively. Without a git repository nothing can be uncommitted and such a
  run has no diff baseline either, so it stays `true`; a repository whose status
  simply could not be read establishes nothing, and reporting `true` there would
  both publish a fact nobody checked and let the pre-existing downgrade silence
  findings on a tree that was never inspected. The downgrade requires a proven
  `true`, so unknown suppresses it;
  HEAD is read again after status fingerprinting. If the two commit observations
  differ, `worktree_head_sha`, `operator_worktree.clean`, and
  `operator_worktree.status_digest` are all `null`, preventing a mixed observation
  from authorizing the clean-tree downgrade. There is no retry or worktree lock:
  this detects a changed endpoint, not edits under an unchanged HEAD or a change
  followed by a return to the original commit (ABA);
  The gate's pre-existing downgrade also uses the captured HEAD, never a later
  checkout to infer where checks ran. The same single status read also yields
  the dirty-path set the per-file substrate proofs consult (today: cargo audit's
  lockfile), so cleanliness, the digest and those paths can never describe
  different observations of the tree. With no captured HEAD no downgrade is
  authorized. HEAD must still match at artifact generation for any downgrade;
  this extra stability check does not re-read cleanliness or rewrite recorded
  starting provenance. With a stable captured non-target checkout, only checks
  known to read a target snapshot remain eligible. A detected checkout change
  disables the downgrade for the run, including these checks;
- `operator_worktree.used_for_analysis` — `true` when analysis used the operator
  checkout, `false` for an independent execution repository or a separate
  target snapshot, and `null` when the source cannot be established.
  A remote ref name alone does not establish which checkout was used.
  Cleanliness describes the operator checkout independently of this field.
- `operator_worktree.status_digest` — `sha256:<hex>` over a canonical rendering of the
  working-tree status, from the *same* read as `clean`. Each line is
  `XY <path>\0<content>`, where `<content>` fingerprints the file the entry
  points at: `blob:<len>:<sha256>` for a regular file (streamed, so a large file
  is not held in memory), `symlink:<sha256 of the link target path>:<fingerprint
  of what it reaches>` for a symlink — the link's own identity is the path it
  names, which is what git stores, but everything the checks read through it
  lives at the far end, so the resolved file is fingerprinted too (`dir` for a
  directory, which is never descended into because an absolute link can leave
  the repo, `absent` for a dangling link, `special` for a device or fifo, which
  is never opened) —
  `gitlink:<head>:<clean|dirty:<sha256>|unknown>` for a nested repository (git
  never recurses into one, so a submodule is a single status entry — its own
  `HEAD` and, when it is dirty, a recursive digest of its own dirty subset are
  what tell two of them apart; the recursion stops after three levels of
  nesting and falls back to a bare `dirty`), `dir` for an ordinary directory, `absent`
  when the path is gone, `unreadable` on an IO error. Paths alone
  identify *which* files are modified, not *how*; two runs that touch the same
  files with different content are different substrates and must not share a
  digest. The path itself comes from git's raw bytes, not from the UTF-8 view:
  a name that is not valid UTF-8 is written as `<non-utf8:<sha256 of the
  bytes>>` and its content is still read through an OS-native path, because the
  single placeholder they shared before collapsed every such entry onto one line
  with an `absent` body. Only the dirty subset is hashed, and the reading is
  **bounded**: one capture may hash 256 MiB in total (measured: ~1 s in a release
  build), shared across every entry and every nested repository it descends
  into. The digest is taken before the first check starts, so an untracked
  dataset or vendored bundle in the dirty subset would otherwise put gigabytes of
  reading in front of the run. A file that does not fit what is left is described
  instead of read, as `stat:<len>:<mtime nanos>` — a deliberately different word
  from `blob:`, because it is not a content hash; two runs where an oversized
  file changed while keeping both its size and its mtime do collide, which is a
  far narrower window than a constant "too big" marker that would have made every
  large file equal to every other. A refused read leaves the allowance intact, so
  the entries after a huge one are still hashed. Entries are ordered before their
  content is read, so which of them the allowance covers — and therefore the
  digest of an unchanged tree — does not depend on the order git reports them in.
  It is a stable fingerprint, not a capture of a specific
  `git status --porcelain` stdout;
- `checks[]` — one row per configured check: `{id, cwd, target_sha, tree_state,
  started_at, cached, skipped}`, with `null` fields for a check that produced no
  provenance. `skipped` is `null` for a check that ran and carries the reason for
  one that did not: a gate ruled out during eligibility (tests disabled, a tool
  absent) never reaches RUN.json's `checks[]`, and omitting it here too made a
  deliberate skip indistinguishable from a gate that was never part of the run.
  Those rows have every substrate field `null`, because nothing was read. Their
  `id` comes from the same canonical mapper as every executed row
  (`check_id_from_name`): a skipped gate is `tsc`, `cargo` or `tests`, never the
  slug of its display name, so a consumer can pair the skip with the gate it
  belongs to. `REPORT.json.checks_skipped[]` carries the same id. The
  synthetic `heuristics_loctree` row is included: Loctree cache creation runs in
  a private governed worker (`command` is `prview loctree worker (internal)`),
  while snapshot interpretation stays in-process. It reads a tree — the `git
  archive` extraction of the target commit in snapshot mode,
  or `repo_root` when no snapshot could be made — and a gating signal whose
  substrate is unstated is unauditable.
- `consistency` — the file's own cross-check: `{comparisons, contradictions[]}`.
  Stating the substrate twice (once for the run, once per check) is only worth
  anything if the two are held against each other, so every comparable row is,
  and a disagreement is named rather than left for a reader to spot. Each
  contradiction carries `{code: "PROVENANCE_CONTRADICTION", kind, check_id,
  field, run_value, check_value, explanation}` with `kind` one of
  `operator-worktree-state` (the tree frozen clean before the run, read
  `local-dirty` by a check, or the reverse), `check-target-sha` (a check scanned
  a commit other than the reviewed target) or `foreign-substrate` (a check ran in
  a checkout that is not this repository). Commit ids are compared allowing a
  git-style abbreviation on either side; an abbreviation is not a disagreement.
  Cache replays are excluded — their provenance describes the ORIGINAL
  execution's tree, and they are dated by the gate's `stale_cache_caveats`
  instead — as are rows with no provenance at all, which are an evidence gap, not
  a contradiction. `comparisons` counts what was actually compared, so "checked
  and consistent" stays distinguishable from "nothing could be checked". The
  identical list is published as `MERGE_GATE.json.provenance_contradictions`, as
  `report.json`'s `quality.consistency.provenance_contradictions`, once per row as
  a `PROVENANCE_CONTRADICTION` review signal, and as a warning in
  `00_summary/CONSISTENCY_CHECK.json`. Both consistency sections — the summary
  checker's and `report.json`'s narrower counter view — fold the same rows in
  through `ConsistencyReport::merge_provenance`, so `consistent` is `false` on
  both while any contradiction stands, and `provenance_comparisons` carries the
  same count `PROVENANCE.json` reports as `comparisons`. It is a confidence
  problem about the evidence, not a
  verified failure: no quality failure, blocking issue or verdict axis is derived
  from it.

The human Markdown gate and AI index render the complete canonical
`decision.review_caveats` list with a matching count. Both use the shared
`append_review_signals` formatter, retaining order and multiline item text;
they omit the section for an empty list. The index reads the finalized gate
JSON, so presentation never recomputes policy or invents review-signal origins.

The three check inventories are projections of the same policy evaluations,
but intentionally answer different questions. `00_summary/RUN.json.checks[]`
contains only checks that produced a `CheckResult`, so `outcome.checks_run` is
the number of executed (including cache-replayed and runtime-skipped) checks,
not the number configured. `00_summary/MERGE_GATE.json.checks[]` additionally
contains checks ruled out before execution, with their policy state and reason.
The legacy root `checks-status.json` is a compact id-to-status projection of
that same complete evaluation list. It never reruns eligibility while artifacts
are being written; doing so could report a different reason from the run that
actually happened. Pre-run skip provenance remains in `PROVENANCE.json` as
described above.

`MERGE_GATE.json` schema 2.3 adds a typed enforcement layer beside those stable
decision axes. `decision.enforcement_disposition` is emitted from effective
policy evaluations, legacy breaking ratchets, and the repo-backed Rust
`ApiDelta`; it never re-ranks canonical `PASS` / `CONDITIONAL` / `BLOCK` or
`allow_merge`. Consequently a pack with only warnings can remain a canonical
`PASS` while carrying `warnings_only`. Pure Rust API additions are neutral;
confirmed/potential breaking facts (when the existing escalation knob is on)
and unknown/degraded analysis raise `review_required`. The Rust backend keeps
using the language-neutral `RevisionFileSource` substrate described below, and
the legacy JS/TS analyzer remains unchanged.

The 2.3 proof is deliberately complete at the artifact boundary. Each check row
states execution, outcome, class, policy conclusion, confidence, merge impact,
severity, and blocking; `inline_findings` additionally states its effective
class and per-source enforcement disposition. Typed quality-failure details
prove the one legal pre-existing downgrade of a raw failure. The validator and
one shared CLI/MCP reader cross-check those relations, so a missing or
contradictory additive field becomes review-required uncertainty rather than a
warning-only permission. Older packs remain readable, but a schema through 2.2
cannot opt into the new warning exception.

Exit policy is an adapter after that read boundary. `prview gate --strict`
accepts `clean` and `warnings_only`, rejects `review_required` with exit 2, and
keeps `block` at exit 1; its explicit `--fail-on-warnings` lane rejects the
canonical warning tally as exit 2. Top-level `prview --ci` intentionally keeps
the historical quality/block contract (exit 1 for Block or failed quality),
with its own `--fail-on-warnings` opt-in. The two commands therefore share typed
facts and parsing, but not an accidentally conflated enforcement mode.

The worktree state is frozen **per run**, and a `--watch` iteration is a run:
each iteration re-reads the working tree before its checks, so the pack it emits
describes the tree that iteration analysed rather than the tree as it looked
when the watcher started. Watch mode uses the default unique allocator for each
immutable iteration pack; combining `--watch` with one explicit `--output-dir`
is rejected instead of reusing or overwriting that path. The default output
root is `~/.prview/runs`, outside the repo.

The file is purely additive: no other pack file changed shape for it. It is
hashed by `MANIFEST.json` like any other artifact and listed in the sanity
`required_files` check.

#### Known limitation (deferred to 0.8)

Provenance is an **observation a check writes**, not a constraint the type
system enforces. The `Check` trait still hands each implementation a `&Config`
and trusts it to resolve its own directory and record what it read; nothing
prevents a new check from running somewhere and reporting something else, or
from returning no provenance at all. Making the substrate a *parameter* — a
`CheckContext` carrying the resolved scan dir and substrate, with `run()` unable
to look elsewhere — is the 0.8 cut. Until then the guarantee is "every check
reports where it ran", not "no check can run anywhere else".

### ledger/mod.rs

A run-wide record of every unit of work it considered: one `TaskEntry` per task,
stating what was resolved (`Run` / `Cached` / `Skipped` / `NotApplicable`) and
under which `TaskKey`.

The key is deliberately *semantic*: `TaskKey { tool, substrate }`, where `tool`
is normalised through `check_id::check_id_from_name` and `substrate` is the pair
(`target_sha`, `TreeState`) the task read. That makes "the same tool on the same
tree" one key regardless of which surface asked for it — the TypeScript gate and
a `tsc` context artifact are one task, not two — without a second alias table
free to drift from `check_id`'s. Both substrate fields are optional, mirroring
`checks::ScanSubstrate`: an unresolved substrate stays visibly unknown rather
than being certified as anything.

`TaskLedger` is shared across a run's concurrent tasks by reference; each field
sits behind its own `Mutex` and no lock is held across an `await`.

The ledger also **owns** the run's shared target snapshot
(`set_shared_snapshot` / `scan_dir`). Materialising it stays the check
dispatcher's job, but the handle lives here because the ledger outlives every
stage: a snapshot parked in it is still on disk when artifact generation asks
where the reviewed tree is, instead of having been dropped with the frame that
created it. Because the artifact stage reads it too, an off-`HEAD` target or an
exact-target same-`HEAD` run is enough to materialise one, whether or not any
gate had to run — see *Where checks run*.

The ledger observes; it never runs, skips or caches anything itself.

`App::run` builds one ledger per run and hands it to `checks::run_all` /
`run_all_with_events`, which record every check as it resolves: a cache hit as
`Cached`, an eligibility skip as `Skipped`, an execution as `Run` with the
duration the result reports. A check that ran is keyed on the substrate its OWN
provenance names — the tree it actually read — so no second resolution can
contradict it; a check with no provenance falls back to the run's resolved
substrate, and to unknown when that is unset too.

A cache replay is keyed on the substrate of the run REPLAYING it (the cache key
is content-derived, so a hit is an answer about the tree this run is reviewing)
while its `origin` names the tree the ORIGINAL execution read, taken from the
provenance stored beside the entry. The two are deliberately separate: the key is
what a later stage asks about, the origin is what makes the replay auditable. It
also carries `cache_age_secs`, the age of the entry it replayed (see
`cache/mod.rs`), so a gate reported as passing off a stored answer states how
stale that answer is.

Skips and replays are decided in the checks stage's *first pass*, which
necessarily precedes `share_target_snapshot` — the runnable set is what decides
whether a snapshot is materialised at all — so they are recorded under an unknown
substrate. `TaskLedger::set_substrate_keyed` therefore **adopts** them: every
entry still keyed on an unknown substrate is re-keyed, because they were this
run's decisions about the tree this run went on to read. The new key is asked for
per entry, by tool id — one tree does not have one identity, and a snapshot that
carries a `node_modules` link is `snapshot` to a cargo gate and
`snapshot-borrowed-deps` to a JS one. The knowledge of which is which stays in
`checks` (`consumable_scaffolding`) and is handed in as a closure; the ledger
holds no table of tools. Only the key moves; a replay's `origin` is never
overwritten with the current run's substrate. An unknown key survives only where
the run genuinely resolved no substrate (nothing needed a shared snapshot), which
is what `TaskLedger::lookup_tool`'s fallback still covers.

Admission is not itself proof that a target command executed. If a non-security
check is admitted but its launcher returns a missing/unlaunchable-tool error,
its no-command provenance is recorded as `Skipped` with both queue timestamps.
A tool that did start, inspect the substrate, and later returns a runtime
`Skipped` result remains `Run`; status text alone cannot erase live coverage.

Context commands that actually execute are recorded too, by
`artifacts::context_artifacts::record_context_runs`, once the runtime knows their
duration: `Run` for anything that started (including a failure or a timeout — the
tool read the tree either way), `Skipped` for a command that never spawned. A
command is recorded under the GATE it stands in for when one exists (`eslint
json` → `ESLint`, `tsc trace` → `TypeScript`), so one tool cannot land under two
ids depending on which surface resolved it; a command with no gate counterpart
(`cargo tree`, `tauri info`, `npm sbom`) is recorded under its own label, slugged
by `check_id_from_name`. The plan site hands that identity over in
`ContextCmd::gate` rather than leaving the label to be reverse-engineered, so
there is no per-command alias table.

#### The `ledger` view in RUN.json

`RUN.json` carries the entries as an additive `ledger` object: `schema` (its own
counter, currently `2`) and `entries[]`, one row per task with `tool`, `kind`
(`check` / `context_artifact`), `lifecycle` (`run` / `cached` / `reused` /
`skipped` / `not_applicable`) and `substrate` (`target_sha` + the same
`tree_state` strings `checks[].tree_state` uses). Each lifecycle adds only the
evidence it has: `duration_secs` for a run, `cache_age_secs` + `origin` for a
replay, `origin` for a same-run reuse, `reason` for a ruled-out task.
`queue_wait_secs` is emitted when both `queued_at` and `started_at` exist — the
gap between entering the budget queue and admission — so a slow tool is not
confused with a long resource wait.

Everything the pack already reported — `checks[].cached`, `context_artifacts[]`,
`context_commands[]`, the top-level `schema_version` — is untouched, so a
consumer that ignores `ledger` cannot tell the section exists. That is why the
pack's `schema_version` does not move (the precedent `CheckProvenance` set) and
why the view versions itself instead.
After context commands finish, `context_artifacts[].generated` is reconciled
against the command outcome and the expected file in the pack. Planning intent
cannot survive a timeout, spawn failure, missing runnable command, or missing
output as a false claim that an artifact was generated.

The context runtime also retains an internal admission fact. Two commands may
both display `timed_out` in the stable `context_commands[]` contract, but only
the one that actually spawned becomes ledger lifecycle `run`; a command whose
shared stage deadline expired while it was still queued becomes `skipped` with
the explicit pre-spawn reason.

#### One tool, one execution per run

The artifact stage reads the entries back through `TaskLedger::lookup_tool`,
which answers "did a gate already do this work on this tree?" before a context
generator repeats it.

The context stage used to derive that answer from the *results* list
(`checks_ran_eslint` and friends), which can only report what reached a result.
A gate ruled out by a preset leaves no result, so absence read as a gap: a fast
remote-only run excluded the lint gate on purpose and the context stage then
spent 23 s linting the whole tree by itself (`PRV-CONTEXT-WORK-DEDUP`).
The ledger holds the missing half — what was
deliberately ruled out and why — so the decision moved there:

- a gate that **ran** covers the artifact, recorded as `Reused` naming the
  substrate that live execution read. A gate that **replayed a cache** covers it
  as `Cached`, with the stored entry's age and the substrate of the ORIGINAL
  execution. A gate that ran and *failed* still covers it as `Reused`: the tool
  read the tree and reported, and a second run buys the same answer at the same
  price;
- a gate that was **ruled out** leaves the artifact unproduced, recorded with the
  gate's own reason — `Skipped` when the reviewed tree could run the tool anyway
  (this run chose not to), `NotApplicable` when it could not (no switch would
  change that);
- a tool **no gate decided on** is still generated by the context stage, which is
  the one case where compensating was ever right.

The `tsc` trace answers to the same rule: a deep run used to compile the
reviewed tree twice, once as the TypeScript gate and once as
`tsc --noEmit --traceResolution`, so the trace is now deduped against a gate
that already compiled the same tree. One exception stands — a gate that failed
with module-resolution errors still forces the trace, because there the second
compile answers a question the gate's own output cannot: which candidate paths
the compiler tried. `tauri info` has no gate to dedup against and keeps its
behaviour; what changed is that a deferred one records its reason in the ledger
too, so the run has one account of what it did not do rather than two.

Both sides resolve the substrate through `checks::resolve_scan_substrate` with
the same `consumable_scaffolding` set, so a gate and its artifact describe one
tree identically instead of differing on `tree_state` alone. A lookup falls back
to an unknown-substrate entry for the same tool, which is what a run that never
resolved a substrate of its own leaves behind; it never crosses two *known*
substrates, which would be evidence of different work.

#### One reviewed tree per run

`share_target_snapshot` (in `checks/mod.rs`) resolves the run's scan directory
once, points the checks' config clone at it via `scan_dir_override`, records the
resolved substrate on the ledger, and hands the ledger the snapshot handle.
`artifacts::generate` takes the ledger in its `GenerateInput` and resolves the
context generators' root as `ledger.scan_dir()`, falling back to
`config.repo_root`.

That fallback is valid only for the ambient local mode, where the reviewed tree
is deliberately the live checkout. If an exact-target or off-`HEAD` snapshot is
required but cannot be created, the checks dispatcher returns an error before
pre-sync or gate execution; it never publishes a mixed-revision pack.

This is what keeps a pack describing ONE revision. `scan_dir_override` is set on
a *clone* of the config inside `run_all`, so `App::run`'s own config never learns
about the snapshot; before the ledger owned the handle, the worktree was also
deleted when `run_all` returned. A `--pr` run therefore had its gates judge the
reviewed snapshot while `30_context/*` was produced from whatever the operator
had checked out locally (`PRV-CONTEXT-SNAPSHOT-PROVENANCE`). Every context
command's cwd and every filesystem probe that decides which commands to plan now
read the reviewed tree. Static Tauri discovery, its source walk, and the
repo-relative mapping used to compare head commands with the base commit use
that same tree and repository view. The default target-less local review still
resolves to the repo root, which *is* its intentionally ambient reviewed tree;
an explicit same-`HEAD` review resolves to a snapshot instead. Cargo context
commands resolve their directory through `checks::planned_cargo_cwd`, the same
resolution the cargo gates use, so a workspace member is not collapsed to the
snapshot root.
Headless same-`HEAD` heuristic scans use this same `scan_dir_override` and record
the selected target SHA; otherwise a dirty operator checkout would produce
heuristic signals for different bytes than checks and context.
The TUI's non-remote explicit-target path uses the same selection on every
analysis run. Its remote path continues to use its dedicated target/base
`AnalysisSnapshot`s for regression comparisons.

### governor/mod.rs

Concurrency used to be decided per stage: the checks stage picked its own
fan-out, the context stage picked another, and nothing held the machine-wide
number. Two stages each behaving reasonably still oversubscribe a laptop, and the
tools are not equal — `cargo clippy` and `cargo test` each want the whole box
while reading a manifest costs nothing.

`ResourceGovernor` is that missing number, plus the registry that makes a run
killable. One governor per run, owned by `App` (and by `tui::run_tui`, which is
its own entry point) so BOTH stages that put load on the machine draw on the same
budget:

```rust
pub enum Weight { Light, Heavy, Exclusive } // semantic declaration

impl ResourceGovernor {
    pub fn new() -> Self;                                  // safe default
    pub fn for_resource_budget(ResourceBudget) -> Self;    // safe | balanced
    pub fn with_budget(total: u32, heavy_cost: u32) -> Self;
    pub fn plan(&self) -> ResourcePlan;                     // parent + child envelope
    pub fn cost(&self, weight: Weight) -> u32;
    pub async fn acquire(&self, weight: Weight) -> Result<GovernorPermit, Cancelled>;
    pub fn try_acquire(&self, weight: Weight) -> Option<GovernorPermit>;
    pub fn register_child(&self, key: impl Into<String>, pid: u32) -> bool;
    pub fn unregister_child(&self, key: &str);
    pub fn cancel(&self);                                   // CancelReason::Operator
    pub fn cancel_with(&self, reason: CancelReason);
    pub fn cancel_reason(&self) -> Option<CancelReason>;     // the first reason wins
    pub fn cancellation_error(&self) -> anyhow::Error;       // Cancelled | DeadlineExceeded
    pub fn cancelled_signal(&self) -> tokio::sync::watch::Receiver<bool>;
    pub async fn cancelled(&self);
    pub fn is_cancelled(&self) -> bool;
}

// Attribute a task's spawned children to a governor without threading it
// through `Check::run`.
pub async fn with_child_scope<F: Future>(g: Arc<ResourceGovernor>, label: &str, f: F) -> F::Output;
pub fn register_active_child(pid: u32) -> Option<ChildRegistration>;
```

- **Weights cost what the governor says.** `Light` is cheap metadata work;
  `Heavy` is a whole-project tool with an explicit descendant-worker cap;
  `Exclusive` consumes the entire budget for unsupported or unbounded child
  pools. The safe default therefore serializes every whole-machine tool.
- **The default is intentionally conservative.** `--resource-budget safe` uses
  one parent permit and at most two supported child workers. Two workers require
  at least four logical cores and a finite, nonnegative one-minute load below
  `0.5/core`; smaller, busy, or load-unknown hosts retain one. The observation
  selects a fixed envelope at startup, not a continuously adapting pool. Parent
  admission remains serialized, including light checks, and stricter inherited
  or repository child limits are preserved. The opt-in `balanced` plan admits at
  most two capped heavy parents, never creates more parent permits than detected
  logical cores, caps each supported child pool at four, and caps the logical
  permit envelope at eight even on a large host. A one-core host therefore stays
  single-parent and single-worker. A one-minute load at or above `0.75/core` (or
  an unavailable load reading) backpressures a requested balanced run to the safe
  plan. This is a CPU/memory envelope, not a claim that future peak memory can be
  predicted exactly.
- **Cargo configuration cannot escape the planner's read bound.** Effective
  `build.jobs` discovery honors Cargo's cwd hierarchy and filename precedence,
  but opens only direct regular `.cargo/config*` files under a direct `.cargo`
  directory. Final or directory symlinks, devices, FIFOs, invalid text, and
  inputs beyond the byte cap are `Uncertain` and lower the child limit to one;
  the synchronous planner never follows or reads them without a bound.
- **Python descendants use the same plan.** The pre-sync and Python gates share
  one reviewed snapshot and per-commit uv environment. uv pools, Cargo-backed
  package builds, and pytest-xdist are clamped to the child-worker limit. A
  third-party PEP 517 backend with its own undocumented pool is still serialized
  at the parent level but is not falsely advertised as internally capped.
- **A permit is held, never released by hand.** `GovernorPermit` returns the
  permits on drop, so an error path cannot leak budget.
- **Cancellation closes the semaphore.** That refuses a newcomer and a task
  ALREADY waiting alike — a task parked on the budget is work that has not
  started. `cancelled_signal()` is a `watch::Receiver` a dispatcher loop can
  `select!` on, and it starts at the current state so a late subscriber is not
  left waiting for a change that already happened.
- **`cancel()` force-terminates each registered process tree.** Unix freezes
  the child's group, reaches a fixed point of live PPID descendants that moved
  into new groups, verifies their native birth identities, and then uses
  leaf-first `SIGKILL`. Windows children are
  attached to Job Objects before execution; synchronous wrappers terminate the
  live Job Object and use native `taskkill /T /F` only as a fallback. After a
  successful tree kill, prview reaps the direct root through the raw child
  handle with a finite budget; it does not block on the Job Object completion
  port. If both mechanisms fail, cancellation returns without an unbounded
  `wait()` rather than turning a kill failure into a hung CLI. Windows-runner
  tests cover child+grandchild, root-exits-first, and cancellation paths.
  It is idempotent in the strong sense: the registry is DRAINED, so a
  second cancel signals nothing — a pid whose process died in between may by then
  belong to another program. Registration checks cancellation while holding that
  same registry lock: a process spawned after the drain is refused (`false`) and
  its process group is killed immediately instead of being inserted too late.
  Callers must `unregister_child` on exit for the same pid-reuse reason.
- **A spawned tree remains owned after its root exits.** Unix retains the
  process-group identity; Windows check and context runners attach the child to
  a Job Object before it starts. A success-shaped wrapper therefore cannot
  orphan background work by making its root PID unavailable to `taskkill`.
- **Output drain after a root exits is bounded by a short grace.** Async and
  synchronous children are reaped, residual Unix process-group or Windows Job
  Object members are terminated, and the registry guard is dropped before
  buffered stdout/stderr are drained. What the owned tree wrote is then read
  within `OUTPUT_DRAIN_GRACE` (30 s, or the command's remaining limit when
  shorter, never under 250 ms) — not within the rest of the command's limit,
  which `--no-deadline` makes unbounded. The grace is generous so that a
  leaked helper closing the pipe a few seconds after the tool still yields a
  complete result; the run's cancel (Ctrl-C or its deadline) ends the wait at
  once, returns the run's typed cancellation and marks the check as cut
  short. What the command printed until then rides beneath that cancellation
  (`proc::CapturedAtCancel`, reachable by downcast; the error a caller reads is
  unchanged) and becomes the interrupted check's partial log. Cleanup stops
  only the pipe readers still running, never awaiting one whose result the
  drain already took. A command the cancel killed whose own cleanup cannot yet
  prove its tree gone (the kill still landing, or the process table unreadable
  in time) likewise ends in the cancellation with its captured bytes, in a
  scope the cancel stopped; anywhere else that failure stands. A group left
  with only zombies, which macOS refuses to signal, is settled by the same
  census as an exited child's group. A pipe still open after that is held
  by a process that escaped the tree (it left the process group and its parent
  exited, e.g. a detached `git maintenance run --auto`). The command then ends
  as `proc::OutputNotDrained`: an error carrying the real exit status and the
  captured bytes, never an `Output`, because a possibly truncated diff, patch,
  archive or test summary must not be parsed as complete. A check reports it
  as an `Error` (`exited but its output stayed open (…), no result: `…``) with
  its exit code, its partial output in the log only, and no cache entry. The
  synchronous readers poll their pipes with a stop flag and the stdin writer
  writes through a non-blocking descriptor, so no thread stays pinned; the
  timeout and cancel paths use the same bounded collection. Every git prview
  starts through `git::cmd::git_cmd` (including the isolated fetch transport)
  carries `maintenance.auto=false` and `gc.auto=0` for that invocation through
  `GIT_CONFIG_COUNT`, after any entries the caller's environment declares, so
  prview's own git never starts that maintenance and the repository's config
  is never changed.

The budget remains `tokio::sync::Semaphore::acquire_many_owned` and the signal
remains `tokio::sync::watch`. Durable Windows ownership promotes `process-wrap`,
already present transitively through Loctree, to an explicit dependency so its
Job Object contract cannot disappear with an unrelated dependency change.

#### Who acquires, and in what order

- **Checks** (`checks::run_all`, `run_all_with_events`) take a permit per check
  before the process starts. The weight comes from `Check::resource_weight`,
  which defaults to `Exclusive`. Rustfmt opts into `Light`; Cargo/rustc, Vitest
  and Semgrep opt into `Heavy` because they receive `CARGO_BUILD_JOBS`,
  `--maxWorkers`, and `--jobs` respectively. Cargo test binaries additionally
  receive `RUST_TEST_THREADS`. TSC, ESLint, Stylelint, Python gates and other
  uncapped pools stay `Exclusive`. Cargo's build and libtest child caps are the
  minimum of the active resource plan, any valid inherited
  `CARGO_BUILD_JOBS`, and the effective Cargo `[build].jobs` visible from the
  exact reviewed cwd (including a remote snapshot). The resolver follows
  Cargo's nearest scalar and legacy-`config` precedence; unreadable, invalid,
  zero-valued, or include-dependent config fails closed to one worker.
  Inherited `CARGO_BUILD_JOBS` uses the same signed logical-core-relative
  interpretation; invalid and zero values also fail closed. Empty `CARGO_HOME`
  follows Cargo's operator-home fallback rather than resolving to the reviewed
  cwd.
  `RUST_TEST_THREADS` is bounded independently by the plan and inherited
  ceiling, so an operator's stricter limit is never raised. Vitest stays at one
  CLI worker in every plan: its CLI option
  overrides project configuration, so passing the wider balanced limit could
  raise a repository's intentional `maxWorkers: 1` ceiling.
  Test selection is runner-specific: Vitest receives a regex, while Cargo gets
  only a literal substring validated before snapshot planning. A filtered Cargo
  exit 0 becomes `Error` unless libtest summaries prove positive execution. In
  a Mixed JS/Rust profile the one shared selector is therefore restricted to
  the literal intersection; per-runner selectors remain a future contract.
- **Context commands** (`artifacts::context_artifacts`) take a permit before each
  spawn, via the synchronous `try_acquire` — `artifacts::generate` is a blocking
  pipeline with a poll loop and has nothing to `.await` on. The weight comes from
  `context_cmd_weight`: `tsc trace`, `eslint json`, `stylelint json` and
  `esbuild meta` are `Exclusive`; the metadata readers (`cargo tree`, `cargo sbom`,
  `npm sbom`, `tauri info`) are `Light`. The context-stage timeout is one
  deadline for the whole batch, not a fresh clock per admitted command.
- **The cargo `target/` lock stays.** It is a correctness lock — one writer per
  `target/` — and the budget is not that. A check that takes both takes them in
  ONE order: **cargo lock first, then budget**. Waiting for that lock races the
  cancellation signal, so a cancelled waiter exits immediately rather than
  waiting for an unrelated Cargo timeout. Same order everywhere is what
  makes two locks deadlock-free, and this direction also avoids parking half the
  budget on a cargo check that is still queueing for `target/`. Nothing acquires
  the cargo lock once it holds budget, so there is no cycle the other way.
  Regression coverage exercises all six cargo-family names: a waiter leaves
  the whole budget available while the target lock is held, remains queued
  while waiting for budget after taking that lock, and releases the target
  lock when cancellation interrupts the budget wait. A separate regression
  checks cancellation while the target lock itself is still held.

#### Queued vs running

Admission is what makes the distinction real, so the run reports it:

- the progress line separates the two, and every number on it belongs to the
  check it is printed next to —
  `Running: Vitest (312s) · Queued: waiting for run resources — Y, Z`.
  The counter is the running check's own elapsed time measured from admission,
  NOT the stage wall clock: under `safe` a check admitted thirty seconds ago can
  sit behind half an hour of queue, and printing the stage clock beside its name
  made an ordinary serialized run read as a hang;
- the line quotes no timeout beside that counter. Elapsed is measured from
  admission while `CHECK_TIMEOUT_SECS`/`TEST_TIMEOUT_SECS` apply from command
  spawn, and Pytest and `Cargo geiger` run bounded probes in between, so the
  pair would not compare like with like — a Pytest at `931s` can be a 900s-capped
  command with time left. No whole-check deadline is enforced anywhere, so there
  is no honest denominator to substitute;
- the queue wording is deliberately neutral about the cause. `admit_check` takes
  the cargo `target/` lock before the governor's budget, so an unstarted cargo
  check may be parked on that lock while permits are free; the board knows the
  check has not started, not which resource is holding it;
- the ledger's `started_at` is the moment of admission, not the first poll of the
  check's future, so `started_at − queued_at` is time spent waiting for the
  machine;
- the PV-18 slow notice measures from admission. A check parked on the budget for
  ten minutes has not been slow, it has not started, and naming it would blame
  the tool for the queue;
- TUI mode gets the same split: `CheckEvent::Started` means "the run considered
  this check" (mapped to the `Pending` lifecycle) and the added
  `CheckEvent::Running` means a process began.

#### Cancellation path (Ctrl-C)

```
governor::with_cancellation(work, governor, DeadlineOrCtrlC::new(config.deadline))
      │
      ├─ tokio::spawn(supervise)
      │        └── a SEPARATE task, drained by an explicit stop handoff
      │        │  first interrupt
      │        ▼
      │   governor.begin_cancel_with(interrupt.reason())
      │        ├─► semaphore.close()  ── refuses newcomers AND tasks already waiting
      │        ├─► watch::send(true)  ── wakes the dispatcher's select! arm
      │        └─► drain children into an owned termination batch
      │                 └─► blocking tree kill runs off the async interrupt owner
      │                      (SIGKILL -pgid / Job Object + taskkill fallback)
      │        │  second interrupt
      │        ▼
      │   Interrupts::abandon_run()   ── exit(130) without waiting for the unwind
      │
      └─ work.await
             │
             ▼
        checks::run_all returns Err(Cancelled)   ── or the context stage stops admitting
             │                                      ── or App::ensure_not_cancelled fires
             ▼
        App::run unwinds through `?`  ── Drop runs: ledger's shared WorktreeSnapshot,
             │                           heuristics AnalysisSnapshots
             ▼
        main exits `CANCELLED_EXIT_CODE` (130 = 128 + SIGINT)
                   ── or 3 when the reason was the run deadline
```

**The supervisor is its own task.** It used to be an arm of the same `select!`
as the run, which works only while the run keeps yielding. `artifacts::generate`
is synchronous and polls its children with `std::thread::sleep`, so for the whole
of the longest stage of a review the task was never polled and NEITHER interrupt
arm could fire — and `tokio::signal::ctrl_c` had by then replaced SIGINT's
default disposition, so the terminal could not end the process either. Watching
from a separate task removes the coupling. `governor::blocking_stage` wraps the
`artifacts::generate` call in both headless `App::run` and TUI `run_analysis`
for the remaining edge, a runtime with a single worker thread: it tells tokio
the stage is about to block so the interrupt supervisor (headless) and the
event loop (TUI q/Escape) keep a thread to be polled on. The interrupt source
is the `Interrupts` trait rather than a direct `ctrl_c()` call, so the state
machine is testable without raising a real signal at the test harness.

Cancellation has a synchronous truth boundary and a blocking cleanup half.
`begin_cancel_with()` publishes the cancelled state and its reason, closes admission, and drains
the child registry before the work future can finish. The owned termination
batch then runs outside the async signal owner, which keeps polling a second
interrupt while a platform tree killer is blocked. Headless completion uses the
same biased `InterruptSupervisor::stop().await` handoff as TUI startup. Before
durable publication, an already-ready signal is drained and cancellation wins
the result handoff. A successful `App::run` return with `Report.unchanged ==
false` proves that publication has already committed, so the dedicated
post-commit handoff preserves that result instead of simultaneously exposing a
verdict and claiming cancellation. An unchanged update has no new commit
boundary and remains cancellation-sensitive.

`blocking_stage` makes the surrounding runtime responsive; it does not preempt
the in-process libgit2 closure itself. After the TUI's first quit request cancels
the governor, the cancel join therefore keeps polling raw input while it waits
for that closure to unwind. A second Ctrl-C aborts the task wait and returns
typed cancellation through `run_tui`, so terminal cleanup runs before the
established exit-130 path. The in-process closure itself continues until it
returns naturally or the process exits. Before the durable publication commit,
cancellation prevents a completion/verdict publication. After that commit the
pack, `latest`, and index row remain valid by design. The first late interrupt
cannot retroactively relabel that success; a hard second interrupt still exits
immediately if it arrives while the supervisor is finishing its handoff.

The first raw-mode Ctrl-C deliberately shares the TUI's existing cooperative
quit result with q/Escape: after the join and terminal cleanup it returns
success. A second Ctrl-C key event selects the typed forced-cancellation path.
After both cancellation joins finish, the TUI reads queued input until the
terminal is idle, checking a 100 ms drain budget between batches so a continuous
stream of keys cannot hold the terminal open. The same input drain applies when
the TUI waits for an expired run's process-tree cleanup.
When a terminal reports event kinds, reported repeat/release events from the
first press do not count. Without keyboard-enhancement negotiation, however,
some Unix terminals encode autorepeated ETX bytes as ordinary press events;
this bounded escape hatch cannot distinguish those bytes from a physically new
press.

Cancelling rather than aborting is the whole point: the supervisor could simply
drop the run future, but returning through the ordinary error path is what lets
the destructors on the way out remove the temporary worktrees a killed process
would leave on disk. Worktree creation arms a path-exact libgit2 rollback before
`git worktree add` starts, covering the interval in which Git has registered the
path but its governed child has not returned. The same in-process fallback is
the only operation performed by `WorktreeSnapshot::Drop`, so an early async
unwind never starts or waits for a `git worktree remove` child. The normal
success path explicitly performs that governed removal from a blocking stage.
Both paths skip unreadable stale sibling registrations, match only the exact
snapshot path, and never run a global prune. `TempDir` remains the filesystem
owner. A **second** interrupt is the
operator declining to wait for the ordinary unwind and exits immediately.

**Cancel ⇒ never a verdict.** Only the checks stage watches
`governor.cancelled()` itself, and it is one stage of several: a cancel arriving
in the heuristics, in the artifact stage, or in a run whose gates all replayed
from the cache (an empty runnable set never builds that `select!` loop at all)
was previously ignored outright. `App::run` would go on to write a pack whose
context commands were every one of them recorded `cancelled`, return a report,
and let `main` compute an ACCEPT or a BLOCK from it. `App::ensure_not_cancelled`
now guards every substantial orchestration/artifact seam. External context tools
finish before merge/report generation. If cancellation reaches artifact
generation, success-shaped verdict/report/RUN/MANIFEST/SANITY surfaces are
removed and `00_summary/INCOMPLETE.json` records `status=incomplete`, the reason,
and the interrupted stage. An unexpected invalid SANITY result is also fatal
before ZIP and publication; its directory and `SANITY.json` are retained for
diagnosis, while `latest`, the run index, and successful completion output
remain untouched.
The `latest` symlink and the run-index row are one publication transaction under
a global lock, not two best-effort writes. Before retargeting `latest`, prview
fsyncs a durable recovery journal containing the
predecessor; the next publisher reconciles a crash from the committed index and
clears the journal. Invalid journal state is quarantined without mutating the
advertised alias, so stale or tampered recovery evidence cannot deny all future
publications. The shared review worktree is explicitly removed before either
advertisement; cancellation during that governed cleanup therefore produces an
incomplete, unpublished pack rather than exit 130 after a published verdict.
An unchanged `--update` only reuses an existing pack and has no new durable
commit boundary, so it remains cancellation-sensitive at the final handoff.
A valid journal is preserved when `index.jsonl` cannot be opened or parsed. The
journal itself is opened without following a final symlink, must be a regular
file, and is read through a 64 KiB limit; a FIFO, device, or oversized record
cannot block or exhaust a publisher while it holds the global lock.
Publication and recovery use a strict loader that rejects every malformed row;
they never turn partial input into a rewritten partial ledger. Failure to commit
the finished pack into that ledger is a fatal generation error, because a pack
that `state` and MCP cannot discover is not a completed publication.
A cancellation that wins after the alias swap performs a
short, uninterruptible consistency rollback while it still owns that lock. The
index append itself is abortable: the file is saved only while the run is still
active, rolled back if cancel arrives before commit, and retention candidates
are first moved
atomically into `$PRVIEW_HOME/prune-trash`. A cancelled transaction restores
those moves and the previous index. Committed tombstones are physically deleted
at the start of the next registration, before that run mutates its index, using
a cooperatively cancellable directory walk. This removes recursive deletion
from the current publication's irreversible window. The run ends in `Cancelled`
and exit `130`. If a custom output path cannot be renamed into prune-trash
atomically (for example across filesystems), registration keeps the new and old
index rows, emits a retention warning, and performs no destructive fallback.
The durable index/retention marker completion is the explicit commit boundary:
after it succeeds, caller layers return the completed report even if a signal
arrives before they render it. Treating that late signal as cancellation would
claim "no verdict" while `latest` and the index already expose one.

The publication lock uses a persistent v2 kernel lock plus the legacy
create-new pathname understood by pre-0.8 binaries. Together they exclude old
and new publishers from the **index critical section**, but not from the whole
publication: pre-0.8 binaries retarget `latest` before attempting the legacy
lock. A 0.8 rollout must therefore use a quiescent cutover that drains and
excludes every pre-0.8 publisher sharing `PRVIEW_HOME`; only 0.8-to-0.8
publication has the end-to-end transaction described above. A live legacy
owner blocks normally; a stale legacy sentinel fails
closed and is never rewritten automatically because an old process could have
observed it before pausing. An operator may remove that exact sentinel only
after ruling out old publishers. MCP branch activation preserves this rule:
stale `.active.lock` evidence becomes non-retryable `storage_locked` with
`recovery_required` and its exact path, rather than the false claim that a live
review will clear on retry. Unsafe or unreadable activation paths become
`storage_corrupt`; they are not folded into lock contention. Lock opens reject
symlinks/reparse points and, on Unix, shared hardlink inodes; journal/index/prune
manifests are published via owned unique temp files and atomic rename.
When the legacy claim fails, the contender explicitly releases its v2 kernel
lock before returning the recovery error; operator recovery can therefore retry
immediately instead of waiting for platform-specific close timing.
The prune manifest is not path authority by itself: before recovery moves or
deletes a payload, the payload root, its `00_summary` directory, and its
`RUN.json` must each be owned non-link components, and RUN must identify the
same artifacts root. Windows rejects every reparse point (including junctions
and mount points); authority files on Unix reject shared hardlink inodes.
Recursive
cleanup unlinks a nested reparse entry itself and never traverses its target. A
missing, invalid, or mismatched manifest/payload pair is
preserved fail-closed without denying the next publisher; an I/O failure after
recovery mutation begins still aborts publication. Rollback attempts the
predecessor moves and previous index independently. If the previous-index write
cannot be confirmed, the outer publication journal remains durable and the run
fails for restart reconciliation. Relative custom output paths are made
absolute before pack creation, so a later cwd cannot retarget recovery. The
final custom path is claimed with one create-directory operation and must not
already exist; one immutable path therefore maps to one pack and one index row.
MCP reserves that path before spawn through a create-new nonce sentinel; only
the child holding the nonce may consume the control-only directory once. These
metadata checks cover accidental and state-at-rest link traversal, not a
same-user adversary racing directory replacement between check and use.
Directory fsync makes the rename/manifest/index ordering a power-loss contract
on Unix (including macOS). The non-Unix implementation does not claim equivalent
directory-entry power-loss durability.

`--update` needs a gate of its own (`App::reuse_unchanged_run`), because it is
the one path that returns a report without reaching any of the others: an
interrupt during `prepare_refs` followed by a HEAD with no new commits used to
hand back the *previous* run's pack, and `main` computed an ACCEPT or a BLOCK
from that. Reusing a pack is still reporting a verdict. Ref preparation is now
inside the run scope and its Git child is registered, so cancellation can stop
the fetch rather than merely rejecting the eventual reuse.

Every child that can be reached this way must be registered. Unix children lead
their own process group (`proc::harden` for async checks and `proc::harden_std`
for synchronous context commands); Windows check and context children belong to
a Job Object. One owned-tree operation therefore reaches `cargo → rustc → cc`
and `sh → pnpm → tool`, even when the wrapper exits first. Checks register through the
`with_child_scope` task-local rather than an argument: the governor is known at
the dispatcher, the pid at the single spawn point five frames below it behind
`Check::run(&self, config)`, and a trait method cannot grow a parameter without
every check and every `run_command_*` call site growing one it never reads. The
returned guard unregisters on drop, so the success, timeout and error paths all
leave the registry clean — a pid the governor still believes in is a pid it may
signal, and pids are reused.

The governor takes the registered children before it announces cancellation.
Both check dispatchers keep their live command handles until that first
termination worker finishes, even when a queued check wakes up first because
its permit was refused. Otherwise dropping a handle can kill a wrapper before
the worker can discover its descendants. The interrupt supervisor remains
available for a second Ctrl-C throughout this wait.

On Unix, cancellation and timeout do not assume that inherited PGID membership
is permanent. The owner first stops the hardened root group, repeatedly takes a
bounded process-table snapshot, follows the live transitive PPID closure, and
stops every newly discovered `setsid`/`setpgid` group until the census reaches a
fixed point. Stability requires every visible member of every owned group to be
stopped or zombie in two consecutive censuses, including the case where no
detached group was found. The first process listings each get up to 250 ms.
A timeout resets the stability count. Subsequent listings may use the rest
of the same 1.5-second census budget, leaving time for cleanup within the
two-second cooperative shutdown window. A late listing or a root missing
after a timeout cannot establish containment. The owner still terminates
the groups it has already identified and signals the root group.
Each detached group is paired with its native
process-birth identity and killed leaf-first before the root PGID. An unreadable
or unstable census is unconfirmed containment, never success. This portable
guarantee ends when a descendant has already double-forked and been reparented
before cleanup; unlike a Windows Job Object, Unix process groups plus a PPID
census are not an OS-owned container for an adversarial daemon.

An MCP `quick` review adds one cross-process ownership boundary around that
in-process registry. The adapter cannot treat the review root's Unix process
group as a recursive tree: checks intentionally lead distinct groups. It sends
Ctrl-C first so the review governor performs its normal drain, while a private
sidecar ledger mirrors group registration and completion to the MCP parent. A
nonce-bound header rejects an incomplete or stale capability. The forked child
first writes a provisional PGID in `pre_exec`, before it can run the tool;
governor registration then upgrades that evidence with the native process-birth
identity. The mode-0600 ledger descriptor remains CLOEXEC in the multi-threaded
MCP parent, becomes inheritable only inside the already-forked review root, and
is restored to CLOEXEC before repository discovery or startup helpers. It stays exclusively
locked by the review root and any fork still in pre-exec. Hard fallback stops
the root and accepts a finite local process-table census only when that same
snapshot reports the root in stopped state. Only process groups led by proven
direct children and committed native identities may be signalled; a provisional
PID never authorizes a signal by itself. After killing and reaping the root, the
MCP parent must acquire the lock before its final drain, so a child cannot
disappear into the spawn-before-registration gap. The descriptor closes at
tool exec. Ordinary descendants remain in that tool group; a live descendant
that creates its own group is recovered by the stopped fixed-point census. The
review root also handles the macOS gap where a very short-lived group leader is
already waitable but no longer exposes its native birth identity: because the
owned leader remains unreaped, registration can safely terminate that exact
PGID and any surviving members before PID reuse becomes possible. The parent
accepts a rejected signal only when a bounded local census proves that the PGID
has no live members (a zombie leader alone is already closed); live members or
an unreadable census remain fail-closed. It then settles the provisional row
without treating it as signal authority. The
sidecar is a control file beside the run directory, never an input to its
immutable manifest or ZIP. If the bounded unwind stalls, the parent terminates
every still-owned group before killing and reaping the direct review root;
tracker Drop repeats that cleanup. Confirmed cleanup unlinks the sidecar;
unconfirmed containment retains it and is surfaced in the MCP error contract.
When the native identity lookup returns `ESRCH` before the direct child is
waitable, registration resamples for at most 100 ms. Each retry still requires
a captured native identity or a positive non-reaping exit observation. Other
identity errors, wait-status errors (including `ECHILD`), and an unresolved
deadline abort fail-closed; a missing PID alone never proves safe completion.
Windows keeps native recursive `taskkill /T` and needs no mirror.

**`--watch` ends on the first interrupt.** One `App`, and therefore one governor,
is shared by every iteration, and `Semaphore::close` is one-way — so a cancelled
watcher can never grant work again. The iteration used to report any failure of
its quick run as an ordinary error and carry on, which turned that into a silent
degradation: every later edit produced a pack with an empty `30_context` under a
cheerful "Regenerated artifacts", until the operator interrupted a second time
and took the cleanup with them. A cancellation is now propagated out of the
iteration, and both watch loops (the filesystem watcher and the polling fallback)
carry a biased `governor.cancelled()` arm so a cancel arriving while the watcher
is idle ends it too. Each iteration captures provenance under the same
supervised synchronous stage, and its `rev-parse`/`status`/`diff` probes use
owned governed subprocesses rather than raw `Command::output` waits.

**Everything long the run spawns must be in a child scope.** The `uv sync`
pre-step was not, and outside a scope `register_active_child` is a no-op, so
`cancel()` had no pid to signal: a Ctrl-C during a cold venv build printed
"stopping running tools" and then waited out the full timeout with `uv` still
running. It is scoped now, takes an `Exclusive` permit, passes the run's worker
limit to uv's download/build/install pools, and refuses to start on an
already-cancelled run. The
Loctree cache creation is the exception: the synchronous third-party scan runs
in a private current-executable worker under its own child scope. Cancelling the
review therefore kills the scan process itself; it never relies on aborting an
already-started `spawn_blocking` closure. Snapshot interpretation remains
in-process and cooperatively checks cancellation.

`--tui` analysis is deliberately NOT wrapped by the headless signal supervisor:
once the terminal is in raw mode, Ctrl-C
arrives as a Control-C key event and the TUI routes it through the same
cancel-and-join path as q/Escape before wizard or panel handling. Its dispatcher is
nevertheless held to the same contract as the headless one — same
`presync_python_venv`, same biased `governor.cancelled()` arm — because it was a
copy that had drifted back into both of the bugs above while still claiming to
mirror `run_all`. Artifact generation on the TUI path uses the same
`blocking_stage` wrapper as headless, so a single-worker runtime can still
poll q/Escape while the pack is being written. After that first quit stops the
ordinary event loop, the cancel join remains a terminal-input owner: it waits
cooperatively for the analysis task but treats a second Ctrl-C as typed forced
cancellation. The initial repository/ref preflight is the exception: it runs
before raw mode under a temporary Ctrl-C signal supervisor, so a slow fetch
cannot enter a window where signals are disabled but the terminal event reader
does not yet exist. The supervisor stays alive until raw mode is enabled, then
completes an explicit biased handoff that consumes any already-pending signal
before key events take ownership. Both the post-stage and post-handoff checks
convert a late interrupt into typed cancellation.

#### Run deadline

Scope, governor, and deadline are three independent mechanisms and each answers
a different question. Scope decides **how much has to run**, the governor decides
**how gently it runs**, and the deadline decides **what happens if it still did
not fit**. A tighter scope and a safe budget both make a run likelier to finish,
but neither is a bound: a single hung `cargo test` or an unexpectedly huge
repository defeats both. The deadline is the safety net under them, so it is
deliberately not derived from either.

It is implemented as a second `Interrupts` rather than a timer bolted onto the
run, because the interrupt supervisor already owns everything an expiring run
needs — closing admission, killing the child tree, refusing a verdict, writing
`INCOMPLETE.json`. `DeadlineOrCtrlC` selects (biased towards the operator)
between `CtrlC` and a `sleep_until`, and both arms produce the same typed
`Interrupt`:

```rust
pub enum Interrupt { Operator, Deadline { budget: Duration } }
pub enum CancelReason { Operator, Deadline { budget: Duration } }
```

The supervisor hands that reason to `governor.begin_background_cancel_with(…)`,
so the governor remembers *why* it was cancelled. The first reason wins: a
deadline that fires while an operator cancel is already unwinding does not
relabel it. The reason is what makes the two outcomes distinguishable
downstream — `governor.cancellation_error()` returns `Cancelled` or
`DeadlineExceeded { budget }`, `is_cancellation()` accepts both so every existing
cancellation seam keeps working, and only `main` separates them: cancellation
exits 130, an expired deadline exits `GATE_EXECUTION_ERROR_EXIT_CODE` (3). 130
means "the operator stopped this"; a deadline is prview failing to reach a
verdict in the time it was given, which is exactly what 3 already means. The
governor also records the stage it entered (`preparing` / `checks` /
`heuristics` / `artifact generation`) so the stderr line can name where the
time went.

A deadline reaching artifact generation takes the existing incomplete-pack path
and adds its cause to the marker, additively (schema `1.0` is unchanged):

```json
{ "status": "incomplete", "reason": "deadline exceeded", "deadline_secs": 1800 }
```

`reason: "cancelled"` is still what an operator interrupt writes. Either way the
pack keeps no success-shaped surface, `latest` and the run index are untouched,
and no partial PASS exists to be mistaken for a verdict.

**A deadline in the checks keeps what they finished.** It used to publish
nothing at all, so a `--deep` run that expired after twenty minutes of `tsc`,
Vitest and Clippy lost every finished result. The path now is:

```
checks dispatcher (cancel arm, or a result that came back after the cancel)
      └─► Err(Cancelled) with context ChecksInterrupted { finished, interrupted,
      │                                                     not_started, skipped }
App::run_inner ── park_interrupted_checks: downcast the context into a shared
      │           slot (also filled from the heuristics stage, with every check
      │           finished), return the governor's typed cancellation
with_cancellation_after_commit_if returns ── the supervisor has stopped, so the
      │                                      governor has killed every child group
main::keep_interrupted_checks (deadline only) ── artifacts::interrupted::write_bounded_unless
      └─► thread + 20 s limit: INCOMPLETE.json first, then 20_quality/<id>.result.json
          and <id>.log for each finished check; exit 3 either way
```

Three rules keep the evidence honest. A check is *interrupted* exactly when the
cancel cut it short: every child a check spawns registers in its own child
scope, and the governor raises that scope's `stopped` flag when the cancel
drains one of its live children to kill it or refuses a new one
(`with_child_scope_observed`). A killed `cargo test` exits like a failing one,
so it must never read as finished; a tool that exited on its own a moment
before the deadline reached a real result, and must not be lost because its
check was still parsing it — whether the run *is* cancelled by the time the
future is polled decides nothing. One conservative exception: a check whose
after-run caller verification did not succeed in a cancelled run is not
vouched for, so it counts as interrupted (`cut_short_by_cancel`). The
dispatcher gives outstanding checks up to 10 seconds to settle. Before it
drops their handles, it also waits for the worker that claimed the live
children to finish its termination attempt. The governor installs this
completion signal before taking ownership of any child. Both dispatchers
honor the handoff even if a caller error arrives before the cancellation
notification. A check that fails with another
error while settling stays interrupted, and the first such error is kept typed
in `ChecksInterrupted::settle_error`. An error that arrives in the same poll as
the cancel, during Python pre-sync or at final caller verification follows
the same rules in both dispatchers. If it
is a caller drift — or a fresh observation of the caller, bounded to 10 s, finds
one when a deadline's evidence is parked (Ctrl-C keeps no evidence and does not
wait for it), or does not finish in time — the evidence follows the
caller-drift policy of an artifact-stage pack: `INCOMPLETE.json` says
`reason: "caller drift"` with the `caller_drift` text and
`partial_output_dir`, lists those checks under `checks_untrusted`
(`reported_status`, `<id>.untrusted.log` — which, like a trusted log, keeps the
captured output of a check that timed out or left its output open — no
`result.json`) with an empty
`checks_finished`, records no `artifacts_root`, and the terminal says the
results are not trusted. Any other settle error keeps the finished results.

The ledger holds the captured tail before any post-check observation can
block. An ordinary result's temporary tail is released on verification.
Semgrep records its own scan directory before releasing the private checkout.
It shares timeout, exit-status and pipe-drain classification with the other
checks. Only the diagnostic log receives the partial stream. The same
`stopped` flag keeps a
cut-short result out of the check cache, or the re-run the expired deadline
asks for would replay it. The TUI dispatcher shares the classification and
never shows a cut-short check as completed. And the directory carries no
success-shaped surface,
so every reader that keys on one treats it as unfinished: MCP `run_status`
needs `SANITY.json` plus the index row, `--update` needs `RUN.json`, history and
regression baselines read `report.json`. The one reader that used to admit any
directory, `RunIndex::rebuild`, now registers only a directory with a readable
`report.json` — an evidence writer stopped before its marker, or an empty
allocation, never comes back as a run — and skips one marked `INCOMPLETE.json`.
Ctrl-C keeps the old behaviour — no evidence, exit 130: the operator is watching
each finished check print, can press Ctrl-C again to exit at once, and the MCP
server's quick-budget cleanup is itself a Ctrl-C. Once the supervisor has
stopped nothing else listens for Ctrl-C, so `write_bounded_unless` races the
evidence writer against it and `main` exits 130 at once.

An explicit `--output-dir` is claimed only when something is written into it,
which for a deep run is long after the checks.
`artifacts::validate_explicit_output_dir` applies the claim's own rule
(`reserved_output_dir`: a new path, or an MCP reservation holding only its
control files) without creating or consuming anything, right before the checks
stage in both `App::run` and the TUI. A rerun into a directory the evidence occupies therefore fails
immediately, and the deadline message says that a rerun needs a new one.

Incomplete runs never enter the index, so index-driven retention could not see
them. `register_and_prune` now also collects `runs/<repo>/<branch>/<id>`
directories that are real directories, absent from the index, and carry an
`INCOMPLETE.json` whose `artifacts_root` names that very directory, applies the
same `RetentionPolicy` to that population on its own, and stages the result
through the same reversible prune transaction. Prune identity accepts that
marker where a pack has no `RUN.json`. The checks-evidence writer writes its
marker first, so a directory it could not finish is still typed, but without
`artifacts_root`; it replaces the marker in one rename with the
retention-named one only after every log is written. A publication running
meanwhile therefore cannot move the marker away from logs still being written,
and a writer abandoned at its time limit leaves a directory retention never
takes. Only a directory prview owns under the
runs root records `artifacts_root`: one it allocated, or the one MCP reserved
for the run and passed as `--output-dir` (`ClaimedOutputDir::McpReservation`,
known only by consuming that reservation). This holds for checks-stage
evidence and for packs cancelled during artifact generation alike. An
operator's explicit `--output-dir` never records it and is never pruned;
neither is a caller-drift pack, whose marker is written through the abort path
and is kept as diagnostics. A run whose `00_summary` is not prview's own
directory (a link) is skipped by the selection rather than failing the staging,
so one odd directory cannot switch retention off for all the others.

A check that fails with a non-cancellation error while a cancelled run settles
stays on the board and is recorded as interrupted; the checks that finished
are kept, instead of the whole evidence being lost to that one error.

**A stopped command keeps what it printed.** `proc::run_capture_with_timeout`
used to read each pipe with `read_to_end` into a task-local buffer and abort the
readers on a timeout, so libtest's "has been running for over 60 seconds" line
died with them. The readers now append each chunk to a shared buffer;
`run_capture_with_timeout_keeping_partial` hands what was read so far to its
`on_timeout` (`CapturedBeforeStop`) on the command timeout; a root that exited
with its output still held open returns `OutputNotDrained` with the same
captured bytes instead (see the drain grace above). Termination and
registration order are unchanged, and the successful `Output` is the same
bytes. Checks keep it in
`CommandTimedOut::captured`; `execute_live_check` renders it
(`render_captured_before_stop`: tail-bounded, UTF-8 safe, labelled partial) onto
the ledger, and only the log writer reads it back, appending it after the
timeout statement. A check the run's cancel killed keeps its output in
`ChecksInterrupted::partial_outputs`, written as `<id>.partial.log`.
The public Rust `RunStage` enum keeps its three variants. Structural
heuristics remain part of `RunStage::Checks` for library callers. The
interrupt message and the incomplete marker report `heuristics` separately.

Both dispatchers also register the commands used to select Cargo tests and
prepare the Python environment. A deadline that stops one of these commands
records `cargo_metadata` or `uv_sync` as interrupted. Cache replays stay
finished and checks waiting for preparation stay queued. The
result, its output field and every parser stay untouched, so partial text never
becomes findings, counts or a verdict, and timed-out or cut-short results are
never cached.

**Per-command caps follow an explicit budget.** `CHECK_TIMEOUT_SECS` (300),
`COMPILE_TIMEOUT_SECS` (900, `cargo check` and Clippy), `TEST_TIMEOUT_SECS`
(900) and geiger's 600 were the only bound a run had before
the deadline, and they kept killing work the operator had bought time for.
`config::CommandCaps` encodes the one rule: a budget longer than the mode's
default (`--deadline` above 30 min locally, above 60 min for `--ci` / `gate`)
makes each capped command's limit `max(default, budget)`; `--no-deadline` lifts
the caps (a far-future 30-year cap keeps the timer arithmetic in range); every
other case keeps the defaults. Only the command line knows whether a budget was
asked for, and `Config` is an exhaustive public struct, so the caps are resolved
by `config::resolve_command_caps` / `resolve_gate_command_caps`, handed to
`App::with_command_caps` (the TUI derives them from its `Config` with
`config::command_caps_for_config`), and reach the call sites through the
`checks::with_command_caps` task-local the checks stage is polled under —
the same mechanism, and the same one-task limitation, as the governor's child
scope. Call sites ask `command_cap_secs(DEFAULT)`, so a timeout still reports
the limit that actually applied. With no cap left, the dispatcher's "still
running" notice repeats every 900 s after its fixed thresholds and goes to
stderr when stdout is reserved.

**The number comes from measurement, not taste.** A full
`prview --deep --no-cache --local-only` of prview-rs itself is the heaviest
workload the project runs on itself — `cargo check` and the whole `cargo test`
suite under the default `safe` budget. Measured twice in September 2026:

| Host | Total | `Cargo test` |
|------|-------|--------------|
| 14 logical cores | 616 s (10.3 min) | 429 s |
| 24 logical cores | 514 s (8.6 min) | 473 s |

More cores buy very little, because `safe` serializes the whole-machine tools by
design; the run is as long as its longest tool. The local default of 30 minutes
is ~3× the slower of the two, which leaves room for a colder cache, a slower
machine, and a bigger repository while still being a number an operator can hold
in their head. CI gets 60 minutes because a hosted runner has fewer cores than
either host measured here, and because a job should learn from prview that its
review hung, not from the runner killing it. Watch mode and the startup
preflight are deliberately unbounded: watch is a session, not a run, and the
preflight already has its own probe timeouts.

| Mode | Default |
|------|---------|
| local review, `--tui`, detached MCP `run_review deep` | 30 minutes |
| `--ci`, `prview gate` | 60 minutes |
| `--watch`, startup preflight | none |

`--deadline <time>` (unit required: `90s`, `45m`, `2h`) overrides any of them and
`--no-deadline` removes the bound; the two conflict, and `--deadline` is refused
with `--watch` rather than accepted and ignored. `prview gate` reads the same two
flags from before the subcommand, so the profile raises the default without
overruling a request. The TUI has no headless
signal supervisor, so it arms the same budget as a spawned timer that calls
`begin_background_cancel_with` on the analysis governor and is disarmed when the
analysis finishes or the operator quits first.

**Operator surface.** `--resource-budget safe|balanced` selects the plan; preflight
prints requested/effective budget, parent permits, child-worker cap, current-load
decision, expensive tools, and cheap-first schedule before checks execute.

### mcp/

The MCP server (`prview mcp`) is a thin contract adapter over the prview core.
It adds no review logic: tools spawn `prview` as a subprocess to produce a pack
and read truth back from storage. Every tool takes an explicit `repo` path,
every response carries `schema_version`, and every failure is fail-loud. See
`docs/mcp.md` for the tool reference.

Synchronous quick reviews retain their hardened child through the bounded wait.
A timeout or child-wait error first requests the root's ordinary cancellation
unwind, then uses the parent-owned child-group sidecar described above before
hard-killing and reaping the direct root. Failed quick runs retain
`RUNNING.json` as diagnostic `Stale` state, which lifecycle readers do not treat
as an active run.

Deep reviews are asynchronous at the RPC boundary, not unowned processes. A
dedicated waiter thread retains each `Child` and reaps its direct root, including
an immediate failure. The review root inherits the same parent-owned child-group
sidecar used by synchronous quick reviews, so after root exit the waiter also
drains separately hardened Cargo, Semgrep, and other nested groups. It removes
`RUNNING.json` only when publication is complete and full containment has been
confirmed; otherwise the marker remains explicit diagnostic state. Residual
Unix root-group members are terminated as part of that proof, while Windows
retains the complete Job Object until wait.
The caller also captures the exact publication-index path before starting the
waiter, so background completion never re-resolves a different storage home.
Active-run discovery rejects markerless history and the completed-run `latest`
alias before lifecycle probing. A run without `SANITY.json` never reads the
global publication index; index lookup is reserved for proving that a finalized
pack committed durable publication.
`RUNNING.json` protocol v2 pairs the PID with the native
process creation identity. A successfully read mismatch proves PID reuse and
becomes stale, while a live PID whose token is absent or whose native identity
cannot be read fails closed as running. Legacy and unknown marker versions use
the same conservative live-PID boundary, then become stale after that PID exits.
The server returns `status: running` for a new review only after identity
capture, marker publication, and reaper installation all succeed.
Failure at any setup seam terminates the child tree, reaps the direct root, and
fails the RPC instead of publishing an untracked run.
Linux, macOS, and Windows are the supported MCP `run_review` targets because
they provide the native PID-reuse-safe identity required by this protocol. A
different source-buildable target is refused before activation locking or child
spawn; the ordinary CLI does not require a durable MCP liveness marker and
remains the direct execution surface there.

### artifacts/mod.rs

The core artifact generator. Builds the numbered directory layout
(`00_summary/`, `10_diff/`, `20_quality/`, `30_context/`):

- Root: `AI_INDEX.md`, `REVIEW_SUMMARY.md`, `PR_REVIEW.md`, `report.json`, `dashboard.html` (or `review.html` with `--no-dashboard`), `artifacts.zip`
- `00_summary/`: `RUN.json`, `PROVENANCE.json`, `FAILURES_SUMMARY.md`, `MANIFEST.json`, `SANITY.json`, `MERGE_GATE.json/md`, metadata
- `10_diff/`: `full.patch`, `per-commit-diffs/` (individual patches through 10 commits, batches through 50, summary-only top-10 churn above 50), `per-file-diffs/` (hotspots)
- `20_quality/`: per-check `*.result.json` + `*.log`, `full-checks.log`, `checks-errors.log`, `coverage-delta.txt`, `PUBLIC_API_DIFF.json/md`, `BREAKING_CHANGES.json/md`
- `30_context/`: optional `INLINE_FINDINGS.sarif`, `changed-tests.txt`, profile-specific (`cargo-tree`, `tsc-trace`, `eslint`, `vitest`)
- `latest` symlink in the parent dir (completed runs only)

SARIF producers assign `properties.finding_class` from structured evidence:
Cargo audit advisories are dependency observations, parsed/extracted source
locations with a nonempty, non-placeholder path and a positive line are source
observations. Unlocated generic or structured results are general observations
pointing at the check log, with unknown origin and no fabricated source region. That axis is independent of diff-origin `classification`;
the AI index counts emitted result rows across both `properties.finding_class`
and `properties.classification` rather than inferring kind from origin or title
text. PR narrative categorization uses the shared commit classifier,
which accepts one bounded optional agent prefix and retains original titles.

The default run generates one HTML entry point, `dashboard.html`.
`--no-dashboard` selects the static `review.html` export instead. `AI_INDEX.md`
points to the selected entry. The interactive report is rendered after its
source evidence, including `REVIEW_SUMMARY.md`, `PROVENANCE.json` and `RUN.json`,
has been written. Manifest and sanity generation follow HTML generation; those
artifacts are available as original files rather than embedded copies of
records that depend on the HTML itself.

#### Generator identity

The generator is distinct from the repository being reviewed. Additive fields
in `report.json.meta.tool` and `00_summary/RUN.json.runner` identify the same
executable: `git_sha`, `binary_build_id`, `binary_build_id_status`,
`binary_build_id_reason`, and `release_tag`. `system_meta.txt` exposes the same
values with a `generator_` prefix. The existing tool name/version and runner
OS/architecture remain available.

`git_sha` is the embedded `PRVIEW_BUILD_SOURCE_SHA`; an unstamped build reports
`unknown` with `git_sha_unavailable_reason` explaining the missing build input.
Stamped builds omit the reason. The generator line in `PR_REVIEW.md` shows
the same SHA and any reason. A process-wide identity value hashes the executable with streaming
SHA256 once, yielding `binary_build_id: "sha256:<64 lowercase hex digits>"`.
An unreadable executable produces a null build ID, status `unavailable`, and an
explicit reason. On Linux, the file is opened through `/proc/self/exe`, so an
upgrade that replaces or unlinks the installed path still hashes the running
image. On macOS, an opened file is hashed only after its device/inode match the
native vnode backing the loaded main Mach-O image. The same file handle is
verified and read. Null/short/unavailable native evidence or a replaced pathname
yields explicit unavailable; a normal verifiable image retains its digest.
Other platforms retain their executable-path lookup.
The digest identifies executable bytes; it is not a signature
or build attestation. Neither the reviewed HEAD, the current directory nor
runtime environment overrides supply generator identity.

`release_tag` is optional build-provided metadata, embedded only with an exact
source stamp and a tag matching the package version. The release workflow owns
verification that the tag actually resolves to that source commit. Syntax and
version checks in `build.rs` do not independently attest a release. A normal
unstamped/untagged build retains null rather than inferring publication from
the Cargo version.

These additive identity fields preserve report schema `3.2`, RUN schema `1.0`,
PROVENANCE schema `2.0`, and artifact layout `1.0`; each record's own version is
authoritative. `PROVENANCE.json.target_sha` and `base_sha` still identify the
reviewed input. Normal manifest hashing and ZIP export carry the generator
record unchanged, so a copied pack remains attributable without the original
host or executable path.

#### Checkout conversion completeness

`create_worktree_snapshot` can retain raw Git objects for raw Git operations.
Source consumers require a confirmed materialized checkout instead. The planner,
artifact generator, and Semgrep's independently owned Ambient baseline enforce
`ensure_checkout_complete` before consuming source; the process-owned evidence
registry covers canonical roots and descendant overrides, including pinned
submodules. Attribute lookup uses a private bare handle with an in-memory pinned
index, so dirty operator workdir symlinks cannot hide target attributes.

Independent remote repositories retain the caller's effective filter
requirements separately from executable Git configuration. Root and module
stores capture per-driver checkout/clean requirements as boolean or unknown
data, keyed by the owned common directory and retained for the owned review's
lifetime. This preserves required/smudge/process behavior, including explicit
identity overrides, without copying driver commands or arbitrary caller config.
Snapshot attribute views read this captured context after repository rebasing;
an undefined driver is an identity conversion only when it was undefined in
that caller context. The context is removed when the owned review is dropped.

Effective required/process/smudge settings determine whether checkout conversion
is needed. Optional undefined and clean-only checkout drivers do not block an
identity checkout; an explicitly empty process suppresses the one-shot side as
in native Git. Unsupported encodings and non-string encoding declarations remain
unconfirmed. Actual missing transformations refuse source analysis even without
execution consent, rather than publishing empty structural scans from pointers.
Pinned modules retain raw blobs. A separate libgit2 checkout at the pinned
attribute tree, without external drivers, checks built-in conversions such as
CRLF and ident expansion. Its private repository handle is bound to the owned
scratch workdir for nested-gitlink inspection, without persisting Git links,
configuration or index changes in the operator repository. Changed bytes or an unavailable comparison leave module
materialization unconfirmed; byte-identical conversions remain available.
Live state probes separately require the clean side of conversion. Actual regular
files are checked even when their index entries are symlinks or gitlinks, while
actual symlinks are never followed. Unsupported normalization produces a typed
unavailable error without executing callbacks.
Deep/CI baseline heuristics confirm checkout-conversion availability at the pinned
base before extracting and reading its archive. A failed proof leaves the baseline
unavailable and produces no comparison; archive success cannot override it.
After a successful proof, its checkout is dropped before extracting the same
immutable base commit. The archive is the sole retained baseline source copy
during heuristic comparison; cancellation is checked again before extraction.

#### Availability of structural evidence

`breaking_evidence` projects the existing legacy findings and typed Rust
`ApiArtifactView` into one presentation value. It preserves known
compatibility-impact counts and unknown observations independently. Report
`quality.breaking_changes.status` and `analysis_complete`, the dashboard's
hero/details/navigation, narrative and copied comment use that value. The
legacy `has_breaking` bool retains its count-only meaning; it is not proof of
completeness. Rust additions remain in the typed view and are not relabelled as
breaking. `rust_status: NOT_APPLICABLE` denotes a run outside Rust scope while
the existing JS/TS structural scan remains measured. Neither `MEASURED` nor
`analysis_complete` claims semantic compatibility.

The presentation also receives `has_api_comparison` from the actual `Diff`
collection. No comparison means `NOT_RUN` and incomplete analysis, even when
the finding count is zero. A real comparison with an empty diff still provides
structural input. This availability fact is independent of the global verdict
and does not alter reference resolution or the canonical merge policy.
Changes to `Cargo.toml`, including deletion, retain Rust API scope even when the
target profile is generic; the existing analyzer determines exact base/target
availability. The dashboard compares prior structural observation counts only
when both runs are complete and `MEASURED`, and all five historical count fields
are available. Missing legacy evidence, `NOT_RUN`, and `UNKNOWN` are not comparable;
measured zero remains comparable. Relocation totals include both JS/TS and Rust.
The previous-run badge is labelled API observations and is neutral in both count
directions: these structural observations include legacy non-breaking JS/TS
relocations, so a total alone does not prove regression or improvement. Typed
breaking facts, risk, and merge policy retain their independent classification.

Dependency regression carries current and baseline evidence separately through
`RegressionContext`. A current measurement requires enabled heuristics, an
available Loctree result and a positive scan scope. `HeuristicsRegression`
records optional `base_scanned_files` from the actual available baseline;
historical records lacking the field deserialize safely without inventing a
measurement. Comparison is `MEASURED` only when both sides have positive
measured scope and all baseline counters exist. A zero-file baseline is
`NOT_RUN`; absent historical proof is `UNKNOWN`. Additive status/reason fields
on `DepsRegression` qualify its legacy counters. This metadata changes neither
the delta algorithm nor scoring or merge policy.

#### Decision presentation

`build_decision_readout` is a pure advisory projection of canonical
`allow_merge` and quality-summary details. The identical value is serialized
as root `decision_readout` in the gate and report; it never enters the closed
`decision` object or the policy calculation. It counts only Failure-origin
records, classifies them separately, and requires exact multiset name coverage
before publishing numeric counters. Incomplete legacy coverage yields nulls.
Permission remains known independently of classification availability. A present
non-array `quality_failure_details` value is malformed and yields unknown class
counts; an absent legacy field remains compatible when no failures are recorded.

Hero, merge card, both narratives and the clipboard handler expose that axis
explicitly. Change-quality labels explain their scope instead of claiming that
all checks passed. Overall warning totals use actual check results; no broad
advisory-warning total is inferred from the selected baseline-warning details.
The clipboard always uses the canonical report gate bool and lists all matching
Semgrep/Cargo audit statuses, preserving failures and missing data rather than
choosing the first result. Existing recommendation vocabulary and verdict rules
remain unchanged.

The dashboard has one evidence reader, including file-row patches. It does not
fall back to a second fetch-based diff modal. Complete original text is stored
as an escaped JSON string inside its template so HTML newline normalization
does not alter downloaded bytes. The reader creates local Blob downloads for
those originals; unembedded files remain explicitly separate file links.
Search walks text nodes and selects individual literal occurrences without
replacing formatted HTML or losing links. Offline section navigation operates
on the existing DOM without rewriting local file URLs.
Active-section tracking compares viewport positions in document order, including
collapsed section headers, and recalculates after resize. The sidebar source-to-test
badge reports matched/evaluated files even when every evaluated source has a match.

Report panels and the evidence reader share the dashboard font and neutral link
palette. Markdown sanitization removes inline syntax-highlighter colors so fenced
code follows the report theme. Collapsible headers and bodies form one panel;
short check output stays inline, while longer output uses a bounded scroll area.
The narrative copy control belongs to its content panel and preserves the original
Markdown; manifest and integrity links belong to the artifact explorer panel.
The reading path omits change/check steps when their sections are absent, as
in a current-only or empty comparison.
When archive creation is enabled, that panel also links directly to the ZIP
finalized after dashboard rendering; `--no-zip` omits the download link.

Absolute finding paths inside the repository are normalized to the same relative
key for source links and committed-source templates. External paths remain plain
locations and never request source from outside the repository.

Failure cards, the failure summary and report JSON share diagnostic extraction.
Pytest process noncompletion without a parsed diagnostic retains its exit code
and unknown cause; passed test names and startup banners cannot become failure
excerpts or located findings. A diagnostic's source location remains an
observation, not proof of the underlying cause. A recorded runner timeout
(`exit_code: -1`) or an exact runner-generated `pytest`/`uv timed out after Ns`
error without an exit code remains an explicit timeout for Pytest; timeout-like words in
passed test names do not establish a timeout. Explicit Pytest usage/configuration
errors and exit-5 no-tests summaries remain unlocated runner diagnostics rather
than being replaced by an unknown-cause claim. Short tracebacks pair their last
recorded frame with following exception evidence; a later terminal diagnostic
location takes precedence, and an uncorroborated frame produces no finding.
Vitest failure excerpts prefer explicit failed-test markers and exclude passing
verbose rows, including passing names that contain the word `failed`.
Semgrep JSON excerpts summarize findings and scan warnings/errors, while the
original log remains available. Incomplete public API analysis states its unknown
regions and labels change counts as known facts; zero known changes cannot imply
that the unobserved API is unchanged. Human decision summaries omit serialized
API payloads, which remain preserved in the original gate artifacts.

#### Stale-cache caveats (`MERGE_GATE.json.stale_cache_caveats`)

A verdict can rest on evidence the run never produced. In the Vista dogfood run
(`PRV-CACHE-STALENESS`) a `Cargo audit` result replayed from a cache written
before a reboot co-authored a `BLOCK`, and the pack said only `cached: true` —
nothing named the age of the evidence.

`generate_merge_gate` therefore reads the run's ledger (the only place that
carries `cache_age_secs`, see [ledger/mod.rs](#ledgermodrs)) and emits one entry
for every gate row whose replay is older than
`STALE_CACHE_CAVEAT_MAX_AGE_SECS` (7 days, a constant in
`src/artifacts/merge_gate.rs`; a CLI knob is a follow-up). This includes stale
passes: unchanged source keys do not bind the compiler or every tool version,
so an old positive result can support a clean verdict the current toolchain
would reject:

```json
"stale_cache_caveats": [
  { "check_id": "cargo_audit", "check_name": "Cargo audit",
    "cache_age_secs": 806400, "age_status": "stale",
    "threshold_secs": 604800 }
]
```

If the ledger cannot establish an age — for example after clock rollback gives
the cache file a future mtime — the entry remains in this list with
`"cache_age_secs": null` and `"age_status": "unknown"`. Unknown age is
unverifiable evidence, not a fabricated fresh replay. Known old entries use
`"age_status": "stale"`.

The field is **WARN-ONLY and additive**. It sits at the top level, deliberately
outside `decision`: that object is closed by contract and every field in it ranks
the verdict, so a report ABOUT the pack must not live there. A stale replay
changes no verdict, no exit code, and no other field — pinned by
`the_stale_cache_caveat_moves_no_other_field`, which diffs the whole `decision`,
`checks`, and `inline_findings` of a stale run against a fresh one.

### artifacts/signal/ (module directory)

Domain-specific signal generators, each producing an artifact **only when** it
has meaningful data. Originally a single 3400+ LOC `signal.rs` file, now split
into 16 focused modules under `src/artifacts/signal/`. The facade (`mod.rs`)
re-exports everything public, so callers continue to use `signal::*` unchanged.

The language-neutral revision substrate is the one intentionally public seam:
`prview::artifacts::revision_source`. It binds every exact-tree or tracked
working-tree-overlay entry/read to explicit provenance. Overlay inventory is the
path-sorted union of the target tree and overlay-only paths reported by tracked
Git status; unrelated untracked paths are neither inventoried nor readable.
The 0.8 Rust language backend is exposed narrowly as
`prview::artifacts::api_surface`; its production comparison seam is exposed as
`prview::artifacts::api_delta`, while the rest of the signal facade remains
crate-private. `snapshot_rust_api(&dyn RevisionFileSource)` creates one
`RustApiSnapshot` only. It does not compare revisions, write artifacts, affect
policy, or replace the production diff scanner.

`RustApiSnapshot` carries the source provenance and path-sorted records for
library crates, parsed module variants, reachable module aliases, externally
reachable items, explicit reexports, and guarded typed unknowns. A crate or
module receives `RustSourceCertainty::Confirmed` only after its exact live
regular UTF-8 source has been read through `RevisionFileSource` and the complete
file has parsed successfully. Active recursion and completed source outcomes are
separate state: successful variants may be reused, while failed reads, UTF-8
decodes, and parses stay failed on every later lookup and can never manufacture
a crate or module. `Added` and `RenamedFrom` roots/modules consume the exact
revision bytes like other live entries; there is no checkout or HEAD fallback.
Evidence paths, source states, private origins, and provenance remain traceable
but are separate from external semantic identity.

Cargo target discovery matches the exact `Cargo.toml` basename. Library
discovery validates every consumed field (`package.name`, `[lib]`, `lib.name`,
`lib.path`, `lib.proc-macro`, `lib.crate-type`, `package.autolib`, and effective
edition) instead of inventing defaults for an invalid schema. Edition is
resolved from a library-target override, direct package value, exact
workspace-package inheritance, or Cargo's 2015 default. The crate contract
includes the normalized `crate-type` set (default `["lib"]`, or
`["proc-macro"]` for a proc-macro target) and `proc-macro`; the library root path
and edition stay in evidence/provenance rather than globally changing every
crate fact. Optional normal/build/target
dependencies without an explicit `[features]` entry become implicit Cargo
features unless suppressed through `dep:` references. Package and explicit
library names must also be non-empty Cargo-valid identities. Keywords addressable
as raw identifiers and Cargo-valid special values `crate`, `self`, `Self`, and
`super` remain string identities in the census; prview does not synthesize an
invalid Rust path from them. A TOML string alone is not semantic validation. A
valid virtual workspace is non-crate; an implicit library exists whenever its
live default `src/lib.rs` exists unless `package.autolib = false`, independently
of edition and unrelated explicit targets. Its absence is not a missing-root
error, while an explicit `[lib]` whose effective root is unavailable remains
typed `MissingLibRoot`. A tracked symlink at an implicit library root is not
followed: its compiler-visible source and module base are revision-ambiguous,
so each compared side retains non-neutralizable `MissingLibRoot` uncertainty.
Repository-relative
paths are normalized fallibly: absolute, prefixed, non-UTF-8, and escaping
paths become manifest/source unknowns rather than being remapped. Missing,
renamed-away, deleted, non-regular, non-UTF-8, unreadable, or parse-failed
manifests and roots remain typed unknowns.

Real binary-target discovery is separate from the library early-exit. It
recognizes Cargo's implicit `src/main.rs`, `src/bin/*.rs`, and
`src/bin/*/main.rs` roots plus explicit `[[bin]]` entries; applies the edition
2015 auto-discovery default per binary target category (only explicit `[[bin]]`
metadata disables implicit bins by default) and `package.autobins`; and validates
target name, explicit or inferred path, target edition, and `required-features`. Explicit
targets claim their roots so the same source is not also invented as an
auto-discovered target. Malformed, unavailable, duplicate, or ambiguous target
metadata remains typed manifest uncertainty. An exact binary root that is
itself a tracked symlink is retained as non-neutralizable typed uncertainty.
Discovery does not separately model a symlinked parent directory such as
`src/` or `src/bin/`; that bounded filesystem-shape residual remains outside
this contract. A binary target name is validated as Cargo target metadata, not
as a Rust dependency-crate identifier: a leading digit is valid, while Cargo's
reserved build-directory names remain invalid. Each binary
uses a stable target-scoped analysis identity (`<package>#bin:<target>`) that
preserves the exact manifest target name, so `foo-bar` and `foo_bar` remain
distinct while preventing
the common same-named library and default binary from sharing projection,
edition, cfg-authority, module-cache, or native-evidence state. These synthetic
identities are evidence keys, not Rust dependency crates and not additions to
the public crate census.

Target projection follows Cargo/Rust linkage semantics. `lib`, `rlib`, and
`dylib` outputs expose the ordinary downstream Rust item graph; proc-macro
targets expose only supported procedural macro entry points. A target whose
effective types are only `cdylib`, `staticlib`, or `bin` is not projected as a
Rust dependency surface. Its public and private native exports are still
scanned, including exported associated functions in inherent and trait impls.
Direct and associated native function evidence contains the normalized
signature and export attributes but not the implementation block; static
initializers remain observable because they can determine exported data.
For ordinary Cargo binaries this scan starts from every discovered binary root;
internal `pub` items remain absent from the dependency API surface, while native
export signatures retain typed uncertainty bound to their local type semantics.
In a native-producing target, including `dylib` and mixed `rlib + cdylib`, an
associated binary export carrying a transforming attribute binds the full
macro-visible member input, a separate normalized owner/ABI contract, and the
revision-backed transformer implementation. A custom associated attribute may
synthesize the `no_mangle`/`export_name` attribute during expansion; for
`dylib`, `cdylib`, `staticlib`, or `bin` output that possibility remains typed
macro-generated native-export evidence even when no export marker exists in the
pre-expansion AST.
Item-position invocations backed by `macro_rules!`, plus `include!`,
`global_asm!`, and other opaque macro invocations, are native-export boundaries
when the crate produces one of those native artifacts, even when the target is
not Rust-linkable; their invocation, included source, or implementation proof
therefore cannot neutralize after the generated native surface changes. The
fallback is not applied to private owners in `rlib`-only crates, whose associated
transform evidence still materializes only after external Rust reachability is
proven. The native target remains typed uncertainty, so a transition to or from
a Rust-linkable target cannot be reported as falsely clean.

Reachability starts at each library root. Ordinary inline modules and
`mod foo;` files (`foo.rs` or `foo/mod.rs`) are walked as whole syntax trees.
Candidate selection distinguishes live (`Present`, `Added`, `RenamedFrom`)
sources from unavailable old-side states, and a recursion stack is distinct
from stable `(crate, source, module path, cfg guard)` variant identity. Safe,
single-literal `#[path = "..."]` modules are source-backed. The walker keeps
the physical declaring-file directory separate from the logical module
directory: a direct `#[path]` in `a.rs` uses the file's directory, ordinary
`mod child;` uses `a/`, and an inline module's own `#[path]` becomes the base for
its children. Conditional `cfg_attr(..., path = ...)` cannot be selected without
a feature/target matrix, so it emits a guarded path unknown and suppresses an
arbitrary default candidate. Malformed, multiple, escaping, or unavailable
paths are likewise unknowns. Both ordinary module
candidates, neither candidate, non-regular/read-failed sources, parse failures,
and actual active cycles are likewise explicit unknowns. Rust compiler behavior
for `#[path]` on non-`mod.rs` external modules may evolve; the backend records
the currently tested declaring-file rule and does not speculate beyond an
executable current-rustc result.

A textual `pub` item is external only when every enclosing module is reachable.
An explicit public reexport can expose an item or the public-edge descendants of
a public child below a private implementation parent. Every module declaration
retains its parent-relative visibility separately from absolute reachability;
therefore a private module cannot be reexported illegally and a private child
cannot leak through a legal alias. Positive admission and private veto are
separate proofs. A public declaration contributes only when its guards are
contained in the symbol's effective guard lineage. Any private proof for the
same module segment vetoes that positive unless `guards_proven_disjoint` proves
the regions disjoint; a different feature predicate is potentially overlapping,
not a disjointness proof. An overlap whose residual public region cannot be
represented emits guarded `AmbiguousReexport` and no broad `Confirmed` record.
A public Unix declaration may therefore remain visible beside a private Windows
variant, while public `feature = "a"` and private `feature = "b"` do not produce
an overbroad positive when both features can be active. Item aliases, internal
resolver-only module aliases, externally reachable module aliases (including
nested `self as alias`), constructors, and chains through `crate`, `self`, and
`super` resolve in one finite stable-set closure. Internal aliases never enter
the semantic snapshot. Unknown-region projection retains the effective cfg
guard of each externally reachable module alias. It follows an alias only when
that guard may overlap both the candidate identity and the source unknown
region; a Unix-only alias cannot project a Windows-only failure.
Declaration and every intermediate reexport guard are merged before an alias
enters the graph. Relative/root candidates that source-level resolution cannot
select uniquely become `AmbiguousReexport`, not two positives. Module/type,
Value, and Macro candidates for one `use` leaf are resolved independently, so
success or ambiguity in one namespace cannot erase a valid sibling namespace.
Ambiguous module and symbolic alias identities become monotonic tombstones. The
resolver retains the complete set of normalized origins for each module-alias
identity and for each symbolic identity in Type, Value, and Macro independently.
It records every overlapping conflicting pair in deterministic order; each
pair's guards describe that pair's overlap, rather than combining unrelated
alternative origins into one false conjunction. A tombstoned identity remains
eligible for origin collection but cannot contribute a positive, so later
declarations complete the conflict component without resurrecting the alias.

Each new tombstone restarts projection from separately retained, source-backed
items and use edges, clearing all derived module aliases, symbolic aliases,
projected items, and reexports first. Consequently invalidation follows the
causal proof graph rather than the output path: a result renamed to `Other` or
through multiple aliases disappears when its ambiguous root disappears. The
old shared 128-pass constant is not part of the contract. Completion is bounded
by a measure derived from the finite non-glob use-leaf graph: a leaf can own one
module-alias identity and one identity in each of the three Rust namespaces,
and a continuing pass must add a monotonic tombstone or a previously absent
leaf-to-leaf derived relation. If implementation drift ever exhausts that
graph-derived budget without the explicit no-rebuild/no-progress postcondition,
the resolver clears every derived positive and emits typed `ResolutionLimit`
instead of returning a partial or silently truncated API.

Guard regions are assumed to overlap unless the backend has an explicit proof
of disjointness. The currently proved family is the tested Unix/Windows target
family split; different feature strings and composite `all`/`any` expressions
are not disjointness proof. Conflicting overlapping origins suppress all
positives for that external key and emit deterministic pairwise guarded
ambiguities for the complete conflict component. Malformed or
unsupported cfg syntax inherits all already-proved outer guards, emits
`CfgPredicate`, and suppresses the affected item/module/reexport. Documentation
and lint-only `cfg_attr` branches are semantic no-ops; conditional cfg, shape,
ABI, path, and transforming branches retain their distinct meaning. Globs, true
cycles, external/prelude paths, `include!`, and unexpanded macro-generated items
remain typed unknowns. An `include!` / `include_str!` / `include_bytes!` unknown
carries a digest of the included file when that path is readable. Its proof
walks the caller-observable contract — signatures, generics, field and alias
types, enum discriminants, trait members, public constants and inherent
associated items, plus observable trait-impl associated types/constants — but
not ordinary function bodies. It materializes only when
the owning declaration is externally reachable, directly or through a public
reexport. An unresolved or changed included source keeps the unknown active
instead of treating an identical invocation as unchanged. Unchanged terminal
`include_str!` and `include_bytes!` proofs may neutralize because the digest
binds their complete output. Plain `include!` remains review-required even when
its direct file is unchanged: that file may contain path-sensitive `file!()` or
nested relative includes whose transitive sources are not yet Merkle-proven.
A reachable
`pub extern crate` is likewise
retained as guarded `UnsupportedExternResolution` until external/prelude
resolution exists; private or unreachable declarations do not create external
semantic surface. A private `extern crate self as alias` is nevertheless a
same-crate module binding for dependency resolution: `alias::Hidden` is followed
back to the root `Hidden` declaration so its layout/auto-trait uncertainty stays
attached to the public owner that exposes it.

`cfg(test)` holds only while rustc compiles a crate's own unit-test harness;
dependents, integration tests, and doctests link the crate built without it. An
item whose guard provably requires `test` (the conjunct `test`, or an `all(..)`
with such an operand) is therefore skipped before any module load, macro, or
include handling, so `#[cfg(test)] mod tests` contributes neither items nor
unknowns. Inner file attributes such as `#![cfg(test)]` also apply to crate roots
and loaded modules before their contents enter the surface. Proven test-only
struct/union fields, enum variants and their fields, and trait members are
excluded from their parent canonical contracts. Member-level records under
`#[cfg(test)]` (impl, trait, or foreign members) leave the surface in one final
pass together with their unknowns.
`any(test, ..)`, `not(test)`, and `cfg_attr(test, ..)` stay observable, and the
predicate re-parses the canonical guard, so a string literal never poses as a
`test` operand. Moving a public item under `#[cfg(test)]` is reported as a
removal, which is what every dependent observes.

Custom cfg leaves are not assumed to be Cargo's built-in feature/target/runtime
predicates. An externally relevant custom predicate on an item, field, variant,
trait or impl member, or foreign item emits `CfgPredicate` evidence bound to a
revision-backed authority digest whenever an active build script or repository
Cargo config can supply `--cfg`. A declared build script must resolve to a live
regular revision entry; Cargo's `build = true` explicitly selects the default
`build.rs`, while `build = false` disables it. For each package, the effective
repository-backed Cargo config is merged from the repository root through the
manifest directory, modeling a direct invocation from that package rather than
assuming every consumer launches Cargo only at the workspace root. Deeper
values follow Cargo precedence; when both names exist in one directory Cargo's
legacy `.cargo/config` precedence over `.cargo/config.toml` is preserved.
Authority is
recognized only at legal schema paths (`build.rustflags`, target-specific
`rustflags`, or a concrete-target link override's `rustc-cfg` when its key
matches the package's `links`). Declaring `package.links` without a live build
script is an invalid manifest, not a way to acquire config authority. Configs
outside the package's ancestor chain and lookalike keys in unrelated sections
such as `[net]` do not upgrade a proof. Config includes remain unresolved until
their authority graph is source-backed. The digest covers the package's Cargo
input scope (described below), so it may still over-report after an unrelated
edit inside that scope; it never executes `build.rs`. With no complete revision-backed authority, the proof
is explicitly unresolved and cannot neutralize against the same text on the
other side. A definitely private untransformed free helper does not create a
standalone cfg unknown; any effect on an exposed opaque return remains covered
by that public proof's implementation digest.
Private non-function declarations with custom cfg currently remain
conservative `CfgPredicate` uncertainty before a complete reachability proof.
That is a known precision residual: it can add review noise, but it cannot
certify a conditionally exposed contract as clean.
Semantic proof comparison includes the public unknown's kind, crate/module
location, exact evidence, and guards, while continuing to exclude private
reexport target/origin spelling. Terminal `include_str!` / `include_bytes!`
proof matching also excludes the private donor source path because its public
path, normalized contract, invocation, and digest already bind the complete
caller-visible output. Plain `include!` remains source-path-sensitive.
A public reexport's
resolved origin is part of the compared contract, so retargeting
`pub use a::A as Public` to `pub use b::B as Public` when both donors remain
public is a `Changed` fact.

Item identity is `crate + external module path + Rust namespace + NFC external
name`. Value, type, and macro namespaces are separate. The snapshot also emits
explicit Module, Crate, and CargoFeature identities: public empty modules,
library-crate declaration changes, and removed or redefined Cargo features
therefore cannot disappear merely because no ordinary item changed. These
container namespaces do not participate in Rust `use`-leaf resolution. Tuple
and unit struct constructors occupy Value; named-field structs remain Type-only.
`macro_export` is projected to the crate-root Macro namespace, with docs,
rustfmt, and lint attributes normalized away. Its item-local contract includes
the effective edition of the defining library target because macro fragment
semantics are edition-dependent; editions do not otherwise manufacture a
crate-wide API change. Proc-macro crate exports use their
external macro/derive names only for public functions declared at crate root;
private or nested declarations become precise unknowns. Unresolved transforming
attributes, including recursively nested `cfg_attr`, are checked on modules,
impls and associated items, foreign blocks/items, macro declarations, and
ordinary items before visibility filtering. A private annotated input can expand
into public output, so it is not
discarded merely because the source item is private. Replacement-style
attribute boundaries suppress only claims for their annotated owner; an
unrelated confirmed change in the same module remains visible. Derives are
additive: the annotated input item remains a confirmed contract while custom generated
output emits `MacroGeneratedItems` evidence bound to the complete input and to
revision-backed transformer provenance. Custom derive/helper attributes are
excluded from the confirmed input contract, and an unqualified builtin-looking
derive is treated as custom whenever an import, glob, or `macro_use` can shadow
that name. Builtin `Default` variant markers are retained only when the enum has
a proven builtin derive, including matching nested conditional predicate
lineage. Singleton `all`/`any` wrappers are normalized; any remaining
unprovable helper/derive relationship emits typed `CfgPredicate` uncertainty
instead of disappearing. Custom helper attributes stay outside the confirmed
contract. Associated-item
transform evidence is materialized only after its inherent or trait owner
reaches the external API, directly or by reexport. Public type-alias chains are
resolved transitively and conservatively emit owner uncertainty because source
analysis does not prove generic specialization. Function-like associated macros
on externally reachable Rust owners, native-artifact item-position boundaries
(including private owners), top-level macro invocations, and nested
trait/trait-impl attributes bind both their invocation/input and the appropriate
revision-backed implementation substrate.
Conditional and nested `cfg_attr(..., macro_export)` declarations remain
crate-root macro API only for Rust-linkable targets. A lock-backed external
candidate binds all reachable product/path manifests, effective Cargo config
bytes, and lockfiles.
When a reachable local proc-macro exists, the current safety floor additionally hashes
every live tracked entry of the package's Cargo input scope by Git object
identity (excluding redundant directory-tree objects). That scope holds every
local transformer the package can reach, its nonstandard `lib.path` and
`#[path]` targets, gitlinks, and declared build assets outside the package
directory. A lock-backed external
candidate must also appear by actual package name, external registry/git source,
and a version satisfying the declared requirement in the effective lock.
Registry entries additionally require a valid checksum and Git entries a
precise commit; a present but stale/empty lock or a same-name local workspace package does not
qualify. Cargo config discovery covers each reachable manifest directory and
its ancestors as well as the lock authority; running Cargo from a workspace
member therefore cannot hide a member-local source replacement. Tracked
symlinks, including working-tree regular-to-symlink type changes, remain
`unresolved` because their Git blob pins only the target path, not the bytes of
an outside-repository target. Exact attribute-to-crate resolution remains a
future precision improvement; the local
aggregate can therefore over-report after any change inside the package's
input scope. Missing
effective product/workspace lock data, no transformer dependency candidate, or
unresolved Cargo manifest/config source replacement (`patch`, `replace`,
`source`, or `paths`) produces an explicit unresolved digest that never
neutralizes. A lockfile owned only by an unrelated fixture cannot qualify the
proof. An unchanged transformer therefore cannot neutralize a changed item or
changed implementation substrate. Foreign functions/statics inherit the parent
ABI, safety, and relevant attributes.

Implementation digests (cfg authority, proc-macro substrate, macro invocation,
and opaque return) bind a package's Cargo input scope rather than the whole
revision. The scope is the package directory, its declared target files, every
literal `include!`/`include_str!`/`include_bytes!`/`#[path]` target of its Rust
sources (a fixpoint over the files they pull in), the literal
`rerun-if-changed` targets of its active default or explicitly configured build
script and the Rust modules/includes it loads, every Cargo authority file (any
manifest, lock, toolchain pin, or `.cargo` configuration), and the scopes of
its local path dependencies, dev-dependencies excluded. Sources are lexed, so
comments and string contents never pose as includes, and `#[path]` resolves to
a finite superset of the module directories rustc may use. Anything the model
cannot bound widens that package back to the whole revision: a non-literal
include argument, an include or `#[path]` inside `macro_rules!`/`quote!`, a
`#[path]` escaping an included source, a source that does not lex, an
unresolvable path-dependency graph, or a Cargo source override. Snapshot-wide
lock and source-override preconditions still fail every package alike, a package
at the repository root bounds its standard Cargo directories (`src/`, `tests/`,
`benches/`, `examples/`), `build.rs`, declared targets, literal includes, and
Cargo authority files instead of sweeping unrelated root directories, and a
crate name shared by several packages binds all of them. Unresolved tracked
symlinks are reported once per symlink rather than tainting every per-item
macro or opaque-return digest: symlinks inside a package's bounded Cargo inputs
emit a single `SymlinkProvenance` unknown per snapshot side without blocking
pairing of unrelated items, while symlinks outside Rust/Cargo inputs (such as
agent skill links) are recorded once in `diagnostics` without inflating
`unknown` counts, SARIF, or review signals. Same-name package digests are aggregated
before any crate root is walked, so even the first package's evidence binds
later packages' inputs. An unloadable root cannot erase another package's
aggregate. Ordinary application strings that resemble `rerun-if-changed`
records do not declare build-script inputs. A file outside the scope that a
build script or proc macro reads without a literal declaration is not bound: Cargo does not
track it either, and editing only such a file leaves the digest unchanged on
both sides.

Contracts are emitted from normalized `syn` ASTs. Ordinary function bodies are
excluded from confirmed item contracts, although private implementation inputs
can contribute to the conservative opaque-return digest described below.
Public trait method and associated-const defaults remain directional structural
contract facts. Adding a default is compatible; removing one can make
downstream impls incomplete, while changing a const default value/type/cfg
remains a confirmed contract change. Member slots retain order, attributes, and
canonical cfg identity, so a default cannot move between same-named disjoint
cfg branches. Trait-default opaque proofs carry the same member cfg key and do
not cross-cancel.
Bodies of caller-observable `async fn` and return-position `impl Trait` items
also carry item-local `OpaqueReturnAutoTraits` evidence because their hidden
types can change `Send`, `Sync`, and other auto traits without a signature edit.
The proof binds a canonical body/signature to the effective product/workspace
lock, the canonicalized repo-backed Rust files of the package's Cargo input
scope, and cheap Git object identities for every other live tracked input in
that scope. This covers nonstandard `include!`/`#[path]`
files and build-script assets without rereading every blob; redundant directory
tree objects are excluded so they do not defeat Rust canonicalization. Tracked
symlinks keep the proof unresolved until their target provenance can be proven;
pinned gitlinks remain object-bound. Free identifiers from the whole body are
reserved before synthetic binders are allocated, and macro namespaces are not
rewritten as type-generic uses. Public opaque bodies are alpha-normalized inside
that substrate so generic binder
spelling plus parameter/local irrefutable-destructuring/closure/loop/shadow
binding names remain neutral; refutable match/`if let`/`while let` pattern names
stay spelling-sensitive unless name resolution can prove they are bindings.
Private helper changes remain observable. This conservative implementation
closure can over-report after an unrelated input in the same scope changes. Missing lock-backed provenance or unresolved Cargo source
replacement never neutralizes.
Changed digests stay typed uncertainty rather than becoming a confirmed API
change, and follow public reexports/inherent origins without suppressing an
independent signature change. One-sided proofs for a wholly new or removed item
are suppressed because the Added/Removed fact already carries the compatibility
decision. Adding a trait-method default is compatible; removing one remains a
confirmed contract change. Ordinary named private member names/order are
excluded. Inherited and restricted field visibility are normalized to the same
external-private form. Their anonymized type multiset remains observable because
a private type can change public auto traits such as `Send`/`Sync`. Only
`repr(C)` fixes named struct-field declaration order. `repr(transparent)` and
standalone `repr(packed)`/`repr(align)` retain their semantic attributes and
private field types but canonicalize named private-field order. `repr(Rust)`
follows the same order-insensitive contract. Tuple-field position and privacy
remain structural because any private tuple element changes constructor
callability and arity. ABI, qualifiers,
generics/bounds/where clauses, return types, public fields with structural tuple
indices, enum variants/discriminants, trait headers and associated items, type
aliases, public constants/statics, and relevant attributes remain. Rust 2024
unsafe attribute wrappers are parsed structurally. Private functions or statics
exported through direct or conditional `no_mangle`/`export_name` remain typed,
guard-aware binary-symbol uncertainty rather than being omitted. Inherent impls
are collected independently of module reachability, resolve owners through
same-crate `self`/`super`/`crate` paths, and retain self type, specialization,
impl generics/bounds/where clauses, and impl/item attributes before projection
through every reachable type alias. Unprovable owners are typed unknowns.
Private trait-impl dependency evidence is keyed by the joint effective cfg of
each resolved trait/owner pair. Alternative trait targets are never flattened
into one owner-independent set, so exchanging cfg-selected traits changes the
public dependency proof even when the owner aliases stay fixed.
Documentation, rustfmt, and lint-control attributes are recursively discarded;
shape/ABI attributes remain. Raw identifiers and NFC-equivalent identifiers
share semantic names. Nested `cfg`/`cfg_attr` use the same recursive sorted and
deduplicated `all(...)`/`any(...)` canonicalization as top-level guards, without
evaluating host configuration.

Union members are canonicalized as an order-independent set even under
`repr(C)`: every member starts at offset zero, while names and types still
determine source compatibility, size, alignment, and auto traits. Named
enum-variant fields are order-sensitive for `repr(C)` and primitive integer
representations. They are order-neutral under `repr(Rust)`, `repr(transparent)`,
and standalone `repr(align)`; tuple-variant order is always
preserved.

Confirmed function contracts canonicalize parameter patterns to `_`. Generic,
const, and lifetime binders are alpha-normalized by declaration order across
free, trait,
inherent, foreign, and higher-ranked function signatures as well as public
structs, unions, enums, type aliases, and associated trait const/type members.
The mapping is reused at every bound, type, and default occurrence, so renaming
a binder is neutral while generic order, types, ABI, and lifetime relationships
remain part of the contract. Opaque macro invocation token bodies are not Rust
AST to `syn`; binder references that exist only inside those tokens remain a
source-parser limitation and are not presented as compiler-backed truth.
Source-only analysis does not pretend to resolve trait selection or coherence:
an impl whose trait and
owner are both externally reachable is retained as `TraitImplResolution`
uncertainty with its normalized source contract until compiler-backed resolution
exists, including impls written in a private helper module. Private/private
impls do not degrade the public surface. Declaring-module reachability does not
gate collection: Rust makes a public-trait-on-public-type impl globally usable
regardless of the helper module's visibility. An unqualified unresolved trait
path is retained conservatively because it may have entered scope through an
external `use`; the backend does not guess externality from a trait-name
allowlist.
Trait and owner aliases are reduced to canonical guarded nominal pairs before
evidence is compared. Top-level alias spelling and reference/pointer/slice/
array owner wrappers are canonicalized, and ordinary fn/const/type impl members
form an order-independent set. The declaring module and source remain part of
the proof because relative associated types and generic arguments resolve in
that scope. Moving an otherwise identical impl can therefore remain a
conservative unknown, and aliases nested only inside generic arguments are not
claimed equivalent until compiler-backed resolution exists. Finite alias
resolution exhaustion is a structural non-neutralizable proof state rather
than a diagnostic-text heuristic; its evidence binds the complete private alias
graph, which is hashed once per graph rather than once per exhausted state.

#### signal/api_delta.rs — revision-backed Rust API production truth (0.8)

The W2-01 backend compares each exact base and target
`RustApiSnapshot` exactly once. `ApiDelta` is the single typed owner of added,
removed, changed, relocated, visibility-changed, and unknown facts. Identity is
crate + external module path + Rust namespace + normalized name + compatible
cfg region. Pairing is one-to-one and conservative: ambiguous identities or
relocations become typed unknowns, an unknown snapshot region suppresses a
confirmed removal/change, and a proven relocation cannot also appear as an
addition/removal. Parsed ordinary declarations include private counterparts
only as evidence for a proven public/non-public transition; externally
reachable `items` remain the API surface.

Named-struct field projection is policy-aware. A public field added to an
existing exhaustive struct is a `Changed` parent contract because downstream
struct literals and exhaustive patterns stop compiling. It remains a parent
`Changed` on an existing `#[non_exhaustive]` struct: callers cannot construct
or exhaustively match that type, but the field type can still remove
compiler-derived auto traits from the parent. A wholly new public struct remains
an added item. Public fields are selected by external visibility, not by the
legal identifier prefix used in the internal private-field projection, so a
user field named `__prview_private_field_*` cannot disappear from the field map.

Enum projection applies the corresponding exhaustiveness policy independently:
adding variants to an exhaustive public enum changes the parent contract, while
an otherwise unchanged public `#[non_exhaustive]` enum exposes an appended
fieldless variant as informational `Added`. A fieldless variant inserted before
an existing variant stays `Changed` because it shifts implicit numeric
discriminants; payload-bearing variants stay `Changed` because their field types
can change auto traits. ABI-sensitive
`#[repr(...)]` enums, including primitive integer reprs from `u8` through
`isize`, remain on the parent `Changed` path even when they are non-exhaustive,
because payload growth can change size or alignment. Adding a field to an
existing variant-level `#[non_exhaustive]` variant also stays on the parent
`Changed` path: `..` protects matching syntax, not auto-trait compatibility.
Exhaustive variants, field removals/type changes, and enum header/policy changes
remain conservative as well.

Exact identity is grouped on both sides before any fact is consumed: only a
`1 ↔ 1` component may become a confirmed change, while wider components are
consumed as deterministic typed ambiguity, including one-sided duplicate
components before the final add/remove pass. Cfg-region changes are paired only
when the guards may overlap. The comparison reuses the snapshot resolver's
conservative disjointness proofs for Unix versus Windows and for a direct cfg
atom versus its direct `not(atom)` negation. Other different feature guards
remain potentially co-active. One shared pair-certainty
check tests both identities and both source paths against the unknown regions
from both revisions before any exact, cfg, relocation, or visibility fact can
be confirmed. A region blocks an identity only when the content it hides could
define that identity or the name bound to it, and only when its cfg guard may
overlap the identity's cfg region:

- Manifest- and crate-level uncertainty (manifest read or parse, workspace
  discovery, a missing library root, a resolution limit, a manifest-declared
  target note) covers the whole crate.
- Unread or unexpanded source (a read or parse failure, a missing, ambiguous,
  or cyclic module, macro-generated items, `include!`, an unresolved inherent
  owner, a custom cfg predicate) binds names in its own module and in the
  descendants the snapshot does not prove. A child module declared under every
  cfg variant its parent was processed with bounds the region; a conditionally
  declared or generated child does not, and neither does any child of a crate
  name that several packages build, because one package's modules prove
  nothing about another package's hidden content. Such a region also covers inherent
  members and crate-root `#[macro_export]` macros anywhere in its crate,
  because any module can contribute them.
- Unresolved re-exports (glob, unresolved, ambiguous, cyclic) bind names only
  in the re-exporting module and its unproven descendants. A glob may bind any
  name there. A named use leaf binds exactly one name, its rename if it has
  one, which the snapshot records as a `bound-name:` evidence line, so the
  leaf hides only that name and what lies below it, and it reaches an ancestor
  only through a re-export whose origin lies below that name or is the leaf's
  own module. A leaf whose path passes through a name that an unresolved leaf
  binds resolves, under that leaf's guard, into the hidden content, even when
  another cfg variant of the name resolves. The snapshot records such a leaf's
  own named unknown under both guards combined, and so for every leaf whose
  path passes through it in turn: with `ali` bound to `real` under `unix` and
  unresolved under `windows`, `pub use crate::ali::Thing` leaves `crate::Thing`
  unknown under `windows` rather than letting a later `windows` addition pair
  as confirmed.
- A region reaches an ancestor only through a proven re-export of a name whose
  origin lies inside it, and it covers its module under every public module
  alias.
- Crate and Cargo-feature identities come from the manifest; only a source
  failure at the crate root, which drops the crate from the snapshot, hides
  them.
- Proof gaps about already visible items (non-UTF-8 paths, trait-impl
  resolution, private type dependencies, opaque-return auto traits, additive
  derive output) block no pairing.

A private `#[tokio::main]` or an `include!` in `lib.rs` therefore no longer
turns every fact of the crate into an unknown, while a glob, include,
source-parse, or other region that can hide a counterpart still blocks a
contradictory confirmed fact at either the source or destination. A blocked
pair becomes an unknown whose `unknown_source` (side, declaring source,
revision provenance) and evidence line name the blocking region's kind, crate,
and module, so the artifact says which region blocked it even when that
region's own proof was neutralized. Standalone unknown findings retain their source side, source path, and revision
provenance. Before those findings are emitted, identical one-to-one unknown
proofs on base and target cancel out: kind, crate/module, cfg guard, evidence,
and provenance class must match, and each proof must belong to its own snapshot.
Because a named use leaf's evidence carries the name it binds, renaming an
unresolved re-export changes its proof and never cancels out.
An unresolved custom-cfg authority proof is structurally non-neutralizable even
when its diagnostic text matches on both sides. A complete unchanged authority
digest may neutralize; a changed digest remains review-required uncertainty.
Source path must also match for every unknown kind except terminal
`include_str!` / `include_bytes!`, whose private donor file may move without
changing the bound public proof. Changed,
one-sided, duplicate, detached, or Git-tree-versus-overlay proofs remain typed
unknowns. A finding ID is `api-delta:` followed by the first 16 hex digits of
the SHA-256 over the complete semantic identity material: Rust identifier case,
both sides' cfg regions, contracts, and typed unknown provenance. IDs are
therefore deterministic and bounded in size; a finding from one of several
folded base/target comparisons re-hashes its ID together with that comparison,
so the same finding from different comparisons stays distinct. Legal ambiguous
input is data, never an assertion failure.

A legal non-UTF-8 Git tree component is represented by a deterministic internal
identity whose surrogate component starts with a NUL sentinel — a byte Git
forbids anywhere in real pathnames. At the artifact boundary every internal
sentinel is removed, including for a nested path, producing a printable
`dir/<git-path-bytes:...>` surrogate without embedding NUL in JSON or rendered
output. A legal UTF-8 file literally named like that surrogate therefore remains
a separate readable entry. The raw path emits a side-specific `PathNonUtf8`
unknown. The tree walk skips only descendants whose prefix cannot be represented
and continues through valid siblings. Unlike an unchanged parser/resolver
unknown, path uncertainty is deliberately not neutralized across revisions and
does not contaminate confirmed facts from independently parsed valid paths.

`compare_rust_api_revisions` constructs snapshots only from the exact
`Diff.base_commit_id` and `Diff.target_commit_id` Git trees. It never reads a
checkout, working-tree overlay, or patch fallback. Crate discovery follows
Cargo workspace `members`/`exclude` when a workspace exists, and otherwise only
the repository-root package — nested fixture and tool manifests are not product
API. A revision source intentionally rooted below the repository may expose one
package or one workspace authority. Multiple rootless packages/workspaces are
not silently unioned, and an unreadable, malformed, or non-UTF-8 rootless
manifest is itself an unresolved authority. A parseable manifest with neither a
top-level `[package]` nor `[workspace]` is invalid in the same way, rather than
being discarded as though it did not exist; a manifest that combines
`[workspace]` with `package.workspace` is also rejected. These cases emit
side-specific `WorkspaceDiscovery` and/or `ManifestParse` uncertainty and no
false confirmed product authority.
Private-field types stay in the parent contract (auto-trait effects such as
replacing `u8` with `Rc<()>`), and implementations of external/prelude traits on
a public type are typed `TraitImplResolution` unknowns. A transitive non-public
local type, private import/module alias, or local impl reached from public API
emits guard-aware `PrivateTypeDependency` uncertainty because its auto-trait,
layout, or inference consequence requires compiler resolution. A root package
that declares `package.workspace` is enumerated through that workspace's full
member authority; missing, invalid, incomplete, or non-reciprocal membership
emits `WorkspaceDiscovery` rather than certifying an isolated root package.
Duplicate exact base/target
OID pairs are coalesced in stable first-seen order before either snapshot is
built; distinct multi-base comparisons each retain their own revision evidence
and comparison-qualified finding ID.

Private dependency analysis remains part of the exact-tree snapshot engine, but
production artifact generation never enters that engine in the parent process.
The fast remote-only standard preset emits a typed, exact-revision unknown and
does not launch the engine. Local standard, deep, and CI runs launch one private
same-binary worker for all unique base/target pairs under one 30-second total
deadline. The governed process group inherits Ctrl-C and cleanup semantics.
Private API and Loctree workers require an application-only argument together
with their matching environment request. Environment variables alone never
select worker execution. Parent launchers always pass the argument and refuse
nested worker launches. This matters when the library runs inside a test harness
or another executable: `current_exe()` identifies that host, not necessarily
PrView. Libtest rejects the private option before running any tests, rather than
re-entering the complete suite. Functional unit fixtures use the in-process
comparison/scan path; separate process-boundary tests append `--list` as an
independent safeguard and verify immediate argument rejection. The MCP probe
likewise uses the explicit `mcp --stdio` server invocation,
so `mcp` cannot become a libtest filter. Review subprocesses already require
application-only output-directory arguments.
Timeout, nonzero exit, or malformed JSON yields one typed unknown per exact
comparison instead of an empty scan. Artifact generation records the honest
`rust-api.fast-preset-unknown` or `rust-api.isolated-worker` stage in
`RUN.json.timings`.
`breaking_changes_view` and `public_api_diff_view` are pure deterministic
projections over the same delta. Their shared counts, IDs, confidence, evidence,
unknown reasons, and provenance therefore cannot drift through independent
re-pairing.

Production keeps the existing artifact filenames and old
`PUBLIC_API_DIFF.json` added/removed/changed rows, then adds the complete Rust
view under `rust_api_delta`. `BREAKING_CHANGES.json` is the lossless Rust view;
both Markdown files are presentations of that same data. MERGE_GATE and
`report.json` serialize the same view directly. Confirmed Removed, Changed,
Relocated, and VisibilityChanged facts use the existing `breaking_escalation`
knob; Added-only is informational. Unknown facts degrade confidence and require
review without changing policy defaults or becoming a confirmed break. When the
fast remote-only preset skips repo-backed Rust API analysis and no other public
API changes are present, the `public_api_diff` check row reports `Skipped`
rather than `Warnings`. In all cases the `public_api_diff` check row is
aggregate context retained as a dashboard note and never creates an inline SARIF
diagnostic or contributes to `findings_count`, including when the summary
contains a path or an unknown region; typed API facts and their merge-gate
escalation remain independent of this presentation.

`tests/fixtures/api_surface/phase_a_parity.json` is the deterministic,
byte-locked v3 machine ledger for all 32 W0 positive/mutant cells. Its test
executes both legacy Rust analyzers on the same normalized repo-shaped patch,
executes the repo-backed delta on the exact base/head fixture trees, and keeps
the complete structured facts rather than polarity labels: multiplicity,
namespace, cfg, contracts, before/after sides, provenance, evidence,
confidence, and unknown reasons survive serialization. Five controlled cases
byte-lock include-macro, glob-reexport, source-parse, namespace/cfg
multiplicity, and zero-fact revision provenance.

Operator-row relationships are derived from executed structured observations:
3 genuine legacy blind spots, 6 inaccurate historical-fixture transfers, and
23 current W0 fixtures that match their declared mapping. The exact six
transferred mappings use stable typed scenario IDs and one patch helper shared
by the original legacy regression test and the parity harness. Each ledger row
stores the historical scenario's expected fact kinds separately from its full
actual legacy facts, as well as the distinct current W0 legacy and repo-backed
facts. This is the deliberately bounded historical proof surface; the remaining
23 matches are derived from current W0 actual-versus-declared data. Recommended
disposition and the actual Phase B product effect remain separate operator
decision fields. Historical regressions are executed, not silently re-baselined
by the W0 ledger.

#### signal/mod.rs — re-export facade

Declares all submodules and re-exports their public API via `pub use`. Adding a
new signal module requires only two lines here: `mod new_module;` and
`pub use new_module::*;`.

#### signal/common.rs — shared types and helpers (lexer)

Types and functions used across multiple signal modules:

- `ReviewFileCategory` enum (`Code`, `Test`, `Config`, `Asset`, `I18n`, `NonCode`)
- `classify_review_file(path)` — categorizes a file path by its role
- `is_non_code_file(path)` — convenience predicate (everything except Code and Test)
- `parse_patch_new_start(line)` — extracts the new-file start line from a `@@` hunk header
- `is_identifier_byte(byte)` / `contains_token_match(haystack, needle)` — word-boundary aware substring matching
- `HOTSPOT_THRESHOLD` constant (80 lines of churn)

#### signal/checks_log.rs — filtered error/warning extraction

- `generate_checks_errors_log(dir, checks)` — produces `checks-errors.log` containing only
  error/warning lines (with +/- 2 lines of context) from failed check outputs.
  Compilation noise (`Compiling`, `Downloading`, `Updating`) is filtered out.

#### signal/breaking.rs & signal/env_requirements.rs — breaking changes & env requirements

Legacy diff scan retained only for JavaScript/TypeScript API changes and the
separate non-API environment-requirement signal across code and shell scripts:

- `BreakingRisk` enum (`High`, `Medium`, `Low`) — publicness heuristic based on file path depth and barrel/re-export file detection
- `BreakingFinding` struct with `BreakingKind` (`RemovedSymbol`, `RelocatedSymbol`, `ChangedSignature`, `NewEnvRequirement`)
- `analyze_js_ts_breaking_changes(patches)` — legacy API facts after structural JS/TS-only filtering
- `analyze_rust_env_requirements(patches)` — added-line Rust env requirements only; cannot emit Rust API facts
- `analyze_non_js_non_rust_env_requirements(patches)` — added-line env requirements for Python, shell scripts, and other code languages
- `deduplicate_env_requirements(findings)` — deduplicates `NewEnvRequirement` findings by variable name across the diff while preserving the highest risk level
- `write_breaking_changes_with_api(...)` — writes lossless Rust JSON and the compatible Markdown view

Environment-requirement semantics (`signal/env_requirements.rs`):
- A review uses the pinned target and each base revision to identify inline
  Rust tests with the pattern scanner, including parameterized test attributes.
  Compound `cfg` predicates must rule out production builds. For example,
  `all(test, unix)` requires a test build, while `any(test, unix)` can also
  include production code. A test-only field or bodyless declaration ends
  at its own boundary so the next production function stays visible.
  A hunk inside a test can begin after its attribute. An example in such
  a hunk cannot add a runtime requirement,
  and a test at the base cannot suppress a new requirement in production.
  The scanner reads from the beginning of each Rust file through the last
  requested line so a block comment or string that begins outside a hunk
  still has the right boundaries. It uses this context only when the target
  lines match the patch. Otherwise the scan keeps the patch evidence.
  Block comments and multiline literals at either revision cannot establish
  a production read. Explicit text markers are tracked separately.
  Coverage, API analysis and the exported patch retain the original lines.
- Only genuinely required new env variables are flagged (e.g. `std::env::var("FOO").expect(...)` / `.unwrap()` / `?`, `os.environ["FOO"]`, `${FOO:?...}`, unguarded `process.env.FOO` without fallback or conditional check, or explicit `REQUIRED_ENV` / standalone `.env` markers).
- Optional or conditionally guarded env accesses (`if let Ok(...) = env::var(...)`, `env::var_os(...)`, `.ok()`, `.unwrap_or*`, `os.environ.get(...)`, `os.getenv(...)`, `if [ -n "${VAR:-}" ]`, `process.env.VAR ?? ...`, `if (process.env.VAR)`, early-return guards without error/throw, and check-then-read blocks such as `GITHUB_STEP_SUMMARY`) are ignored and do not trigger breaking escalation.
- Repeated references to the same variable across lines, hunks, files, or languages are deduplicated to a single `NewEnvRequirement` finding.
- A Rust read bound to a local (`let value = std::env::var("FOO");`) is required only if that binding is unwrapped (`value.unwrap()` / `value.expect(...)`) while it is still in scope: the walk stops when the enclosing block closes, when the name is rebound or reassigned, and when the result is first consumed another way (`unwrap_or*`, `.ok()`, `?`, `match`, `if let`, a move into a call). The base-revision scan reads the same rule, so an unwrap of another function's `value` neither reports a requirement nor hides one at the base. The walk reads code through the shared `SourceScanner` (literals and comments dropped, carried across lines, walked by char), a rebinding lets the rest of its own statement read the old binding (`let token = token.expect(...)` is required), and a pattern that moves nothing (`Err(ref e)`, `Err(_)`) does not consume the result.

Production Rust public symbols no longer enter this diff-only API analyzer.
JS/TS `export` removals/signature changes remain here. Rust env requirements are
preserved by a dedicated parser because they are not API surface facts. Only
code files are scanned (not tests, config, docs). The shared patch boundary is
side-aware for renames: JS/TS→JS/TS keeps both sides, Rust→JS/TS keeps only the
added JS/TS side, JS/TS→Rust keeps only the removed JS/TS side, and a non-JS
pair is discarded. Quoted Git paths are decoded structurally before the
normalized legacy header is emitted. The decoded `diff --git` paths own section
identity: `---`/`+++` markers must match them exactly, `/dev/null` requires the
corresponding new/deleted-file mode, and a hunk without both markers is
discarded fail-closed. Marker-free metadata-only rename/copy and mode-only
add/delete sections remain valid.

Remove + re-add pairing (applies to every `pub` symbol kind above, not just
functions): when a declaration is removed and re-added for the same name and
kind, an identical declaration line is a diff artifact and yields no finding,
while a changed one yields a single `ChangedSignature` — never a removal plus a
silent re-addition. A re-add in a *different* file is a module move and becomes
`RelocatedSymbol`, which is reported but deliberately excluded from breaking
escalation.

JS/TS `export` lines pair the same way, after the patch is read
(`pair_js_ts_exports`). Every removed export line used to be a
`RemovedSymbol`, so a formatter rewriting an unchanged export (an arrow
function's `=> {` block body turned into an `=>` expression body, as in the
vbl-190 review) reported it removed. `common::js_ts_export` gives each line the
binding importers use (the declared name or `default`), whether it lives in
TypeScript's type namespace (`interface`, `type`), and a comparison form with
formatting, comments and implementation removed: an arrow function up to its
`=>` (a later declarator of the same binding, `f = (x) => x, legacy = 1`,
stays, its own arrow body dropped the same way). The arrow is looked for only
in a declarator's initializer (`common::js_initializers`): its name and type
annotation come before its `=`, and there `<` and `>` bracket type parameters,
so neither a type parameter's default (`: <T = unknown>(x: T) => R = …`) nor a
function type in a later declarator's annotation (`a = 1, b: () => R = f`) is
taken for an initializer or its arrow body. The form also drops the body a
`function` opens or holds, `;` after it or not (a comment may stand on either
side of that `;`), when that `{` follows the parameter list or a finished
return type (a `{` after `:`, `=>`, `|` opens a return-type literal, which
stays); a one-line class's method and static-block implementations while its
member declarations stay; only the `{` from a class body continued below; and
parentheses that group an initializer whole (`= ((x) => x)`;
a comma expression `(a, b)` and a called group `((x) => x)(1)` keep theirs).
An arrow in a conditional's branch
(`c ? (x) => 1 : (y) => 2`) is no body to cut at, since the other branch
follows it, so that line compares whole. The form is built from a line lexer
(`common::js_lex`) that reads string, template and regular-expression literals
as opaque units (a template's `${…}` is lexed as code, so a template nested in
it is part of the outer one) and `//` / `/* */` comments as whitespace. A `/`
is a division only after an operand: a name that is not a keyword such as
`return` or `default` (or is one read as a property, `mod.default`), a
literal, a closing `)` (unless it closes an `if`, `while`, `for` or `with`
condition, after which a regular expression starts), `]`, a `}` that closes
an object literal or function-expression body rather than a statement block
(`common::js_closes_block`: a block's `{` follows a `)`, except when those
parentheses belong to a `function` expression in expression position, or follows `;`, `{`,
`}`, `else`, `do`, `try`, `finally` or a name that is no expression keyword;
therefore `if (x) {} /[{]/` starts a regular expression while `= {} / 2`,
`return {} / 2` and `= function () {} / 2` divide), a postfix `++` or `--`, or
TypeScript's non-null `!`.
Whitespace survives only where the characters on both sides would join into
another token (`+ +`, `= >`, `/ /`, but not `+ -`). Where the file may write
JSX (any JavaScript file, and `.tsx`), each JSX element is one opaque unit too
(`common::opaque_js_jsx`): a `<` where an operand starts (on a binding line,
inside an initializer), followed by a tag name or a fragment's `>`, and not a
generic arrow's `<T,>`, `<T extends U>` or `<T = U>`. A bounded reader
(`common::jsx_element_end`) follows the element's attributes, its `{…}`
expressions (nested JSX included), its children and its closing tag, and the
unit ends where the element closes, so a later declarator or the `}` that ends
a one-line body stays visible. An element still open at the end of the line
runs to it. JSX the reader cannot follow (a bare `>` or `}` in its text) keeps
the whole line uncut: noise, never a hidden change. JSX text such as a URL's
`//` is then no comment, and the unit never equals a string literal of the
same text. A removal pairs with an addition in
the same file with the same name and namespace, equal forms first. Equal forms
report nothing; different forms are checked by `signal::ts_api` using
`oxc_parser` AST analysis over reconstructed single-line and multi-line export
headers (including context-started multi-line headers modified inside their
parameter list) plus same-file/same-patch `interface` and object `type`
definitions. Backwards-compatible extensions (appended optional/defaulted
parameters, defaulted or optional destructured component `Props` fields,
equivalent arrow ↔ async arrow ↔ `export async function` refactors with
identical `Promise<...>` return contract, and optional-only additions to
exported object types) are suppressed from `BREAKING_CHANGES`, while real
breaking changes (required parameters/props, parameter removals/reorderings,
type/return-type changes, sync↔async without `Promise<...>`, overloads, and
ambient `declare` signatures) emit `ChangedSignature`. Re-exports without
a single identity remain additions or removals whether whitespace or comment
trivia follows the `export` keyword or the list/star follows it directly.

Each side of a section has its own file (`common::LegacyPatchSides`): removed
lines take the `--- a/…` path and added lines the `+++ b/…` path read before
the first hunk, so a modified rename's old-module export is a removal there and
not paired away by the new path the normalized `diff --git` header carries. A
copy section (`copy from` in its header, which the JS/TS filter keeps) is
different: its source still exists, and a removed line only says how the copy
differs from it, so both analyzers skip a copy's old side. libgit2 prints
`copy from` only for an unchanged copy; the patch printers
(`git::push_patch_line`) add it, quoted as Git quotes it, for every copy, as
Git does. Both analyzers collect the same export lines
(`common::is_js_ts_export_line`: a line opening with the `export` keyword and a
declaration, list, star or assignment, or any other spelling
`common::js_ts_export` reads as a declaration), so the public API diff
pairs every form the reader recognizes (`export async function`,
`export declare`, `export abstract class`, `export let`/`var`), not only the
forms its own prefix list names. A line with no single name
(`export { a } from`, `export *`, `export =`), an export moved to another
file, and an export written indented (`common::js_ts_export_is_nested`) stay a
`RemovedSymbol`, and a removal (or an addition) in the public API diff: an
indented export
is a member of a `namespace` or ambient `module` block whose name the line
does not show, and moving it between blocks breaks consumers of the old
qualified name. An unindented member of such a block still pairs; that is the
bound of the line heuristic.

The old Rust limitation below is historical only: a diff-only scanner could not
see an enum variant, trait method, or public struct field removed beneath an
unchanged item opener. Production Rust now reads both exact repository trees,
so those contracts participate in `ApiDelta`. The bounded declaration-line
logic that follows remains relevant only to the retained JS/TS legacy backend
and test-only historical compatibility fixtures.

Declarations are compared on their FULL text, continuation lines joined, up to
`MAX_DECL_CONTINUATION_LINES` (32) — a runaway bound for static bodies and
generated data tables, not a display width. The bound used to be eight lines,
which cut inside the real distribution of `pub` signatures: two long
declarations agreeing on their opener and first eight lines finalized to the
same truncated text and paired as an unchanged re-add, so a parameter, bound or
return type changed below the cut produced no finding at all.

A hunk interleaves two texts, and the accumulators reconstruct both: the before
side is context ∪ removed lines, the after side is context ∪ added lines. So a
`-` line never touches the added accumulator, a `+` line never touches the
removed one, and a context line EXTENDS whichever side still has a declaration
open. Ending both accumulators at the first line from the other side truncated
every declaration a patch edits in place — `pub fn f(` and a shared `x: u8,`
followed by `-old: u16,` / `+new: u32,` finalized to two identical openers,
paired as an unchanged re-add, and the parameter change was reported nowhere.
Context lines only ever CONTINUE a declaration; a `pub` item that first appears
on one is unchanged by the patch and must not open an accumulator, which keeps
the reconstruction inside the hunk that emitted it. The bound is unchanged:
`MAX_DECL_CONTINUATION_LINES` still caps growth, and a hunk header or a new file
still finalizes both sides.

Where a declaration ENDS is decided on a separate, comment-resolved view of the
same lines, fed through the pending declaration's own `SourceScanner` one
physical line at a time. The joined text has no line breaks, so scanning it as a
whole let a `//` on any continuation line comment out every line appended after
it: the closing `)` and the body `{` were never seen and the accumulator ran on
into the body, so a body-only rewrite came out as a phantom `ChangedSignature`.
Feeding line by line ends a `//` where it really ends while the scanner still
carries an open literal or `/* … */` across the continuation lines.

`BREAKING_CHANGES.md` renders those declarations into markdown tables, so every
cell carrying source text has its `|` escaped as `\|`. Rust states bitwise or,
patterns and closures with that character, and a declaration like
`pub const MASK: u32 = READ | WRITE;` written verbatim opened new columns —
the row rendered as garbage exactly where the declaration was interesting.
GitHub's table parser splits on unescaped pipes before any inline markup runs,
so a code span is no protection. The span itself is fenced by a backtick run
LONGER than any inside the cell, because a declaration may state a backtick of
its own — `pub const TEMPLATE: &str = r#"`value`"#;` — and a single-backtick
span ends at the first interior one, leaving the rest of the declaration to
render as prose. When the content itself begins or ends with a backtick the
fence carries one space of padding, which CommonMark strips back off.

Display text and comparison identity are separate. `BREAKING_CHANGES.md` and a
`ChangedSignature` show the declaration verbatim, comments included, because a
reader shown a change should see the source as written; pairing COMPARES a
comment-free view of the same lines. A comment inside a declaration is not part
of the API, and rewording one used to come out as a `ChangedSignature` — a
breaking-change claim about text no consumer can observe. That view keeps string
and char literals verbatim: a literal is code, so `pub const GREETING: &str =
"hello";` and the same line ending `"bye";` must stay different declarations.
`SourceScanner` therefore offers both resolutions — `code_only` for the
delimiter trackers, which want a brace inside a string silenced, and
`code_with_literals` for callers comparing source.

The identity keeps a physical line break only where the break is part of the
value — that is, where the previous line left a string literal open. A literal
spanning two physical lines otherwise compared equal to the same literal
rewritten with a space in it, and a changed public constant paired away as an
unchanged re-add. Everywhere else the break is layout and the lines are joined
with a space: keeping it there made `pub type Alias =` followed by `u32;` a
different declaration from `pub type Alias = u32;`, so a purely cosmetic reflow
was reported as a `ChangedSignature` whose "before" and "after" were the same
string. By the same rule a line contributing no code is dropped from the
identity — a comment-only line says nothing about the API — unless a literal is
open, where a blank line is a blank line in the value.

Whitespace at a line's edges follows the same rule, one edge at a time: the
leading edge is kept when the PREVIOUS line left a literal open, the trailing
edge when THIS line does. Lines reached the accumulator already trimmed, so
re-indenting the inside of a multi-line public constant produced two identical
identities and the changed value paired away as an unchanged re-add. Trimming
neither edge would be worse in the other direction — every reflow would become a
phantom `ChangedSignature`, and a trailing comment's leading gap would make `a:
u8, // x` a different declaration from `a: u8,// y`. The per-edge rule keeps
whitespace only where a literal is open across it, which is exactly where it is
part of the value: measured over the local crates.io registry, of 200,553
multi-line public declarations only 640 continuation lines sit at a literal edge
at all, and 272 of those carry edge whitespace the old view dropped. No
formatter re-indents inside a string literal, because that changes the program.

A declaration ends at a `;` or a body `{` outside its brackets. Square brackets
count for the same reason parentheses do: an array type states its length with a
`;`, as in `pub const TABLE: [u8; 2] = [`, and reading that as the terminator
finalized both diff sides at their identical opener — the changed values below
produced no finding at all. Measured over the local crates.io registry, 719
public `const`/`static` declarations in 126 crates open a multi-line initializer
on a line whose type carries such a `;`.

A `{` in type position is not that body brace. `pub type Alias = Buffer<{` opens
a const argument, and finalizing there truncated both diff sides to the same
prefix, so a changed const expression below — a different public type — paired
away as an unchanged re-add. The scanner tracks the generic argument list
itself, so a const argument that is not the first one — `Buffer<u8, {`, where
the brace follows a comma — is recognized as well; a const generic is rarely the
leading argument, which made that the common half of the construct. `<` opens a
list only directly after an identifier, a closing `>`, or a `:`, `->` never
closes one, and `<<` is consumed whole, because `<` is also the shift operator
and the 4,666 public `const`/`static` declarations in the local registry that
state a shift on their own line must still terminate at their `;`. Measured over
that registry (59,946 files, 2,025 crates, 4,354,142 public declaration lines),
argument-list tracking and the narrower `<{` sequence rule it replaced judge zero
lines differently.

The `:` in that rule admits the TURBOFISH spelling of the same construct.
`pub fn run() -> Buffer::<{` is a valid return type — rustc accepts `Type::<…>`
in type position without a warning — but its `<` follows a `:`, so the list went
uncounted, the const block's `{` read as the item's body opener, and both diff
sides finalized at that identical prefix. They paired as an unchanged re-add and
a changed const argument, which is a changed public return type, was reported
nowhere: the direction that HIDES a break. Only `:` joins the openers, never
whitespace, so a comparison is still not a list. The widening is verdict-neutral
where it is not needed: `::<` appears on 557 public declaration lines in the
registry and a `:` immediately before a `<` on exactly one — inside a string
literal, which the code-only view never shows this scanner — and running both
rules over all 4,334,018 public declaration lines produces zero disagreements,
because a turbofish that closes on its own line (`size_of::<T>()`) nets to the
same depth counted or ignored. What changes is the list left OPEN at end of line,
which the accumulator carries into the next one; two public declarations in the
registry wrap a turbofish that way today.

INSIDE that const argument the same characters are operators, so the generic
depth is frozen there. `pub fn run() -> Buffer<{ 1 < 2 }> {` counted the
comparison as another opener, the argument list's own `>` closed only that
phantom level, and the depth was still above zero at the item's real body brace
— which therefore read as a further const argument and swallowed the body,
turning a body-only rewrite into a phantom `ChangedSignature`. Freezing costs
nothing, because whatever a const block states about generics is balanced
against itself: a turbofish (`{ size_of::<u32>() }`) and a qualified path
(`Uint<{ <Self>::LIMBS / 2 }>`, the shape crypto-bigint carries) close what they
open. Those are also the only shapes the corpus holds — across 58,614 files,
61 declaration or field lines put a const argument's braces around a `<` or `>`,
43 of them a turbofish and 18 a qualified path or a shift, and none a bare
comparison. The previous rule survived all of them by cancellation, the block's
stray `>` closing the outer list and the outer list's `>` then finding nothing
left; the freeze reaches the same verdict by construction instead.

Nor is the `{` of an initializer that body brace. After a top-level `=` the item
states a VALUE and runs to its `;`, so `pub const LIMIT: usize = {` and
`pub const ZERO: Self = Self {` open an initializer, not an item body — and a
`;` inside it terminates a statement, not the declaration. Finalizing at that
brace truncated both diff sides to their identical first line, they paired as an
unchanged re-add, and a changed expression inside the block produced no finding.
Only a TOP-LEVEL `=` counts: inside a generic argument list one states a default
(`struct Foo<const N: usize = 4>`) or an associated type
(`impl Iterator<Item = u8>`), and both are followed by a body brace that must
still end the declaration; `==`, `=>` and the compound assignments are excluded
too. This is the widest of the brace rules by frequency — measured over the
local registry (58,586 files, 1,960 crates, 4,334,320 public declaration lines),
2,465 lines change verdict, every sampled one a public constant whose
initializer is a struct literal or block spanning several lines. What such a
declaration accumulates is still bounded by `MAX_DECL_CONTINUATION_LINES`.

Inline module names keep their raw-identifier prefix. `mod r#type` and
`mod r#match` were both recorded as `r`, so two namespaces looked like one and a
removal from the first was cancelled by an unrelated addition in the second.

Pairing is scoped: two declarations pair only when their declaration site and
their `#[cfg(…)]` guard may be the same. The site is the inline `mod` path AND
the `impl` owner, tracked on one stack because they answer one question — which
namespace does this item belong to? An associated `pub const VALUE` moving from
`impl A` to `impl B` in the same file used to be an exact pairing on file, kind,
name and text, with an empty scope on both sides, so `A::VALUE` disappeared from
the report along with the removal. The owner is recorded as TEXT — everything
before the body brace, whitespace collapsed — and nothing about it is parsed.
The asymmetry is the whole rule: two KNOWN and different owners never pair, but
an owner the hunk did not show stays unknown and pairs with anything, which is
the accepted limit for an unseen opener and is not narrowed here. Over 211
commits of this repository the reports are identical with and without the owner;
over 708 crates.io release pairs removals move 30,555 → 30,694 and signature
changes 53,938 → 53,805, so the change mostly reclassifies a real owner change
from "signature changed" to "`A::x` removed". Its limit is the mirror of the
`cfg` one: the same owner written with a different path qualifier reads as two
(40 of 2,784 blocked pairings, all in one crate), and resolving that would mean
parsing types. The guard tracker resolves comments away
before it reads anything, with one per-side scanner reset with the guard, so a
block comment is not syntax on either count: `/** … */` standing between the
`cfg` and the item it guards no longer reads as a new item and clears the guard,
and `/* ))) */` inside a wrapped predicate no longer balances the attribute
early. The guard TEXT keeps literals, because `#[cfg(feature = "a")]` and
`#[cfg(feature = "b")]` are different gates and a literal-dropping view would
make them one; the DELIMITER COUNT drops them, from a second scanner walking the
same lines in step. Counting a literal's brackets as syntax broke the tracker
both ways. A `)` typed inside a multi-line `#[doc = r#"…"#]` balanced the
attribute early, and the literal's remaining lines then read as ordinary items
and cleared the pending `cfg`. The reverse cost more: the counter carried its
literal state per LINE, so a literal opened earlier was forgotten and its own
closing quote read as an opener — `#[must_use = "… \` continued onto the next
line swallowed the `]` after `…"`, the attribute never closed, and everything
below it, the real `#[cfg(…)]` included, was absorbed as continuation. Measured
over the local crates.io registry, of 237,368 `cfg`-guarded attribute runs
reaching a public declaration, 8,793 wrap across lines, 90 carry a literal
spanning the break, 13 of those a raw string, and 9 balanced wrongly under the
per-line state — all 9 of the line-continuation shape, in `rustix` and
`wit-bindgen`.

Spacing follows the same split. Whitespace outside the literals is formatting —
`#[cfg(feature="a")]`, `#[cfg(feature = "a")]` and the same predicate wrapped
across four lines are ONE guard, and reading them as three would report removals
that never happened. Whitespace inside a literal is value: `--cfg 'api="a b"'`
and `--cfg 'api="ab"'` are different configurations, so the two attributes are
different gates. The tracker stripped it from the whole attribute text, literals
included, which made those two one guard and paired a struct that really left
one configuration with its re-add under another. The strip is now the scanner's
own dense view, so it cannot reach inside a value while normalizing layout.
This one is a fix by construction rather than by frequency: of 524,530 gating
attributes in the local registry only 3 carry whitespace inside a value literal,
and none of them collide. Both directions still cost what they always did, and
the hiding one is not worth leaving open for a one-line rule.

Those were three findings of one shape — a delimiter, a space, a line break —
so the rule is stated once as an INVARIANT rather than patched a fourth time:
**bytes inside a literal traverse the whole attribute pipeline verbatim.** It
holds by enumeration, not by testing shapes, because the pipeline alters text in
exactly two places and both defer to the same `ScanState`. The delimiter count
runs on `code_only`, a view with no literal bytes in it at all, so trimming or
counting there cannot reach a value. The guard text runs on
`code_with_literals_dense`, whose only subtractive rule sits in the one `scan`
arm reached solely outside every literal and comment; each literal is emitted as
an unmodified slice. Everything downstream — `gates_the_item`, the sort, the
dedup, `cfgs_may_pair` — compares whole strings and transforms nothing. So the
line's raw bytes now reach the tracker (trimming at the caller ate a
continuation's indentation before it could be asked whether it was inside a
value), no `.trim()` survives inside the tracker (after the dense view there is
no whitespace left outside a literal, so a trim there could only eat value), and
the physical break is joined with a `\n` exactly when the previous line left a
literal open — gluing it unconditionally made `#[cfg(api = "a\nb")]` the same
guard as `#[cfg(api = "ab")]`. Measured like its siblings and just as rare: of
568,128 `cfg` attributes in the local registry, 4 carry a literal spanning a line
break, 2 of them gate an item, and none collide.

The guard is the WHOLE conjunction of
the attributes stacked above the declaration, sorted — `#[cfg(unix)]
#[cfg(feature = "x")]` and `#[cfg(windows)] #[cfg(feature = "x")]` are different
guards, while reordering the same two is not. An unseen scope or guard is
`None`, which pairs with anything: the diff may simply not have re-emitted the
context line on that side.

An attribute is read to its balanced close, not to the end of its first line. A
predicate wrapped as `#[cfg(any(` + feature lines + `))]` is one guard, equal to
its single-line spelling — whitespace and line breaks are formatting, not a
different gate. Reading only the opener left the continuation line looking like a
new item, which cleared the guard and let a declaration that really disappeared
for one configuration pair with its re-add under another. Any other wrapped
attribute (`#[derive(…)]`) is carried the same way so it cannot take the `cfg`
above it down with it; an attribute that never closes within
`MAX_ATTRIBUTE_CONTINUATION_LINES` falls back to the tolerant `None`.

`cfg_attr` counts as a guard exactly when it applies a `cfg`:
`#[cfg_attr(feature = "a", cfg(unix))]` gates the item as surely as `#[cfg(unix)]`
does, so it joins the conjunction, while `#[cfg_attr(unix, derive(Debug))]` decides
an attribute ON the item and stays out — inventing a gate there would split an
ordinary re-add into a phantom removal. The two families separate cleanly on the
whitespace-stripped substring `,cfg(`: of the 44,562 `cfg_attr` attributes in the
local crates.io registry, 189 apply a `cfg` (12 crates, the `portable-atomic`
idiom) and none of them carry that substring inside a string literal.

Reordering operands INSIDE one predicate is an accepted limit. Stacked
attributes are sorted, so `#[cfg(unix)] #[cfg(feature = "x")]` pairs either way
round, but `#[cfg(any(unix, windows))]` rewritten as `#[cfg(any(windows, unix))]`
is compared as text, does not pair, and reports a phantom `RemovedSymbol` under
an untouched declaration. Normalizing it means canonicalizing arbitrarily nested
predicates — a `cfg` parser — and the measurement says the parser would not earn
its risk. Across 708 consecutive-version pairs in the local registry, whole
releases and so far wider than any diff this scanner reads, 32 `cfg` attributes
were reordered at all, in 2 crates; across the 393 patch-level bumps among them,
the closest available proxy for a PR-sized change, zero. Of the 32, only 6 are
reachable by sorting an attribute's direct operands: the dominant real shape is
`not(any(a, b, c))`, with the reorder one level down. A bounded sort would close
a fifth of an already absent class while looking complete, which is worse than a
limit written down — and the error direction here is the tolerable one, a
phantom removal being visible in review rather than a real removal pairing away
in silence.

Both the module path and the perf tracker's test-context scope are counted over
CODE only, via the shared scanner in `src/rust_source.rs`. It resolves comments
and literals in ONE pass — `"http://x"` is a string and `format!("{}/*.{}")` is
a glob, not a comment — and carries an open `/* … */` **or an open string
literal** across lines, so a brace inside a multi-line template or JSON fixture
never reaches a delimiter tracker as syntax. Every raw form is recognized —
`r`, `br` and `cr`, with any hash count — because an unrecognized raw opener is
worse than an unknown token: its body is then read as code, and the first
interior `"` opens a phantom literal. That state is per side and per hunk: a
hunk boundary is where contiguity ends, and every consumer resets there.

What OPENS that context has to be provable, not merely suggestive. The marker
set is an exact `#[cfg(test)]`, a `#[cfg(all(…))]` with `test` among its
operands — which cannot hold unless `test` does — `#[test]` / `#[tokio::test]` /
`#[rstest]`, and
`mod tests`. Reading the bare token `test` anywhere inside a `cfg` predicate
instead made `#[cfg(not(test))]` — code compiled into every build EXCEPT the
test one — open test context and silently drop the production hits beneath it,
and did the same for `#[cfg(any(test, feature = "bench"))]`, which compiles
outside the test build whenever the feature is on, and for
`#[cfg(feature = "__internal-test")]`, a feature that merely has `test` in its
name. Measured over the local registry (58,586 files): of the 11,030 attributes
the old pattern read as test context, 83.62% are exactly `cfg(test)` and 6.76%
are `all(…, test, …)`; the remaining 9.62% are the ones it got wrong. `all` is
commutative, so the operand's position carries no meaning and reading only the
first one made `all(feature = "bench", test)` production while
`all(test, feature = "bench")` was test context; accepting it anywhere adds 72
attributes over that registry and removes none. The operand must be a DIRECT
one, so nothing before it may open a nested predicate — `all(not(test), …)`
proves the opposite of itself and `all(any(test, …), …)` proves nothing. That
also drops `all(not(windows), test)`, an under-detection kept deliberately
rather than growing a paren-matching parser. Everything
unproven is production, because the two errors are not symmetrical — an
unrecognized test context costs one extra finding a reader can dismiss, while a
claimed one that does not hold deletes a production finding nobody ever sees.

The pattern describes a complete `#[…]`, so it is matched against a complete
one. Attributes wrap — rustfmt breaks a long predicate over several lines — and
running the pattern per physical line meant a wrapped
`#[cfg(all(` / `feature = "bench",` / `test` / `))]` matched on no line at all,
leaving a test-only item read as production. An `AttributeAccumulator` joins the
lines of one attribute and matches once, on the line that closes it, counting
brackets on the same comment- and literal-resolved view the rest of the scan
uses so a `]` inside a string or a trailing comment cannot close it early. It
only ever CONTINUES: a wrapped attribute is bounded by
`MAX_ATTRIBUTE_CONTINUATION_LINES` (8), and one that never closes is dropped
rather than allowed to swallow the rest of the hunk — nothing was proven, and an
unproven gate is production. The shape is rare: 10 occurrences over the same
58,614-file registry, all of them genuine `all(test, …)` gates. It is a P2
because its error direction is the mild one — a phantom finding a reader can
dismiss, not a muted production hit.

An attribute's brackets are its own, and the brace scan skips them by tracking
attribute depth per character. `#[rstest]` stacked with
`#[case(Case { id: 1 })]` carries braces that belong to the attribute, never to
the annotated item, and letting them through made the `{` a body opener whose
`}` closed the test context on the same line — the test function below then read
as production. The plain shape survived by luck, because the attribute's `[` and
`(` hold `sig_depth` above zero; two clamping `>` comparisons
(`#[case(1 > 0, 2 > 1, Case { id: 1 })]`) drive it back to zero first and the
brace lands where the opener is accepted. Skipping the attribute outright
removes the class instead of the one shape that reaches it. This is separate
from the line-level `AttributeAccumulator` above and deliberately so: that one
answers "is this LINE part of an unterminated attribute" for the marker match,
while the brace scan needs "is this CHARACTER inside one". The depth persists
across lines, since attributes wrap; literals are already resolved away, so a
`]` inside a string cannot close one early.

The perf tracker's test context closes two ways, because not every test item has
a body. One that opens a brace closes when that brace balances again; one that
does not — `#[cfg(test)] mod tests;`, `#[cfg(test)] use crate::helper;` — closes
at the `;` ending the item the marker annotates. Waiting for a brace that never
comes left the context open for the rest of the hunk, and every production loop
and query below it was recorded as test-only and dropped from the signal.

Which brace opens that body is decided against the signature's bracket nesting,
not by taking the first `{`. A brace in type or pattern position —
`fn run() -> Buffer<{ LIMIT }>`, or the extractor idiom
`fn handler(Parameters(Req { field }): Parameters<Req>)` — balances before any
body exists, so reading it as the opener made the very next line look like the
item closing again: the context ended at the signature and the whole test body
was classified as production. Inside a signature `<` is reliably a generic
opener — but only where one can be: a `<` counts as opening a generic when it
FOLLOWS what it parameterises (`Buffer<`, `Vec<`, `fn f<`, `::<`), and a `<`
after whitespace is a comparison. `->` is excluded so a return arrow is not read
as a closing angle bracket; closers stay unconditional and the depth is clamped
at zero, so a `<` this rule misjudges — like a hunk starting mid-signature — can
only end the context early, never hold it open and mute production code.
Measured over the local crates.io registry: of 1,697,077 `fn` signatures, 1,191
carry a brace in that position and 715 place the body opener on a later line —
the shape that actually breaks the tracker — 59 of them test-annotated.

Spacing is where that rule stops being a boundary, so the boundary is drawn
around it: signature tracking is FROZEN inside a brace opened within those
brackets. A const argument holds an expression (`Buffer<{ 1 < 2 }>`) and a
destructured parameter holds a pattern, and in both `<` and `>` are operators.
The spacing heuristic reads the spaced spelling correctly and the compact
`Buffer<{1<2}>` — the same type, formatted without spaces — wrongly, because `<`
after a digit is indistinguishable from `<` after an identifier. Counting that
comparison left the depth stuck above zero, the real body brace read as another
type-level brace, and the context never closed, muting every production hit
after the test — the direction that HIDES work. Freezing costs nothing, because
what such a brace states about generics closes what it opens. Measured over the
same registry, of the 618 `fn` signatures whose brackets hold a brace, 6 put a
`<` or `>` inside it, all of them the qualified path
`Uint<{ <Self>::LIMBS / 2 }>` as crypto-bigint writes it, and none the compact
comparison. Those 6 reached the right verdict before only through the clamp —
the path's `>` closed the outer list, and the outer list's own `>` was then
clamped away — and now reach it by construction.

The item's own top-level `=` is the second such boundary, and by frequency the
larger one. After it the item states a VALUE, so both angle characters are
operators, and tracking is frozen for the rest of the item. A body-less item ends
at its `;` — the close that tests whether the signature's brackets are balanced —
so a counted comparison there could not be undone by anything: the context stayed
open and every production hit below the test was recorded as test-only, which
over-detects test context and HIDES work. `#[cfg(test)] const ENABLED: bool =
1<2;` is the reported shape, but the corpus idiom is the compact SHIFT, because
this tracker (unlike the declaration scanner) has no rule consuming `<<` whole.
Measured over the local registry on the same code-only view the tracker reads,
excluding lines with lifetimes, which this model cannot lex: of 2,206,540
single-line `const`/`static`/`type` declarations ending at their own `;`, 1,069
left the bracket depth stuck open under the old rule — dominated by
`const Reverse = 1<<8;` as objc2 generates its bitflags — and 64 still do. Those
64 are not a residual bug but the protection working: an array type wrapping to
the next line (`pub static X: [[u16; N];`) must hold its depth open so that `;`
is not mistaken for the end of the item.

#### Evidence scope and previous-run provenance

Report/gate schema 3.2 adds descriptions without changing decision semantics.
`checks::security_scope` uses the dispatcher's actual eligibility for preflight,
then projects recorded results/skips without re-probing PATH after execution.
Requested mode, cached evidence, fresh execution, runtime skips and errors stay
separate. The public CLI JSON and regression Rust structs keep their shapes.

`artifacts::evidence_scope` describes source/test-change matching, counts weak
associations and explains Loctree whole-repository scope and net count deltas
(`finding_identities_compared: false`, not a set-identity comparison). When a
measured baseline comparison reports `regression_detected: false` (net
improvement or no count increase), `heuristics_loctree` emits `passed`/`PASS`
and records the uncompared-identities note explicitly instead of flagging a
warning; measured metric regressions (`regression_detected: true`) and
uncompared runs with dead exports or cycles still warn. The same pure projections
feed gate/report/RUN, `heuristics_loctree.result.json`, and narrative warnings.

`artifacts::history` loads the previous metric and its report path/run ID once;
its original review-range and run-freshness metadata travel to report/RUN under
`regression.tests.coverage_comparison`. Legacy ratio/delta fields still describe
a previous-run trend. They never become measurements of the PR base commit.
Missing historical metadata stays unknown. The source/test matching ratio formula and
its thresholds are unchanged; `measured` retains its legacy availability meaning
and `execution_coverage_measured:false` states the narrower evidence explicitly.

`regression::tests::analyze` separates two signals. `low_test_match_detected`
describes the current change only: fewer than 40% of its changed code files have
a matching test change, or more than ten untested files below 50%. It needs no
previous run. `coverage_regression_detected` is historical and requires a
comparable previous run: the previous `report.json` must carry the same
`regression.tests.metric_fingerprint` (`COVERAGE_METRIC_FINGERPRINT`, the
definition of the test-file classifier and the matching; bumped when either
changes, independent of the generator SHA and of the review range). The current
`source_test_change_match/runner-binding-v16` definition retains the v15
JS/TS rules. It accounts for runner aliases, argument reassignment, interpreter
options and Rust attribute boundaries. Earlier packs can contain different
matches at the same commit, so `--update` also verifies the fingerprint.

A changed Rust source is paired at `High` with
a changed test file it declares as one of its own out-of-line modules — `mod
name;` or `#[path = "file.rs"] mod name;` at the file's top level (not inside an
inline module, a comment or a string), resolved as rustc resolves them — before
any filename or import guess, because the declaration is the compiler's own
link. A file name that merely looks like a test is not enough: the declaration
must be `#[cfg(test)]` or the declared file must hold a `#[test]`. Declarations
are read on the code the shared `SourceScanner` resolves, literal spans
included: text inside a string carried across lines, a raw string with any
number of hashes, a byte string or a char literal (`'{'`) is neither a
declaration nor a brace, a lifetime stays code, and a `#[path]` that climbs
above the repository root names no file. Documentation and other attribute
contents and macro invocation arguments stay outside the declaration matcher.
Direct path attributes support
ordinary and raw string literals. Ambiguous escaped paths stay unresolved.

A `Medium` script pair requires run evidence. The statement spelling the
path, a statement using the variable it was assigned to, or a helper defined
in the test must start a process or load a module (`subprocess`, `os.system`,
`exec*`, `spec_from_file_location`, `run_path`, …); in a shell test the path
must be the command word or the script handed to an interpreter. A path the
test only names or checks (`assert … in listed`, `.exists()`, `[ -x … ]`) is
`Low`. Only command position counts — the first argv item, the script after
an interpreter, the first argument of a runner call or test helper (including
`subprocess.run(HOOK)`, `subprocess.run(str(HOOK), shell=True)` and the other
`subprocess.<call>(…)` forms, read since v14) — so
`subprocess.run(["git", "add", path])` does not run the script. One rule
reads every form outward from the path: a list or tuple is an argv only as the
first positional argument or `args=` of a runner (`assert run([...]) ==
["scripts/deploy.sh"]` runs nothing), a by-path loader loads only its file-path
argument (`run_path(path, run_name=…)`, `spec_from_file_location(name,
location)`), and a variable counts only through the binding its read sees — a
reassignment, a parameter, a loop variable or a same-named local stops an
earlier value, a nested function sees its enclosing function's binding, and a
function reading a module-level name sees the module's last one. Names
imported from `subprocess` count only if they start a process
(`CompletedProcess` does not). Aliases retain the original call's argument
roles. Writes to command list items or class attributes invalidate a prior
path. A shell variable runs only through the assignment its read sees.
A class attribute read through
`self.`/`cls.` (in the enclosing class) or `ClassName.` (in that class), a path method (`resolve()`, `as_posix()`) and the body of a
one-line function count as reads. Calls through module aliases retain their
original signatures. A helper argument counts only when the corresponding
parameter reaches a command or loader position without an intervening
write to the command list. A local helper may name this parameter
`executable`. Only a process API interprets that keyword as a program
override. Passing a script to
`shellcheck` or ignoring the argument gives no execution evidence.
An interpreter flag that does not run its argument
(`bash -n`, `python -m`/`-c`) leaves the path data. Shell tests go through one
pre-scan that carries quotes, command and arithmetic substitutions and
heredocs across lines. A heredoc body is data unless it feeds a shell
that executes it (`bash <<EOF` executes it, `bash -n <<EOF` checks syntax).
A shell function reads the assignments made by each
caller. Each coverage computation parses the changed Python and shell tests
once per path when script matching is first needed. It reuses the parsed
literals across source files and resolves each path against the individual
source, preserving diff order for ties. Since v15 the
command text written before the path inside that argument counts too: only
nothing or a known interpreter with flags (`"bash " + str(HOOK)`,
`f"bash {ROOT}/x.sh"`) runs it, while `"shellcheck " + str(HOOK)` and
`f"shellcheck {ROOT}/x.sh"` (also under `os.system`) hand it to another
program as data, and a keyword argument other than `args=` (`cwd=`, …) is
never the command. A nested function can use a binding from an enclosing
scope unless it shadows that binding. Runners imported from `subprocess`/`os`/`runpy`,
annotated assignments and the shell prefixes `run` (bats), `env`, `timeout`,
`exec` and `uv run` are read. The matcher can follow explicit forwarding
between helper parameters. Dynamic dispatch, argument unpacking and
pytest fixture injection can leave a pair at `Low`.
A test that reaches a sibling module only through `use super::*` is not
paired this way. The `script-path-v10` definition extends `ts-import-v9`
with script pairing through explicit paths: a changed Python or shell script is
paired with a changed Python or shell test whose code (not a comment or
docstring) spells out a path that resolves to it from the test's directory, one
of its ancestors, or the repository root — a `/`-joined or `os.path.join`
literal chain, an f-string tail after its last placeholder, or a shell word
after a leading `$VAR/`. A path with a directory component, or a bare file name
loaded as a module by path (`spec_from_file_location`, `run_path`,
`SourceFileLoader`), is `Medium`; a bare file name joined onto an unresolved
base is `Low`; a string merely equal to a file name is no evidence. The
`ts-import-v9` definition extends `pwsh-test-v8`
(PowerShell `.ps1` test classification `*.Tests.ps1` Pester specs and
`test-*.ps1` test scripts keeping `.ps1` outside `CODE_EXTENSIONS`, `.sh`
scripts in source code classification, `-selftest`/`_selftest`/`.selftest` test
stem suffixes and pairing, hunk-aware Rust inline `#[cfg(test)]` recovery where
untouched pre-existing inline test modules no longer inflate coverage, Rust
module-root pairing with internal `tests/*.rs` modules and same-crate
integration tests via crate/symbol evidence, and Swift's case-insensitive
extension classification and CamelCase `Tests` matching) with
comment/string-aware JS/TS import, re-export, and mock resolution. Each changed
JS/TS test is parsed once (`oxc_parser`) and its import links are indexed by
the source paths, package names and module names they can name, so pairing does
not scale with sources × tests. Type-only imports and imports inside comments or
strings are ignored. Manifests are read at the reviewed revision through the
same reader as the test contents and cached per directory. A package boundary
is the nearest ancestor `package.json` that parses and has a non-empty string
`name`; nameless or malformed manifests are skipped for the boundary, and a
repository without a named one is a single package. The dependencies a test's
manifests declare are the union of every `package.json` from the test's
directory up to and including its boundary (or the repository root), named or
not. A `Medium` (`HAS_TEST_CHANGE`) pair needs a sound link that is not fully
mocked: a relative import (multiline ES, CommonJS `require`, dynamic
`import()`, NodeNext `.js`→`.ts`, directory `index.*`) or 1-hop barrel
re-export resolving to the source, where an existing file takes precedence over
a directory index and a barrel that itself fully mocks what it re-exports is no
link; a path alias (`@/`, `~/`, `#`, `$`,
`@name/`, or a `baseUrl`-style multi-segment path) whose subpath ends the
source path inside the test's own package; or a package import (`name`,
`name/sub`) whose `name` equals the source package's `package.json` `name`,
with `sub` being the source path relative to the package directory or its
`src/` (an explicit extension must be NodeNext-compatible with the source's,
`.mjs`/`.mts` never matching `.cjs`/`.cts`, and never names a directory index;
mock comparisons keep the same distinction; a bare `name` pairs with the `index`, `src/index`, `main`, `module` or
`source` entry, resolved from the package directory like a relative import so
an explicit entry extension is kept, and the modules its entry barrel
re-exports). Every route is a chain of hops judged by one function
(`JsTsTestIndex::hop_reach`): the importer of each hop must not fully mock the
hop's specifier or the file it reaches, and a test must not mock a barrel or
package entry its route passes through. Mocks and imports are compared by the
file each resolves to through one resolver (`spec_names_file`: a relative
specifier, or the package reading an import gets, every entry or the subpath
of a real local package that is not external for the importer), so a barrel that mocks `../time` while re-exporting
`@/time`, a test that imports `../src/index` and mocks `clock-kit`, and a test
that imports `clock-kit` and mocks `../src/index` all pass no link; an alias
mock names no file and only replaces the identical specifier; a partial mock
or an `importActual` resolving to the file keeps it, a relative specifier is resolved at the reviewed
revision, and a non-relative one is classified as external or not before its
alias and package readings. A chain is as strong as its weakest hop. Without reading
`tsconfig.json` `paths` an alias cannot be disproved, only blocked: an alias
into another named package, or one whose subpath also exists as a different
module under one of the test's own directories (unless the test imports that
module itself by a relative specifier), gives no `Medium` pair but stays a
weak hint. Only a specifier proven external is ruled out: a Node.js built-in
(`fs`, `node:path`, `fs/promises`, ...) or a package the importer's manifests
declare as a dependency (a `workspace:`, `file:`, `link:` or `portal:` version
points into the repository and is not external). A declared registry
dependency named like the source's own package is external only when its
range provably excludes the local `version` or it comes from git or a URL.
When the range admits the local version (`*` admits a package without one)
and the importer and the package belong to the same npm/Yarn workspace root
(the root package itself, or a package its `workspaces` globs cover; roots do
not nest), npm and Yarn link it locally and the hop is judged like a local
one; otherwise (separate or no workspace roots, as with pnpm, which links a semver range only with
`link-workspace-packages`, or an unreadable range) the hop is weak. When no sound link exists, a
weak route, or a test's runtime, not fully mocked, non-relative specifier
that resolves to no changed source, is not proven external, carries no
incompatible explicit extension, and ends in the source's module name (stem,
or directory for `index.*`), gives a `Low` (`WEAK_TEST_MATCH`) pair unless the
test fully mocks the source. This is a match on the last path segment only,
not a resolution; relative specifiers never enter it. A `Low` JS/TS
filename pair is upgraded to `Medium` by a sound link; otherwise each filename
candidate (stem and path-mirrored matches in test order, then keyword overlap)
is tried in turn and the first that is not vetoed is kept, so the result does
not depend on the order of the changed tests. A candidate is vetoed only when the
test fully mocks the source through a relative or real package-name
specifier, or relatively
imports a different existing JS/TS module with the same module name (directly
or through a resolved 1-hop barrel) without importing the source; for a
browser end-to-end spec (importing `@playwright/test` or `cypress`, a `*.cy.*`
file, or one under a `cypress/` or `playwright/` directory) a same-named page
object or helper in the test tree is not such a module. A same-named helper
of a unit test does veto; differently named helpers, assets and packages
never veto, and a weak hint naming the source blocks the veto, so an
alias verdict never weakens an existing weak pair. A `vi.mock(spec, factory)`
is a partial mock, which keeps the module loaded, when the factory calls its
first (`importOriginal`) parameter, or passes it as a call argument, in a scope
where it is not rebound (nested function parameters, block `let`/`const`,
function and class declarations, loop heads, `catch` parameters and `switch`
cases shadow it), or when its options are `{ spy: true }`;
`vi.importActual`/`jest.requireActual` of the path likewise override a mock.
Mocking a barrel does not mock a module the test imports by its own path, and an
alias or foreign package mock never marks a local file as mocked. Workspace
globs are matched in polynomial time (`*` within a segment, `**` across
segments) and bounded in length and number, as are version ranges. `__mocks__/` and
`__fixtures__/` files remain test files for classification and filename
matching but are never import evidence. Sources still unmatched may pair at
`Low` through a strict 1-hop indirect link (test → intermediate → source, no
mocks on the path, the intermediate's import judged as a hop, so a Node.js
built-in such as `fs/promises` never reaches a local `fs/promises.ts`, and the
test referencing an exported symbol of the source).
What remains heuristic without `tsconfig.json` `paths` and package `exports`
maps: an alias whose subpath ends several files of one package pairs with each
of them (`@/utils/time` also with `src/legacy/utils/time.ts`, and `@/time` from
`tests/` with a nested `src/features/clock/time.ts`); a `baseUrl`-style or
`@name/` specifier is read as an alias when no manifest declares it
(`lodash/debounce` with a local `src/lodash/debounce.ts`, `@tauri-apps/api/core`
with a local `api/core.ts`), while an alias that happens to equal a declared
dependency is treated as that external package; an `exports` subpath map is not
read, so `@acme/ui/button` mapped to `src/components/button.ts` is only a weak
hint; entry barrels are followed one hop. For every language, stem and
path-mirrored filename matching return a later same-module (`High`) test over
an earlier cross-module (`Low`) one. It preserves the existing confidence rules: a stem match across different
modules remains low confidence unless import evidence upgrades it. Previous
v2/v3/v4/v5/v6/v7/v8 (`selftest-v6`, `rust-hunk-v6`, `rust-hunk-v7`,
`pwsh-test-v8`) metrics retain their provenance but are not compared to v9. Otherwise
`comparison_status` is `not_comparable` (fingerprint missing or different, the
previous run recorded another or no `meta.repo.full_name`, or either side has
no measured ratio: a count-only previous record or a current run without
changed source files) or `unavailable` (no previous metric), `coverage_delta`
is null, no historical regression is derived and the score awards no
"coverage dropped" points. The `PR_REVIEW.md` notice is written after the
regression is computed and states whether the previous run was compared.
Known limit: `meta.repo.full_name` is inferred from a GitHub `origin` only
(compared case-insensitively), so repositories hosted elsewhere or without a
remote are `not_comparable` until a host-independent identity is recorded.
`base_coverage_ratio` keeps the raw previous value as provenance either way.

#### signal/coverage.rs — source-to-test matching

Cross-references changed source files with test files. This is structural
matching, not an execution-based line or branch coverage measurement:

- `CoverageSignal` struct — canonical single source of truth for all consumers (`dashboard.html`, `MERGE_GATE.json`, `PR_REVIEW.md`, text artifact)
- `CoverageDelta` struct — legacy wrapper with `from_signal()` conversion
- `CoverageFile` struct — a single changed source file with its matched test files and matching state
- `CoveragePair` struct — a matched (source file, test file) pair with the match strategy used
- `compute_coverage_signal_with_patches(diffs, repo_root, repo, patch_texts)` — the canonical computation function used during pack generation with pre-indexed unified diffs
- `compute_coverage_signal(diffs, repo_root, repo)` — thin public wrapper delegating with empty `patch_texts` (resolves per-file diffs via libgit2)
- `generate_coverage_delta(dir, signal)` — renders `coverage-delta.txt` from a pre-computed signal
- `format_coverage_pct(Option<u32>)` — the one renderer for the percentage; `None` becomes `not measured`

**Unmeasured is not 100%.** `coverage_pct` / `CoverageDelta::pct` are
`Option<u32>` and are `None` whenever no changed source file was evaluated
(`total_source_files == 0`). Consumers must render that as "not measured" or
omit the matching surface entirely — never as a percentage. A real `0/N`
(N > 0) means no matching tests were found among the evaluated source files.
The dashboard presents the matched/evaluated count under **Tests for changed
files**. Legacy `coverage` field names and heuristic ratios remain in machine
artifacts; they do not establish which lines executed, whether behavior is
tested, or whether tests passed. In `report.json`,
`quality.coverage.heuristic_ratio` is `null` in the unmeasured case and is
paired with `measured: false` + `not_measured_reason`. That nullability — with
the loctree counters becoming omittable for the same reason — is why
`report.json` moved to schema 2.0: a decoder written against `1.0`,
where the ratio was always a number, does not parse every pack.

`report.json`'s `gate.quality_failure_details[]` mirrors `MERGE_GATE.json`'s
`decision.quality_failure_details[]` field for field — `name`, `classification`
and `origin` (`"failure"` or `"warning"`). The origin is what makes
`introduced_quality_failures: ["Rustfmt"]` and `quality_pass: true` readable
together: the arrays admit warning-level baseline signals so the pre-existing
downgrade can be computed for them, and only a `"failure"` origin can fail the
quality gate. Emitting it in the gate artifact but not in `report.json` left the
two artifacts of one run disagreeing about what "failure" meant. The field is
additive within schema 2.0 and remains present in 3.0.

**Current report schema: 3.0.** `quality.breaking_changes.md_path` is a
pack-relative string only when `20_quality/BREAKING_CHANGES.md` exists as a
file at report generation, otherwise it is explicitly `null`. Readers migrating
from 2.0 must handle null and omit the link. The old hard-coded 2.0 path did not
prove the file existed. `has_breaking` is independent: a Rust API report can
exist with no breaking findings, and its link remains available. Artifact write
errors still abort generation; null does not replace a failed write. The
coverage nullability retains its prior meaning.

Schema 3.0 also makes `gate.status` a projection of the same canonical verdict
as `gate.verdict` (`PASS` / `CONDITIONAL` / `BLOCK`). Report schemas 1.x/2.x
instead projected `allow_merge` as ALLOW/BLOCK, which mislabeled CONDITIONAL as
BLOCK. Older packs must be read through their explicit `gate.verdict`; their
status cannot recover the lost distinction. The writer consumes the derived
dashboard context and does not add another policy evaluator. The human
`recommended_label` and policy/quality/permission axes keep their meanings;
MERGE_GATE.md displays those axes and explains a non-blocking quality HOLD.

Source-to-test matching uses language-compatible evidence: JavaScript/TypeScript,
C/C++ (including headers), and Java/Kotlin each form a compatible family.
Unrelated languages such as JavaScript and Rust cannot match each other:

- High confidence: normalized source/test names in the corresponding module or
  mirrored test path. Test suffixes include `_test`, `_tests`, `.test`, `.spec`,
  `-selftest`, `_selftest`, `.selftest` and the `test_` prefix. For Rust inline
  `#[cfg(test)]` modules and standalone `#[test]` functions, high-confidence
  recovery requires added substantive lines in the diff inside a verified inline
  test block (untouched pre-existing `#[cfg(test)]` modules and test-only helpers
  or imports without a real `#[test]` attribute are excluded).
- Medium confidence: an explicit import of the source module in a test file
  read from the target revision, or internal Rust module tests
  (`<dir>/tests.rs` / `<dir>/tests/*.rs`) paired with a changed module root
  (`lib.rs`, `main.rs`, `mod.rs`) that imports via `crate::`/`super::` with
  symbol or external `mod tests;` evidence.
- Low confidence: matching stems outside the corresponding module, keyword
  recovery requiring the source stem and at least two source path segments in
  the test name, or same-crate Rust integration tests (`<crate>/tests/**/*.rs`)
  referencing the crate's `Cargo.toml` identifier and a symbol declared in the
  changed source file (heuristic only; does not prove execution coverage).

A nearby `tests.rs` or tests directory does not by itself match every source
in that directory. Test files are excluded from the evaluated source count.

Test files are recognised by one shared rule set, `regression::tests::is_test_file`,
which every consumer reads (report `diff.files` categories, dashboard filters,
this matching, risk/breaking/perf signals and the regression analysis): the
`tests/`, `test/`, `__tests__/`, `e2e/`, `spec/`, `__mocks__/`, `__fixtures__/`
directory markers, the `_test`/`_tests`/`.test`/`_spec`/`.spec`/`-selftest`/`_selftest`/`.selftest`
stem suffixes, the `test_` basename prefix, a bare `tests`/`test` stem, and the
Swift XCTest convention: a `.swift` file inside a `<Target>Tests/` directory or
named `SomethingTests.swift`. `Tests` is a CamelCase word boundary there, so
`Protests.swift` is not a test; and the XCTest rule is Swift-only, so a README
or JSON fixture inside the test target stays non-code. The boundary is a plain
suffix check, so a domain name ending in `Tests` (`BloodTests.swift`, a
`LabTests/` feature folder) is classified as a test as well; Objective-C XCTest
files are not covered. Shell scripts (`.sh`) are classified as code unless
matched as tests. The 184-path reference fixture
`tests/fixtures/review_file_paths/codescribe_pr225.paths` pins the corrected
classification (88 code / 83 test / 13 other).

#### signal/diffs.rs — per-file diff generation

- `generate_per_file_diffs(dir, repo, diffs)` — creates `per-file-diffs/` directory with
  individual `.patch` files for every changed file, plus `00-INDEX.txt` index.
  Files exceeding `HOTSPOT_THRESHOLD` (80 LOC churn) are tagged `[HOTSPOT]` in the index.

Uses injective `~XX` path encoding (`sanitize_path`) so that different source paths
always produce different filenames (collision-free). The `00-INDEX.txt` maps encoded
filenames back to original source paths.

#### signal/ghost_refs.rs — dangling references to deleted files

Detects references to files that were deleted in the PR but are still mentioned in
the rest of the reviewed tree (imports, requires, documentation links, etc.):

- `GhostRef` struct — referencing file path, line number, matched line, and the noise
  category the referencing file falls into
- `generate_ghost_refs(dir, diffs, scan_root)` — collects all deleted file paths from
  the diff, then scans `scan_root` for lines that reference them. Produces
  `GHOST_REFERENCES.json` and `GHOST_REFERENCES.md`; returns a `Warnings` check only
  when at least one finding survives the noise filter.

`scan_root` is the **reviewed tree**, not the operator's checkout: for an off-`HEAD`
target it is the shared target snapshot the rest of `30_context/` is planned from
(`PRV-CONTEXT-SNAPSHOT-PROVENANCE`), and it coincides with `repo_root` only for a
local review where `target == HEAD`. Scanning the ambient checkout instead made the
audit describe a revision nobody reviewed — local untracked or dirty files surfaced
as ghost findings belonging to no PR, and a file deleted by the PR but still present
locally looked like a relocation survivor, so the relocation guard suppressed a real
deletion.

A relocation guard runs before the scan: if the exact deleted path still exists in
`scan_root` the deletion is audited anyway (a same-basename file elsewhere is a mere
name collision), while a surviving basename with the exact path gone is treated as a
relocation and suppressed. Findings in build artifacts, logs and generated assets are
counted as noise rather than reported, and each deleted file is capped at
`MAX_GHOST_REFS_PER_DELETED_FILE` findings.

The guard and the scan agree on what the reviewed tree is: both skip hidden path
components and every `node_modules` dependency tree. A target snapshot links the
operator's `node_modules` in as a symlink the walk does not follow, while a local
review would walk the same directory for real, so without the skip a vendored
`node_modules/pkg/util.js` could pass for a relocation survivor and silence a real
`src/util.js` deletion in one review mode but not the other.

A match counts only when the deleted file's stem appears as a standalone identifier
in a module-path, import or file-path context: Rust `mod foo;` / `use crate::foo` /
`foo::Bar`, JS/TS `import … from './foo'` / `require('foo')`, Python `from foo import`,
and literal `foo.rs` / `foo/…` path references. Bare prose and identifier substrings
(`high-signal`, `signals`, `signal_reasons`) are rejected. The `SKIP_EXTENSIONS` list
is skipped outright — images, media and fonts (`png`, `jpg`, `gif`, `webp`, `avif`,
`ico`, `svg`, `mp3`, `mp4`, `pdf`, `woff`, `woff2`, `ttf`, `eot`), plus `zip`, `lock`
and the machine-report formats `json` and `sarif` — as are `logs/` and `archive/`
paths and anything the PR itself touched.

#### signal/risk.rs — per-file risk scoring

- `FileRiskScore` struct — path, numeric score, and contributing factor labels
- `compute_file_risk_scores(diffs, coverage, breaking)` — computes composite risk
  scores from multiple signals. Scoring factors: deleted (+20), security-path (+15),
  hotspot (+10), breaking (+10), uncovered (+5), has-test (-10).
  Returns every risky file sorted by score descending; presentation consumers
  may truncate that list, but `RiskHeatmap.total_risk_score` and the risk level
  always aggregate the full deduplicated PR surface. The original diff path is
  retained as the join key even when the displayed path is normalized. Test
  files are excluded.
- Prose files (`.md`, `.mdx`, `.rst`, `.txt`, `.adoc`, case-insensitive) can still
  contribute file-level signals such as churn or deletion. Their names do not
  add security-path points or place them in production risk zones. SQL migrations
  and machine-readable schemas remain eligible for those zones, including under
  `docs/`.

#### signal/i18n.rs — locale key parity analysis

- `I18nDelta` struct — missing keys per locale, per-locale key counts, locale count
- `compute_i18n_delta(diffs, repo_root)` — discovers changed i18n files (in `locales/`,
  `i18n/`, `translations/` directories), reads all sibling locale JSON files from disk,
  flattens nested keys with dot notation, and reports keys missing from any locale.
  Returns `None` if no i18n files were changed.

#### signal/patterns.rs — risky pattern scanning

Scans added lines in diff patches for 11 risky patterns:

- `PatternHit` struct — file, line number, pattern name, context snippet, test_code flag
- `generate_pattern_scan(dir, diffs, repo)` — produces `PATTERN_SCAN.json` with per-pattern
  aggregation, prod/test split counts, and sample contexts

Scanned patterns: `unwrap`, `expect` (Rust files only: `.expect(` is an
assertion in chai, supertest and pexpect; in Rust it is the same panic site as
`unwrap`, with the same production/test split; it is matched last, so a line
that also holds another pattern or a `panic!` keeps reporting that), `println`/`print`/`eprintln`/`eprint`, `dbg`,
`todo`/`FIXME`/`HACK`/`XXX`,
`@ts-ignore`/`@ts-expect-error`/`@ts-nocheck`, `eslint-disable`, `console.log`/`error`/`warn`,
bare `catch`, `unsafe`, `#[allow(...)]`, `as unknown as`/`as any`.

Every needle is matched with word boundaries, and each side is bounded only
where the NEEDLE has an identifier edge — that is the only side a longer
identifier can swallow it from. `todo!(` is already right-bounded by its `(`
but must be left-bounded, so `mytodo!(…)` is not a TODO marker; `.unwrap()`
starts with `.` and must NOT be left-bounded, or `value.unwrap()` would stop
matching. Bounding only needles made entirely of identifier characters left
`todo!(`, `dbg!(`, `println!(`, `console.log(`, `unsafe {` and `as any` on raw
substring matching — the last of which reported every `has any` in a doc
comment as a type cast. The `eprint` family is listed explicitly because it used
to be caught by accident: `eprintln!(` CONTAINS `println!(`.

Full-file `#[cfg(test)]` / `#[test]` context seeding: reads the complete file at the
target commit and builds a set of line numbers inside test blocks, using string/comment-aware
brace counting. This correctly classifies additions inside pre-existing test modules
even when the `#[cfg(test)]` annotation is outside the patch hunk.

Lexical Rust `type-cast` scanning (`signal/patterns_rust.rs`): for `.rs` files,
the already-loaded target-commit source is tokenized with `proc_macro2`
(`span-locations`) to detect raw pointer casts (`as *const` / `as *mut`) strictly
in code tokens. Line comments, doc comments (`///`, `//!`), nested block comments,
and string/raw/byte/c-string literals are ignored automatically (so English prose
such as `well as any` and safe casts like `as usize` never trigger `type-cast`),
while `todo`/`FIXME`/`HACK`/`XXX` scanning in Rust comments and TypeScript
`as any` / `as unknown as` detection remain unchanged. Malformed `.rs` files fall
back to a single-pass stateful scanner that preserves multiline/nested block
comment and string/raw-string state across lines and only matches `as *const` /
`as *mut`.

JS/TS `bare-catch` AST-aware analysis: for JavaScript and TypeScript files
(`is_js_ts_path`), reads the complete file at the target commit once per file and parses
it with `oxc_parser` (`SourceType::from_path`, with JSX enabled for `.js`/`.jsx`/`.tsx`)
to distinguish genuinely empty swallowed catches from handled exception blocks before
recording `bare-catch` hits. An `oxc_ast_visit` visitor flags only empty blocks (only
`EmptyStatement` or nested empty `BlockStatement` nodes) on `CatchClause` (optional catch
binding and parameterized catch) and single-argument Promise `.catch(...)` / `?.catch(...)`
arrow or function expression callbacks, while leaving non-empty handlers (state updates,
rethrows, expression bodies) unflagged. PowerShell files (`.ps1` and `.psm1`) route
through `signal/patterns_pwsh.rs` (below), other languages (such as `.cs` and `.py`) keep
the existing word-bounded needle path, and unreadable target revisions or parser panics
fall back safely to word-bounded matching.

PowerShell lexical/structural `bare-catch` scanning (`signal/patterns_pwsh.rs`):
for `.ps1` and `.psm1` files, `generate_pattern_scan` reads the full file at the
target commit once and runs a UTF-8-safe PowerShell lexer and `try` → `catch+`
structural parser (handling single/double-quoted strings, here-strings, `$(...)`
subexpressions, `#` and `<# ... #>` comments, backtick escapes, `${...}`/`$ident`
variables, `-Param` flags, and typed/generic catch lists). Only `catch` clauses
whose `{ ... }` body contains zero executable tokens (whitespace, comments, and
bare `;` only) are flagged as `bare-catch`; idiomatic handled blocks such as
`catch { throw }` or `catch { Write-Error ...; exit 1 }` are not flagged. Other
patterns (such as `todo`) keep the standard line matcher, and `is_pwsh_test_file`
in `regression::tests` classifies `.ps1` test files (`*.Tests.ps1`, `test-*.ps1`,
case-insensitive) as test code so empty catches in PowerShell test suites land in
`test_hits` rather than `prod_hits`.

#### signal/public_api.rs — hybrid public API artifact writer

The writer preserves the legacy top-level JSON fields while embedding the full
repo-backed Rust `ApiArtifactView` additively. Rust findings are projected only
for old-reader compatibility; the embedded view is authoritative. Legacy
analysis receives JS/TS patch sections only.

- `PublicApiDiff` — the legacy `added` / `removed` (`ApiFinding`: file, symbol
  type, signature) and `changed` (`ApiSignatureChange`: before/after) rows,
  plus the embedded Rust view
- `generate_public_api_diff(dir, patch_texts)` / `write_public_api_diff(...)` —
  write `PUBLIC_API_DIFF.json` and `.md`
- `analyze_js_ts_public_api_diff(patch_texts)` — reconstructs single-line and
  multi-line added/removed export headers via `signal::ts_api`, then pairs the
  two sides of one declaration (`api_pair_key`):
  same file (the old path for a removed line, the new one for an added line),
  symbol type and name, and for JS/TS the same namespace; an indented JS/TS
  export never pairs. JS/TS declarations compare on `common::js_ts_export`'s
  comparison form plus `ts_api::js_ts_export_contracts_equivalent` (equating
  identical-contract arrow ↔ `async function` refactors and local destructuring
  defaults on an unmodified `Props` type); equal forms are claimed first and
  report nothing, and a pair that differs is one signature change.

Confirmed Rust facts include namespace, cfg, before/after contracts, source
paths, provenance, confidence, evidence, and stable IDs. JS/TS remains a bounded
text heuristic. Non-code files (tests, config, assets) are excluded.

#### signal/deps.rs — dependency manifest diffing

- `DepsDelta` struct — `added`, `removed`, `changed` dependency name lists
- `generate_deps_delta(dir, diffs, repo)` — reads full manifest files from both base
  and target commits, parses dependency sections, and diffs them. Produces `DEPS_DELTA.json`.

Supported manifests:
- `Cargo.toml` — `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`
- `package.json` — `dependencies`, `devDependencies`, `peerDependencies`, `optionalDependencies`
- `pyproject.toml` — PEP 621 (`[project] dependencies`, `[project.optional-dependencies]`) and
  Poetry (`[tool.poetry.dependencies]`, `[tool.poetry.group.*.dependencies]`)

#### signal/unsafe_audit.rs — new unsafe blocks + SAFETY comment scan

Scans diff patches for newly introduced `unsafe` blocks and checks whether each one
is accompanied by a `// SAFETY:` comment explaining the invariant:

- `UnsafeHit` struct — file path, line number, surrounding context, and `has_safety_comment` flag
- `audit_unsafe(diffs)` — iterates added lines in all patches, identifies `unsafe {` block
  openings, and checks the preceding lines for a `// SAFETY:` annotation.
  Produces `UNSAFE_AUDIT.json` only when new unsafe additions are found.

Rationale: undocumented `unsafe` blocks are a common review gap; surfacing them with
explicit pass/fail per-block makes reviewer attention tractable.

#### signal/consistency.rs — cross-artifact consistency checker

Compares key counters between `MERGE_GATE.json`, `report.json`, coverage, breaking
changes, and inline findings to detect mismatches that would erode trust in the pack.
This is the independent side of the cross-check: it recovers counters from the
already-serialized artifacts on disk and flags any disagreement.

Beyond counters it cross-checks one set of claims: the `PR_REVIEW.md` checklist.
`pr_review.rs` owns the single derivation (`derive_pr_checklist`): a universal
claim (`Compiles / type-checks`, `Tests pass`, `No lint errors`) is ticked only
when every executed check of its category passed and at least one executed.
The renderer prints that derivation; `ConsistencyReport::merge_pr_checklist`
re-derives it and compares it with the marks `parse_pr_checklist` reads back
from `PR_REVIEW.md` — a divergence is a `pr_checklist.<item>` warning.
`CONSISTENCY_CHECK.json` re-derives from the statuses serialized in
`report.json` (`/checks`, read from disk after report.json is written);
`report.json`'s `quality.consistency` is built before report.json exists, so it
re-derives from the in-memory statuses it is about to serialize. The parser
reads only the checklist inside the PR Template's fenced block — the
`## Checklist` heading under the final generated `## PR Template` heading and its
preceding separator, up to the block's closing fence — so even a complete
signature in an earlier newline-containing Git path cannot stand in for the
template. Git paths, including loctree twin pairs, are escaped onto one line before rendering; a second
complete PR Template, or a second `## Checklist` inside it, leaves every
item unreadable. Inside that section each item may be named by exactly one
line, `- [x] <label>` or `- [ ] <label>`: a second line naming the same item (a
duplicate, a contradicting copy, or a variant spelling) leaves that item
unreadable instead of letting the first copy win. The fold fails closed: a missing or unreadable checklist line
is a warning for its item, and `/checks` entries without a readable `name`,
an `id` matching that name's canonical check ID, boolean `cached`, and status
from the serialized vocabulary (`PASS`/`FAIL`/`ERROR`/`SKIP`/`WARN`)
withhold the comparison behind one `pr_checklist` warning. A missing or
unreadable gate likewise withholds it. The disk reader compares the complete executed-row multiset
of `(id, name, status, cached)` against `MERGE_GATE.json`, using an explicit
five-value mapping from gate raw statuses to report display statuses. Canonical ids alone
cannot prove identity because distinct names can share an id; this comparison
also detects a missing failed row without restricting custom check names. A present but
unreadable `report.json` does the same; only an absent report is skipped while
the pack is being built. A present but unreadable `PR_REVIEW.md` likewise
withholds the comparison with a `pr_checklist` warning, rather than being
treated as an absent checklist. Because both sides share the derivation, the checker catches the
rendered text drifting from the statuses; the derivation's own semantics
(all-of, not any-of, and which check belongs to which item) are pinned by the
`artifacts::tests` checklist tests.

#### signal/semantic.rs — semantic cross-file rules

Domain-aware finding generation backed by multi-file evidence. The first rule
detects delete flows (e.g. a DB record removal) that lack a corresponding resource
cleanup (file/storage/S3 artifact deletion).

#### signal/tauri_commands.rs — Tauri command surface

`generate_tauri_commands(...)` analyzes the Tauri command surface exposed by the
changed files, for Tauri (mixed JS + Rust) projects. Its head-side directory,
filesystem walk, and changed-file mapping come from the run-wide reviewed tree;
the base side is read from the exact Git objects. An off-HEAD review therefore
cannot leak commands or layout from the operator's current checkout.

#### signal/test_helpers.rs — shared test fixtures (`#[cfg(test)]`)

Test-only module providing mock constructors used across all signal submodule tests:

- `mock_check(name, status, output)` — creates a `CheckResult`
- `mock_diff(files)` — creates a `Diff` with fixed base/target IDs
- `mock_file_change(path, status, adds, dels)` — creates a `FileChange`
- `make_test_repo(files)` — creates a temp git repo with two commits (base -> target)
- `make_diff_with_ids(base_id, target_id, files)` — creates a `Diff` with specified commit IDs

Compact review summaries (`PR_REVIEW.md`, `FAILURES_SUMMARY.md`, `AI_INDEX.md`) and
per-finding SARIF generation are orchestrated by `artifacts/mod.rs`, which calls into
the signal modules for data computation.

### artifacts/dashboard/

Generates `dashboard.html`, the default human entry point for a review pack.
The reading path moves from changed files and check results to failure
evidence, provenance and the consolidated summary. The same view provides gate
data, the narrative, full diff, source locations and an artifact explorer.

Responsibilities are split across `mod.rs` (layout and orchestration),
`sections.rs` (panels), `evidence.rs` (artifact inventory, embedded text, source
previews and the evidence reader), `assets.rs` (embedded CSS/JS and locale
loading), and `tests.rs`/`trends_tests.rs`.

`evidence.rs` inventories real pack files without following symlinks, excluding
HTML and ZIP containers. Markdown, JSON, logs and patches are embedded as
bounded text and opened in an offline dialog with search and an original-file
download. Markdown also has a rendered reading view. Text is limited to 2 MiB
per file and 12 MiB across artifact content. A separate 12 MiB budget applies
to source previews, also limited to 2 MiB per file. These are input text limits,
not a maximum HTML size: escaped text and rendered Markdown add markup.
Oversized, binary and otherwise non-embedded artifacts keep original download
links. Manifest and sanity results are generated later and are not embedded.

Source previews use blobs from the diff's committed target tree, never the
ambient checkout. Changed files and Loctree candidate locations share this
reader. A WIP overlay is visible in the diff and provenance, not substituted
for committed source. JSON and SARIF source previews retain committed line
boundaries; pretty-printing applies only to artifact views, so recorded source
locations remain stable. Missing target blobs or files outside preview limits
produce an explicit unavailable state.

Panel labels preserve the scope of their evidence:

- Source-to-test matches do not claim execution coverage.
- Structural risk and its baseline comparisons do not measure behavioral
  regressions or include failed-test results in their score.
- Loctree details describe the whole analyzed repository. Export names,
  locations, confidence and baseline count changes are exposed where available;
  repeated names alone do not justify deduplication.
- Check timing is the sum of recorded durations with execution statuses, not
  total wall-clock report time. A skipped check does not become a fast pass.
- Ownership is computed from CODEOWNERS at the analyzed target revision. Path
  grouping never invents an owner when no declaration matches.
- Tool observations retain their originating check and supported file/line
  locations. A failure site is distinct from a diagnosis; unlocated signals
  remain general check evidence.

### heuristics/

prview compiles against Loctree 0.15.2 with its optional `aicx-inprocess`
integration disabled. The library version in `Cargo.lock` determines the
analyzer independently of any installed `loctree` CLI. Snapshot creation
stays inside the governed same-binary
worker, with the existing timeout and cancellation cleanup. The library
upgrade retains the source-only base/target archives and their SHA provenance.
These deliberate archives contain no `.git`, so the integration explicitly
sets Loctree's `force_non_git` option; library tests use the same scan function
as the production worker. No operator environment opt-in is required.
Loctree 0.15.2 uses JSON snapshot schema 0.11.0. prview checks schema
compatibility and Git freshness before reusing a snapshot. After a scan it
reads the exact cache entry for the reviewed tree.

Structural code analysis:
- `loctree.rs` — universal heuristic (works with any profile): cycles, dead
  exports, unused symbols, exact twins across Rust/JS/TS/Python

**A zero-file scan is a skip, not a clean run.** Loctree can report
`available: true` while `summary.total_files == 0`. Every consumer treats that
as SKIP: `MERGE_GATE.json` and `20_quality/heuristics_loctree.result.json` emit
status `skipped`/`SKIP`, and `report.json`'s `quality.heuristics` emits
`status: "skipped"` with a `skip_reason` and omits `dead_exports`, `cycles`,
`twins`, and `unused_symbols` rather than writing zeros that read as results.

**A disabled scan is not a broken scanner.** `--quick` and `--no-heuristics`
short-circuit `heuristics::run_all` to a default result, which the caller still
passes on, so `report.json` used to describe an intentional skip as
`skip_reason: "loctree analysis unavailable"` — a tool failure that never
happened — and hand the reader a `log_path` pointing at a zero-filled stub. The
three skips are now distinguishable in `quality.heuristics`:

| `skip_reason` | meaning | `total_files` | `log_path` |
|---|---|---|---|
| `heuristics not run` | not asked for (`--quick`, `--no-heuristics`) | absent | absent |
| `loctree analysis unavailable` | asked for, scanner failed | present | present |
| `loctree scanned no files` | ran, measured nothing | `0` | present |

### cache/mod.rs

Hash-based caching:

```rust
pub struct Cache {
    dir: PathBuf,  // $PRVIEW_HOME/cache/<repo>/ (default root: $HOME/.prview)
}

impl Cache {
    pub fn get(&self, check_name: &str, key: &str) -> Option<CachedResult>;
    pub fn set(&self, check_name: &str, key: &str, status: &str, output: Option<&str>);
}

// Key generation
pub fn rust_hash(root: &Path) -> String {
    // manifest and lockfile digest plus Rust source digest,
    // 16-byte digest segments
}
```

Cargo file fingerprints frame each relative filename and content length before
hashing its bytes. Moving bytes between manifests or renaming a Rust source
file therefore invalidates the cache even when concatenated contents match.
The versioned framing also separates these keys from older unframed entries.
The public hash helpers return strings. For persistent reuse, the checked
reader can decline a key. The `cargo-files-v3` digest covers Cargo manifests,
lockfiles and Rust sources under the selected root, including the enclosing
workspace for a configured member. The local cache skips uncertain inputs
such as unreadable files, FIFOs, files over 16 MiB and dependencies beyond
the fingerprinted tree. The size cutoff applies only to caching. Snapshot
checks still inspect large regular manifests and reject a size change during
the read. The `guard-v3` and `sel-workspace-v2` key components invalidate
entries from earlier snapshot and selection rules.
This bounded fix does not claim a complete fingerprint of compiler/tool versions,
Cargo configuration, environment, external path dependencies, or advisory database
updates within the existing daily audit window.

Exact-target audit policy identity follows the snapshot's pinned gitlinks,
including a missing local policy selecting the live Cargo-home fallback.
Operator submodule HEAD and dirty policy bytes do not select that identity.
Missing pinned objects, symlink/non-directory ancestors, and case aliases disable
replay; identical safe lock/policy/day inputs can reuse a clean result.

A hit also reports `age_secs`: how long ago the entry was published, read from
the entry file's mtime — an entry is published by a single `rename`, so its mtime
IS the moment the result became readable. Nothing changed on disk to carry it, so
a cache warmed by an older prview reports its age too (the legacy layout keeps
its status file as the entry, and the same mtime answers). `None` when the age is
unknowable — no metadata, or a timestamp in the future after a clock moved
backwards — never a fabricated zero. The age travels with the replay into the
ledger's `Cached` state and out through `RUN.json`'s `ledger` view as
`cache_age_secs`; it deliberately does NOT enter `CheckResult`, since it is a
property of the entry, not of the check's verdict.

## Dependencies

| Crate | Use |
|-------|-----|
| `clap` | CLI parsing |
| `tokio` | Async runtime |
| `git2` | Git operations |
| `serde` / `serde_json` | Serialization |
| `rmcp` | MCP server (JSON-RPC over stdio) |
| `colored` | Terminal colors |
| `indicatif` | Progress bars |
| `rayon` | Parallel processing |
| `zip` | ZIP creation |
| `sha2` | Hashing |
| `toml` | TOML manifest parsing (Cargo.toml, pyproject.toml) |
| `anyhow` | Error handling |
| `async-trait` | Async traits |

## Extending

### Adding a new check

1. Create `src/checks/mycheck.rs`:

```rust
use super::{Check, CheckResult, CheckStatus};

pub struct MyCheck;

#[async_trait]
impl Check for MyCheck {
    fn name(&self) -> &str { "MyCheck" }
    fn can_run(&self, config: &Config) -> bool { ... }
    async fn run(&self, config: &Config) -> Result<CheckResult> { ... }
}
```

2. Register in `src/checks/mod.rs`:

```rust
mod mycheck;
pub use mycheck::MyCheck;

fn get_checks_for_profile(config: &Config) -> Vec<Box<dyn Check>> {
    // ...
    checks.push(Box::new(MyCheck));
}
```

### Adding a new signal generator

Signal generators live in `src/artifacts/signal/`. Each module owns one signal domain
and produces an artifact only when it has meaningful data to report.

1. Create `src/artifacts/signal/mysignal.rs`:

```rust
//! My signal — short description of the domain.

use anyhow::Result;
use std::path::Path;

pub struct MySignalData {
    // ...structured output
}

pub fn generate_my_signal(dir: &Path, /* inputs */) -> Result<()> {
    let data = compute(/* ... */);
    if data.is_empty() {
        return Ok(()); // No file = no noise
    }
    std::fs::write(dir.join("MY_SIGNAL.json"), serde_json::to_string_pretty(&data)?)?;
    Ok(())
}
```

2. Register in `src/artifacts/signal/mod.rs`:

```rust
mod mysignal;
pub use mysignal::*;
```

3. Call from `src/artifacts/mod.rs` in the appropriate numbered layout section and add
   status logging.

4. Add tests using `test_helpers`:

```rust
#[cfg(test)]
mod tests {
    use super::super::test_helpers::{mock_diff, mock_file_change};
    use super::*;

    #[test]
    fn my_signal_empty_diff() { /* ... */ }
}
```

### Adding a new profile

In `src/config/mod.rs`:

```rust
pub enum ProfileKind {
    // ...
    MyLanguage,
}

fn detect_profile(...) -> Result<DetectedProfile> {
    // Add detection
}
```

### Optional dependency listings and structural measurement status

`REVIEW_SUMMARY.md` labels a retained SBOM context output as a dependency
listing only when its command completed successfully and its readable output
has no truncation marker (current head/tail or legacy prefix-only). Truncated
output is an INCOMPLETE diagnostic even after exit code zero.
Failed/timed-out output remains linked as a diagnostic log with its status;
an unstarted command is `NOT_RUN`. A file without command outcome evidence is
`UNKNOWN`, and a completed command with missing output is also `UNKNOWN`.
These labels do not change the merge gate or relax incomplete analysis.

For the supported npm/pnpm listing commands, the reviewed tree's
`packageManager` declaration takes precedence over its lockfile. Without a
package-manager declaration, nonempty lockfiles can select the manager; empty or
whitespace-only files are ignored. If both lockfiles are nonempty, the existing
pnpm-first order is retained; this is not validation of lockfile syntax. An
explicit unsupported manager bypasses lockfile inference and retains the
existing PATH fallback. pnpm uses `list --depth Infinity`; npm uses
`ls --all`. The compatibility fix adapts the existing local donor `08f7a5d9`.
The command label identifies npm or pnpm; the existing `npm-sbom.txt` filename
remains compatible for both. Other package managers retain the existing fallback
behavior; this is not a claim of Yarn/Bun support. Failed commands record their exit status in RUN.

`PR_REVIEW.md` reports Loctree twins
and unused-symbol counts only for an available scan of at least one file.
Disabled/absent heuristics display `NOT_RUN`; unavailable/empty scans display
`NOT_MEASURED`. A measured zero remains zero. Machine-readable counters and
canonical gate decisions retain their existing contracts.

### Bounded optional context text logs

Large optional context text artifacts (`.txt`/`.log`) retain the beginning and
end of stdout followed by stderr within the 500,000-byte limit, including a
marker that states the original byte count and that the middle was omitted.
Both cut boundaries preserve UTF-8. The collector seeks to bounded windows
before allocating text, so retained-log memory does not grow with source size.
Invalid UTF-8 in retained bytes is decoded lossily with an explicit marker.
This keeps late diagnostics visible after large traces; the retained artifact is
explicitly incomplete. Short valid UTF-8 text stays byte-identical.

Object/array JSON is validated as a stream without constructing an in-memory value, then
copied byte-for-byte (including surrounding whitespace and stdout larger than
500 KB). Validation checks JSON syntax, UTF-8 and paired Unicode escapes; it
does not convert numbers to f64 or impose that numeric range. Downstream
consumers may have narrower numeric limits. Invalid JSON is retained
as bounded text in an additive `<requested-name>.raw.log` sibling, for example
`eslint.json.raw.log`, with a format warning and the final diagnostic. It is
never written under the requested `.json` name. A normal exit with invalid JSON
is `failed`; a timeout remains `timed_out`. Reasons retain the command failure
or timeout and explain the diagnostic fallback. Read/write errors have no
artifact link and an explicit reason. RUN links the file actually written on
both normal exit and timeout. Deadlines, ownership, merge gates, RUN schema and
the artifact manifest contracts retain their existing behavior.

Timed-out context commands retain their captured diagnostics only after their
owned process tree has been confirmed terminated. RUN keeps `timed_out` and
the timeout reason; an artifact link is recorded only if the output was actually
written. Queued commands that never started and ownership
cleanup failures retain their existing behavior.

`cargo-tree.txt` remains available as a diagnostic when truncated, but logs
with the truncation marker (including the legacy prefix-only marker) are not
indexed for advisory dependency paths. Neither PR_REVIEW nor FAILURES_SUMMARY
may infer ancestry across an omitted portion; advisories remain visible without
those paths. Complete trees keep their existing path enrichment.

### Remote review repository ownership

`--pr`, `--remote` and `--remote-only` runs transport local Git objects and refs
into an independently owned temporary repository before refreshing refs or
planning checks. Its Git common directory, target worktrees and cleanup are
separate from the invocation checkout. The copy imports neither its index,
untracked source, hooks or unrelated configuration, nor ambient
`node_modules`/`.venv`. Available submodule object stores are transported separately, including retained
historical stores and old-form checkouts. Active module names are mapped to
their gitlink paths. Module ODB bytes include pins no longer reachable from
module refs and alternate-backed objects; destination ODBs retain no alternates.
Missing pinned objects still fail closed. No automatic checkout restoration is attempted.

Shallow callers retain their Git shallow boundary during transport. For a
partial clone, the owned repository copies only objects currently available in
the caller and copies refs separately, without asking the caller's promisor to
fill its object store. With fetch enabled it then performs an origin
`--refetch` and, when requested, a PR ref `--refetch` in the owned repository
before checkout, using the captured transport settings; this requires Git 2.36
or newer. Origin cannot supply
objects that are no longer reachable or otherwise unavailable there. With
fetch disabled no network hydration occurs: the review can use locally
available objects and reports an error when a required object is absent.
Sparse partial checkouts can therefore require fetch even when their visible
files are present. Module name/path mappings come from committed
`.gitmodules` metadata read from the owned object store with includes disabled;
a half-written invocation-checkout file does not control setup.

The existing caller boundary guard observes that execution repository. An
unrelated nested repository or concurrent caller edit is not an input to its
baseline. The invocation checkout still has its own once-per-run provenance
observation, including its actual dirty paths, digest and HEAD; it is not
replaced by the clean execution checkout. TUI preflight ref refresh also uses
an owned repository while retaining the original invocation config for later
analysis. The private repository stays owned through the TUI session, so a
preflight-only PR object survives a later force-push. Each run still refreshes
refs and propagates fetch failures; retaining objects does not freeze symbolic
refs or waive requested network refreshes. Selecting a local target in the
wizard restores the ambient local-review path for that run; it does not reuse
the remote execution repository. Every GUI analysis session, including a local
startup followed by a remote wizard selection, retains the original profile and
CLI-detection authority separately from prepared UI detections; each run uses
that authority with the current selection before rebasing and refreshing its
profile. Private display paths from a prior run do not become caller inputs.
Relative local origin paths retain the invocation checkout as their
resolution base. The ordered origin fetch refspecs, including exclusions and an
empty mapping, retain their meaning. When fetch is enabled, the same workspace
captures the caller's effective Git transport configuration at origin setup,
including includes, conditional includes, worktree and command-scope entries.
Only HTTP, credential and protocol settings, core SSH/proxy/askpass, SSH variant,
and the origin proxy, proxy-auth, tag policy, upload-pack and VCS settings are
admitted. Tag policy includes `remote.origin.tagOpt`,
`remote.origin.pruneTags` and `fetch.pruneTags`. Both pruning settings are
replayed so Git retains its native precedence: an explicit origin value
overrides `fetch.pruneTags`, including `false`. The owned origin fetch uses
`--prune`; when tag pruning is enabled it deletes copied tags absent upstream.
Changed tags retain Git's normal refspec rules (Git 2.20+ rejects replacement
without a forced tag refspec); PrView does not add `--force`. With `--no-fetch`,
copied tags are left unchanged.
Each fetch receives this snapshot through its child environment, with ambient
system/global Git config replaced by empty config. Other caller config, hooks,
includes and URL rewrites are not imported. Git still interprets URL-specific
settings and ordered multivalues. URL and fetch mappings are checked against
native Git before and after capture; this detects observed changes but is not a
filesystem transaction. A retained TUI session retains that same origin and
transport epoch; a new workspace is needed to enable fetch if it was created
without fetch.

The owned fetch runs from the caller directory for relative transport commands
but explicitly targets the owned Git directory and worktree. Trusted helpers
and commands can have external effects; this is not a host filesystem sandbox.
The built-in credential-store helper is replaced by an inert marker when its
configured or default files resolve inside the caller worktree, Git directory
or common directory, or when its options or default locations cannot be
interpreted safely. In particular, an unset HOME does not use Git's complete
platform-specific fallback behavior; Windows compatibility for that case is
not guaranteed. Git still selects helpers by URL and applies ordered resets; only invocation of
the marker fails the review, even if the fetch itself succeeded. Objects and
refs fetched before that failure remain confined to the owned repository. Cookie
saving for the origin is refused because it can write to the caller. For a credential-bearing or
query-bearing HTTP origin, a configured cookie-saving policy cannot be safely
inspected and is refused. Non-UTF-8 admitted settings are refused. Replayed
transport configuration values are not placed in arguments, repository config,
review artifacts or diagnostic command labels; they exist in the fetch child
environment and are not protected from other processes of the same user. The
origin URL is still stored in the owned repository and may appear in artifact
metadata; inline credentials in that URL have not been removed by this change.
Git tracing is disabled for discovery and owned fetch; failure diagnostics redact known transport
values. Arbitrary output from trusted helpers is not a confidentiality boundary.
Remote setup explicitly rejects an origin URL that is not valid UTF-8,
including with `--no-fetch`, because this transport path cannot preserve it
losslessly. It also surfaces origin inspection errors; an unreadable origin is
never treated as an absent remote and cannot silently suppress requested fetches. Concrete output collision checks still protect the original caller's
tracked files and aliases. Remote home/output/Cargo/uv write roots must be outside
the caller; an internal override is refused rather than silently dropping its
protection. The same namespace admission runs before each retained-session
analysis, so a late output/cache redirect is refused before directory allocation. Snapshot-integrity and exact owned-output pre/postimage checks remain
active. Ambient local reviews retain their existing caller baseline.
Cargo/uv scratch planning carries the original caller identity through both
headless and TUI dispatchers, including pre-sync. It rechecks configured and
effective roots and descendant links for late redirects before tool commands.

`00_summary/EXECUTION_ROOTS.json` records caller, execution repository, target and
output separately. Its `path_encoding: utf8_lossy_display` marks these strings
as display paths, including on Unix paths containing non-UTF-8 bytes. It
explicitly reports `host_write_confinement: false`.
The live pack preserves those local operational locators. The ZIP is a portable
projection: it replaces them with non-resolvable roles (`path_encoding:
portable_roles`) and rewrites its own manifest for the projected bytes. Raw
patches are unchanged. Display excerpts in the portable report can contain
path substitutions. The JSON marks affected loop snippets with
`snippet_redacted: true`.
This is separation of Git ownership and ordinary execution paths, not OS access
control: arbitrary tests/plugins may still address absolute host paths. Default
host home/tool caches and target-owned external links are not made into a sandbox
by this change. The issue #69 Semgrep baseline planner, pinned range and
cancel/timeout process cleanup remain unchanged; its resets operate only on the
owned detached snapshot. No new sandbox backend is required to run a review.
