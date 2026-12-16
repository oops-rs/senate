#!/usr/bin/env python3
"""Compare an optional older debug build with observation off and on.

Build senate, senated and senate-e2e-fake-acp in target/debug. Run
/usr/bin/python3 -B scripts/perf/acp.py [--baseline /path/to/older/target/debug]
from the same clean test environment as the integration suite.
"""
from __future__ import annotations

import argparse
import ctypes
import os
from pathlib import Path
import signal
import statistics
import subprocess
import sys
import tempfile
import time

import bench


def wakeups(pid: int) -> tuple[int, int] | None:
    if sys.platform != "darwin":
        return None
    # sys/resource.h, rusage_info_v2 starts with a UUID and 18 uint64s.
    usage = (ctypes.c_uint64 * 20)()
    if ctypes.CDLL("libproc.dylib").proc_pid_rusage(pid, 2, ctypes.byref(usage)):
        return None
    return usage[4], usage[5]


def elapsed(start: float) -> float:
    return round(1000 * (time.monotonic() - start), 3)


def wait_exit(process: subprocess.Popen) -> int:
    # A timeout on Popen.wait introduces polling delays comparable to quit.
    signal.alarm(15)
    try:
        return process.wait()
    except TimeoutError:
        process.kill()
        process.wait()
        raise
    finally:
        signal.alarm(0)


def session(fx: bench.Fixture, fake: Path) -> list[float]:
    start = time.monotonic()
    client = subprocess.Popen(
        [fx.senate, "session", "acp", "--permission-mode", "ask", "--", fake],
        cwd=fx.work, env=fx.env(), stdout=subprocess.PIPE, stdin=subprocess.PIPE,
        text=True,
    )

    def until(message: str) -> None:
        signal.alarm(12)
        try:
            for line in client.stdout:
                if message in line:
                    return
            raise RuntimeError(f"ACP exited before {message!r}")
        finally:
            signal.alarm(0)

    def send(message: str) -> float:
        sent = time.monotonic()
        client.stdin.write(message + "\n")
        client.stdin.flush()
        return sent

    with client:
        try:
            until("ACP session")
            times = [elapsed(start)]
            for prompt, reply in [
                ("hello", "Hello from fake-acp."),
                ("permit edit", "Answer with a number"),
                ("1", "permission: allow"),
                ("wait", "› wait"),
                ("/cancel", "cancelled"),
            ]:
                sent = send(prompt)
                until(reply)
                if prompt != "wait":
                    times.append(elapsed(sent))
            sent = send("/quit")
            if wait_exit(client):
                raise RuntimeError("ACP client failed")
            return times + [elapsed(sent)]
        finally:
            if client.poll() is None:
                client.kill()


def measure(root: Path, binaries: Path, enabled: str | None, fake: Path) -> None:
    fx = bench.Fixture(root, binaries.resolve())
    fx.home.mkdir()
    fx.work.mkdir()
    fx.senate_home.mkdir(mode=0o700)
    config = (f'person="bench"\nlocale="en"\n[local]\nlisten="127.0.0.1:{bench.free_port()}"\n'
              '[notify]\ndesktop=false\n')
    if enabled is not None:
        config += f"[context]\nenabled={enabled}\n"
    (fx.senate_home / "senate.toml").write_text(config)
    start = time.monotonic()
    with (root / "daemon.log").open("wb") as log:
        daemon = subprocess.Popen(
            [fx.senated, "--machine"], cwd=root, env=fx.env(),
            stdin=subprocess.DEVNULL, stdout=log, stderr=log,
        )
    try:
        while not bench.listening(fx.senate_home / "bridge.sock"):
            if daemon.poll() is not None or elapsed(start) > 20000:
                raise RuntimeError("Daemon failed to start")
            time.sleep(0.005)
        print(enabled or "baseline", "ready ms", elapsed(start))
        pid = daemon.pid
        fx.cli("status")
        time.sleep(1)
        before = wakeups(pid)
        cpu = bench.cpu_seconds(pid)
        time.sleep(10)
        print("idle CPU %", round((bench.cpu_seconds(pid) - cpu) * 10, 3))
        after = wakeups(pid)
        if before and after:
            print("package idle / interrupt wakeups", after[0] - before[0], after[1] - before[1])
        print("RSS MiB / threads / FDs", bench.rss_mb(pid), bench.threads(pid), bench.descriptors(pid))
        samples = [session(fx, fake) for _ in range(11)]
        print("median ms init / hello / ask / allow / cancel / quit",
              [statistics.median(values) for values in zip(*samples)])
    finally:
        start = time.monotonic()
        daemon.terminate()
        print("daemon exit code / ms", wait_exit(daemon), elapsed(start))


def timeout(*_args) -> None:
    raise TimeoutError("ACP fixture timed out")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path)
    args = parser.parse_args()
    for key in list(os.environ):
        if key not in {"PATH", "USER", "LANG", "TMPDIR", "LC_ALL"}:
            del os.environ[key]
    signal.signal(signal.SIGALRM, timeout)
    debug = bench.REPO / "target/debug"
    fake = (debug / "senate-e2e-fake-acp").resolve(strict=True)
    cases = [(debug, "false"), (debug, "true")]
    if args.baseline:
        cases.insert(0, (args.baseline, None))
    for binaries, enabled in cases:
        with tempfile.TemporaryDirectory(prefix="acp-") as folder:
            measure(Path(folder), binaries, enabled, fake)
