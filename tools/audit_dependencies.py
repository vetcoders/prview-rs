#!/usr/bin/env python3
"""Run the repository's Cargo dependency audit."""

from pathlib import Path
import subprocess
import sys


def main():
    """Run cargo-audit in the repository and propagate its exit status."""
    repo = Path(__file__).resolve().parents[1]
    return subprocess.run(["cargo", "audit"], cwd=repo, check=False).returncode


if __name__ == "__main__":
    sys.exit(main())
