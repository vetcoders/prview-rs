# Contributing to prview

Thank you for your interest in contributing. This document covers the essentials.

## Prerequisites

- Rust stable toolchain (edition 2024) -- install via [rustup](https://rustup.rs/)
- Git

## Setup

```bash
git clone https://github.com/vetcoders/prview-rs.git
cd prview-rs
make install
make precheck
```

## Code style

- Format: `cargo fmt` (enforced in CI)
- Lint: `cargo clippy -- -D warnings` (zero warnings policy)

Run both before submitting a PR:

```bash
make precommit
make check
```

Process fixtures that use PID-file existence as a readiness barrier must write
the complete record to a sibling temporary file, close it, and rename it into
place. Creating the final path before writing its contents lets the parent
observe an empty record. The detached MCP reaper fixture follows this protocol.

Binary contract tests must set `PRVIEW_HOME` to a test-owned temporary directory
and keep that directory alive until all child processes finish. This prevents
fixture packs and lock state from leaking into the caller's storage. Preserve
each test's intended tool environment: gate exit-code fixtures deliberately
exclude Semgrep, since its absence is part of the verdict being tested.

## Making changes

This repo is trunk-based on `main`.

1. Fork the repository
2. Create a feature / fix / chore branch from `main`
3. Make your changes
4. Run the local gates before pushing:
   - `make precommit` — fast pre-commit gate
   - `make check` — full local gate (`cargo fmt` + `cargo clippy -- -D warnings` + `cargo test`)
5. Open a pull request against `main`; PRs land as merge commits (no squash)

## Commit conventions

This project uses [Conventional Commits](https://www.conventionalcommits.org/):

```
feat: add risk scoring system
fix: handle empty diff in remote mode
refactor: consolidate check orchestration
test: add regression detector coverage
docs: update CLI help examples
chore: bump dependency versions
```

Scope is optional but welcome: `fix(dashboard): XSS in copy button`.

## Pull request guidelines

- Keep PRs focused -- one logical change per PR
- Include a brief description of what changed and why
- Ensure CI passes (fmt, clippy, tests)
- Link related issues if applicable

### Merge checks on main

Update the PR with the current `main` before merging. The two required
checks serve different purposes. `Release PR contract` validates marked
release candidates. `CI required` checks formatting, Clippy, release
automation contracts and the dependency audit on Ubuntu. It also checks
tests and installer contracts separately on Ubuntu and macOS, and
process-tree cancellation on Windows.
Each required job must succeed. A missing, skipped, cancelled or failed
job cannot satisfy the aggregate. Review the remaining CI results too,
including release builds, coverage and bounded runtime acceptance.

A push to an ordinary PR supersedes the opening run or an earlier push
for that same PR. CI and Gate Shadow use independent groups. Pushes to
`main`, release branches, ready-for-review events, reopened PRs, manual
starts and reruns have unique groups.

## Dependency maintenance

`.github/dependabot.yml` checks Cargo dependencies and GitHub Actions weekly
on Mondays at 07:00 Europe/Warsaw. Cargo version updates have at most two
open PRs; the Loctree library, AST crate, and report renderer are grouped.
Actions updates share one group and at most one open version-update PR.
These limits apply to version updates; GitHub handles security-update PRs
separately ([Dependabot options](https://docs.github.com/en/code-security/reference/supply-chain-security/dependabot-options-reference)).

The bot proposes changes for review and the normal CI gates; this repository
configuration does not enable auto-merge. Dependabot reads its configuration
from the default branch, so adding this file on a feature branch does not yet
activate scheduled updates.

The CI Security Audit uses `python3 tools/audit_dependencies.py`. It runs
`cargo metadata --locked --format-version 1` at the repository root and stops
if the manifest and lockfile disagree. On success it runs `cargo audit` and
returns its exit status. Both local and CI audits read
`.cargo/audit.toml`. Its ignore list is empty, and the
runner passes no command-line exceptions. The lockfile uses plist 1.11.0
with quick-xml 0.42.0, which resolves [RUSTSEC-2026-0194](https://rustsec.org/advisories/RUSTSEC-2026-0194.html)
and [RUSTSEC-2026-0195](https://rustsec.org/advisories/RUSTSEC-2026-0195.html).

Loctree and the prview MCP server share one patched rmcp 3.x release.
The previous CI exceptions for [RUSTSEC-2026-0457](https://rustsec.org/advisories/RUSTSEC-2026-0457.html)
and [RUSTSEC-2026-0462](https://rustsec.org/advisories/RUSTSEC-2026-0462.html)
have been removed. Check `cargo tree --locked -i rmcp` and the audit when
upgrading either dependency. A move to SQLite-backed snapshots also needs
a published Loctree version compatible with a fix for
[RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html).

## Release maintenance

Maintainers should use the repo-level helpers instead of ad-hoc commands:

```bash
make version TYPE=patch
make version-show
make version-check
make release-check
make release-plan
make release-tag
make release-push
make publish-checklist
```

## Reporting bugs

Use the [bug report template](https://github.com/vetcoders/prview-rs/issues/new?template=bug_report.yml)
on GitHub Issues.

## License

By contributing, you agree that your contributions will be licensed under the
[Business Source License 1.1](LICENSE).
