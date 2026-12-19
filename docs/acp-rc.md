# ACP terminal release candidate

Start with the [controls](acp-migration.md#interactive-controls) and the
[Agentamer reader boundary](acp-agentamer.md). The release candidate keeps
the 0.4.1 dependency and the existing ACP JSONL format. The 0.5.0 comparison
changes only the dependency version and registry checksum in the lockfile.
No trial enables cross-harness transfers.

## Console compatibility

The Mac and Linux PTY checks exercise Chinese and emoji paste, narrow
resize and expansion, draft restoration after history and tool review, a
completed turn and shell restoration. A capture of the previous client
showed one keyboard mode push and two pops on exit. The same capture now
shows exactly one of each. The supervisor and UI share the outstanding
reset. The OpenCode fixture checks the control sequences and saved terminal
settings. Cancellation pauses a queued prompt and explicit resume sends it
once.

On Windows the interactive UI reuses the host's console mode guard,
UTF-16 translator and resize notifications. Redirected streams and failed
VT initialization select the line reader. The Linux and Windows GNU x64
targets passed cross-checks and strict Clippy for the CLI and machine tests.
Linux arm64 also ran inside Ubuntu. Native Windows execution, MSVC and
physical keyboard layouts remain open checks. The [Windows host
checklist](acp-migration.md#interactive-controls) covers these interactions.

## Studio comparison

The same Apple M5 Ultra ran eight balanced serial rounds per arm with
separate Cargo targets and the optimized perf profile, LTO off, 16 codegen
units and no debug symbols. Each legacy measurement reopens 10,000 rows and
requests the last 80. The history-only arm changes just the decoder on
f9c21c6f. The RC adds the console work. The last arm repeats the RC with
Agentamer 0.5.0. Latencies below are medians in microseconds except where
indicated.

| Operation | Integration | History only | RC | RC with 0.5 |
| --- | ---: | ---: | ---: | ---: |
| Legacy history, ms | 6.503 | 4.896 | 4.870 | 4.910 |
| Legacy history p95, ms | 6.968 | 5.178 | 5.178 | 5.193 |
| Edit during streaming | 1.292 | 1.416 | 1.375 | 1.416 |
| Warm 128 KiB tail edit | 12.708 | 12.042 | 12.042 | 12.125 |
| Complete Markdown | 356.625 | 351.583 | 352.833 | 355.417 |
| Simulated PTY response | 863 | 884 | 912 | 835 |
| Idle output, bytes/s | 0 | 0 | 0 | 0 |

Two extra decoder comparisons used 120 samples per arm per workload.
Reopening 4,000 timestamped text rows with explicit prompt boundaries fell
from 3.318 ms to 1.889 ms. Adding 6,000 tool and turn-boundary rows brought
the totals to 7.230 and 7.141 ms. The general decoder still handles tool
events. The small mixed-workload difference provides little evidence of a
speedup for tool-heavy logs. Replay still scans the file in order.

The PTY used eight processes per arm and five turns per process with one
shared synthetic agent. It includes process scheduling and excludes model
inference. The initial launches had unequal warmup. Avoid ranking cold
starts or attributing small PTY differences to the dependency.
