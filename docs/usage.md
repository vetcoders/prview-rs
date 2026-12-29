# prview usage guide

This document is the user guide for `prview`.
If you want to work on the repo, see `docs/development.md`.
If you want to understand the architecture, see `docs/architecture.md`.
For the `prview.toml` and `.prview-policy.yml` configuration files, see `docs/configuration.md`.

## Installation

### From source

```bash
cd prview-rs
cargo build --locked --release
./target/release/prview --help
```

### Globally (cargo install)

```bash
cargo install --locked --path .
prview --help
```

Full installation details, including release binaries and checksums, are in `docs/INSTALL.md`.

## Execution consent

The default invocation generates an analytical pack without running project
tools. All project tool checks are recorded as **NOT_RUN** (`skipped`, with the
reason `project execution not authorized`). No successful result, command or
exit code is fabricated. Source parsing, Git object analysis and PrView's owned
static analyzer workers remain available. Git/GitHub transport uses the
operator's trusted installed tools and authentication configuration.

```bash
prview --deep                              # analysis; project checks NOT_RUN
prview --deep --allow-project-execution    # acknowledge project code execution
prview fix --allow-project-execution       # acknowledge mutating fixers
prview gate --allow-project-execution      # permit tools within the gate preset
prview --ci --allow-project-execution      # explicit CI execution consent
```

For subcommands, put the command name before the consent flag, for example
`prview gate --allow-project-execution` or `prview fix --allow-project-execution`.
The existing CLI grammar treats root-level review options before a command as
an ordinary branch review, so the command-first form preserves its meaning.

The acknowledgement applies only to this invocation. It does not enable checks
disabled by the selected preset. It is independent of `--full-tests`, `--with-tests`,
`--with-lint`, `--security-full`, the chosen target and project policy files.
There is no persistent trust store. TUI and watch retain the invocation's setting.
An unchanged `--update` cannot reuse an authorized pack without new consent, or
reuse an inert/legacy pack as execution after consent is granted.

Without consent, dependency setup (`uv sync`), Cargo scope metadata, language
tools, context-only tools and tool-version probes are suppressed. `doctor` also
requires consent for toolchain probes. State/worktree analysis does not execute
configured Git filters. Fix refuses without the flag. Skipped check evidence
feeds the existing canonical merge decision as incomplete/review-required,
including when project policy labels a check ignored. Context artifacts already
deferred by a preset keep that preset's reason; enabling consent does not override
the preset.

Exact-target snapshots never run Git clean, smudge or process filters. PrView
checks the effective checkout configuration, including pinned submodules. An
independent remote review retains the caller's effective filter requirements
for the root and module stores as process-owned evidence. It does not copy
driver commands into the review repository or execute them to classify input.
An optional undefined driver, a clean-only driver, or a configured checkout no-op
can retain normal source analysis. A required unavailable driver, a configured
smudge/process transformation, an invalid encoding attribute, or an unsupported
`working-tree-encoding` (such as UTF-16LE) prevents source stages from using raw
Git blobs as materialized source. PrView refuses before static analysis, checks,
presync or context, reports the affected path and `NOT_RUN`, and produces no
verdict. This refusal applies without execution consent as well. UTF-8/UTF8 and
unset/unspecified encoding controls remain supported. PrView neither downloads
LFS data nor runs custom drivers to repair that input.
For pinned submodules, built-in conversions that would change the retained raw
bytes (for example CRLF or ident expansion) also leave source materialization
unconfirmed. Byte-identical cases remain supported. Deep/CI baseline comparisons
are unavailable when baseline conversion cannot be confirmed, even if a Git
archive could be extracted. A confirmed baseline proof checkout is released
before archive extraction, so both full temporary copies do not remain resident
through baseline analysis.

This is **not a sandbox**: with consent, project code can access the host as the
running user. Process supervision, temporary snapshots and caller drift checks
do not provide host-write confinement. Review only code you are willing to run,
or run authorized checks in an isolation environment you manage.

Examples elsewhere in this guide describe the selected check budget. Add
`--allow-project-execution` whenever you intend those project checks to execute.

## Basic usage

### Auto mode (default)

```bash
prview
```

Automatically:
- detects the profile (JS/Rust/Python/Mixed)
- uses the current branch as the target
- diffs against the repo's default base
- in standard mode, generates the full artifact pack
- with execution consent, runs tests and lint by default, unless you pick a lighter mode (`--quick`, `--update`, `--ai-only`) or an explicit `--skip-*`

The profile is detected from the tree being reviewed. An explicit target
(`--pr`, `--target-sha`, `--remote`, or even `HEAD`) derives markers from regular
files in the pinned Git tree. A committed symlink to a marker or source path
does not make the operator's files part of the target profile. Uncommitted
additions or deletions in the checkout cannot change that profile. The TUI
uses the same profile selection as headless runs.
Exact target snapshots expand committed submodules from local pinned Git
objects without fetching. If the pinned submodule commit is unavailable
locally, the review stops with its path and object ID rather than scanning an
empty submodule directory.
Profile detection and Cargo-root planning expand those same pinned objects,
including nested gitlinks. A `project.cargo_root = './backend/'` can select a
regular `Cargo.toml` committed inside the `backend` submodule even when the
operator has checked out another submodule revision or deleted its manifest.
Symlink manifests and symlink components of the Cargo root never supply
project markers, including inside submodules.
Its header and check list refresh before checks start, including when a later
analysis in the same TUI session selects a different target.
An ordinary target-less local review uses the live checkout. `--profile` still
chooses the requested profile kind; its project markers come from the reviewed
tree. An absolute `project.cargo_root` outside the repo remains valid for that
ambient local review.
For an exact target, relative manifest Cargo roots such as `backend`,
`./backend`, and `backend/` resolve to the same tracked directory. Paths that
escape the pinned tree do not select Cargo checks.
For library callers, `App::from_config` keeps a supplied `Config.profile` when
`requested_profile` is `None`. Set it to `Some(Profile::Auto)` to request the
same target-derived detection used by the CLI.
A caller that edits `Config.profile` after `Config::from_cli` also keeps that
manual choice when passing the config to `App::from_config`.

The `prview` tool can analyze repositories that use any base branch
(`develop`, `main`, `master`, etc.); by default it resolves the first of
`develop`, `main`, `master` that exists.

When structural heuristics use target/base snapshots, Loctree reads the selected
Git archives without attaching local `node_modules`. Installing a dependency
in the operator's checkout therefore does not change import resolution in those
snapshots. Dependency files committed to the reviewed revision remain visible;
language checks have their own dependency handling and provenance.

### Quick mode

```bash
prview --quick
```

Skips tests, lint, and heuristics. Diffs and core artifacts only.

`prview --quick` analyzes the current local branch (`HEAD`) and compares it
against the bases resolved for the current repo. It does not pick a PR number
automatically.

To review a specific GitHub PR:

```bash
prview --pr 23 --quick
```

### Gate mode

```bash
prview gate
prview gate --json
prview gate --base origin/main
prview gate --base "$GIT_PUSH_BEFORE" --exact-base

# Only for trusted code in a trusted environment
prview gate --strict --allow-project-execution
prview gate --strict --fail-on-warnings --allow-project-execution
```

`prview gate` runs the standard fast gate profile, consumes the existing
policy/merge-gate verdict, and exits with a stable automation contract. It does
not compute a second verdict path.

| Exit code | Meaning |
|-----------|---------|
| `0` | `PASS`, advisory `CONDITIONAL`, or typed warnings-only under `--strict` |
| `1` | `BLOCK` |
| `2` | Review-required under `--strict`, or warnings-only with `--strict --fail-on-warnings` |
| `3` | Gate execution failed before a trustworthy verdict was available |

`--json` makes stdout machine-readable (`schema_version: "gate-json/v1"`) with
the verdict, `enforcement_disposition`, caveats, blocking issues, and artifact
paths. Only a schema 2.3 or 3.x pack with typed warning proof can use the warnings-only
strict exception; older or malformed packs remain strict-rejected.

`--base <REF>` replaces base auto-detection (`develop`/`main`/`master`) with an
explicit branch, tag, or commit; an unresolvable explicit base exits `3`.

`--exact-base` (which requires `--base`) reviews `<REF>..HEAD` literally instead
of normalizing the base to its merge-base with the target. Normalization is the
default for every base and is what makes a review match GitHub's three-dot
"Files changed" view; `--exact-base` is for the one caller that asks "what did
this push deliver?", where a force-push makes the merge-base range a different,
larger range than the push produced.

Local pre-push hook recipes, base selection for CI `push` events, and the
recommended Shadow -> Warn -> Block rollout are in
[`docs/gate-playbook.md`](gate-playbook.md).

#### Gate profile and measured pre-push budget

`prview gate` applies its own deterministic pre-push profile. It runs as a
quick, quiet review and does not inherit global step opt-ins such as
`--with-tests`, `--with-lint`, `--with-security`, or `--security-full`.

Effective profile:

| Surface | Gate behavior |
|---------|---------------|
| Rust / Cargo | `Cargo check` runs; `Clippy`, `Rustfmt`, `Cargo test`, and `Cargo audit` stay visible as skipped checks |
| Security | Semgrep runs when the `semgrep` binary is available, unless `--skip-security` is explicit |
| Geiger | `Cargo geiger` is out of the gate profile |
| Tests, lint, bundle, heuristics | Disabled for the pre-push gate budget |
| JS/TS | Existing JS checks only run when repo-local `node_modules` tools exist; they are not part of the measured budget below |

Measured on 2026-07-06 with a prebuilt release binary
(`target/release/prview`); compile time is excluded.

| Repo checkout | State | Runs | Wall times | Mean | Verdicts | Dominant measured check |
|---------------|-------|------|------------|------|----------|--------------------------|
| `prview-rs` | `feat/gate-core`, W1-B worktree dirty | 2 | 8.73s, 7.36s | 8.05s | `CONDITIONAL` / exit 0 | Semgrep 4.41s; `Cargo check` cached |
| `pensieve` | `chore/deprivatize`, clean checkout, 14 commits behind origin | 2 | 48.27s, 45.95s | 47.11s | `CONDITIONAL` / exit 0 | Semgrep 32.78s |

### GitHub Actions

This repository ships a composite Action at `action.yml` for external CI usage.
It installs `prview`, runs `prview gate --json`, and maps the step result only
from the gate exit-code contract:

| Exit code | Action result |
|-----------|---------------|
| `0` | success (`PASS`, advisory `CONDITIONAL`, or typed warnings-only in strict mode) |
| `1` | failure (`BLOCK`) |
| `2` | failure (strict review-required, or warnings-only with `fail-on-warnings`) |
| `3` | failure (gate execution error) |

Advisory pull request example. Project commands stay disabled, so inspect
the reported `NOT_RUN` checks even when the Action succeeds.

```yaml
permissions:
  contents: read
  security-events: write

jobs:
  prview:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
        with:
          fetch-depth: 0
          persist-credentials: false
      - uses: vetcoders/prview-rs@v0.9.0
        id: prview
        with:
          strict: "false"
          version: "0.9.0"
      - uses: github/codeql-action/upload-sarif@v4
        if: ${{ steps.prview.outputs['sarif-path'] != '' }}
        with:
          sarif_file: ${{ steps.prview.outputs['sarif-path'] }}
```

With `strict: "false"`, `CONDITIONAL` exits `0` and `BLOCK` exits `1`.
For trusted code on a trusted runner, the
[required check example](gate-playbook.md#ci-required-check) pairs
`strict: "true"` with `args: --allow-project-execution`. Without permission,
project checks are skipped and strict mode exits `2`. Strict mode also
rejects degraded analysis. It accepts a typed warnings-only result unless
`fail-on-warnings: "true"` is set.

On `push` events the checkout is the pushed tip, so a push to the default
branch auto-detects that branch as its own base and reviews an empty change.
Pass the pre-push commit through `args`
(`--base ${{ github.event.before }} --exact-base`, guarded to push events);
`--exact-base` keeps a force-push reviewed as the range it delivered. Both flags
are available in the 0.9.0 runtime. The Action forwards `args`. The guarded example,
version requirement, and edge cases are in
[`docs/gate-playbook.md#choosing-the-base`](gate-playbook.md#choosing-the-base).

The Action prefers `cargo-binstall` when that binary is already available on the
runner and falls back to `cargo install prview --locked --force`. The base gate
exists from `0.6.0`; typed warnings-only enforcement and the
`fail-on-warnings` Action input ship from `0.8.0`. The example pins both the
Action and the runtime to 0.9.0.

SARIF upload requires `permissions: security-events: write`. prview writes
`30_context/INLINE_FINDINGS.sarif` only when there are inline findings or
advisories. GitHub code scanning limits matter for large diffs: SARIF uploads
must be at most 10 MB after gzip compression, and GitHub displays at most 50
annotations per workflow step.

### Specific branch and base

```bash
prview feature/my-feature main
prview feature/x main
```

## Execution modes

| Mode | What it does |
|------|--------------|
| standard (default) | Full review with tests and lint enabled by default |
| `--quick` | Light pass: skip tests/lint/bundle/heuristics |
| `--deep` | All heavier checks enabled (including security and heuristics); tests stay narrowed to the change |
| `--ci` | Like deep, tuned for automation: no colors; non-zero on Block/quality failure; runs the FULL test suite |
| `--update` | Incremental rerun after new commits, skipping heavy checks unless forced |
| `--ai-only` | Minimal artifact pack for AI/review flows |

### Resource budget

`prview` defaults to `--resource-budget safe`: at most one whole-machine tool
runs at a time. Supported descendant pools receive up to two workers when the
machine has at least four logical cores and its observed one-minute load is
below `0.5/core`; otherwise they receive one. Unknown or invalid load stays
single-worker. The plan is selected once at startup, and stricter inherited or
repository worker limits still apply. This is the recommended setting for
ordinary developer machines.

A standard `--pr` review already skips tests by default, but can still perform
a full `cargo check`. Its snapshot builds use a separate persistent directory
at `~/.prview/cargo-target/<repo>`, so the first Rust review can compile a cold
dependency graph even when the developer's own `target/` is warm. Two workers
allow independent dependencies to build in parallel without admitting another
check concurrently. The result cache replays a completed check for the same reviewed commit;
`--no-cache` disables that replay, but does not clear the Cargo build directory.

Under `safe` the budget is a single permit and admission is fair-FIFO, so
**every check runs one at a time, light ones included** — a check that has not
been admitted is waiting for the machine, not stuck. On a large repository the
whole stage therefore takes roughly the sum of its checks. A queue alone does
not prove a hang; use each check's elapsed time and the recorded stage timings
to identify the expensive work.

The progress line reports this directly:

```
● Running: Vitest (312s) · Queued: waiting for run resources — Cargo check, Clippy, TypeScript
```

- the counter after each running check is **that check's own elapsed time**,
  measured from the moment the run admitted it. It is not the stage wall clock,
  so a large number means that check has genuinely been working that long;
- no timeout is quoted beside it, deliberately. A check's clock starts at
  admission, but the timeout that kills it starts when its command is spawned,
  and some checks probe first (Pytest runs a bounded version probe,
  `cargo geiger` a `cargo metadata` call). Printing the two as a ratio would
  show impossible values such as `931s/900s` for a check whose command is still
  inside its limit;
- a check that reaches its limit (a fixed default per command, raised by an
  explicit longer `--deadline` or lifted by `--no-deadline`, see *Run
  deadline*) is stopped and reported as **timed out, no result**: the row keeps the command that was stopped and its limit
  (`timed_out_after_secs` in `20_quality/<id>.result.json`, `exit_code: null`),
  and `MERGE_GATE.json` gives `timed out after <N>s, no result` as the check's
  `reason`. It stays `status: error` / `class: FAIL` and is never classified
  as pre-existing, so a timeout can never make the verdict greener. Its
  `20_quality/<id>.log` starts with that statement and then holds what the
  command printed before the stop, under a heading that says it is partial
  output and not a result (the last 256 KiB, split between stdout and stderr,
  invalid UTF-8 replaced). Nothing parses it into findings, counts, a pass or a
  failure, and nothing caches it. For `cargo test`, tests libtest reported as
  running for over 60 seconds without a later result are named on stderr as
  still running when stopped;
- under `balanced` several checks can be running at once and each carries its
  own counter;
- queued checks have not started, so they have no elapsed time of their own,
  and the "still running after Ns" notice ignores them for the same reason. The
  wait is stated without guessing its cause: a queued check may be waiting for a
  machine-budget permit or, in the cargo family, for the shared `target/` lock,
  and the line does not claim to know which.

`--resource-budget balanced` is an explicit throughput opt-in. It still admits
at most two capped heavy parents and never creates more parent permits than the
detected logical-core count; a one-core host therefore remains single-parent
and single-worker. Cargo/rustc receive `CARGO_BUILD_JOBS`, Cargo test binaries
receive `RUST_TEST_THREADS`, and Semgrep receives `--jobs`.
Vitest remains capped at one CLI worker in both budgets because a higher CLI
value would override and raise a repository's stricter `maxWorkers` setting. Tools without
a stable portable cap (including tsc
and ESLint across supported project versions) remain serialized. High current
load, or an unavailable load reading, backpressures the effective plan to
`safe`. Inherited `CARGO_BUILD_JOBS`, repository Cargo `[build].jobs`, and
positive inherited `RUST_TEST_THREADS` values remain operator ceilings: prview
may lower an effective limit to the active plan, but never raises it. Cargo config is
resolved from the exact reviewed cwd, including a materialized remote snapshot,
using Cargo's nearest-scalar and legacy-`config` precedence. An unreadable,
invalid, zero-valued, or include-dependent `build.jobs` contract fails closed
to one worker instead of guessing a wider limit. Configuration planning opens
only bounded direct regular files; a symlink, device, FIFO, or oversized config
also lowers the plan fail-closed and is never followed or read without a bound.
Signed inherited
`CARGO_BUILD_JOBS` values use Cargo's logical-core-relative semantics; invalid
or zero inherited values fail closed in the same way. An empty `CARGO_HOME`
falls back to the operator home rather than being mistaken for the reviewed cwd.

Cold Python environment setup and every later `uv run` apply the same cap to
`UV_CONCURRENT_DOWNLOADS`, `UV_CONCURRENT_BUILDS`,
`UV_CONCURRENT_INSTALLS`, and `CARGO_BUILD_JOBS` for Rust-backed Python
packages. Each uv pool is the minimum of the run plan, a positive inherited
environment value, and the matching project value from `uv.toml` or
`[tool.uv]`; `uv.toml` wins when both project files exist. Invalid or
unreadable concurrency authority fails closed instead of widening the run.
Pytest configuration reads are also capped at 1 MiB; an oversized candidate
fails the check before collection rather than falling back to another config.
The selected project-scoped uv authority is opened only as a regular file and
read up to 1 MiB before parsing; a FIFO, device, or oversized `uv.toml` or
`pyproject.toml` therefore cannot block or exhaust the synchronous planner.
An in-tree metadata symlink remains supported and is bounded at its resolved
regular target.
Python pre-sync and check runners resolve Cargo's effective `[build].jobs`
from their exact reviewed cwd as well, using the same precedence and
fail-closed rules as direct Cargo gates.
`pyproject.toml`, `uv.lock`, and any discovered `uv.toml` must resolve inside the
reviewed tree. An explicit in-tree `UV_CONFIG_FILE` replaces discovery, matching
uv's precedence. An enabled boolish `UV_NO_CONFIG` skips discovered `uv.toml`
and `[tool.uv]` concurrency values, while an explicit `UV_CONFIG_FILE` remains
authoritative even when both variables are set. The project manifest and other
metadata still require containment because uv and the selected Python tools
consume them independently of uv configuration discovery. `UV_PROJECT`,
`UV_WORKING_DIR`, and the legacy `UV_WORKING_DIRECTORY` are refused when they
redirect execution away from the exact reviewed root; an in-tree explicit
config remains the concurrency authority uv will actually use. User- and
system-level uv configuration is not currently reproduced by this project-level
resolver. When uv is unavailable, direct Ruff, Mypy, and Pytest invocations do
not parse `uv.toml`, `uv.lock`, `[tool.uv]`, or uv-only environment selectors;
those inputs cannot affect a process that will not consume them. Generic Python
metadata and the run's `CARGO_BUILD_JOBS` descendant cap remain in force.
Mypy that cannot be started is judged against what the check's own command
would provide. It is an `error`, not a skip, only when mypy's own
configuration exists (`mypy.ini`, `.mypy.ini`, `[mypy]` in `setup.cfg`,
`[tool.mypy]` or `[[tool.mypy.overrides]]` in `pyproject.toml`), or when
`uv run` selects it from `[project].dependencies` or a default dependency
group. The default group is `dev`, including legacy
`[tool.uv].dev-dependencies`. The project setting
[`[tool.uv].default-groups`](https://docs.astral.sh/uv/concepts/projects/dependencies/#default-groups)
can select a list, `"all"` or `[]`. Included groups are followed.
For a selected mypy dependency, prview also checks
[environment markers](https://packaging.python.org/en/latest/specifications/dependency-specifiers/#environment-markers).
For example, `mypy; sys_platform == 'win32'` only requires mypy on Windows.
On Linux, macOS and Windows the check evaluates `sys_platform`, `os_name`
and `platform_system` with `==`, `!=`, `in`, `not in`, `and`, `or` and
parentheses. It does not launch a Python interpreter to infer its version or
architecture. If applicability remains uncertain, a missing mypy is skipped
with an explanation unless another applicable declaration or mypy's own
configuration requires it. Broken TOML
or an invalid group selection leaves that configuration unchecked. This
project-level inspection does not reproduce environment overrides for uv
group selection. A bare `mypy .` installs nothing, so a dependency alone
never makes it an error. mypy declared only for
another tool or environment — pre-commit, tox, a Poetry or Hatch environment,
an unselected dependency group, an optional extra, `setup.py`, a `Pipfile` or a
requirements file (`*requirements*.txt`/`.in`, `requirements/*.txt`) — keeps
the check skipped as unavailable, with a one-line reason naming where it is
declared. With nothing found the reason names the files read and how far: up
to the repository root, or the check directory only when no `.git` is found
above it (a target snapshot). A file that could not be read (larger than
1 MiB, unreadable) makes the reason say the configuration was not checked. A
bare `mypy` that never started records no command, so the task ledger counts
it as a skip. The launcher's own message stays in `20_quality/mypy.log`.
Pytest also receives `PYTEST_XDIST_AUTO_NUM_WORKERS`; when project or inherited addopts request
xdist (`-n auto`, `logical`, or explicit `-n N`), prview caps only a dynamic or
too-large pool. An explicit smaller count and `-n 0` remain unchanged. A short,
isolated probe of the actual project pytest selects the matching supported
major/minor config-discovery rules; unsupported versions fail closed. The probe
disables conftest loading, so discovering the version does not execute project
`conftest.py` code. Prview then
passes `-c` for the single highest-precedence config inside the reviewed root,
or an explicit empty config when none exists, and fixes `--rootdir` to that
root. Malformed, unreadable, non-UTF-8, or conflicting recognized config and
addopts are reported instead of silently skipped. A standalone `--` in config
or inherited addopts is rejected because it would disable the later isolation
and worker-cap arguments. Xdist `--tx` and `--px` gateway options are rejected
because their process fan-out is independent of `-n` and cannot be bounded by
the numeric worker override. Parent-directory pytest
options therefore cannot change test selection or worker count. If the operator
already set a lower positive uv/Cargo value, prview preserves that stricter
limit. Arbitrary third-party PEP 517 backends can
still own private worker controls that no portable parent setting can infer;
they remain serialized as one Exclusive parent rather than being claimed as a
universally capped child pool. The same boundary applies to executable project
`conftest.py` code and third-party pytest plugins: Pytest remains Exclusive, but
prview does not claim to infer arbitrary plugin-created processes or xdist hook
mutations.

When Pytest runs in a reviewed snapshot, prview first starts it with a null
config, disabled plugin autoload, empty plugin/addopts environment and no
conftests. A temporary bootstrap plugin supplies fresh `HOME`,
`USERPROFILE`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME`,
`XDG_STATE_HOME`, `XDG_RUNTIME_DIR`, `APPDATA` and `LOCALAPPDATA` directories.
The bootstrap then restores the original pytest environment and calls
`pytest.main` with the original bounded test arguments. Project and environment
addopts keep their native precedence, including early `-p` plugins and ini
overrides; pytest-managed project plugins and tests load after HOME is redirected.
Tests that census the default home directory therefore see snapshot-local data,
rather than the operator's live stores. The pytest log identifies this as
`prview: snapshot-local HOME/XDG`; command provenance includes both the
bootstrap options and the original test arguments after `--`.
The directories and plugin are retained through the run and removed together
when pytest finishes. Each concurrent run gets its own home.

The uv/pytest launcher still uses the existing tool and dependency environment.
Python's user package base is pinned before redirecting HOME, so user-installed
pytest and xdist subprocess imports continue to work. Existing `PYTHONPATH`
entries and explicit application-specific paths remain available. This is
isolation of default home/config lookups, not an OS filesystem sandbox. A local
checkout review keeps its original HOME/XDG behavior; only a snapshot enables
the temporary plugin. Ruff, Mypy and uv dependency preparation are unaffected.

Before checks start, the human preflight prints the requested/effective budget,
parent and child caps, expensive tools, and the cheap-first execution schedule.
The envelope is conservative; it does not pretend to predict exact future peak
memory.

This envelope covers review generation and its check/context subprocesses. The
explicit mutating `prview fix` command still invokes formatter/fixer toolchains
synchronously and is not yet governed by `--resource-budget`; do not treat the
review envelope as a product-wide cap for that separate command.

### Keep snapshot build output separate from review artifacts

For automated review runs with a dedicated artifacts directory, opt in to a
separate PrView state directory and pass an explicit pack destination:

```bash
# Capture the real home before any test harness overrides HOME.
real_home="$HOME"
line=field-a  # Use a distinct name for each independent review line.
run=run-001   # Choose a fresh name for every invocation.
artifact_root="$real_home/review-artifacts"

export PRVIEW_HOME="$real_home/.cache/cargo-targets/prview-$line"
prview --pr 123 --output-dir "$artifact_root/$line/$run"
```

The review pack is written to the explicit output directory. The run index
(`$PRVIEW_HOME/index.jsonl`), result cache, diagnostics, and other PrView state
remain in the selected home. Pass your usual review and execution flags when
using this layout. Use the same `PRVIEW_HOME` for subsequent history
queries. Existing pack retention rules still apply to explicit output paths.

Snapshot Cargo checks choose their own `CARGO_TARGET_DIR`. With the external
home above, the usual path is `$PRVIEW_HOME/cargo-target/<repo>`. If that
location would be visible in the caller's source tree (for example, an
unignored in-checkout home), PrView can relocate it to
`prview-managed-scratch/cargo-target/<repo>` under the system temporary
directory for that run. An inherited `CARGO_TARGET_DIR` alone cannot direct
snapshot checks.

Leave creation of the target directory to Cargo. Before cleaning, confirm
the effective target from the Cargo child process's `CARGO_TARGET_DIR`
during the check or its build output paths. Verify the per-repository
directory and its Cargo marker, and wait for all users of that cache to
finish. Run `cargo clean --dry-run --target-dir "$verified_target"` with
a suitable manifest before cleaning that same target. Preserve the
surrounding PrView state and other repositories' caches. This setup
performs no cleanup or migration of existing caches.

### Change-scoped test runs

prview decides, per ecosystem, how much of a test suite a change actually
requires, and then runs exactly that:

| What changed | `Cargo test` | `Vitest` |
|---|---|---|
| Rust source inside a workspace member | that package **and everything that depends on it**, as `-p <pkg>` arguments | unaffected |
| JS/TS source | unaffected | `vitest related <changed files>` — the tests that import them, directly or transitively |
| Nothing the suite covers | `Skipped`, `no tests related to the change` — no command runs | the same |
| Anything the decision cannot account for | the full suite, with the reason published | the full suite, with the reason published |

**Doubt always widens the run.** A manifest or lockfile, a build script, a test
config, a deletion or rename, a file under `tools/` or `fixtures/`, more than one
diff base, a file type neither selector can see — any of these runs everything
and says which fact widened it. A narrowing is never a guess.

**A full Cargo run is the whole workspace.** When the manifest at the cargo root
declares `[workspace]`, `Cargo check`, `Clippy` and a full `Cargo test` run with
`--workspace`, so a changed member that the root package does not depend on is
compiled, linted and tested — not skipped behind a green row. `default-members`
is ignored on purpose: a member that does not build on the reviewing host fails
these checks and is reported as a failure. A single-package repository keeps the
same commands; a narrowed run uses only its `-p` list.

A configured member uses its own package selection. For a pinned review,
prview checks the effective workspace root, lockfile and local dependency
paths against the snapshot. If it cannot establish membership or a required
path leaves the snapshot, the check reports an error. For a local checkout,
an uncertain set of cache inputs causes a fresh check. In particular, changing
only a member's features invalidates cached check and Clippy results.

**Blind spots, stated rather than hidden.** Vitest selects by the STATIC import
graph: dynamic imports with computed paths, files read through `fs`, templates,
JSON assets and env-driven branches are invisible to it. Cargo selects by package
membership and path dependencies: a test that reaches another crate through a
registry version, or reads a file with `include_str!`, is invisible the same way.
Both are covered by the escalation rules above wherever the change touches
something recognisable — but if your suite depends on data neither graph
contains, `--full-tests` is the answer.

`--full-tests` runs both suites in full regardless of the change, and the pack
records `full test run requested (--full-tests)` as the reason. Nothing else
changes: the same commands, the same caps.

**With execution consent, `--ci` runs everything; `--deep` narrows.** Narrowing exists to keep a
reviewer's laptop usable, and a runner is not a laptop — so the automation
preset pins both suites to the full run and the pack records
`full test run requested (--ci)`, naming the preset rather than an operator.
A local `prview --pr N --deep` stays change-scoped. `--ci --full-tests` is legal
and simply names the operator as the one who asked. `prview gate` is unaffected:
the gate profile runs no tests at all.

**Reading it in the pack.** Every `Cargo test` / `Vitest` row **with an executed
result** in `RUN.json`, `report.json` and `MERGE_GATE.json` carries a `scope`
object. A check that never ran at all — disabled by a preset, ruled out by the
profile, missing its tool — is listed as a pre-flight skip and carries no
`scope`: there is no command to describe, and a decision alone is not one.

The object holds `mode`
(`full` or `change-scoped`), the `reason`, how many inputs were considered, how
many units were selected out of what universe — Cargo counts packages, Vitest
counts the test files its reporter collected — and the `selector`, the exact
fragment of the command line that narrowed the run. The selector is a substring
of the `command` recorded in `20_quality/<gate>.result.json`, so the claim can be
checked against the command itself. `mode` describes what RAN: a run that
escalated at execution time reports `full`, never `change-scoped`. A narrowed or
skipped suite also adds an advisory line to `decision.review_caveats`; it never
moves the verdict.

An empty selection is reported as `change-scoped` with `selected: 0`, a null
selector and a `skipped` row. It is never reported as a pass — no suite ran. The
check proves that skip rather than leaving a blank: its row in
`20_quality/<gate>.result.json` carries `command: "<no command recorded>"`, and
the pack keys the empty selection on that record. A test row that was skipped
for any other reason — a missing tool, a preset, a crash — reports `full` with
`scoped execution not confirmed by the check`.

**In prose, too.** `PR_REVIEW.md` carries a `## Test Scope` section with one
sentence per suite that ran — `Cargo test: full run (manifest or lockfile
changed: Cargo.lock)`, `Vitest: change-scoped — 1 of 12 test files related to the
diff ran`, `Cargo test: skipped — no tests related to the change`.
The sentences use the `scope` objects above, so the prose and the JSON cannot disagree.

**How prview knows a narrowed Vitest run found nothing.** From Vitest's JSON
reporter, which the narrowed command carries (`--reporter=default
--reporter=json --outputFile.json=…`, written to a temporary file), never from
the words in its output — a test is free to print anything, including Vitest's
own "No test files found". Zero suites and zero collected files is the skip;
executed tests hand the verdict back to the exit code. If that report is missing
or unreadable, the row is an `error` saying the run could not be verified, not a
pass and not a skip. A full `vitest run` is untouched: same command, same
exit-code verdict.

### Run deadline

Every run is bounded. If the work does not fit in the budget, prview stops it
and says so — it never reports what it managed to finish as a verdict.

| Where | Default budget |
|---|---|
| a local run (`--quick`, `--deep`, plain) | 30 minutes |
| `--ci` | 60 minutes |
| `prview gate` | 60 minutes (`prview --deadline 2h gate` — the flag goes before the subcommand) |
| `--watch` | none: a watch session is a loop, not a review — `--deadline` is refused with it rather than ignored |
| `prview mcp` `run_review` (`deep`) | the local default it inherits from the CLI it spawns |
| `prview mcp` `run_review` (`quick`) | the server's own 120-second budget, which is always the tighter one |

```bash
prview --deep --deadline 2h        # a big repo, deliberately
prview --deep --no-deadline        # no net at all
```

`--deadline` requires a unit — `90s`, `30m`, `1h`, `1h30m`. A bare `30` is
thirty seconds to one reader and thirty minutes to the next, so it is refused
rather than guessed, and so is a number too large for the runtime clock to
hold. `--deadline` and `--no-deadline` cannot be combined.

**It is a safety net, not a scheduler.** The deadline decides nothing about
what a review checks: the change decides how much work is necessary (see
*Change-scoped test runs*), `--resource-budget` decides how gently that work is
done, and the deadline only decides what happens when the necessary work did
not fit. It never turns a partial run into a partial `PASS`.

**What an expired run leaves behind.** The governor stops granting budget and
kills the process groups the run started, then the run unwinds through its own
error path — the same path Ctrl-C uses, which is what removes the temporary
worktrees a killed process would leave on disk. Nothing it leaves is a verdict,
and `latest` and the run index are never touched:

- **Stopped during its checks or the heuristics after them**, it keeps what the
  checks finished as an *incomplete evidence* directory, written once every
  child process is gone, in the run directory a pack would have used (or the
  `--output-dir`). `00_summary/INCOMPLETE.json` carries `status: "incomplete"`,
  `reason: "deadline exceeded"`, `deadline_secs`, `stage` (`checks` or
  `heuristics`) and four lists: `checks_finished` (each with its `status`,
  `duration_secs` and the paths of its result and log), `checks_interrupted`
  (running when the deadline fired), `checks_not_started` and
  `checks_skipped`. Each finished check also has its
  `20_quality/<id>.result.json` and `<id>.log`, exactly as a full pack writes
  them, so a check that finished FAILED reads failed. What counts is what the
  deadline did to each check: one whose tool it killed, or whose next command
  it refused, is *interrupted* — never reported as finished, failed or passed,
  and never cached, because a killed tool exits like a failing one. A check
  whose tool exited on its own before the deadline keeps its result, even if
  the check was still processing it when the deadline fired; that result is
  genuine and caches like any other. A check whose after-run caller
  verification did not succeed once the run was cancelled is not vouched for
  and counts as interrupted. Checks still settling when the deadline fires get
  up to 10 seconds to do so. What an interrupted check had printed goes to
  `20_quality/<id>.partial.log`, referenced as `partial_log` in its
  `checks_interrupted` entry, with `still_running` naming any slow `cargo test`
  tests that had not reported a result. It has no `result.json`.
  If the deadline interrupts test selection (`cargo_metadata`) or Python
  setup (`uv_sync`), that step gets its own entry and any captured output.
  Checks waiting for setup remain in `checks_not_started`.
  There is no `MERGE_GATE`, `report.json`,
  `RUN.json`, `SANITY`, `PR_REVIEW.md`, `AI_INDEX.md`, dashboard or ZIP. The
  terminal names the directory and lists the finished, interrupted and
  not-started checks before the deadline line.
  If the checkout changed or its final verification timed out, the marker
  records `reason: "caller drift"` and moves the earlier checks into
  `checks_untrusted`. Each has a `reported_status` and an `.untrusted.log`.
  The finished list is empty and no result files are written. A stopped
  Semgrep scan retains its partial output in the log, along with the scan
  directory in the provenance of any completed error result.
- **Stopped during artifact generation**, it removes every success-shaped
  surface and writes `00_summary/INCOMPLETE.json` with
  `reason: "deadline exceeded"`, `deadline_secs`, and the stage it reached.
- **Stopped before the checks began**, it leaves nothing.

Writing the evidence is bounded (20 s) and best effort: if it fails or the
filesystem stalls, stderr says so and the run still exits 3. A Ctrl-C while it
is being written exits 130 at once. Every reader treats
such a directory as what it is — `--update` never reuses it, `prview runs
--rebuild` registers only directories that carry a `report.json`, so neither
evidence nor a directory left without any marker comes back as a run, the MCP `verdict` tool reports it as a run that did
not complete, and `findings` / `read_artifact` refuse it like any unfinished
run. A Ctrl-C during the checks still leaves nothing: the operator is present,
has watched each finished check print its own line, and may press Ctrl-C again
to exit at once (the MCP server also stops a quick review with Ctrl-C when its
own budget runs out). The TUI honours `--deadline` and the per-command limits
below, but keeps no incomplete evidence when its deadline fires.

**An explicit `--output-dir` is single-use.** It must name a new directory (or
the one an MCP reservation prepared), and that is now checked before any check
starts, with the same message the pack writer gives. A deadline that keeps
evidence in it, or stops artifact generation there, leaves it occupied, so the
terminal says a rerun needs a new `--output-dir`; rerunning with the same one
fails at once instead of after the checks.

**Retention of incomplete runs.** When a later review publishes, prview
can remove the oldest managed incomplete runs, including their logs.
The default limits are 20 per branch, 200 per repository and 5 GiB in
total, counted separately from completed reviews. Keep an explicit
`--output-dir` if you need to retain diagnostics beyond those limits.
A directory is eligible only if its own `INCOMPLETE.json`
names it as its `artifacts_root`, which evidence records only once it is fully
written. That covers evidence and packs cancelled
during artifact generation in directories prview allocated, including the run
directories MCP reviews use. Evidence in an explicit `--output-dir` never
records one and is never removed, and neither is a pack kept after a caller
drift.

**An explicit budget also governs per-command limits.** Long commands have
fixed default caps — 900 s for the Cargo checks that compile the project
(`cargo check`, Clippy), 300 s for other check commands (TypeScript, ESLint,
Stylelint, Ruff, Mypy, Semgrep, `cargo audit`, `cargo fmt`, `uv sync`…), 900 s
for a test command (`cargo test`, Vitest, Pytest), 600 s for `cargo geiger`.
The compile cap is 900 s because a cold large workspace under the default
`safe` budget (one Cargo job) measured 212 s on one run and was stopped at
300 s on another, against 39 s warm. The rule is: **when
you set a budget longer than the mode's default (`--deadline` above 30 minutes
locally, above 60 minutes for `--ci` and `prview gate`), no check or test
command is capped below that budget, and with `--no-deadline` none is capped at
all.** Without those flags, and with a budget at or below the default, the
default caps apply unchanged, so a tighter deadline never loosens anything. A
command that does hit its cap still reports the limit it actually ran under
(`timed out after <N>s, no result`). Under `--no-deadline` nothing but you stops
a hung command, so the "still running" notice repeats every 15 minutes for as
long as a check runs — on stderr when stdout is reserved for `--json` or
silenced by `--quiet`. Short bounded probes (tool version checks, `cargo
metadata`) and the loctree heuristics keep their own limits. The MCP server's
120-second quick budget is a budget of its own and leaves the caps at their
defaults.

**Exit 3, not 130.** An expired run exits `3`, prview's existing "could not
reach a trustworthy verdict" code, and prints the budget it spent plus how to
change it. `130` stays what it has always meant: the operator pressed Ctrl-C.
The distinction matters in automation — a job that retries on `130` because a
human cancelled should not retry on a run that will exhaust the same budget
again.

The defaults come from measurement, not taste: a full `--deep --no-cache`
self-review of prview-rs took 616 seconds on a 14-core machine and 514 seconds
on a 24-core one in September 2026, `cargo test` being most of both. The local
default is roughly three times the slower of those — long enough that an honest
review never meets it, short enough to end a stuck one while you are still
watching.

### Test selection

`--tests-pattern PATTERN` is runner-aware rather than one portable regex:

| Runner | Selection contract |
|--------|--------------------|
| Vitest | Regular expression passed to `--testNamePattern` |
| Cargo/libtest | Literal substring only; regex metacharacters and values beginning with `-` are rejected before Cargo starts |
| Pytest | Not currently filtered by this flag |

A Mixed JS/Rust review runs both Vitest and Cargo with the same value, so the
portable contract is their literal intersection. A regex-specific value makes
the Cargo check `ERROR`; use a literal substring common to both runners, omit
the shared selector, or run runner-specific test commands separately.

`--tests-pattern` filters INSIDE whatever the scope decision selected; it never
widens a narrowed run and never replaces the selection. On a change-scoped run
the two compose: the packages or files come from the change, the pattern picks
tests within them.

A filtered Cargo run is `ERROR`, not `PASS`, unless standard libtest summaries
prove that at least one selected test executed. This prevents both zero-match
false greens and option-shaped values such as `--no-run` from turning a test
gate into compile-only success. Custom Cargo harnesses without a verifiable
libtest summary therefore require an unfiltered run or a separate runner-aware
profile.

## Quick cheat sheet

```bash
# 1) Fast daily check of the current branch
prview --quick

# 2) Check a specific GitHub PR
prview --pr 23 --quick

# 3) Deeper PR analysis (tests + lint + full gate)
prview --pr 23 --deep --allow-project-execution

# 4) Compact JSON for automation (stdout = JSON only)
prview --pr 23 --quick --json --quiet

# 5) Automation gate with contractual exit codes
prview gate --json

# 6) Pick up new commits without a full run
prview --update

# 7) Fast machine-readable repo state (branch, HEAD, dirty, latest run)
prview state --json --fast
```

State statistics and hot files follow native `git diff HEAD`: staged edits
restored to HEAD in the worktree disappear, while staged deletions preserve Git's
index semantics even if an untracked replacement exists at the same path.
When Git would need an unsupported clean/process conversion or encoding to
establish those counts, the state probe reports unavailable instead of running
the driver or publishing guessed dirty/churn values. MCP reports this case as
`state_unavailable`; it does not mean the path stopped being a Git repository.

## zsh aliases (`prv`, `prvpr`, `prvjson`)

The repo ships a ready-to-source file:

`tools/shell/prview-aliases.zsh`

To wire it up:

```bash
echo 'source $HOME/Git/prview-rs/tools/shell/prview-aliases.zsh' >> $HOME/.zshrc
source $HOME/.zshrc
```

## Flags

This is a practical shortlist of the most common flags.
The full, always-current option list is available via:

```bash
prview --help
```

### Presets

| Flag | Effect |
|------|--------|
| `--quick` | Skip tests/lint/bundle/heuristics |
| `--allow-project-execution` | Explicit per-invocation acknowledgement for project commands; false by default, not a sandbox |
| `--deep` | Enable all checks (including security and heuristics); project tools still require execution consent |
| `--ci` | CI mode: all checks, no colors; Block/quality failure exit |
| `--ai-only` | Minimal checks, AI context pack only |

### Step control

| Flag | Effect |
|------|--------|
| `--with-tests` | Force tests on when a preset disabled them; also restores tests for standard `--remote-only` |
| `--skip-tests` | Skip tests |
| `--with-lint` | Force linters on when a preset disabled them; also restores heavier Rust lint for standard `--remote-only` |
| `--skip-lint` | Skip linters |
| `--with-bundle` | Enable the bundle build |
| `--skip-bundle` | Skip the bundle build |
| `--with-security` | Raise the heavy security posture (does not add cargo-geiger or full-tree Semgrep) |
| `--skip-security` | Skip Semgrep and heavy security checks; cargo-audit follows the selected profile |
| `--security-full` | Full security tier: runs full-tree Semgrep and adds cargo-geiger's unsafe scan (slow; off even under `--deep`) |
| `--resource-budget safe\|balanced` | Select the whole-machine envelope (`safe` is the default; `balanced` is capped and load-aware) |
| `--tests-pattern PATTERN` | Filter Vitest by regex or Cargo/libtest by literal substring; Mixed uses the literal intersection and Pytest remains unfiltered |
| `--full-tests` | Run every test regardless of what changed, disabling change-scoped narrowing for this run (implied by `--ci`) |

An explicit `--skip-security` disables Semgrep before tool discovery, including
in quick review runs. This is separate from the heavy-security opt-in; an
ordinary run without `--with-security` still uses the default Semgrep scan.
The explicit opt-out is a declared mode skip. If policy requires Semgrep at
`block` severity, the missing scan requires review and leaves analysis incomplete.
A required scanner that is unavailable without an explicit opt-out still blocks.
Cargo audit retains its separate lint/security eligibility; quick and gate
profiles can skip it when both settings are disabled.

By default, Semgrep is scoped to the change when prview can resolve a clean git
baseline: it passes Semgrep `--baseline-commit <merge-base>` so existing
findings outside the diff do not degrade the merge verdict. If the worktree is
dirty or the merge-base is unavailable, prview falls back to a full scan and the
artifact classifier still separates introduced from pre-existing findings.
Semgrep parse/scan errors remain surfaced even when no rule findings are
introduced. When Semgrep reports paths in `errors[]`, the merge decision caveats
name the files that were only partially parsed, so the reviewer does not need to
open the raw tool log to discover the analysis gap. Up to ten paths are shown in
the caveat, followed by a remaining count when necessary.

Cargo-audit advisories are baseline-classified as `new`, `pre-existing`,
`resolved`, or `unknown-baseline`. If `Cargo.lock` did not change, every current
advisory is safely pre-existing. If it changed, prview audits the base lockfile
governing the same Cargo root as the live check (a member lock first, then the
workspace lock) and compares advisory, package, and locked version. Inability to
establish that base remains explicit as baseline `unavailable`; current
findings stay unclassified, including for lock-only changes, instead of being
inferred from manifest deltas. Invalid or truncated current tool output fails
the check and uses a separate `current-unavailable` baseline state; it is never
interpreted as a clean report.

An intentionally omitted check is described as “Not executed by this PrView
run. External CI status not included.” The reason from this run is retained;
prview never treats an absent local execution as evidence that an external CI
job passed or failed.

### Profiles

| Flag | Effect |
|------|--------|
| `--profile auto` | Auto-detect (default) |
| `--profile js` | JavaScript/TypeScript only |
| `--profile rust` | Rust only |
| `--profile python` | Python only |
| `--profile mixed` | All available |

### Special modes

| Flag | Effect |
|------|--------|
| `--update` | Incremental update (skip heavy checks) |
| `-R, --remote` | Analyze a branch from origin/ |
| `--remote-only` | Resolve bases from origin/* only; a faster remote-review preset in standard mode |
| `--local-only` | Resolve bases from local refs only |
| `--policy-file <path>` | Path to `.prview-policy.yml` |
| `--policy-mode <shadow\|warn\|block>` | Override the policy mode |
| `--why-blocked` | Explain why the merge gate is blocking |
| `--deadline <time>` | Bound the whole run at `90s` / `30m` / `1h30m` instead of the default (30m local, 60m `--ci`); a unit is required |
| `--no-deadline` | Remove the whole-run deadline; the run ends only on its own or on Ctrl-C |

### Output

| Flag | Effect |
|------|--------|
| `-q, --quiet` | Minimal output |
| `--json` | JSON output |
| `--no-color` | Disable ANSI colors |
| `--no-zip` | Skip ZIP creation |
| `--no-dashboard` | Generate static `review.html` instead of the interactive `dashboard.html` |
| `--soft-exit` | Always exit 0, whatever the checks found |
| `--fail-on-warnings` | With `--ci`: also exit 1 when any check reports warnings |

### `--ci` exit codes

`--ci` is the automation variant of the plain review run: it exits `1` on a `BLOCK`
verdict or a broken quality gate, and `0` otherwise. Warning-level signals — a
formatter delta, an unmaintained-crate advisory, lint warnings — are advisory:
they can keep the verdict at `PASS` or `CONDITIONAL` and surface as review
caveats, but they do not fail the process. Add `--fail-on-warnings` to opt into
exit `1` for `--ci`; that top-level flag still requires `--ci`. The gate
subcommand exposes its own equivalent lane as
`prview gate --strict --fail-on-warnings`, which exits `2` for typed
warnings-only (see `docs/gate-playbook.md`).

`--fail-on-warnings` counts the artifact pack's canonical typed warning tally,
not only the CLI's in-memory check list. That tally includes `checks[]` plus the
validated inline-findings warning source. The artifact run also generates
further checks — `public_api_diff`, `unsafe_audit`, `ghost_refs` and the
synthetic `heuristics_loctree` — which reach `MERGE_GATE.json` and the dashboard
but never the in-memory report the plain tally is built from. The `--json`
summary states both numbers:
`checks_summary.warned` is what the CLI ran, `checks_summary.warned_in_pack` is
the complete count the flag keys off, and it is always the larger of the two.

Strictness follows the `--ci` you typed, not the preset label the run reports.
`--update` outranks `--ci` when the execution preset is resolved, so
`prview --ci --fail-on-warnings --update` publishes `mode.execution_mode:
"update"` — and reading strictness off that label made both `--ci` exits
(`!quality_pass` and the warning hardening) silently inert for exactly the
combination CI jobs use.

An `--update` run with no new commits can reuse a matching published pack.
It recomputes the review if the source/test matching definition is missing
or has changed, even at the same commit.
It requires a valid `00_summary/SANITY.json` and an entry in the run index
with the same run ID and directory. A directory left by an interrupted
publication is insufficient, even when it contains both JSON reports.
The exit code is derived from the reused pack. A reused `BLOCK` or a
reused warning under `--fail-on-warnings` exits non-zero rather than reporting a
green second invocation over an artifact nothing re-checked. `--soft-exit`
remains the one way to ask for `0` regardless.

Two exits are not verdicts at all and mean what they mean in every mode:

| Exit | Meaning |
|------|---------|
| `3` | prview could not reach a trustworthy verdict — an unreadable pack, or a run stopped by its deadline (see *Run deadline*) |
| `130` | the operator cancelled with Ctrl-C |

`--soft-exit` does not apply to either: it converts a verdict into `0`, and
neither of these is a verdict.

## Examples

### Rust project

```bash
prview --profile rust --with-tests feature/x main
```

### Python project

```bash
prview --profile python --with-tests --with-lint
```

### Mixed (Tauri app)

```bash
prview --profile mixed --deep
```

### CI pipeline

```bash
prview --ci feature/x main
```

### Incremental update

After new commits on a branch:

```bash
prview --update feature/x main
```

### JSON for scripts

```bash
prview --json --quiet feature/x main > summary.json
```

After the initial banner, human-readable non-watch runs show a `PRVIEW CONFIG`
panel. The panel follows the active terminal width, wraps long refs and notes
within aligned walls, and falls back to an unboxed list when the terminal is too
narrow to draw a coherent frame or its width cannot be queried safely.
Redirected human output uses a deterministic 100-column layout; `--watch` and
`--json --quiet` emit no panel, with the latter remaining the machine-readable
surface.

In `--json --quiet` mode, stdout contains only the compact JSON summary
(no banners or text summaries). This payload is meant for scripts and agents:
it carries the verdict, `output_dir`, a short `checks_summary`, `top_failures`,
`context_artifacts`, and paths to artifacts. Full detail stays in the run files
on disk, especially the canonical `RUN.json` and `MERGE_GATE.json` pair, plus
`PR_REVIEW.md`.

The verdict fields (`verdict`, `allow_merge`, `quality_pass`,
`merge_recommendation`, `analysis_status`) are read from the run's
`00_summary/MERGE_GATE.json` and from nowhere else. If that artifact is missing,
unparsable, or stamped with a `schema_version` this build cannot read, prview
reports an execution error and exits `3` instead of re-deriving a verdict —
including on `--update` runs that re-read an earlier pack. A newer MINOR schema
within a known MAJOR is accepted and reported through the optional `caveats`
array, which also carries any verdict the reader had to normalize.

## Output

The **Review** section of `REVIEW_SUMMARY.md` shows the PR label, risk,
commit and file counts, and up to three files ranked by additions plus
deletions, in `report.json` order (`regression.diff.top_hotspots`). It links
to `PR_REVIEW.md` when present for the full narrative and evidence. With
multiple bases, both Markdown files count commits against the first base.

`REVIEW_SUMMARY.md` and its rendered view in `review.html` include an
**Available Artifacts** section only when at least one listed context artifact
exists (pattern scan, dependency delta, Cargo/npm SBOM, or inline SARIF).
The summary does not emit an empty **Artifact Map** placeholder.

When a review has caveats, `00_summary/MERGE_GATE.md` and `AI_INDEX.md`
include a **Review signals (N)** section listing every canonical caveat.
The list explains the headline count without requiring JSON inspection;
it is omitted when empty and does not change the merge recommendation.

Artifacts are written to `$PRVIEW_HOME/runs/<repo>/<branch>/<run_id>/`
or, when `PRVIEW_HOME` is unset, to
`$HOME/.prview/runs/<repo>/<branch>/<run_id>/` in an ordered numbered layout.
New run ids use a timestamp plus short HEAD suffix, for example
`20260704-120500-a1b2c3d`; treat the full value as opaque.
On Unix, a `latest` symlink points at the most recent **completed** run in
`$PRVIEW_HOME/runs/<repo>/<branch>/latest` or
`$HOME/.prview/runs/<repo>/<branch>/latest` when `PRVIEW_HOME` is unset.
An unexpected invalid `00_summary/SANITY.json` is a fatal generation result:
the diagnostic directory and SANITY evidence remain on disk, but no ZIP,
`latest` update, index row, or successful completion message is produced.
SANITY and CONSISTENCY_CHECK cover selected pack invariants, counters,
provenance and checklist consistency; manifest verification samples at most
five files. A valid/consistent pack is not independent proof that its
classifier, matching, security analysis, or the reviewed code is correct.
A cancellation observed before the durable publication commit writes
`00_summary/INCOMPLETE.json` and does not update `latest` or the run index. The
marker names its cause: `reason: "cancelled"` for the operator's Ctrl-C, and
`reason: "deadline exceeded"` plus `deadline_secs` for an expired run. A
deadline that lands earlier, during the checks or the heuristics, leaves the
same marker with the finished checks' results (see *Run deadline*). If
cancellation is observed after `latest` has
already been retargeted, the previous completed run is restored. A cancel
during index registration rolls the index file back and does not prune older
runs. Once both advertisements cross the durable commit point, the run is
completed; a signal arriving after that point does not retroactively relabel the
published verdict as cancelled. Unix publishers serialize `latest` and
`index.jsonl` as one transaction, and a durable publication journal reconciles either side after a
process crash **when all publishers are 0.8 or newer**. A journal whose pack is
missing, malformed, or has a mismatched `RUN.json` identity is never trusted to
retarget `latest`: prview preserves it as a uniquely named
`publication-transaction.invalid.*` quarantine file and permits the next clean
publication instead of permanently denying every later run. A valid journal is
not discarded when the durable index is unreadable: transactional readers
reject any invalid JSONL row, preserve the journal, and fail the run rather than
reconstructing or saving a partial ledger. Journal reads are capped at 64 KiB
and refuse final symlinks and non-regular files, so a FIFO, device, or oversized
record cannot block recovery while the global publication lock is held.
Likewise, failure to commit the
finished pack into the index is fatal; a pack is not reported as completed when
`state`/`verdict` could not discover it. The compatibility lock
serializes the index critical section with pre-0.8 binaries, but it cannot
serialize their earlier `latest` update. Before installing or starting 0.8,
drain and exclude every pre-0.8 publisher that shares `PRVIEW_HOME`; concurrent
mixed-version publication is unsupported. If prview reports a **stale legacy
index lock**, first establish that no pre-0.8 publisher is still running, then
remove exactly the reported legacy sentinel; prview deliberately does not take
it over automatically. Retention
candidates are staged atomically in
`$PRVIEW_HOME/prune-trash`; physical cleanup occurs before the next index
registration and may therefore lag one completed run. If a custom output path
cannot be staged atomically, prview keeps every index row and skips that prune
with a warning. Recovery validates a staged payload's owned regular
`00_summary/RUN.json` identity against the manifest before moving or deleting
it; missing, invalid, or mismatched transaction metadata leaves a payload
preserved in prune-trash without blocking a clean publication. An I/O failure
after recovery begins still aborts publication. If restoration of the previous
index cannot be confirmed, prview leaves the outer publication journal intact
and fails the run so the next lock owner can reconcile durable state. Relative
`--output-dir` values are converted to absolute paths before pack creation, so
restart recovery is independent of a later process's working directory. An
explicit output path must not already exist: it is atomically claimed for one
immutable pack and cannot be reused for a later run. This prevents stale files
and multiple history rows from pretending that one mutable directory contains
several historical packs. `--watch` and `--tui` are mutually exclusive because
they are separate run controllers; neither can be combined with an explicit
`--output-dir`. Each watch iteration and each interactive TUI rerun emits a
separate immutable pack through the default unique allocator. MCP
keeps the same invariant
through a private, one-shot reservation that only its child process can claim;
ordinary CLI callers cannot adopt an existing directory.
On Windows, every reparse-point directory or file (including junctions and
mount points, not only symlinks) is treated as linked storage. Retention refuses
such an index path and never recursively traverses it during cleanup. These
path checks prevent accidental or state-at-rest link traversal; the retention
store is not a security boundary against a same-user attacker concurrently
swapping directory entries between validation and rename/read.
Parent-directory fsync supplies the stated rename ordering on Unix/macOS. Other
platforms retain atomic/process-crash recovery but do not claim the same
power-loss durability for directory entries.

```
$HOME/.prview/runs/my-repo/feature-x/20260225-185357/

├── 00_summary/
│   ├── RUN.json             # Run metadata, execution mode, check inventory
│   ├── PROVENANCE.json      # What was analysed: base/target SHAs, operator checkout, per-check substrate
│   ├── FAILURES_SUMMARY.md  # Compact blocking failures without raw dumps
│   ├── MANIFEST.json        # SHA256 hashes for generated files
│   ├── SANITY.json          # Integrity validation results
│   ├── MERGE_GATE.json      # Machine-readable merge decision
│   ├── pr-metadata.txt      # Branch, bases, profile
│   ├── file-status.txt      # A/M/D + file paths
│   └── commit-list.txt      # hash date author message
├── 10_diff/
│   ├── full.patch            # Full diff with diff-stat header (+N -N, same Myers diff as the hunks)
│   ├── per-commit-diffs/     # Individual per-commit patches
│   │   ├── 00-SUMMARY.md     # Commit stats + batch mapping + thematic labels
│   │   ├── 01-abc1234-message.patch
│   │   └── ...
│   └── per-file-diffs/       # Hotspots: files with >=80 lines changed
│       ├── 00-INDEX.txt      # Index with diff-stat per file
│       └── *.patch
├── 20_quality/
│   ├── *.result.json         # Per-check machine-readable outputs
│   ├── *.log                 # Per-check raw logs
│   ├── full-checks.log       # Full output from all checks
│   ├── checks-errors.log     # Filtered: errors/warnings only, with +/-2 lines of context
│   ├── coverage-delta.txt    # Source<->test mapping with change status
│   ├── PUBLIC_API_DIFF.json  # Compatibility rows + lossless Rust ApiDelta
│   ├── PUBLIC_API_DIFF.md    # Human API summary
│   ├── BREAKING_CHANGES.json # Lossless Rust ApiDelta breaking view
│   └── BREAKING_CHANGES.md   # Human Rust + bounded JS/TS/env summary
├── 30_context/
│   ├── INLINE_FINDINGS.sarif # Optional: only when the run has findings/advisories
│   ├── changed-tests.txt     # Test files changed in this PR
│   ├── cargo-tree.txt        # (Rust) dependency tree for CVE/dependency paths
│   ├── tsc-trace.log         # (JS) optional module-resolution diagnostics
│   ├── eslint-report.json    # (JS) ESLint result
│   └── vitest-report.json    # (JS) Vitest result
├── AI_INDEX.md               # Reading order; points to the selected HTML entry
├── REVIEW_SUMMARY.md         # Consolidated review summary
├── PR_REVIEW.md              # Review narrative and changed-file map
├── report.json               # Machine-readable aggregate report
├── dashboard.html           # Default human report and offline evidence reader
└── artifacts.zip             # Everything zipped
```

With `--no-dashboard`, the root contains `review.html` instead of
`dashboard.html`. When `PR_REVIEW.md` is present, the static page embeds it
in a collapsed **Full Review** section immediately after **Review Summary**.
You can expand it without opening a separate file. In this mode, the
`files.dashboard` field in `MERGE_GATE.json` points to `review.html`.

### Identify the generator of a copied pack

Read `report.json.meta.tool` or `00_summary/RUN.json.runner`. Both include the
embedded `git_sha`, `binary_build_id` (SHA256 of the generator executable),
`binary_build_id_status`, `binary_build_id_reason`, and optional `release_tag`.
`00_summary/system_meta.txt` repeats these as `generator_*` fields for human
inspection. They survive ordinary ZIP export and are independent of the
reviewed repository's base and target SHAs.

An unstamped source build reports `git_sha: "unknown"` and explains why in
`git_sha_unavailable_reason` and `PR_REVIEW.md`. A known SHA omits the reason.
An untagged build has `release_tag: null`. If the executable cannot be read, the build ID is null and
its status/reason explicitly say why. A package version alone does not prove a
published release. The tag is build-provided metadata; the release workflow
verifies its source binding. The executable digest is an identity check, not a
signature or attestation. Report, RUN, PROVENANCE and layout schema versions
are separate from the generator's package version.

### Read a pack in the browser

The decision views state **Automatic merge: YES/NO** from the canonical
`allow_merge` value, alongside introduced, pre-existing, mixed and unclassified
failed-check counts. **Change quality: PASS** means the change's quality gate
found no new/indeterminate failures; it does not mean every check passed or that
analysis was complete. Read the separate overall check status and availability.
A human review recommendation or policy allowance does not authorize automatic
merge when the canonical value is false. Unknown classification displays
UNKNOWN, not a clean zero. The copied PR comment carries the same distinctions
and separate recorded Semgrep/Cargo audit results, including multiple statuses.
Machine consumers can read additive root `decision_readout` in the report or
merge gate; the canonical permission remains `decision.allow_merge` in the gate.

Open `dashboard.html` from the extracted pack. Its reading path starts with
what changed and what was checked, then leads to the failure summary,
provenance and consolidated summary. Shortcuts provide the full diff, gate
decision and reasons, narrative, and located tool observations. The artifacts
explorer exposes the remaining evidence. `AI_INDEX.md` lists the selected HTML
entry point and the important source artifacts; that list is a starting point,
not a limit on the evidence available in the dashboard.

Markdown, JSON, logs and diffs share one centered, opaque reader. Search selects
each literal occurrence, including repeated occurrences in one line or
paragraph, and shows the current match and total for the displayed page.
Markdown has a rendered view and source text. File and
symbol links open source from the analyzed target commit, rather than whatever
happens to be in the working directory when the HTML is opened. For a WIP run,
that source preview is committed code; inspect the diff and provenance for the
working-tree overlay.

Embedded text is bounded to 2 MiB per file and 12 MiB for artifact text, with a
separate 12 MiB budget for source previews. Long text is paged in windows of up
to 5,000 lines; search applies to the visible page. Markdown up to 256 KiB and
5,000 lines offers a formatted view; larger embedded Markdown opens as source
text. For complete embedded text, downloads use its preserved original content,
including line endings and any byte-order mark, rather than the formatted preview.
Source downloads contain the committed target blob. Check provenance may
identify a different scan substrate, so the reference is not proof that a check
ran on that exact source. Files outside the embedding limits, binary
files and other non-embedded artifacts have a separately labeled link to open
the original file; a browser may display that file rather than download it.
Older embedded content without a lossless original marker is labeled as an
embedded-text download, not a byte-exact original.
Keep the extracted pack together to use those relative links; copying only the
HTML preserves embedded evidence but does not copy the original files.
`MANIFEST.json` and `SANITY.json` are finalized after the dashboard and remain
separate originals rather than embedded copies. Local section and file links
scroll and expand the existing document without rewriting a `file://` URL.
HTTP-hosted reports also update the current section hash.

The report distinguishes observations from conclusions:

- **Tests for changed files** shows source-to-test matching, not measured line
  or branch coverage. Finding a matching test file does not establish that the
  changed behavior is tested or that its tests passed.
- **Code change structure** compares structural indicators. Its score is not
  a probability of failure and does not include test results. The lowest band
  is labeled minimal, not a general assurance that the change is OK.
- **Structural observations** exposes repository-wide Loctree candidates with
  details and source links. Repeated export names are not proof of duplicate
  implementations, and a missing detected import is not proof of unused code.
- **Check duration** shows recorded durations alongside execution statuses.
  Their sum is not the total report preparation time; zero seconds does not
  establish that a check ran.
- **Ownership** lists only people or teams declared by matching CODEOWNERS
  rules in the analyzed target commit. If none are established, the report
  says so; directory names are not substitutes for reviewers. Matching supports
  root-anchored paths, bare names at any depth, directory rules, `*`, `?`, and
  `**`. For example, `docs/*` covers immediate files, `/docs/` covers the root
  documentation tree, and `docs/` can match that directory at any depth.
  Negation, bracket ranges, escaped paths, and malformed patterns are skipped.
- **Tool observations** retains source and location evidence. A traceback
  location identifies where a failure was reported, not necessarily its cause.
  General check signals remain general instead of gaining an invented line.
  Pytest startup output and passed test names are not failure diagnostics.
  If the process ends unsuccessfully without a diagnostic, the report states
  the exit code and that the cause is unknown; it does not infer an assertion
  failure, exhausted memory, or a signal from that code alone.
- **Quality status colors** are independent of merge policy: a failed quality
  result stays red, even when policy permits review or does not block the merge.

### Key artifacts

#### Signal generators (20_quality/, 10_diff/)

Several generators produce high-signal artifacts — each writes a file **only when**
it has something worth showing:

| Artifact | Description | When generated |
|----------|-------------|----------------|
| `checks-errors.log` | Errors and warnings from checks with +/-2 lines of context | When checks found errors |
| `PUBLIC_API_DIFF.json/.md` | Exact-tree Rust API delta plus legacy JS/TS export compatibility rows | When an API fact or typed unknown exists |
| `BREAKING_CHANGES.json/.md` | Same Rust delta IDs/counts/evidence used by the gate, plus bounded JS/TS and env presentation | When a Rust API fact/unknown or legacy JS/TS/env signal exists |
| `coverage-delta.txt` | Source-file-to-test mapping (multi-strategy matching) | When the diff contains source files |
| `per-file-diffs/` | Individual patches for files with `>=80` lines changed | When such hotspots exist |

When a generator produces no file, the CLI prints an `i` note explaining why.

Rust API facts are computed from the exact `Diff.base_commit_id` and
`Diff.target_commit_id` Git trees; the working tree and patch text are not
fallbacks. Duplicate exact OID pairs are compared once; distinct base/target
comparisons retain separate provenance. JS/TS exports remain on the legacy diff
analyzer behind a side-aware boundary: a cross-language rename retains only its
JS/TS side, including standard quoted Git paths, so Rust lines cannot leak and
removed JS exports cannot disappear. File markers must agree exactly with the
decoded Git header identity; incoherent, truncated, or markerless hunk sections
are discarded fail-closed, while coherent mode-only add/delete metadata remains
valid. Confirmed removed, changed, relocated, and
visibility-changed Rust facts are breaking; added-only facts are informational.

The aggregate `quality.breaking_changes` in `report.json` states `status`
(`MEASURED`, `UNKNOWN` or `NOT_RUN`), `analysis_complete`, and the separate `rust_status`.
These describe the bounded structural observations, not semantic compatibility.
`has_breaking: false` means no known compatibility-impact observation was found;
when `analysis_complete` is false it does not establish absence of changes.
Unknown observations remain visible alongside known counts in the dashboard,
`PR_REVIEW.md`, and the copied PR comment. Rust additions
remain in the typed API view without becoming breaking observations. Outside
Rust scope, `rust_status: NOT_APPLICABLE` does not invalidate the JS/TS structural
scan. The details anchor is available even for a measured zero.

If no review comparison was resolved, structural analysis is `NOT_RUN`, with
`analysis_complete: false`; an empty list of observations is not a measurement.
This differs from a valid base/target comparison whose diff contains no files.
Known observations are retained even when their comparison is unavailable.

`regression.deps` separately records `current_status`/`current_reason` and
`comparison_status`/`comparison_reason`. Read the legacy numeric counts only
with the relevant `MEASURED` state. Disabled analysis, unavailable Loctree and a
zero-file scan cannot establish a measured zero. A measured target without a
baseline retains its current counts, while comparison is `NOT_RUN`. Baseline
counts alone are insufficient: comparison also requires a positive measured
baseline scan. Older metadata without that proof remains `UNKNOWN`. The
existing delta and score calculations are unchanged.

A JS/TS export removed and added again in the same file under the same name
(and, for `interface`/`type`, in the same type namespace) is paired rather than
reported as a removal plus an addition. When the two lines agree once
formatting, comments and implementation are set aside, the export was only
re-emitted, for example a formatter turning an arrow function's `=> {` block
body into an `=>` expression body, and nothing is reported. When they differ,
the pair is one signature change. Every export form the reader recognizes is
paired, `export async function`, `export declare function`,
`export abstract class` and `export let`/`var` included. Comments, string,
template and regular-expression literals, JSX (in JavaScript and `.tsx` files,
read element by element, so what follows an element on the line stays
visible), a one-line class's member declarations (with method and static-block
implementations set aside), a return-type literal, a type
parameter's default (`<T = unknown>`), a function type in a declarator's
annotation, a conditional whose branches are arrow functions and the
declarators a binding lists after an arrow function
(`f = (x) => x, legacy = 1`) are read for what they are, so they never hide a
change; a regular expression is recognized after a statement block too
(`if (x) {} /[{]/`), while a function-expression body ends an operand
(`function () {} / 2`). A line whose JSX the reader cannot follow is compared
whole. A file
copied from one the same change modifies removes nothing from its source: the
copy's differences are not read as the source's exports removed or changed.
The comparison is a single-line heuristic: an export with no single declared
name (`export { a } from`, `export{ a } from`, `export/*…*/{ a }`, `export *`),
one moved to another file (the old path of a renamed module included), and one written indented inside
TypeScript `namespace` or `declare module` block keep their removal (and an
added one its addition) in both `PUBLIC_API_DIFF` and `BREAKING_CHANGES`, since
importers of the old path or qualified name still break. For inferred `Promise`
return types in diff-only JS/TS analysis, `invoke` is inferred only when its
Tauri import is visible in the patch (`@tauri-apps/api/core`,
`@tauri-apps/api/tauri`, or `@tauri-apps/api`), while `fetch` and `Promise`
are treated as globals unless shadowed by an import or top-level binding
visible in the patch. Known limitation: if `fetch` or `Promise` is shadowed
outside the diff hunk (or by a multi-line destructured binding), the diff-only
analyzer cannot observe that binding.

The ordinary remote `prview --pr <number>` fast preset does not enter the full
repo-backed Rust engine. It emits an exact-revision typed unknown instead, so
the run is degraded and requires review rather than reporting a clean scan.
Local standard, deep, and CI modes run all exact base/target comparisons in one
private same-binary worker with a single 30-second total deadline. Private workers
require a matching internal argument and environment request and reject nested
launches. If called from a test harness, those arguments are rejected before any
child tests run. No public worker command or environment-only activation is
supported. Artifact
generation announces and records `rust-api.fast-preset-unknown` or
`rust-api.isolated-worker` in `00_summary/RUN.json.timings`. Worker timeout,
failure, or malformed output becomes an exact-comparison typed unknown.
Headless Ctrl-C terminates the governed child and remains cancellation with
exit 130; the TUI retains the first/second-interrupt semantics documented in
the architecture guide. A run stopped by its own deadline follows the same
termination path but exits 3, because nobody cancelled it.
Typed unknowns degrade confidence and require review without claiming a
confirmed removal. Rust identities include ordinary type/value/macro items plus
public modules, library crates, and Cargo features. An implicit library target
is present whenever a live `src/lib.rs` exists unless `package.autolib = false`;
explicit targets and the package edition do not turn it off. Absence is not a
`MissingLibRoot`, while an explicit unavailable `[lib]` root remains unknown. A
tracked symlink in the implicit root position is not followed and remains non-neutralizable typed
uncertainty on both sides. Cargo-valid keyword package and library names that
can be addressed as raw identifiers remain part of the census, as do Cargo-valid
special identities `self`, `crate`, `super`, and `Self`; these remain manifest
identity strings rather than synthetic Rust paths. Ordinary Rust
items are projected only for Rust-linkable `lib`/`rlib`/`dylib` outputs. Real
Cargo binary roots are discovered from `src/main.rs`, both supported `src/bin`
layouts, and explicit `[[bin]]` tables with Cargo's `autobins`, edition, path,
and `required-features` rules. For edition 2015, only explicit `[[bin]]` metadata
disables implicit binary discovery by default; unrelated explicit
examples, tests, benches, or libraries do not. An exact tracked binary-root symlink fails
closed; symlinked parent directories such as `src/` or `src/bin/` are not
separately classified by this discovery layer. Each binary has a target-scoped
analysis identity separate from a same-named library. The identity preserves
the manifest target name: digit-prefixed targets are accepted, Cargo's reserved
build-directory names remain invalid, and names such as `foo-bar` and `foo_bar`
remain distinct in prview despite normalizing to the same Rust crate name.
This is an evidence identity only; it does not publish binary internals as Rust
dependency API. Proc-macro exports remain separate, and
native-only `cdylib`/`staticlib`/`bin` targets retain binary-export and target
uncertainty, including exported associated functions in inherent and trait
impls, without pretending that their internal `pub` items are dependency API.
Native export signatures are bound to local type semantics so an alias-only ABI
change cannot neutralize as unchanged evidence. Direct and associated function
bodies are excluded from native ABI evidence; static initializers remain part
of the observable native contract. Native-producing targets (including `dylib`
and a mixed `rlib + cdylib`) also retain typed potential-export evidence when a
custom associated attribute or item-position macro can generate the
native symbol; an
internal associated macro in an `rlib`-only private owner remains outside the
external contract. Exported declarative macro contracts
bind the effective direct, workspace-inherited, or library-target edition; an
edition change without such a macro does not create a synthetic break.
Tuple-constructor privacy,
`repr(C)` named-field order, private field types under every repr, primitive
integer enum reprs, and exhaustive-enum variant additions are observable
changes. `repr(Rust)`, `repr(transparent)`, and standalone
`repr(packed)`/`repr(align)` private named-field order is not; their attributes
and private field types remain observable through layout and auto traits.
Inherited and restricted field visibility are equivalent to an external caller.
Appending a fieldless
variant to an otherwise unchanged `#[non_exhaustive]` enum is informational
unless an ABI-sensitive repr makes layout observable. A new payload-bearing
variant, a fieldless variant inserted before an existing implicit discriminant,
a field added to an existing variant, or a field added to an existing public
struct remains a parent `Changed`: non-exhaustive syntax prevents exhaustive
construction and matching, but does not prove stable auto traits or numeric
discriminants.
Direct private-field types remain in that confirmed parent contract. When a
public item instead reaches a transitive non-public local type, private alias,
or local trait implementation whose compiler-derived effect cannot be proven
from source, prview emits guard-aware `PrivateTypeDependency` uncertainty. It
does not promote that evidence to a confirmed breaking change.
Expression-position include macros retain included-byte digests.
Transforming-attribute unknowns, including recursively nested `cfg_attr`, are
collected before visibility filtering and bound both to their annotated input
and to revision-backed transformer provenance. Derives are additive: confirmed
input-item changes remain visible,
while custom generated output stays Unknown; custom/helper tokens are not
duplicated as confirmed breaking semantics, builtin-looking names shadowed by
imports remain conservative, and associated transforms require an externally
reachable inherent owner. Builtin `Default` helpers follow matching nested
  conditional predicate lineage; relationships that cannot be proven remain
  typed uncertainty. Lock-backed external candidates use reachable manifest,
  effective Cargo config from every reachable member context, and lock identity;
  their external source, registry checksum or precise Git commit, and locked
version must satisfy the declared package requirement. When a local proc-macro
is reachable, the conservative safety floor hashes every live
tracked entry by Git object identity (excluding redundant directory-tree
objects) so nonstandard crate roots, pinned gitlinks, and build assets do not
disappear. Only the effective product/workspace lock qualifies; a fixture lock,
stale lock missing a dependency candidate, or tracked symlink whose target bytes
are not revision-proven does not. Missing lock/candidate provenance and
unresolved manifest/config Cargo source replacement never neutralize, while the
local aggregate may over-report after an unrelated tracked-file edit. Custom
cfg predicates bind revision-backed build-script or Cargo-config authority when
present, including nested public contract positions. A declared build script
must be a live revision file; `build = true` selects the default `build.rs` and
`build = false` disables discovery. For each package, prview merges the
repository-backed Cargo config visible from that manifest directory through
its in-repository ancestors. This models the package's direct Cargo invocation
context; a Cargo command launched only from the workspace root sees a narrower
set, but prview cannot assume that is the only supported invocation. Legal
build/target rustflags or a concrete-target link-override rustc-cfg matching the
package's `links` can define custom cfg.
Deeper values follow Cargo precedence, and an extensionless `.cargo/config`
wins over `.cargo/config.toml` in the same directory. The package must still
own a live build script when it declares `package.links`. Child-process
environment settings and lookalike keys in unrelated tables do not qualify.
The conservative digest may likewise over-report, but a missing,
invalid, included, or otherwise unresolved authority proof never cancels merely
because both sides have the same diagnostic text. Public trait method and
associated-const defaults are directional and structural: adding a default is
compatible, while removal, const value/type/cfg changes, or moving a default
between disjoint cfg-qualified members remains a confirmed contract change.
Body or private-helper changes affecting a
caller-observable `async fn` or return-position `impl Trait` produce item-local
`OpaqueReturnAutoTraits` uncertainty bound to canonicalized repo-backed Rust,
all other live tracked input identities, and effective lock data. This covers
nonstandard include/path/build inputs without reading every tracked blob. A
tracked symlink keeps this proof unresolved; a wholly new or removed opaque item
relies on its Added/Removed fact instead of a redundant Unknown, and adding an
async trait default is treated the same way. This conservative source closure
may over-report after an unrelated tracked input
changes, but it does not promote uncertainty to a confirmed break. Legal
non-include macro invocation token bodies remain opaque to source-level binder
normalization. Their invocations bind to a revision-backed implementation
substrate, and conditional `macro_export` declarations remain crate-root API.
Rust-AST opaque bodies alpha-normalize generic, parameter, irrefutable local
destructuring, closure, loop, and lexical-shadow binder spellings. Refutable
match/`if let`/`while let` pattern names remain spelling-sensitive without name
resolution; macro token bodies are not compiler-backed semantic proof. Private
binary symbols exported by direct or conditional `no_mangle`/`export_name`
produce guard-aware typed uncertainty. Legal non-UTF-8 Git paths emit
side-specific typed path uncertainty while valid sibling
files continue to be analyzed; their collision-free internal identity cannot be
forged by a literal UTF-8 surrogate filename. Multiple independent workspace
authorities in a rootless revision source emit `WorkspaceDiscovery` uncertainty
instead of unioning product and fixture crates. An unreadable, malformed, or
non-UTF-8 rootless manifest is also an unresolved authority and cannot be
discarded in favour of a parseable sibling. The same fail-closed rule applies to
a parseable `Cargo.toml` that defines neither `[package]` nor `[workspace]`;
`[workspace]` and `package.workspace` cannot coexist in one manifest.
When a root package points at another workspace with `package.workspace`, that
workspace's full member authority is used; unreadable, invalid, incomplete, or
non-reciprocal membership remains `WorkspaceDiscovery` uncertainty.
Unqualified imported trait impls on public owners remain typed uncertainty
until compiler-backed name resolution exists. Trait/owner alias spelling is
canonicalized at the resolved nominal pair, including reference, pointer,
slice, and array owners. Each resolved trait remains correlated with only the
owner cfg regions where that impl can exist; cfg-selected trait swaps therefore
cannot collapse into one global evidence set. Ordinary impl members are compared
as an unordered set. Declaring scope intentionally remains part of the proof because relative
paths inside an impl can change meaning when it moves modules. Aliases used only
inside generic arguments can therefore still produce a conservative warning;
they are not neutralized without compiler-backed name resolution.

#### Changes made inside a review snapshot

Before and after each live check, and after checks finish, prview compares the
shared snapshot with the original reviewed commit. Tracked/index changes or a changed snapshot HEAD require review; an
unverifiable comparison also requires review. The original check status and exit
code stay intact: passing Cargo tests still show PASS, while the pack becomes at
least CONDITIONAL. Existing blocking failures remain BLOCK.

`20_quality/SNAPSHOT_INTEGRITY.json` and `.md` preserve the original target,
observed HEAD, complete tracked-path list, and any observation error. AI_INDEX
points at this evidence; the dashboard artifact explorer links both files only
when they exist. The gate and dashboard carry the same review signal.
Newly untracked files, including a generated Cargo.lock, do not trigger this rule;
a changed **tracked** Cargo.lock does. Staged changes, deletions and changes
committed inside the snapshot are included. Local operator worktrees are outside
this snapshot rule. An observed change remains visible even if a later check
restores the file. Check names label observation boundaries and do not identify
the writer when checks overlap. An observed HEAD change also remains in the
human caveat after HEAD is restored, including an empty commit with no changed
paths. Results overlapping an observed change are not
written to cache. These observations are not atomic and do not cover later
context commands; a change restored between observations can remain undetected.
Boundary comparisons run on a blocking worker so progress and cancellation can
still be polled. A failed comparison worker requires review and prevents caching
the affected result.

Checks use the commit resolved for the diff, even if its branch or PR ref moves
or is deleted before snapshot creation. If that commit is unavailable, planning
fails instead of scanning the operator checkout, including Semgrep's planner.
A branch named exactly like the captured SHA cannot redirect the pinned object.
The base is pinned the same way: a check that needs a base range (Semgrep's
diff-scoped scan) reads the exact merge-base commit the pack diff was computed
from, so a base branch that advances past your target while the run is still in
flight cannot shrink the scanned range below what the pack reports.
A new watch iteration resolves
the target again. As a final consistency check, `shared snapshot target mismatch`
aborts publication if the snapshot creation SHA differs from the diff target, and
`shared snapshot missing for an off-HEAD review` aborts it when a review of a
commit other than your checkout produced no reviewed tree at all, and
`shared snapshot missing for a review with an unknown operator checkout` aborts
it when no reviewed tree was materialised and your checkout could not be
identified — an unborn `HEAD`, or a checkout switched while prview was reading
provenance, which is discarded rather than certified. Rerun once the tree is
settled.
Changes made inside an already created snapshot still follow the integrity rule
above.

#### How to read an artifact pack

`report.json` schema 3.0 uses `null` for `quality.breaking_changes.md_path`
when the Markdown artifact is absent. Render a link only for a non-null path;
`has_breaking: false` does not imply that the report is absent.

In the same schema, `gate.status` equals `gate.verdict`: `PASS`, `CONDITIONAL`,
or `BLOCK`. Do not derive it from `allow_merge`: that permission is false for
both CONDITIONAL and BLOCK. Older report schemas used ALLOW/BLOCK for status;
use their `gate.verdict` when reading the canonical outcome. `recommended_label`
is human guidance: HOLD can accompany a non-blocking failed check because
quality failed even though policy did not hard-block. MERGE_GATE.md names the
quality, policy, and permission axes beside that explanation.

- `00_summary/MERGE_GATE.json` is the canonical source of check statuses. Schema 3.0 records the loaded policy as `origin: file` with a source path, or `origin: builtin-default` with `source: null`; later filesystem changes do not rewrite that observation. Schema 3.2 publishes `checks_summary` (`executed`, `passed`, `failed`, `warned`, `skipped`, `total`) across `MERGE_GATE.json`, `RUN.json`, `PROVENANCE.json`, and `report.json`, and `decision.quality_status` (`passed` | `failed` | `not_evaluated` | `incomplete`) alongside `decision.quality_pass` (`true` only for `passed`). Older packs written with the same schema numbers (`MERGE_GATE.json` 3.2 / `PROVENANCE.json` 2.0 prior to these additive fields) may omit these optional fields.
- `00_summary/PROVENANCE.json` schema 2.0 answers *what was judged*: `target_sha` and the base commits (`requested_base_sha` vs `effective_base_sha`, mirrored in `RUN.json` and `report.json.meta.range`),
  separately from the pre-check operator checkout (`worktree_head_sha`) and `operator_worktree`
  cleanliness/digest (including dirty content). Unknown operator observations remain `null`.
  If HEAD moves during capture, the recorded operator HEAD, cleanliness and
  status digest are `null`. The independent execution checkout or snapshot
  can still establish `operator_worktree.used_for_analysis: false`. Capture is
  bounded and does not lock files or provide an atomic filesystem snapshot.
  A later checkout cannot retroactively make operator-scanned findings target findings.
  The pre-existing downgrade requires captured identity and the same operator HEAD
  through artifact generation. Recorded starting provenance stays unchanged.
  Schema 1.0 called the operator fields `head_sha` and `worktree`; its HEAD was read later, during
  artifact generation. Use `target_sha` for review identity in both versions. The record also carries,
  per check, the directory and commit it actually read. `bases[]` names every baseline the pack's patches
  were computed from — the merge base of each diff, not the tip of the base branch — and `base_sha` is its first
  entry, kept for older consumers. A `cached: true` row replays the provenance of the earlier run
  that filled the cache entry, and a row with a non-null `skipped` is a gate that was ruled out
  before it ran, with the reason. `consistency` holds the file's own cross-check: how many run/check
  substrate statements were compared, and every `PROVENANCE_CONTRADICTION` between them — a tree frozen
  clean but read dirty, a check that scanned another commit, or a check that ran in another checkout.
  The same rows appear in `MERGE_GATE.json.provenance_contradictions`, in `report.json` as
  `quality.consistency.provenance_contradictions` (beside `provenance_comparisons`), and as review
  signals; they mark
  evidence you cannot yet trust to describe the reviewed commit, not a failure of the code under review.
  Any contradiction turns `consistent` to `false` in BOTH `00_summary/CONSISTENCY_CHECK.json` and
  `report.json`'s `quality.consistency`, so no reader can pick a surface that calls the run clean.
- `PR_REVIEW.md` is a concise review narrative, not a raw log dump.
- The `## Checklist` of the PR Template in `PR_REVIEW.md` auto-ticks three universal claims —
  `Compiles / type-checks` (TypeScript, `cargo check`, Mypy), `Tests pass` (checks named `*test*`, Vitest,
  Pytest) and `No lint errors` (checks named `*lint*`, Clippy, Ruff). A claim is ticked only when at least
  one check of its category executed in this review and **every** executed check of that category passed;
  a cached `PASS` replay does not count as execution, while a cached failure still vetoes the claim. A failed,
  errored or warnings-only check, or no executed check at all, leaves it `[ ]` (skipped checks neither
  earn nor veto it). A failing ESLint next to a passing Clippy therefore leaves `No lint errors` unticked;
  the failing check is named in the Check Status table above it. `Manually tested` is never auto-ticked.
- `00_summary/CONSISTENCY_CHECK.json` re-derives those three claims from the check statuses serialized in
  `report.json` (and `report.json`'s `quality.consistency` from the statuses it serializes) and compares
  them with the marks rendered in `PR_REVIEW.md`. A mark the statuses do not earn — or an earned claim left
  unticked — is a `pr_checklist.<item>` warning (`compiles`, `tests_pass`, `no_lint_errors`) and turns
  `consistent` to `false`. The check fails closed: all three items always count toward `checked_fields`, a
  checklist line that is missing or carries an unreadable mark is itself a `pr_checklist.<item>` warning,
  and `report.json` `/checks` entries without a readable `name`, matching canonical `id`, boolean
  `cached`, and a `status` from the serialized
  vocabulary (`PASS`/`FAIL`/`ERROR`/`SKIP`/`WARN`) withhold the comparison behind one `pr_checklist`
  warning. The executed rows must also match the complete check set in a readable
  `MERGE_GATE.json`; a missing or damaged gate cannot certify the checklist. This compares
  `(id, name, status, cached)` values after mapping the gate's lowercase raw
  status vocabulary to the report's uppercase display vocabulary. This catches alias collisions that preserve
  an id but change checklist category, altered outcomes, duplicates, and omitted failures while
  allowing custom check names. An existing `report.json` that cannot be decoded also withholds the comparison and warns; an
  absent report is expected while the pack is being built. An existing `PR_REVIEW.md` that cannot
  be read as UTF-8 likewise emits a `pr_checklist` warning, including a broken symlink. Only the
  checklist inside the final generated PR Template's fenced block is read; the preceding separator anchors
  it even when earlier diagnostic text or a newline-containing Git path quotes the complete template
  signature. Changed paths and loctree twin paths are escaped onto one line before rendering. A second complete PR Template
  makes every item unreadable, as does a second line naming the same item for that
  item. Only without `PR_REVIEW.md` or `report.json` is nothing compared. In a normal
  run both sides come from the same check results, so this catches the rendered checklist diverging from
  the statuses (a rendering regression, or an artifact edited or damaged after the run), not a check filed
  under the wrong category: that mapping is shared by both sides and pinned by tests.
- `00_summary/FAILURES_SUMMARY.md` summarizes blocking failures and advisories without copying whole JSON files.
- When `30_context/INLINE_FINDINGS.sarif` exists, it emits source diagnostics,
  dependency advisories and general check evidence. `properties.finding_class`
  identifies that kind independently of the existing diff-origin
  `classification`; use real source locations for source annotations, lockfile
  locations for Cargo audit advisories, and the combined check log for general
  evidence. Structured test failures without a real file/positive line also
  remain general log evidence, with unknown origin and no fabricated source
  line. `AI_INDEX.md` reports counts from the emitted rows for both
  `properties.finding_class` (`source`, `dependency`, `general`, `unknown`) and
  `properties.classification` (`introduced`, `preexisting`, `unclassified`,
  `unknown`).
- In Rust runs, `PR_REVIEW.md` and `FAILURES_SUMMARY.md` can surface dependency paths to vulnerable crates based on `30_context/cargo-tree.txt`.
- `10_diff/per-commit-diffs/00-SUMMARY.md` carries both the batching and thematic batch labels.
- `20_quality/coverage-delta.txt` is a heuristic; for Rust it drops DELETED files in favor of disk searches for orphaned tests (raising an `ORPHANED_TEST_DETECTED` flag). Inline `#[cfg(test)]` modules are handled silently, without false alarms.
- In fast `remote-only` runs, heavier diagnostics such as `30_context/tsc-trace.log` or `30_context/tauri-info.log` may be intentionally skipped. Check `RUN.json` for `recommended`/`reason` notes on whether they are worth generating.

Commit categorization in `PR_REVIEW.md` accepts one optional agent prefix of
1–64 ASCII letters, digits, `/`, `.`, `_` or `-`, followed by a space, for
example `[codex/triage] docs: explain usage`. The Conventional Commit header
must include a recognized type, optional nonempty scope and optional `!`, a
colon and a nonempty description. Original titles are preserved in the commit
table. Malformed or repeated prefixes remain `other`; existing type aliases
such as `bugfix` and `doc` remain recognized.

#### Commit batching

For large PRs, per-commit diffs are grouped automatically:

| Commit count | Behavior |
|--------------|----------|
| <=10 | Individual `.patch` per commit |
| 11–50 | Batches of 5 commits in `batch-NN.patch` |
| >50 | Summary-only `00-SUMMARY.md` with top-10 churn; no per-commit patch files; full range in `10_diff/full.patch` |

#### MERGE_GATE

The policy-aware merge decision. Details: `docs/contracts/merge_gate.md`.

## Troubleshooting

### "Not inside a git repository"

Run from a directory inside a git repo.

### "object not found" in a partial clone

A clone made with `--filter=blob:none` (or another filter) stores only some
objects and lets Git download the rest on demand. prview reads the repository
directly and never downloads on demand, so an ordinary review stops with
`object not found - cannot read header for (<sha>)` and a hint naming the
partial clone. The repository is not damaged. Either fetch the missing objects:

```bash
git fetch --refetch --no-filter origin
```

or review refs that exist on `origin` with `--remote-only` or `--pr <N>`: those
modes fetch what they need into prview's own copy and leave your clone unchanged.

### "Could not resolve ref: &lt;branch&gt;"

The named base branch does not exist. Pass an existing branch explicitly:

```bash
prview feature/x develop
# or, if the repo has no develop:
prview feature/x main
```

### TypeScript check fails

Make sure `tsconfig.json` exists and `pnpm`/`npm` are available.

### Cargo check fails

Check that `cargo` is on PATH and `Cargo.toml` is valid.

### Explicit self-diffs

`prview HEAD HEAD` and `prview gate --base HEAD` cannot establish review of a
change. They still run target-tree checks, but emit `CONDITIONAL` with a
`No change reviewed` explanation in CLI output and the review pack. Use an
actual earlier base, for example `prview gate --base HEAD^ --strict`, to review
that change. Existing gate policy applies: `--strict` rejects the self-diff with
exit 2; advisory gate mode reports it with exit 0. Automatic base discovery,
`--current-only`, and different commits with identical trees remain distinct
cases in the pack's `review_range` metadata.

## Reading evidence scope

The configuration box shows security **requested mode** separately from each
provider's **eligibility**. The completed pack records execution independently:
a requested scan may be unavailable, skipped, cached, or fail to start. Missing
Semgrep remains an explicit skip with its existing policy impact; `--deep`
does not install a scanner or certify that all security checks executed.

“Coverage heuristic” describes matching changed source files to changed tests.
For example, 25/41 (60%, truncated) includes any declared weak matches. It is
not measured line/branch coverage or proof of tested behavior. The report names
the method and weak count while keeping legacy JSON fields compatible.

Loctree counts describe the whole analyzed repository, and
`finding_identities_compared: false` records that net count deltas do not
compare individual finding identities. When a measured baseline comparison shows
no metric regression (`regression_detected: false`, including net improvements),
`heuristics_loctree` reports `passed`/`PASS` without raising a warning caveat
while keeping the uncompared-identities diagnostic explicit; true metric
regressions (`regression_detected: true`) and runs without a baseline that find
dead exports or circular imports still emit `warnings`.
Coverage trends use a previous run, which can have a different pair of revisions;
`regression.tests.coverage_comparison` identifies that source explicitly and
never labels it as a measurement of the current PR base. A trend is only derived
when both runs name the same repository (a GitHub `origin`), both measured a
ratio over changed source files and the previous run carries the same
`metric_fingerprint`; otherwise `comparison_status` says `not_comparable` or
`unavailable`, the `PR_REVIEW.md` notice says the previous run was not
compared, and no coverage regression is reported. Low matching in the current
change is a separate signal, `low_test_match_detected`, not a regression.
Swift source classification and XCTest matching accept Swift extensions
case-insensitively, so `FooTests.SWIFT` can pair with `Foo.SwIfT`. Shell scripts
(`.sh`) count as source code, and `-selftest`/`_selftest`/`.selftest` suffixes
count as tests and pair with matching source stems. Rust inline `#[cfg(test)]`
recovery requires added substantive lines inside a verified inline test block
rather than pre-existing untouched test modules; Rust module roots pair with
internal `tests.rs` / `tests/*.rs` modules only via `crate::` or `super::`
imports plus symbol or external `mod tests;` evidence (medium confidence), and
same-crate integration tests pair only with both `Cargo.toml` crate identifier
and declared symbol evidence (low confidence). A test module the source declares
(`#[cfg(test)] #[path = "x_tests.rs"] mod x;`) pairs at high confidence.
The scanner recognizes ordinary and raw path literals. It ignores
declarations inside documentation or strings and paths above the repository
root. A brace in a character literal leaves later declarations visible.
Python and shell tests pair at medium confidence when the script is the
command, the program passed to an interpreter, or the path a loader opens.
The scanner follows the current assignment and checks the runner's argument
position. A heredoc passed to `bash` can execute a command. A heredoc used
as data or passed to `bash -n` provides no such evidence.
Unrelated test names do not cover
a source file merely by sharing the test directory. PowerShell `.ps1` test files (`*.Tests.ps1` and `test-*.ps1`, case-insensitive)
count as test files while keeping `.ps1` outside `CODE_EXTENSIONS`. JS/TS
pairing parses each changed test once and pairs with medium confidence only on
a sound import link that is not fully mocked: a relative import or 1-hop
barrel resolving to the source, a path alias (`@/`, `~/`, `#`, `$`, `@name/`)
naming it inside the test's own package, or a package import whose name equals
the source package's real `package.json` `name` (a bare name reaching the
`index`, `src/index`, `main`, `module` or `source` entry, resolved with its
explicit extension so `main: "./entry.cjs"` never names `entry.mjs`, or a
module its entry barrel re-exports). Every route, direct, barrel, package,
package barrel and indirect, applies the same checks to each hop: mocks (a
barrel that fully mocks the source, by the re-exported specifier or another
one resolving to it, passes no link), extensions, package boundaries and
external classification. A package boundary is the
nearest `package.json` with a non-empty `name`; nameless or malformed manifests
only contribute their declared dependencies. Without reading `tsconfig.json`
`paths` an alias is never disproved: an alias into another package, or one
whose subpath also exists in the test's own directories, gives a weak match.
A non-relative import that cannot be resolved but whose last segment names the
source (for example `@acme/ui/button` for `button.ts` with no `package.json` to
decide) also gives a weak match instead of none, unless the test fully mocks
the source or an explicit extension rules it out; relative imports never enter
this fallback, so a missing `./button` does not pair with `src/button.ts`. Node.js
built-ins and declared dependencies (other than `workspace:`, `file:`, `link:`
or `portal:` ones) are excluded as proven external, except a registry
dependency named like the source's own package whose range admits the local
`version` (`*` also admits a package without one): when the importer and that
package belong to the same npm/Yarn `workspaces` root it is linked locally and
counts like a local import; otherwise, or when the range cannot be read (a dist tag, an
`npm:` alias), it gives a weak match, never a medium one. When several tests match by filename, each is tried in
turn, so the order of changed tests does not matter. A weak filename match is
dropped only when the test fully mocks the source through a relative path or its
real package name, or imports a
different existing module with the same name, a same-named helper included (for
Playwright or Cypress specs, not a same-named page object or helper in the test
tree); differently named helpers, assets and packages never drop it. Vitest partial mocks (a factory that calls its
`importOriginal` parameter, under any name and not shadowed by a local binding,
or passes it to a helper, or
`{ spy: true }`) keep the original module, a barrel mock does not hide a direct
import, and mocks are compared with imports by the file each resolves to, at
every file a route passes through (test, barrel, package entry): a mock by
relative path or by the real local package name replaces every file that
spelling can load (each entry of a bare name) under any import spelling, while an alias or foreign package mock (`@/time`,
`@tauri-apps/api/core`) never marks a local file as mocked and only replaces
the identical specifier. `__mocks__/` and
`__fixtures__/` files still count as test files but never serve as import
evidence. Remaining sources may pair at low confidence through a strict 1-hop
indirect link. Alias suffix matching, `@name/` or `baseUrl`-style specifiers
without a declaring manifest, and `exports` subpath maps (not read) stay
heuristic. In every language, a same-module stem match wins over an earlier
cross-module one. This definition uses
fingerprint `source_test_change_match/runner-binding-v16`. Earlier runs
retain their original ratios and provenance. Their results are excluded
from comparisons with v16 because the rules for matching files changed.
Slow-check messages
name active checks without assuming that their delay is Cargo compilation.

Remote reviews (`--pr`, `--remote`, `--remote-only`) use a private Git repository
and target snapshot. Existing local agent worktrees and concurrent source edits
are not review inputs. Ambient installed dependencies are not borrowed from your
checkout; a check whose toolchain is unavailable records its existing explicit
skip/error rather than scanning the live checkout. Put `PRVIEW_HOME`, explicit
`--output-dir`, Cargo build cache and uv environment roots outside the caller.
Internal write overrides are refused in remote mode; local ambient mode keeps
its previous behavior. `00_summary/EXECUTION_ROOTS.json` shows the actual roots.
Those absolute roots remain in the local run record for history and diagnostics;
the copied `artifacts.zip` replaces them with portable roles and uses `.` only
where the unpacked pack root is a truthful relative reference.
When remote fetching is enabled, the workspace captures the origin and an
allowlisted snapshot of the caller's Git transport settings together; retained
sessions keep that snapshot, and enabling fetch after creating a workspace
without it requires a new review. This includes origin tag selection and tag
pruning: `remote.origin.pruneTags` overrides `fetch.pruneTags`, including an
explicit `false`. Enabled pruning removes stale tags in the private repository;
changed tags follow Git's normal refspec rules and can fail the fetch rather
than being overwritten. `--no-fetch` leaves copied tags unchanged.
If Git selects a credential-store helper
whose destination is inside the caller or cannot be determined safely, the
review fails; it also refuses cookie saving for the origin. Default credential
store locations depend on HOME and XDG settings, and Windows HOME fallback
compatibility is not guaranteed. Partial clones copy only locally available
objects; with fetch enabled, the owned workspace refetches from origin before
checkout and requires Git 2.36 or newer. With fetch disabled, missing objects
required by the review are reported as errors; unneeded missing objects do not
by themselves block setup. See
[remote review repository ownership](architecture.md#remote-review-repository-ownership)
for the supported settings and details.

This separation is not a host filesystem sandbox: trusted custom transport
helpers, project tests and plugins can perform arbitrary external writes.

### Loop performance evidence

`PR_REVIEW.md` lists up to 50 distinct (file, line, snippet) hits, production
first and tests second, preserving source order within each group. It states
how many distinct hits were omitted when the limit applies.

`report.json` (`regression.perf.clone_collect_hits`) retains all
detected clone and collect calls with their file, one-based target line
(`new_line`), snippet and test context. For Rust files, detection tracks real
loop scopes across the target lines of each hunk (`for`, `while`, and `loop`
bodies, `while` conditions, `for_each` closures, and block-bodied per-element
closures such as `.map(|x| { ... })`), regardless of distance from the loop
header; a loop header above the hunk is not visible. For non-Rust files, both
the call and a loop marker must be on added lines within eight added lines of
each other in the same hunk, so a call added inside an unchanged loop can go
unreported and proximity alone cannot establish loop membership. When a Rust
hunk starts mid-string (showing a leading closing quote) or ends inside an open
string literal, detection falls back to the eight-line added-line proximity
heuristic for that hunk and records `proximity_fallback_hunks` and
`proximity_fallback_files` in `report.json` (plus a note in `PR_REVIEW.md`).
The distinct
file counts `production_files_with_clone_collect`
and `test_files_with_clone_collect` can both include a file with inline tests.
Only production hits affect scoring. For compatibility,
`clone_collect_in_loop_count` still counts production hunks and
`skipped_test_hits_count` counts excluded test paths plus inline-test-only
suspect files across patterns. It never counts skipped test executions.

The same evidence is recorded in `00_summary/RUN.json`. Excerpts come from
the bounded regression patch, so matches outside a truncated patch are not
observed. The Markdown rendering shows control characters as visible
escapes to keep each record on one line. Live JSON preserves the original
values. In a portable ZIP, `snippet_redacted: true` identifies excerpts
where local paths were replaced. Use `10_diff/full.patch` for the original
source. These fields are specific to the pack and do not change Rust's
public `PerfRegression` struct.

### Pull request identity and risk

In `report.json`, `meta.pr_display` matches the Markdown PR label.
`meta.pr_status` is `resolved` for a numbered PR when both revision IDs are
40 hexadecimal characters each. It is `provided_number` for a number
without two such IDs, `provided_url` for a URL alone and `not_queried` when
neither is available. The URL is trimmed. Blank values or those still
containing control characters or Unicode line or paragraph separators are
treated as absent. The status describes the
numbered comparison. An explicit `--pr-url` is a display label and can
override the URL even for a resolved PR. The existing `meta.pr` object is
available for numbered pull requests.

Use `quality.risk_heatmap.summary` for display and `fully_assessed` to check
completeness. The existing `risk_level` field now returns `not_fully_assessed`
instead of `low` when analysis was skipped or incomplete. Medium and high
warnings remain visible with a qualification. The numeric `total_risk_score`
and zone data still describe the observed changes.

An adverse result by itself does not make the measurement incomplete.
A missing requested baseline, contradictory check provenance, a manual
Cargo or Vitest filter or a skipped applicable check can prevent a full
assessment. Local reviews scan only the selected tree. A check
outside the project profile or an empty test selection supported by execution
evidence does not count as a gap. Readers that enumerate risk levels must
accept the new string value. Treat absent completeness in older packs as
unknown. On the same commit, `--update` regenerates a pack if its recorded
repository or PR identity differs or if it lacks the current identity and
risk fields.
