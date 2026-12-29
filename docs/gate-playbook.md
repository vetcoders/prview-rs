# prview gate rollout playbook

`prview gate` is the automation entry point for local hooks and CI. It runs the
measured fast gate profile, reads the generated `MERGE_GATE.json`, and returns a
stable process exit code. Hook recipes must decide from that exit code only;
they must not parse stdout.

Project tools require explicit per-invocation consent. A hook or CI job that is
intended to execute the selected checks must use
`prview gate --allow-project-execution` (plus its existing policy/base flags).
Without the acknowledgement, project checks are NOT_RUN and the canonical
decision requires review; `--strict` therefore rejects it. Advisory mode can
still exit zero for CONDITIONAL by its existing exit contract—zero alone is not
evidence that checks ran. `--allow-project-execution` does not enable tests/lint
disabled by the fast gate preset and does not provide host isolation. Apply
this acknowledgement to the execution recipes below only in trusted environments.

The repository's `Gate Shadow` workflow is an explicit CI opt-in: its gate
invocation passes `--allow-project-execution` because the job is intended to run
the gate's Cargo check against the reviewed tree. The workflow uses the ordinary
`pull_request` event, a GitHub-hosted runner, `contents: read`, and checkout with
credentials disabled; it does not reference repository secrets. Treat pull
request source as code that this CI job executes, including fork contributions
when GitHub permits the run. This workflow choice does not change the default
for local CLI or MCP invocations.

For the composite GitHub Action, pass the acknowledgement through its existing
`args` input. The action appends those arguments after `prview gate`; for example
`args: --allow-project-execution`. Without it, the action retains the analytical
default rather than granting execution on behalf of its caller.

## Exit-code contract

| Exit code | Meaning | Default hook effect |
|-----------|---------|---------------------|
| `0` | `PASS`, advisory `CONDITIONAL`, or typed warnings-only under `--strict` | Allow |
| `1` | `BLOCK` | Block in Warn and Required |
| `2` | Review-required under `--strict`, or warnings-only with `--strict --fail-on-warnings` | Block in Required |
| `3` | Gate execution failed before a trustworthy verdict was available | Block in Warn and Required |
| `130` | The operator cancelled the run (Ctrl-C) — a deadline is `3`, not this | Block in Warn and Required |

Use `prview gate --json` when CI needs a machine-readable summary, artifact
paths, or SARIF path discovery. Pass/fail still comes from the process exit code.

Exit `130` (128 + SIGINT) is deliberately outside the verdict codes: a cancelled
run produced no verdict, so reporting `0`, `1` or `2` would claim it did. The
contract is absolute — once cancellation is requested, the run ends there, even
if the stage that was interrupted had already written part of a pack. Ordinary
GitHub-hosted jobs almost never see it, because nothing in the workflow sends
SIGINT; a runner or workflow cancel still can. A local hook should treat it
exactly like `3`.

Exit `3` covers every way the run can end without a trustworthy verdict — the
review failing to execute, the run exceeding its deadline, and the pack's
`00_summary/MERGE_GATE.json` being missing, unparsable, or stamped with a
`schema_version` this build cannot read.
Plain `prview --ci` uses the same code for the same conditions: it never
re-derives a verdict when the gate artifact cannot be read.

## The gate is bounded in time

`prview gate` and `prview --ci` give a run 60 minutes before stopping it, so a
hung tool cannot hold a job open until the runner's own timeout kills it without
explanation. An expired run terminates its child tree, publishes no verdict, and
exits `3` — the hook effect above therefore already covers it. Override with a
budget typed before the subcommand (`prview --deadline 2h gate`, unit required)
or remove the bound with `prview --no-deadline gate`; `prview --ci` takes the
same flags directly. Keep the workflow's own `timeout-minutes` above the
deadline so prview is the thing that reports the timeout.

## Choosing the base

`prview gate` reviews the current checkout against a base. By default the base
is auto-detected from `develop`, `main`, and `master`. Pass `--base <REF>` to
name it explicitly — a branch, tag, or commit SHA:

```sh
prview gate --base origin/main
prview gate --base 3f9c2a7d0b1e4c6f8a2d5e7b9c1f3a5d7e9b2c4f --json
```

The explicit base must already resolve in the local repository. If it does not,
the gate exits `3` with an error naming the ref instead of reviewing an empty
change. A base that resolves to the checked-out commit itself is not an error: the
review simply has no change to judge.

The ref is resolved once, before the review starts, and the review is handed the
commit id it named rather than the name itself. The review opens with
`git fetch --prune`, which deletes remote-tracking refs whose upstream branch is
gone: pinning the commit is what stops a `--base origin/<branch>` that gets
pruned mid-run from quietly vanishing and leaving an empty change to pass. If the
pinned commit is missing anyway when the review resolves its bases, the gate
exits `3` instead of reporting a verdict. The pin is an identity, not a label:
`PR_REVIEW.md`, `AI_INDEX.md` and `report.json` still show the ref you wrote,
with the reviewed commit beside it (`release-base (0f1e2d3c4b5a)`).

`--base` is the only way to choose the gate's base, and it cannot be combined
with `--pr`, because a pull request defines its own base. Top-level options and
positional `<target> <bases>` arguments cannot precede the `gate` subcommand:
`prview --pr 42 gate --base main` and `prview feature main gate --base main` are
parser usage errors (exit `2`, no JSON on stdout) and never start a gate run.

**CI on `push` events must pass the pre-push commit.** A push workflow checks
out the pushed tip. On the default branch, auto-detection then resolves `main`
to that same commit, so the gate reviews an empty change and passes without
having looked at what the push delivered. Pass `github.event.before` as the base
for push events and keep auto-detection for pull requests, where the target
branch is the right base. The following example authorizes project commands.
Use it only for trusted code on a trusted runner.

```yaml
- uses: actions/checkout@v7
  with:
    fetch-depth: 0 # the pre-push commit must be present locally
    persist-credentials: false
- uses: vetcoders/prview-rs@v0.9.0
  with:
    strict: "true"
    version: "0.9.0"
    args: ${{ github.event_name == 'push' && format('--allow-project-execution --base {0} --exact-base', github.event.before) || '--allow-project-execution' }}
```

`--exact-base` makes the review the literal `before..HEAD` range instead of
normalizing the base to its merge-base with the tip; it changes nothing on an
ordinary push and is what keeps a force-push honest. See
[Merge-base normalization and `--exact-base`](#merge-base-normalization-and---exact-base).

`gate --base` and `gate --exact-base` require prview 0.9.0 or later.
The Action's `version` input selects the runtime. The Action forwards `args`
to `prview gate` unchanged. Two push shapes need care. A push
that creates a branch reports an all-zero `before` (no pre-push commit, so the
explicit base is unresolvable and the gate exits `3`), and a force push may
name a `before` commit that is no longer fetched. This repository's own `Gate
Shadow` workflow (`.github/workflows/gate.yml`) handles both by falling back
to auto-detection, and records the base it used in the job summary. A force
push that still names a fetched `before` is reviewed as the range it delivered
— see [`--exact-base`](#merge-base-normalization-and---exact-base) below.

### Merge-base normalization and `--exact-base`

Diff bases are resolved to their merge-base with the target before reviewing,
unless base and target already match. That is the three-dot "Files changed"
model GitHub shows, it is right for a pull request, and it stays the default for
every base — including an explicit `--base`.

It answers the wrong question for exactly one caller: a push. On an ordinary
push, where `before` is an ancestor of `HEAD`, the merge-base *is* `before`, so
normalization changes nothing. On a force-push `before` is no longer an
ancestor, and normalization silently widens the review to
`merge-base(before, HEAD)..HEAD` — a different, larger range than the one the
push delivered.

`prview gate --base <REF> --exact-base` opts that one base out. The pinned base
anchors the diff verbatim, so the review is `<REF>..HEAD` literally: on a
force-push that is the tree-to-tree delta the push actually produced, including
files the rewrite removed. `--exact-base` requires `--base` (a bare
`--exact-base` is a parser usage error), and it affects only the requested base:
auto-detected bases, and every base of a run that did not pass it, keep
merge-base normalization.

When `--exact-base` is in force and the pinned base is not an ancestor of the
target, follow the **Full review** link in `REVIEW_SUMMARY.md`. The base in
`PR_REVIEW.md` carries this explanation. *"Force-push detected: the file set reflects the
pre-push → current tree difference, so it may contain changes not
attributable to any commit in the displayed commit list."* This explains why
the file list can carry a change no listed commit made. It leaves the verdict,
disposition and quality signals unchanged. On a fast-forward it does not appear.

This repository's own `Gate Shadow` workflow passes `--exact-base` on `push`
events and records the resulting mode in its job summary, including whether the
push was a force-push.

## Breaking-change escalation

A genuine breaking API change — a confirmed removed, changed, relocated, or
visibility-changed public Rust fact; a legacy JS/TS break; or a newly required
environment variable — escalates the
verdict to at least `CONDITIONAL` (never `BLOCK` on its own, and never lowering a
verdict already raised for another reason). Its typed disposition is
`review_required`, so `prview gate --strict` exits `2`; a warning-only
`CONDITIONAL` remains the distinct strict-accepted exception.

The escalation is on by default and controlled by the `[gate]
breaking_escalation` knob in `prview.toml` (see `docs/configuration.md`). Set it
to `false` to keep breaking findings as an **informational caveat only**, with no
effect on the verdict — useful for repositories that intentionally ship breaking
changes on a cadence. Whether on or off, the reason
(`breaking API change detected: <n> finding(s)`) is reported identically on the
console, in `report.json`, and in `MERGE_GATE.json`.

Added-only Rust API touch is informational. A typed Rust unknown is not called a
break; it degrades analysis confidence and requires review because the exact
repository trees could not prove the counterpart. MERGE_GATE embeds the same
structured `rust_api_delta` IDs/counts/evidence as both API artifacts.

### Which command enforces it

Escalation raises the *verdict*; whether that verdict fails your CI depends on
which command you run. Two contract lines, deliberately distinct:

* **`prview --ci`** — the legacy advisory review exit. It exits `1` only on a
  hard failure (`BLOCK` or a broken quality gate); a `CONDITIONAL` verdict —
  including a breaking-only `CONDITIONAL` — exits `0`, exactly as it does for any
  other `CONDITIONAL` cause. This is the historical review contract and does not
  change with breaking-change escalation. Warning-level checks are advisory and
  do not break the quality gate, so a warnings-only run exits `0`; add
  `--fail-on-warnings` to opt into exit `1` for them. Both `--ci` exits hold
  whatever preset the run resolves to — `--ci --update` is still CI-enabled,
  and an `--update` run with no new commits takes its exit from the pack it
  reused.
* **`prview gate`** — the contractual enforcement path. Advisory mode accepts
  `CONDITIONAL`; `prview gate --strict` exits `2` for the typed
  `review_required` disposition but accepts `warnings_only`. Add
  `--fail-on-warnings` (which requires `--strict`) to make that warning-only
  lane exit `2` too. The disposition is emitted from typed policy facts; the
  adapter never infers it by parsing caveat prose.

To enforce review-required decisions in a trusted environment, use the
[required check](#ci-required-check) after checking your policy.

## Rollout ladder: Shadow -> Warn -> Block

Start advisory. A gate that blocks too early trains people to bypass it.

| Stage | Command | Enforcement | Move forward when |
|-------|---------|-------------|-------------------|
| Shadow / advisory | `prview gate` | Report only; hook exits `0` even when the gate exits non-zero | At least 7 days of runs, no false `BLOCK`, no repeated exit `3`, and runtime fits the team budget |
| Warn | `prview gate` | Block only `BLOCK` (`1`) and execution errors (`3`); `CONDITIONAL` remains exit `0` | At least 14 days of runs, false-block rate under 2%, flaky tools fixed, and caveats are triaged quickly |
| Block / required | `prview gate --strict --allow-project-execution` | Rejects `BLOCK`, review-required decisions and execution errors | Trusted code and runners only, after validating policy and tools |
| Warning-clean required | `prview gate --strict --fail-on-warnings --allow-project-execution` | The Block stage plus exit `2` for a canonical warning tally | Trusted code and runners only, where every warning is actionable and owned |

Measured baselines from the initial gate profile:

| Repo | Mean wall time | Dominant check |
|------|----------------|----------------|
| `prview-rs` | about 8s | Semgrep plus cached Cargo check |
| `pensieve` | about 47s | Semgrep on a larger repo |

Treat those as starting budgets. If a repo is consistently slower, tune the
policy or Semgrep scope before moving from Shadow to Warn.

## Repository-local hooks

The pre-push gate is a product feature for repos that adopt prview. It is opt-in
through the recipes below and is **not** installed in this repo.

prview-rs' own git hooks are fast push/commit guards only. No hook compiles the
crate or runs a heavy gate: no `cargo check`, `cargo clippy`, `cargo test`,
`cargo build`, and no `prview gate`. Quality proof lives in required CI (the
prview Action) and in an explicitly invoked `make check` or `prview gate` on a
dedicated host.

```bash
make git-hooks
```

The target is idempotent. It symlinks:

- `tools/githooks/pre-commit` -> `.git/hooks/pre-commit`

The pre-commit guard runs `rustfmt --check` on staged `.rs` files; `rustfmt`
formats without building, so the guard stays fast. When `rustfmt` is missing the
hook prints a note and exits 0, because formatting is enforced in CI. Re-running
`make git-hooks` also removes an older `.git/hooks/pre-push` symlink into
`tools/githooks` — the one that used to run `prview gate` on every push.

## Hook recipes

The strict recipes below authorize project tools. Use them only when you
trust both the checked-out code and the environment. The advisory recipes
keep project execution disabled.

### Lefthook

`lefthook.yml`:

```yaml
pre-push:
  commands:
    prview-gate:
      run: prview gate
```

Install with:

```bash
lefthook install
```

Advisory Shadow variant:

```yaml
pre-push:
  commands:
    prview-gate:
      run: prview gate || status=$?; echo "prview gate advisory exit: ${status:-0}"; exit 0
```

Required strict variant:

```yaml
pre-push:
  commands:
    prview-gate:
      run: prview gate --strict --allow-project-execution
```

### pre-commit

`.pre-commit-config.yaml`:

```yaml
default_install_hook_types: [pre-push]

repos:
  - repo: local
    hooks:
      - id: prview-gate
        name: prview gate
        entry: prview gate
        language: system
        pass_filenames: false
        stages: [pre-push]
```

Install with:

```bash
pre-commit install --hook-type pre-push
```

Advisory Shadow variant:

```yaml
repos:
  - repo: local
    hooks:
      - id: prview-gate-advisory
        name: prview gate advisory
        entry: sh -c 'prview gate || status=$?; echo "prview gate advisory exit: ${status:-0}"; exit 0'
        language: system
        pass_filenames: false
        stages: [pre-push]
```

Required strict variant:

```yaml
repos:
  - repo: local
    hooks:
      - id: prview-gate-strict
        name: prview gate strict
        entry: prview gate --strict --allow-project-execution
        language: system
        pass_filenames: false
        stages: [pre-push]
```

### Husky

Install Husky, then create `.husky/pre-push`:

```sh
prview gate
```

Advisory Shadow variant:

```sh
prview gate
status=$?
echo "prview gate advisory exit: $status"
exit 0
```

Required strict variant:

```sh
prview gate --strict --allow-project-execution
```

### Raw Git hook

`.git/hooks/pre-push`:

```sh
#!/bin/sh
set -u

if ! command -v prview >/dev/null 2>&1; then
  echo "prview is required: cargo install prview --locked --force" >&2
  exit 3
fi

prview gate
```

Install with:

```bash
chmod +x .git/hooks/pre-push
```

Advisory Shadow variant:

```sh
#!/bin/sh
set -u

prview gate
status=$?
echo "prview gate advisory exit: $status"
exit 0
```

Required strict variant:

```sh
#!/bin/sh
set -u

prview gate --strict --allow-project-execution
```

## CI required check

Use this step only for trusted code on a trusted runner. It authorizes
project commands. For untrusted pull requests, start with the
[advisory example](usage.md#github-actions) instead.

```yaml
- uses: vetcoders/prview-rs@v0.9.0
  id: prview
  with:
    strict: "true"
    version: "0.9.0"
    args: --allow-project-execution
```

Before requiring this check, try it on a clean change and inspect
`MERGE_GATE.json`. Missing consent leaves project checks unrun. Even with
consent, the fast preset disables heuristics. If the policy rates this as
degraded analysis, the decision is `review_required` and strict mode exits
`2`. Check the reported reasons before rollout. Strict mode accepts
`warnings_only` unless `fail-on-warnings: "true"` is set. A `BLOCK`
decision always exits `1`.

## Troubleshooting

| Symptom | Likely cause | Fix |
|---------|--------------|-----|
| Hook blocks with exit `3` | `prview` is missing, the repo is not a valid git checkout, or a required tool failed before a verdict was produced | Install `prview`, run `prview gate` manually, and inspect the printed error |
| Gate exits `3` naming a base ref | The explicit `--base` does not resolve locally (not fetched, typo, or an all-zero `before` from a new-branch push) | Fetch the ref (`fetch-depth: 0` in CI) or fall back to auto-detection; see [Choosing the base](#choosing-the-base) |
| Push run on the default branch passes with nothing reviewed | The gate auto-detected `main` as the base while `main` is the checked-out target | Pass the pre-push commit: `--base ${{ github.event.before }} --exact-base` on push events |
| Hook blocks with exit `1` | Merge gate verdict is `BLOCK` | Open the generated run directory and read `00_summary/MERGE_GATE.json` and `PR_REVIEW.md` |
| Required CI blocks with exit `2` | The typed disposition is `review_required`, or warnings-only is running with `--fail-on-warnings` | Fix the typed cause, remove the warning-clean opt-in, or move the repo back to Warn until the signal is actionable |
| Hook is too slow | Semgrep or language checks dominate the measured budget | Stay in Shadow, tune policy/check scope, then re-measure before Warn |
| SARIF is missing | No inline findings/advisories were produced | This is normal; upload only when `30_context/INLINE_FINDINGS.sarif` exists |

External hook-manager references:

- [Lefthook configuration](https://lefthook.dev/configuration/)
- [pre-commit stages and pre-push installation](https://pre-commit.com/#confining-hooks-to-run-at-certain-stages)
- [Husky get started](https://typicode.github.io/husky/get-started.html)
- [Git pre-push hook contract](https://git-scm.com/docs/githooks#_pre_push)
