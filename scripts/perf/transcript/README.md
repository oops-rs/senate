# Transcript reader measurements

These tools measure and compare Senate's native transcript readers and
Agentamer's content reader for Codex, Claude and agy. They cover the
Timeline page, Watch and search. The results and the contract built on them
are in [docs/transcript-contract.md](../../../docs/transcript-contract.md).

All data is synthetic. Every test binary runs with its own `HOME` and
`TMPDIR`, and never reads `~/.claude`, `~/.codex` or an agy profile.

| File | What it is |
| :--- | :--- |
| `bench.py` | Runs the ignored test `timeline::comparison::measure_paths` per harness, path, size and reader. It also prints tables and summarizes parity exports. |
| `readcount.c` | A macOS `DYLD_INSERT_LIBRARIES` interposer. For each phase marked by `BENCH-MARK <label>` on stderr, it counts `read`/`pread`/`readv`/`preadv` bytes and calls on transcript files, `malloc` calls, bytes and peak live heap, CPU, disk bytes and maxrss. `bench.py` compiles it with `cc`. |
| `follow-only.patch` | Historical, for 410af9a1. A measurement-only variant. agy Watch and search use Agentamer's `AgyFollow` change detection without content projection, and JSONL and agy pages read natively. Never commit it applied. |

## Readers

The native, combined and follow readers, and `follow-only.patch`, apply to
410af9a1 only: the native readers it patches are gone. Since then every
build reads through Agentamer, and a `build` run measures that one reader;
pass the same binary as `--native` and `--combined` and keep one of the
two rows.

| Reader | Binary | `SENATE_BENCH_READER` |
| :--- | :--- | :--- |
| native | built with `--no-default-features` | `build` |
| combined | default build: native read plus the Agentamer comparison | `build` |
| follow | default build with `follow-only.patch` (agy only) | `build` |
| agentamer | default build. Agentamer 0.3.2 content alone, through the test `Shadow` | `agentamer` |

## Build and run

Run from the repository root. Each `cargo` command prints the test
binary's path on its `Executable unittests src/lib.rs (...)` line.

```sh
cargo test --release --locked -p senate-machine --lib --no-run                         # combined
cargo test --release --locked -p senate-machine --lib --no-run --no-default-features   # native
git worktree add /tmp/senate-follow HEAD && git -C /tmp/senate-follow apply \
  "$PWD/scripts/perf/transcript/follow-only.patch"
(cd /tmp/senate-follow && CARGO_TARGET_DIR=/tmp/senate-follow/target \
  cargo test --release --locked -p senate-machine --lib --no-run)                      # follow

scripts/perf/transcript/bench.py run --native NATIVE --combined COMBINED \
  --follow FOLLOW --out results.json            # 10 rounds, 240 and 2000 turns
scripts/perf/transcript/bench.py table results.json
```

One cell by hand, without the counter:

```sh
env -i HOME=/tmp/senate-perf/transcript TMPDIR=/tmp/senate-perf/transcript/tmp \
  SENATE_BENCH_RUNTIME=agy SENATE_BENCH_PATH=watch SENATE_BENCH_TURNS=240 \
  SENATE_BENCH_READER=build COMBINED --ignored --exact \
  timeline::comparison::measure_paths --nocapture
```

The `--nocapture` output ends with `runtime= path= reader= turns= items=
micros= append_micros= idle_micros= selected= source= digest= visible=`.
`selected` counts rows on which production took the Agentamer projection.
`digest` covers every item; `visible` leaves out reasoning items, whose text
Agentamer 0.3.2 does not supply.

### What the numbers mean

- **Wall time** is measured inside the test, per fresh process, as p50 and p95 over `--rounds`. Readers alternate order each round.
- **Warm only.** The source sits in the page cache, so disk bytes stay 0. Cold timing needs a cache purge, which needs root. Report cold as unknown.
- **Logical bytes** are the source size (`source=`). Syscall bytes are what `readcount.c` counts.
- **RSS** is `/usr/bin/time -l` maxrss on the uncounted runs.
- **agentamer search** extracts documents and does not write the SQLite index, so compare only its bytes and allocations with the other readers. **agentamer page** rebuilds ordinals by holding every `before` page, so its peak heap reflects the harness, not Agentamer.

## Parity fixtures

```sh
SENATE_PARITY_DIR=/tmp/senate-parity cargo test -p senate-machine --lib \
  timeline::comparison::parity::export -- --ignored --exact
scripts/perf/transcript/bench.py parity /tmp/senate-parity
```

`export` writes one directory per scenario. Each holds `step-NN.jsonl` or
`step-NN.db` snapshots and an `expected.json` that records, for every step,
the operation, the native, combined and Agentamer-only states, the search
documents, the usage points and a comparison with native. The export is
deterministic: two runs are byte-identical, SQLite files included. That is
why the fixtures are generated, not committed. The test fails if a
hidden-reasoning canary reaches any output, or if visible reasoning reaches
a search document.
