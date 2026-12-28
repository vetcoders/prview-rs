#!/usr/bin/env python3
"""Run the repository's Cargo dependency audit."""

from pathlib import Path
import subprocess
import sys


def main():
    """Audit the locked graph only after Cargo accepts it for this checkout."""
    repo = Path(__file__).resolve().parents[1]
    # cargo-audit reads Cargo.lock directly. A stale lockfile could otherwise
    # pass while the build resolves a different set of dependencies.
    metadata = subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        cwd=repo,
        check=False,
        stdout=subprocess.DEVNULL,
    )
    if metadata.returncode:
        return metadata.returncode
    return subprocess.run(["cargo", "audit"], cwd=repo, check=False).returncode


if __name__ == "__main__":
    sys.exit(main())
