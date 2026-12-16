# Agentamer 0.2.0 integration measurements

See [final integration and acceptance](agentamer-acceptance.md) for the
synchronized candidate, SQLite lifecycle, review results and new checks.
The measurements below describe the earlier migration.

Measured on Apple silicon, macOS 27.2, Rust and Cargo 1.100.1. Release
sizes are in bytes. Runtime tests used debug builds, temporary homes and
synthetic data. The [ACP](acp-migration.md) and [context](context.md)
guides describe permissions, privacy and differences in usage accounting.

The migration review on 2026-12-16 covers production commit `50fc4a42`. It
repeated the release size measurement, dependency counts, formatting,
version check, Clippy, rustdoc and the seven targeted test commands below.
Physical line counts, installed-agent runs, external packaging probes and
runtime measurements describe the earlier integration through `4821eef8`.
The lockfile and manifests did not change during review.

## Build and dependency cost

| Build | Workspace crates | Normal packages | Raw tree lines | senate | senated |
| --- | ---: | ---: | ---: | ---: | ---: |
| Baseline `c9c403fd` | 21 | 314 | 413 | 30,894,240 | 48,766,304 |
| Foundation `d2f412f0` | 21 | 314 | 413 | 30,894,336 | 48,784,592 |
| ACP only `b0400074` | 20 | 313 | 412 | 31,070,224 | 48,887,968 |
| Integrated before review | 20 | 314 | 414 | 31,272,112 | 49,498,320 |
| After review `795b332e` | 20 | 314 | 414 | 31,351,664 | 49,584,944 |
| Final review `50fc4a42` | 20 | 314 | 414 | 31,352,048 | 49,594,160 |
| Final review vs baseline | −1 | 0 | +1 | +457,808 | +827,856 |

Baseline and foundation sizes came from the prior measurements. The
foundation lock change only replaces Agentamer. Local ACP-only and combined
builds took 164.421 s and 150.137 s respectively. The second reused compiled
dependencies. Build times include concurrent work and cannot establish a
speedup.

```sh
cargo build --locked --release -p senate -p senated --bin senate --bin senated
wc -c target/release/senate target/release/senated
cargo tree --locked -p senate -p senated -e normal --prefix none --format '{p}' | awk 'NF {print $1, $2}' | sort -u | wc -l
cargo tree --locked -i libsqlite3-sys
cargo tree --locked -e normal -p senate -p senated -i agentamer -f '{p} {f}'
cargo tree --locked -e normal -p senate-ipc --target x86_64-pc-windows-msvc -i agentamer -f '{p} {f}'
```

Normal packages count name/version pairs including the roots. Sorting raw
lines instead includes the separator and Cargo's `(*)` repeats. Unique names
fell from 297 to 296. Names with multiple versions rose from 15 to 16.
Removing `senate-acp` offsets adding `hmac 0.12.1` alongside 0.13.0. There
is still one `libsqlite3-sys 0.37.0` via `rusqlite 0.39.0`.

Cargo resolves published `agentamer 0.2.0` with defaults off. The binaries
unify `acp,agy,claude,codex,process,pty,runtime,terminal,transcript-agy,transcript-claude,transcript-codex`.
Machine selects the readers. Bridge selects only ACP directly and shares
the unified dependency through Machine. IPC alone selects no features on
Windows. Test support stays outside the production graph.

| Physical Rust lines | Production before → after | Tests before → after | Benchmark after |
| --- | ---: | ---: | ---: |
| Generic ACP crate | 2,141 → 0 | 1,115 → 0 | 0 |
| Senate ACP adapter | 4,117 → 5,277 | 582 → 1,471 | 0 |
| Native Timeline and statistics parsers | 2,288 → 2,288 | 303 → 303 | 0 |
| Context and session context handler | 0 → 3,190 | 0 → 1,552 | 288 |

Counts include comments and blanks. Adapter scope covers Machine's `acp/`,
managed client, daemon managed ACP and approvals, and Timeline ACP. Native
scope covers Timeline agy, Codex, Claude and parse, plus `stats/scan.rs`.
The first test module separates inline tests. Fake, shadow and test files
count as tests, excluding opt-in context costs. Shared dispatch and CLI
files are outside these focused counts. Against the foundation, integration
tests and the fake executable changed by +1,424/−13 lines, the separate
Python benchmark adds 160 lines and English guides changed by +344/−35
before this report.

## Validation

Each run started with empty HOME, SENATE_HOME and TMPDIR directories,
preserved Cargo and rustup homes, and removed inherited agent, host, hook
and credential settings. Local fixture daemons confined their own children.
The following checks passed.

```sh
cargo fmt --all -- --check
./scripts/deploy/bump-version.sh --check
cargo clippy --locked --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
cargo package --workspace --list --locked --offline
cargo metadata --locked --offline --format-version 1
```

Version 0.38.0 agreed in 37 places. Package listing covered 806 entries
with manifest metadata warnings. An offline external Cargo consumer compiled
Bridge and Machine with published Agentamer, checked permission types,
launch defaults and deserialized the old `session_history` request. Package
publication and installation from a registry were outside this check.
Of 438 resolved packages, 343 declared Rust requirements at or below 1.95
and 95 declared none. No Rust 1.95 toolchain was installed, so compiler
compatibility at the unchanged MSRV remains unverified. The review host has
Rust 1.99.1 and 1.100.1 plus stable. Release verification still needs a
locked build on 1.95 and installation of normalized packages from an
isolated registry. The earlier file inventory and path consumer do not
exercise that installation.

Run each row with `cargo test --locked` followed by the arguments shown.
Counts overlap. The review repeated the first six rows and the full
`senate --test suite` row. A fixture that relaunches its own test binary
counts as one logical test. The CLI suite used a neutral process parent.
Even with an empty environment the person-only fixtures detect an ancestor
named Codex. The setup fixture reproduced this refusal with the original
parent and passed under the neutral parent with the same guard enabled.
During concurrent compilation, one run of the full suite failed its
one-second attach picker bound at 1.069 s. The final suite ran separately
from builds with the original bound and four test threads.

| Arguments | Passed | Ignored |
| --- | ---: | ---: |
| `-p senate-machine --lib -- --test-threads=4` | 1,190 | 5 |
| `-p senate-bridge --lib` | 182 | 0 |
| `-p senate-ipc` | 18 | 0 |
| `-p senate-e2e --test acp_lifecycle` | 3 | 0 |
| `-p senate-e2e --test suite acp -- --test-threads=4` | 7 | 3 |
| `-p senate --test context_cli -- --nocapture` | 1 | 0 |
| `-p senate --test suite timeline:: -- --test-threads=4` | 7 | 2 |
| `-p senate --test suite -- --test-threads=4` | 403 | 9 |
| `-p senate --bin senate --test upgrade -- --test-threads=4` | 1 | 0 |
| `--workspace --exclude senate --no-fail-fast -- --test-threads=4 --skip native_context` | 3,218 | 11 |
| `-p senate-machine --lib _costs -- --ignored --nocapture --test-threads=1` | 4 | 0 |
| `-p senate-e2e --test suite acp::large_context_during_hosted_work -- --ignored --exact --nocapture` | 1 | 0 |

The broader run covered 96 harnesses before the final disabled-observation
control. The Machine rerun includes that control. An initial ownership test
saw a Codex ancestor and passed under a neutral parent with the assertion
unchanged. The CLI join failure reproduced on the baseline. Preserving the
fixture connection config alongside the companion override fixed it.

### Installed agents before review

With `SENATE_REQUIRE_REAL_HARNESSES=1`, offline Cargo, disposable homes,
loopback providers and macOS sandbox profiles, these checks passed.

* `cargo test --locked -p senate-machine --test context_real native_context -- --exact --nocapture`
  passed one scenario including child verification. Codex 0.178.0 showed
  five requests (185 input, 15 output). Claude Code 2.1.347 showed three
  (111/9) of seven gateway calls. Both showed two semantic compactions
  and matched after cursor restart. agy 1.5.32 went from two requests
  (202/28) and one tool to four (404/56) and two tools after same-ID
  restore. One cursor reset reconciled with a full scan.
* `cargo test --locked -p senate --test real_harnesses --no-run`, then
  the emitted binary with `--nocapture` under `/usr/bin/sandbox-exec`,
  passed all three installed CLI checks. These cover flags, scoped hooks,
  MCP, resume and partial registration.
* `cargo test --locked -p senate-e2e --test suite acp::real::isolated_agy_round_trip -- --ignored --exact --nocapture`
  passed one 20-stage hosted scenario, including MCP nonce verification
  before and after strict restore, approval cancellation, agent exit and
  cleanup.

No paid agent, production data or global configuration was used. Linux,
Windows execution, native apps, signed release identity checks, Bonjour
advertising and the account-backed smoke test remain unverified.

### Combined cases and storage

* Restore and cursor reset ran in
  `strict_acp_restore_does_not_validate_a_replaced_native_cursor` and the
  installed agy test. Replay and native accounting ran in control 5 below.
* `hosted_compaction_then_shutdown_between_poll_and_commit` covered active
  compaction and shutdown during a poll. A cancelled batch left the first
  boundary intact. Historical inspection subsequently recovered both.
* Hosted and interactive tests read context during approval and cancellation.
  The mixed workload below kept an approval pending in one seat while a
  second seat received 37/4,096. A forged update from another process with
  all three IDs was refused by the hosted test.
* Control 8 covered inspection during hibernation and deletion during a
  pending read. `identical_native_ids_never_share_logical_occupancy`
  distinguished logical sessions even with identical native IDs.

Fresh fixtures, `migration_old_rows_idempotence_forget_and_retention`,
`draft_and_partially_created_observation_tables_are_rebuilt_in_isolation`
and `cursor_corruption_version_change_and_cancellation_preserve_other_state`
covered missing, interrupted, repeated, corrupt and restarted projections.
The lifecycle suite preserved old ACP JSON and JSONL. The isolated
`private_projections_exclude_content_keys_and_cursors` test checked privacy.

A separate temporary probe ran `Index::open` in an archive of `c9c403fd`,
seeded ACP and native sources, a searchable document and statistics, then
ran the external consumer twice to persist occupancy. The original code
reopened the upgraded index, found both sources, the projection, FTS hit
and statistics, inserted a document and passed `PRAGMA integrity_check`.
This checks index compatibility only. Older releases do not maintain the
new cache during deletion. The committee log schema and events are untouched.
`stream_has_no_gap_or_duplicate_while_appends_race_the_replay` also passed.

### Negative controls

Append the test name to `cargo test --locked -p senate-machine --lib` (M),
`cargo test --locked -p senate-e2e --test suite` (E), or
`cargo test --locked -p senate-e2e --test acp_lifecycle` (L).

| Control | Test | Observed invariant |
| --- | --- | --- |
| 1. Remove capability | M `readonly_session_never_advertises_or_executes_writes_or_terminals` | No write or terminal |
| 2. Withhold approval | E `a_local_acp_session_answers_its_own_permission_and_cancels_a_turn` | No denied.txt |
| 3. Expire approval | M `broker_redacts_secrets_enforces_single_resolution_and_cleans_up_on_timeout` | Late allow rejected, no secret.txt |
| 4. Missing native session | L `acp_failed_setup_never_publishes_or_replaces_history` | Strict load fails, no replacement |
| 5. Replay usage | M `acp_replay_and_native_accounting_have_independent_scopes` | Live 82/200 retained, native input 100 |
| 6. Replace source | M `rotated_and_truncated_sources_stage_across_restarts_and_rollback` | Staged rebuild preserves prior commit |
| 7. Remove identity | M `disabled_observation_and_unidentified_usage_leave_no_projection` | No invented occupancy or input |
| 8. Inspect sleeping seat | M `hibernated_inspection_preserves_registration_and_forget_fences_pending_read` | No wake or stale read after forget |
| 9. Disable observation | M `disabled_observation_and_unidentified_usage_leave_no_projection` | No poll, index creation or ACP write |

## Runtime before review

These samples cover a single development machine and synthetic clients.
The empty-daemon sample measures idle resource use only. It establishes
neither active-session overhead nor a latency distribution under load.
Paired on/off scheduler measurements with retained sessions, active CPU,
RSS, descriptors, wakeups and shutdown under mixed load remain unmeasured.

Build debug binaries and run the [local benchmark](../scripts/perf/acp.py)
with a separately built baseline. Both builds use the same fake peer.

```sh
cargo build --locked -p senate -p senated --bin senate --bin senated
cargo build --locked -p senate-e2e --bin senate-e2e-fake-acp
/usr/bin/python3 -B scripts/perf/acp.py --baseline "$BASELINE_DEBUG"
```

Each local daemon settled for one second after status. Idle samples span
ten seconds without sessions. CPU uses process time rounded to centiseconds.
Wakeups are macOS process counters. Supervised tasks come from the separate
`context_task_costs` fixture, also applied to the baseline without the
context setting. ACP numbers are medians of 11 serial console sessions.
Initialization includes process startup through the ready message. Exit
times use blocking waits to avoid delays from timeout polling.

| Measure | Baseline | Integrated off | Integrated on |
| --- | ---: | ---: | ---: |
| Idle CPU | 0.1% | 0.1% | 0.1% |
| RSS MiB | 56.671875 | 56.859375 | 56.59375 |
| Open descriptors | 18 | 18 | 18 |
| Threads / supervised tasks | 32 / 13 | 32 / 13 | 33 / 13 |
| Package idle / interrupt wakeups | 18 / 30 | 15 / 32 | 12 / 30 |
| Daemon socket ready ms | 32.562 | 25.723 | 33.476 |
| Session launch through ACP init ms | 12.039 | 12.933 | 13.947 |
| Hello response ms | 1.335 | 1.498 | 1.921 |
| Permission prompt ms | 0.671 | 0.891 | 1.092 |
| Allow to acknowledgement ms | 0.770 | 0.754 | 0.881 |
| Cancel to cancelled ms | 0.602 | 0.610 | 0.669 |
| Quit to client exit ms | 1.366 | 1.989 | 2.168 |
| Daemon shutdown ms | 2.985 | 2.912 | 3.408 |

Enabling observation changed idle RSS by −0.265625 MiB versus off.
The difference is within run-to-run variation. The integrated client took
1.908 ms longer than baseline to initialize and 0.802 ms longer to exit.
Most of the exit difference was present with reporting disabled. The ACP
client drains jobs, waits for its child and finishes registration cleanup.
The enabled adapter also joins one bounded reporter. This run cannot
attribute each millisecond to individual operations.

### Workloads

The four ignored cost tests and the mixed hosted test above used no timing
assertions beyond the fixture timeout. These are local samples, unsuitable
as service guarantees.

| Synthetic workload | Elapsed |
| --- | ---: |
| Mean direct refresh pass over ten, 1/1 active | 0.353416 ms |
| 10/10 active | 3.458924 ms |
| 1/25 active | 2.965491 ms |
| 1/50 active | 5.024625 ms |
| 50 metadata peeks every 1 / 5 / 10 s per simulated minute | 2.795917 / 0.572583 / 0.289917 ms |
| 100 concurrent in-memory ACP clients ready / turns | 10.093166 / 10.922458 ms |
| 100 sequential direct snapshot writes / 100 client joins | 72.312291 / 2.3295 ms |
| Simulated sleeping history, 200 compactions, 128 retained | 20.535583 ms |
| Mean agy WAL read and persisted query after each of 20 appends | 1.81097 ms |
| CLI current / repeat / history / JSON with fixture IPC | 989.468417 / 14.498625 / 12.711708 / 10.178208 ms |

Each active/retained row calls refresh for every fixture session on each
pass. The production worker can skip unchanged sessions. The cadence rows
time repeated metadata checks without running the scheduler or waiting
between checks. The 100 clients use in-memory transports. The serial SQLite
writes bypass adapter IPC and admission, and the join timer is separate.
These samples cannot predict throughput for 100 hosted seats.

The first CLI call spent 966.679417 ms reaching the first IPC connection,
before the fixture ran the observation. The repeated call used the same
arguments. Four historical 100 MiB sources took eight queries and
2.140631958 s in total. Concurrent hosted registration took 573.741542 ms,
delivery to Timeline 205.548084 ms, approval 2.149459 ms, typed PTY input
to Timeline 103.703416 ms and session stop 358.454 ms. Timeline checks use
100 ms sampling. All completed while the history workload made progress.

### Ablation

Rows 1–3 isolate build stages. Rows 4–10 use the integrated build. The
100 MiB input contains 1,600 synthetic 64 KiB tool results plus framing.
Each persistence mode started with a fresh projection of the same bytes.
Unchanged polling averages 20 calls. Full scans and single appends are
individual samples. Rows 11–12 share the same 2,000 Codex usage records.

| Variant | Result |
| --- | --- |
| 1. Baseline | 314 packages, 12.039 ms ACP init |
| 2. Foundation only | 314 packages, +96 / +18,288 bytes vs baseline |
| 3. ACP migration only | 313 packages, +175,888 / +103,376 bytes vs foundation |
| 4. Disabled early return in the observation function | 2.333 µs first disabled call, 31 ns per repeat |
| 5. Active metadata, no persistence | 509.432042 ms in seven batches |
| 6. With persistence | 519.85725 ms in seven slices, +10.425208 ms including slice overhead |
| 7. With keyed fingerprints | 2,453.86525 ms, unchanged 85.318 µs, append 516.75 µs |
| 8. Separate ACP hello and serial snapshot samples | 1.921 ms hello vs 1.498 ms off, 72.312291 ms for 100 persisted snapshots |
| 9. Full scan control | 509.432042 ms rereading all 1,600 results, same control as row 5 |
| 10. Incremental default | 96.462 µs unchanged, 364.042 µs after one appended request |
| 11. Existing statistics scanner | 50.750666 ms including legacy statistics and notices |
| 12. Agentamer metadata shadow | 15.602917 ms, 2,000 requests and the same 20,000 input tokens |

Rows 5 and 9 reuse one measurement. The difference in row 6 includes
different call boundaries. Row 8 combines two independent timers. None
measures the cost of a full scheduler cycle or a concurrent IPC burst.

The keyed full scan cost about 4.72 times as much as ordinary persistence.
Keep fingerprints opt-in, retain five-second metadata checks and resume
from bounded persisted cursors. The legacy path performs additional work
and has different semantics on corrections, sidechains and incomplete
usage. Keep it authoritative for dated statistics. Timeline retains body
and tool rendering. Neither accounting path may synthesize live occupancy.
