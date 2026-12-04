"""Time a command and, when requested, its first diagnostic in the same clock."""

import argparse
import json
import os
from pathlib import Path
import selectors
import signal
import subprocess
import time


def run_logged(command, log, *, timeout, diagnostic=None, cwd=None, env=None):
    started = time.monotonic()
    first = None
    needle = diagnostic.encode() if diagnostic else b""
    tail = b""
    with log.open("wb") as output, subprocess.Popen(
        command, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        start_new_session=True,
    ) as process, selectors.DefaultSelector() as ready:
        ready.register(process.stdout, selectors.EVENT_READ)
        try:
            while True:
                remaining = started + timeout - time.monotonic()
                if remaining <= 0 or not ready.select(remaining):
                    raise subprocess.TimeoutExpired(command, timeout)
                data = os.read(process.stdout.fileno(), 65536)
                if not data:
                    break
                output.write(data)
                if needle and first is None:
                    window = tail + data
                    if needle in window:
                        first = time.monotonic() - started
                    elif len(needle) > 1:
                        tail = window[-(len(needle) - 1):]
            code = process.wait(timeout=max(0, started + timeout - time.monotonic()))
        except subprocess.TimeoutExpired:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()
            output.write(f"\nBenchmark timeout after {timeout} s\n".encode())
            code = 124
    result = {"seconds": time.monotonic() - started, "exit_code": code}
    if first is not None:
        result["first_diagnostic_seconds"] = first
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log", type=Path, required=True)
    parser.add_argument("--timeout", type=int, required=True)
    parser.add_argument("--diagnostic")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    print(json.dumps(run_logged(args.command[1:], args.log, timeout=args.timeout,
                                diagnostic=args.diagnostic)))
