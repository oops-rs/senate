#!/usr/bin/env python3
"""Startup and idle cost of the kernel, embedded vs the HTTP server.

Three variants, each changing one factor from the one before:

  minimal   senate-server without `http`, started embedded
  linked    the same start, with `http` linked in       (factor: the feature)
  listen    the HTTP server, bound on loopback           (factor: the listener)

Runs are interleaved round-robin, each over a fresh log in its own temp
directory with an isolated HOME and SENATE_HOME. Per run: in-process time to
ready, wall time from spawn to the ready line, then RSS and CPU time over an
idle window after ready.

  measure.py <minimal-binary> <http-binary> [runs] [idle-secs]
"""

import os
import statistics
import subprocess
import sys
import tempfile
import time


def cpu_seconds(text):
    """`ps -o time=`: [[dd-]hh:]mm:ss.cc."""
    total = 0.0
    for part in text.strip().replace("-", ":").split(":"):
        total = total * 60 + float(part)
    return total


def sample(pid):
    out = subprocess.run(
        ["ps", "-o", "rss=", "-o", "time=", "-p", str(pid)],
        capture_output=True, text=True, check=True,
    ).stdout.split()
    return int(out[0]), cpu_seconds(out[1])


def run(binary, mode, idle, settle=1.0):
    with tempfile.TemporaryDirectory(prefix="kc-measure-") as dir:
        env = {
            "PATH": "/usr/bin:/bin",
            "HOME": os.path.join(dir, "home"),
            "SENATE_HOME": os.path.join(dir, "senate-home"),
            "RUST_LOG": "off",
        }
        os.makedirs(env["HOME"])
        window = settle + idle + 2
        began = time.perf_counter()
        child = subprocess.Popen(
            [binary, dir, str(int(window)), mode],
            stdout=subprocess.PIPE, text=True, env=env,
        )
        line = child.stdout.readline().split()
        wall = (time.perf_counter() - began) * 1e3
        if not line or line[0] != "ready":
            child.kill()
            raise SystemExit(f"{binary} {mode}: no ready line")
        ready = int(line[1]) / 1e3
        time.sleep(settle)
        _, cpu0 = sample(child.pid)
        time.sleep(idle)
        rss, cpu1 = sample(child.pid)
        child.wait()
        return {"ready_ms": ready, "wall_ms": wall, "rss_mb": rss / 1024,
                "idle_cpu_ms": (cpu1 - cpu0) * 1e3}


def main():
    minimal, http = sys.argv[1], sys.argv[2]
    runs = int(sys.argv[3]) if len(sys.argv) > 3 else 10
    idle = float(sys.argv[4]) if len(sys.argv) > 4 else 5
    variants = [("minimal", minimal, "embedded"), ("linked", http, "embedded"),
                ("listen", http, "listen")]
    for _, binary, mode in variants:  # warm the file cache, not counted
        run(binary, mode, 0.1, settle=0)
    results = {name: [] for name, _, _ in variants}
    for i in range(runs):
        # Rotate the order too, so no variant always runs first.
        for name, binary, mode in variants[i % 3:] + variants[:i % 3]:
            results[name].append(run(binary, mode, idle))
    print(f"runs={runs} idle={idle}s; median (min..max)")
    for name, rows in results.items():
        cells = []
        for key in ["ready_ms", "wall_ms", "rss_mb", "idle_cpu_ms"]:
            values = [row[key] for row in rows]
            cells.append(f"{key} {statistics.median(values):.1f} "
                         f"({min(values):.1f}..{max(values):.1f})")
        print(f"{name:8} " + "  ".join(cells))


if __name__ == "__main__":
    main()
