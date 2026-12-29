#!/usr/bin/env python3
"""Run a full Cargo test command with a bounded timeout and preserved log."""

from __future__ import annotations

import argparse
import os
import pathlib
import signal
import subprocess
import sys
import threading
import time
from typing import Sequence


KILL_GRACE_SECONDS = 5.0
WAIT_SLICE_SECONDS = 0.05


def parse_args(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "Stream a command's stdout/stderr live and save it to --log-file "
            "while enforcing a process-group timeout."
        )
    )
    parser.add_argument(
        "--timeout-seconds",
        type=float,
        required=True,
        help="Maximum command duration in seconds before terminating the process group.",
    )
    parser.add_argument(
        "--log-file",
        type=pathlib.Path,
        required=True,
        help="Destination path for captured combined output and outcome summary.",
    )
    parser.add_argument(
        "command",
        nargs=argparse.REMAINDER,
        help="Command to execute after `--`.",
    )
    args = parser.parse_args(argv)
    if args.timeout_seconds <= 0:
        parser.error("--timeout-seconds must be greater than 0")
    cmd = list(args.command)
    if cmd and cmd[0] == "--":
        cmd = cmd[1:]
    if not cmd:
        parser.error("missing command after `--`")
    args.command = cmd
    return args


def terminate_process_group(pid: int, grace_seconds: float, proc: subprocess.Popen[str]) -> None:
    try:
        os.killpg(pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    deadline = time.monotonic() + grace_seconds
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            return
        time.sleep(WAIT_SLICE_SECONDS)
    try:
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        return
    try:
        proc.wait(timeout=2.0)
    except subprocess.TimeoutExpired:
        pass


def run_bounded(command: Sequence[str], timeout_seconds: float, log_file: pathlib.Path) -> int:
    log_file.parent.mkdir(parents=True, exist_ok=True)
    started = time.monotonic()
    deadline = started + timeout_seconds
    cancelled_signal: int | None = None
    timed_out = False

    def handle_signal(signum: int, _frame: object) -> None:
        nonlocal cancelled_signal
        if cancelled_signal is None:
            cancelled_signal = signum

    prev_sigterm = signal.signal(signal.SIGTERM, handle_signal)
    prev_sigint = signal.signal(signal.SIGINT, handle_signal)
    try:
        with log_file.open("w", encoding="utf-8", errors="replace") as log_fp:
            header = (
                f"[bounded-cargo-test] start timeout_seconds={timeout_seconds:g} "
                f"command={' '.join(command)}\n"
            )
            log_fp.write(header)
            log_fp.flush()
            sys.stdout.write(header)
            sys.stdout.flush()

            proc = subprocess.Popen(
                list(command),
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                start_new_session=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                bufsize=1,
            )

            def pump_output() -> None:
                assert proc.stdout is not None
                for line in iter(proc.stdout.readline, ""):
                    log_fp.write(line)
                    log_fp.flush()
                    sys.stdout.write(line)
                    sys.stdout.flush()

            reader = threading.Thread(target=pump_output, daemon=True)
            reader.start()

            while proc.poll() is None:
                if cancelled_signal is not None:
                    terminate_process_group(proc.pid, KILL_GRACE_SECONDS, proc)
                    break
                if time.monotonic() >= deadline:
                    timed_out = True
                    terminate_process_group(proc.pid, KILL_GRACE_SECONDS, proc)
                    break
                time.sleep(WAIT_SLICE_SECONDS)

            reader.join(timeout=2.0)
            elapsed = time.monotonic() - started

            if cancelled_signal is not None:
                outcome = "cancelled"
                exit_code = 130 if cancelled_signal == signal.SIGINT else 143
                summary = (
                    f"[bounded-cargo-test] outcome={outcome} exit_code={exit_code} "
                    f"signal={cancelled_signal} elapsed_seconds={elapsed:.2f} "
                    f"timeout_seconds={timeout_seconds:g}\n"
                )
            elif timed_out:
                outcome = "timeout"
                exit_code = 124
                summary = (
                    f"[bounded-cargo-test] outcome={outcome} exit_code={exit_code} "
                    f"elapsed_seconds={elapsed:.2f} timeout_seconds={timeout_seconds:g}\n"
                )
            elif proc.returncode == 0:
                outcome = "pass"
                exit_code = 0
                summary = (
                    f"[bounded-cargo-test] outcome={outcome} exit_code={exit_code} "
                    f"elapsed_seconds={elapsed:.2f} timeout_seconds={timeout_seconds:g}\n"
                )
            else:
                outcome = "fail"
                rc = proc.returncode if proc.returncode is not None else 1
                exit_code = rc if rc > 0 else 128 + abs(rc)
                summary = (
                    f"[bounded-cargo-test] outcome={outcome} exit_code={exit_code} "
                    f"elapsed_seconds={elapsed:.2f} timeout_seconds={timeout_seconds:g}\n"
                )

            log_fp.write(summary)
            log_fp.flush()
            sys.stdout.write(summary)
            sys.stdout.flush()
            return exit_code
    finally:
        signal.signal(signal.SIGTERM, prev_sigterm)
        signal.signal(signal.SIGINT, prev_sigint)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    return run_bounded(args.command, args.timeout_seconds, args.log_file)


if __name__ == "__main__":
    sys.exit(main())
