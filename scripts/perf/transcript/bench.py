#!/usr/bin/env python3
"""Transcript reader benchmark and parity summary. See README.md here.

  bench.py run --native BIN --combined BIN [--follow BIN] [--rounds 10]
               [--turns 240,2000] [--home DIR] --out results.json
  bench.py table results.json
  bench.py parity DIR          # a SENATE_PARITY_DIR written by parity::export

`run` executes the ignored test timeline::comparison::measure_paths from
senate-machine test binaries. Timing runs load nothing extra; one more run
per cell preloads readcount.c for reads, allocations, CPU and RSS by phase.
"""
import argparse, json, os, re, statistics, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
TEST = "timeline::comparison::measure_paths"


def counter(home):
    lib = os.path.join(home, "libreadcount.dylib")
    subprocess.run(["cc", "-dynamiclib", "-O2", "-o", lib, os.path.join(HERE, "readcount.c")], check=True)
    return lib


def run(binary, mode, runtime, path, turns, home, lib):
    tmp = os.path.join(home, "tmp")
    env = {"HOME": home, "TMPDIR": tmp, "SENATE_BENCH_RUNTIME": runtime, "SENATE_BENCH_PATH": path,
           "SENATE_BENCH_TURNS": str(turns), "SENATE_BENCH_READER": mode}
    # /usr/bin/time is protected by SIP and would drop DYLD_INSERT_LIBRARIES.
    wrap = ["/usr/bin/time", "-l"]
    if lib:
        env |= {"BENCH_PREFIX": os.path.realpath(tmp), "DYLD_INSERT_LIBRARIES": lib}
        wrap = []
    p = subprocess.run(wrap + [binary, "--ignored", "--exact", TEST, "--nocapture", "--test-threads=1"],
                       env=env, capture_output=True, text=True, timeout=1800)
    text = p.stdout + p.stderr
    line = re.search(r"runtime=\S+ path=.*", text)
    if p.returncode or not line:
        return {"error": text[-2000:]}
    r = dict(kv.split("=", 1) for kv in line.group(0).split())
    rss = re.search(r"(\d+)\s+maximum resident set size", text)
    r["rss"] = int(rss.group(1)) if rss else None
    r["stats"] = {}
    for label, rest in re.findall(r"BENCH-STAT (\S+) (.*)", text):
        r["stats"].setdefault(label, []).append({k: float(v) for k, v in (x.split("=") for x in rest.split())})
    return r


def phase(stats, label, key, mean=False):
    xs = [s[key] for s in stats.get(label, [])]
    return (sum(xs) / len(xs) if mean else sum(xs)) if xs else None


def pct(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, round(q * (len(xs) - 1)))]


def measure(a):
    os.makedirs(os.path.join(a.home, "tmp"), exist_ok=True)
    lib = counter(a.home)
    # reader -> (binary, SENATE_BENCH_READER)
    readers = {"native": (a.native, "build"), "combined": (a.combined, "build"),
               "agentamer": (a.combined, "agentamer")}
    if a.follow:
        readers["follow"] = (a.follow, "build")
    results = []
    for turns in (int(n) for n in a.turns.split(",")):
        for rt in ("codex", "claude", "agy"):
            for path in ("page", "watch", "search"):
                names = [n for n in readers if n != "follow" or rt == "agy"]
                samples = {n: [] for n in names}
                for i in range(a.rounds):
                    for n in (names if i % 2 == 0 else names[::-1]):
                        samples[n].append(run(*readers[n], rt, path, turns, a.home, None))
                for n in names:
                    ok = [x for x in samples[n] if "error" not in x]
                    row = {"runtime": rt, "path": path, "turns": turns, "reader": n}
                    if not ok:
                        row["error"] = samples[n][0]["error"][-400:]
                    else:
                        c = run(*readers[n], rt, path, turns, a.home, lib)
                        st = c.get("stats", {})
                        ms = [int(x["micros"]) / 1000 for x in ok]
                        row |= {"items": int(ok[0]["items"]), "source": int(ok[0]["source"]),
                                "digest": sorted({x["digest"] for x in ok} | ({c["digest"]} if "digest" in c else set())),
                                "visible": sorted({x["visible"] for x in ok}),
                                "wall_p50": statistics.median(ms), "wall_p95": pct(ms, 0.95),
                                "rss_mib": statistics.median(x["rss"] for x in ok) / 2**20}
                        if path == "watch":
                            row["append_p50"] = statistics.median(int(x["append_micros"]) / 1000 for x in ok)
                            row["idle_p50"] = statistics.median(int(x["idle_micros"]) / 1000 for x in ok)
                        for key in ("read_bytes", "read_calls", "alloc_calls", "alloc_bytes", "peak_live", "cpu_us", "disk_bytes"):
                            row[key] = phase(st, "initial", key)
                            if path == "watch":
                                row["append_" + key] = phase(st, "append", key, mean=True)
                                row["idle_" + key] = phase(st, "idle", key)
                    results.append(row)
                    print(json.dumps(row), file=sys.stderr, flush=True)
    with open(a.out, "w") as f:
        json.dump(results, f, indent=1)


def table(a):
    rows = json.load(open(a.results))
    mb = lambda x: "-" if x is None else f"{x / 1e6:.2f}"
    for turns in sorted({r["turns"] for r in rows}):
        print(f"\n### {turns} turns\n")
        print("| harness | path | reader | items | digest / visible | wall p50/p95 ms | CPU ms | read MB (calls) "
              "| allocs k (MB) | peak live MB | RSS MiB | append read | idle read |")
        print("| --- | --- | --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
        for r in (r for r in rows if r["turns"] == turns):
            if "error" in r:
                print(f'| {r["runtime"]} | {r["path"]} | {r["reader"]} | error | | | | | | | | | |')
                continue
            append = f'{r["append_read_bytes"] / 1e3:.1f} kB' if r["path"] == "watch" else ""
            idle = f'{r["idle_read_bytes"]:.0f} B' if r["path"] == "watch" else ""
            print(f'| {r["runtime"]} | {r["path"]} | {r["reader"]} | {r["items"]} | {",".join(d[:8] for d in r["digest"])} / {",".join(d[:8] for d in r.get("visible", []))} '
                  f'| {r["wall_p50"]:.1f}/{r["wall_p95"]:.1f} | {r["cpu_us"] / 1000:.1f} '
                  f'| {mb(r["read_bytes"])} ({r["read_calls"]:.0f}) | {r["alloc_calls"] / 1000:.0f} ({mb(r["alloc_bytes"])}) '
                  f'| {mb(r["peak_live"])} | {r["rss_mib"]:.1f} '
                  f'| {append} | {idle} |')


def parity(a):
    for name in sorted(os.listdir(a.dir)):
        d = json.load(open(os.path.join(a.dir, name, "expected.json")))
        print(f"== {name}")
        for i, s in enumerate(d["steps"]):
            w = lambda v: v.get("watch") or f'{len(v["updates"])} upd'
            nat, com, ag = s["native"], s["combined"], s["agentamer_0_3_2"]
            st = ag["state"]
            diff = "=" if st["matches_native"] else ("= except reasoning" if st["matches_except_reasoning"]
                                                      else f'missing={st["missing"]} extra={st["extra"]} changed={st["changed"]}')
            print(f'{i:02} {s["op"][:58]:58} native[{w(nat["watch"])}, {len(nat["state"])} items] '
                  f'combined[{w(com["watch"])}, {"=" if com["state"]["matches_native"] else "DIFF"}] '
                  f'agentamer[{ag["poll"]}, {diff}] docs={"=" if s["search"]["agentamer_documents_match"] else "DIFF"}')


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--native", required=True)
    r.add_argument("--combined", required=True)
    r.add_argument("--follow")
    r.add_argument("--rounds", type=int, default=10)
    r.add_argument("--turns", default="240,2000")
    r.add_argument("--home", default="/tmp/senate-perf/transcript")
    r.add_argument("--out", required=True)
    t = sub.add_parser("table")
    t.add_argument("results")
    q = sub.add_parser("parity")
    q.add_argument("dir")
    a = p.parse_args()
    {"run": measure, "table": table, "parity": parity}[a.cmd](a)


if __name__ == "__main__":
    main()
