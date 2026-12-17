# Session context

```sh
senate context
senate context demo --history
senate context chair --window 10 --window 20
senate context project::chair --history --json
senate context project::reviewer
```

In a recognized agent session, omitting the target selects that session. In a
person's terminal, the daemon can infer a single live local session. Use a
unique session ID from `senate session history` for ambiguous names or older
sessions. A bare `chair` uses the current committee. A qualified alias such
as `project::reviewer` resolves to an authorized live seat first, even if a
previous occupant used the same alias. Ambiguous matches require a session ID.
Completion includes live aliases. Lookup checks the current alias at the
server and rechecks it after a wait and before returning a report. A stale
display cache, workspace label or retired alias cannot select a transcript.
Use a session ID for history or when the alias service is unavailable.
The chair badge appears only for a verified `chair` or `committee::chair`
lookup. An ID or alias lookup makes no assertion about the current chair.

This is a local socket operation. A person can inspect local registrations.
An agent must prove ownership of its live session. Only the verified current
chair can inspect another session on that same committee. Senate checks the
caller and current authority after lock waits and before returning a report.
A missing caller selector requires a person's terminal. A target can never
supply a transcript path. Reading a hibernated session leaves it asleep.

## Reading a report

**Context** measures occupancy. A native log can show a capacity or the size
of a previous request even when the report says `Context: Unknown`. Missing
token fields are omitted in JSON. Observed usage sums available fields
independently. Input already includes its known cache components. Adding
cache hits again would double count them. The provider's cumulative counter
is separate from the sum of observed requests. Neither is a billing ledger.

| Source | What Senate can observe | Boundaries |
| --- | --- | --- |
| Codex | Thread-bound JSONL, observed requests, cumulative counters, model and available capacity | Full compaction with matching presentation notices collapsed |
| Claude Code | Primary session JSONL, streaming corrections and cache components, excluding sidechains | Full compaction and microcompaction counted separately |
| agy | Root UUID SQLite database and live WAL, supported generation rows and tool steps | Step 23 is a checkpoint. Its presence alone does not establish semantic compaction. |
| ACP | Interactive and hosted clients report live used tokens and capacity after registration. | Replay provides no fresh measurement. ACP has no native transcript reader. |

For example, in the synthetic Codex fixture, `senate context demo --history`
shows a last input of 50 tokens, five output tokens and one compaction.
Current occupancy remains unknown. An ACP agent reporting 37 used out of
4,096 instead supplies a window measurement. This adds no observed request.

Live ACP readings take precedence for occupancy only. The daemon accepts
updates from the adapter process for the same logical session, native
conversation and incarnation. It timestamps receipt. A slow or unavailable
daemon can miss intermediate updates. Check the timestamp and live flag
before acting on a saved reading. Senate never pairs conversations by
similar names, directories or timestamps. Managed ACP registrations exist
only in memory and have no durable observation target. An ended ACP session
retains the observation time. Its current occupancy is unknown and the live
label disappears. Opaque ACP conversation IDs up to 4,096 bytes stay in
private state. Usage IPC uses a session-scoped digest. Reports omit these
IDs and filter URL-like or credential-shaped model names.

Use `--history` for up to 128 recent boundaries and comparisons over 10, 20
and 40 observed requests. Repeat `--window N` to choose sizes from 1 to 128.
Comparisons take the last N requests before the latest boundary and the
first N after it, within each adjacent segment. JSON also includes trailing
windows and usage since the latest boundary. Check the actual request counts
for short segments. Before, after and peak values are observed input sizes.
Uncertain ordering suppresses those sizes, adjacent request counts and
boundary comparisons. The total observed request count remains available.
Tool output is measured in bytes. Repeated reads may be deliberate verification.

`quality` identifies missing data, incomplete requests, pending tails,
uncertain order and discontinuities. Complete coverage refers to the
readable observations. For example, an isolated Claude run made seven mock
provider calls and exposed three requests in the primary transcript. The
provider can see operations that never reach this file. A large source can
take several reads to catch up. Check `quality.more_pending` and the last
observation time.

A dated primary Claude response without usage leaves coverage incomplete
until the matching usage arrives. A late correction can clear boundary
values that can no longer be verified. Deduplication uses bounded evidence.
After 128 retained boundaries, 256 requests and boundaries combined, or
128 requests on Claude or agy, a distant duplicate may be counted again.
`quality.dedup_limited` marks such reports partial. Missing usage and a
measured zero have different meanings.

## Configuration and storage

The defaults in `$SENATE_HOME/senate.toml` are

```toml
[context]
enabled = true
fingerprints = false
```

Setting `enabled = false` stops background and on-demand context polling
and disables ACP storage. A disabled query skips resume state and the
writable index. History can run without creating new context tables.
New ACP registrations then start no reporter.
History, search and activity statistics retain their own readers. The
existing low-priority history worker coalesces file metadata changes on its
five-second tick, including changes to the agy WAL. It skips context reads
for inactive or sleeping sessions. On demand, two readers can enter the
blocking work queue. Each slice uses Agentamer's default limits of 256 records
and a 16 MiB byte budget per batch, with one background batch or up to four
on demand. The reader may need a complete record and merge lookahead.
The worker yields after eight consecutive slices for a session. A busy
database waits for a later pass. A repeated reset on an unchanged source
preserves the prior commit and stops the immediate rescan. Disconnect and
shutdown cancel queued reads and signal active polls to stop at a safe point.
The daemon admits one snapshot at a time per adapter, up to 16 overall.

The daemon derives the native ID from a registered logical session, checks
its runtime incarnation and requires a verified runtime claim or hosted
association. A matching ID inside a file alone grants no access. The daemon
checks the canonical profile and rejects redirected subdirectories even on
cache hits. Codex uses `sessions` or `archived_sessions` under `CODEX_HOME`
(default `~/.codex`), Claude uses `projects` under `CLAUDE_CONFIG_DIR`
(default `~/.claude`), and agy uses `~/.gemini/antigravity-cli/conversations`.
A native conversation can survive replacement of its underlying file.
The additive `context_observations` table in `history/session-search.sqlite`
keeps the cursor, file and WAL stamps, counters, bounded windows and
diagnostics together. A single immediate transaction advances the cursor
and its projection. On a reset or invalid cursor, a separate staging slot
keeps the prior commit intact until replacement. The index rebuilds recognized
incomplete development schemas transactionally and preserves unrecognized
layouts separately. Retention rechecks current registrations under the index
lock before deleting observations. The committee log and
delivery state are independent. A reader may miss edits outside the checked
JSONL edges or beyond the last two consumed rows per agy table. Follow the
[history rebuild procedure](workflow.md#troubleshooting) if an older
in-place correction is suspected.

Only opt-in comparisons use HMAC-SHA256. Each session gets a random 32-byte
key. Turning off fingerprints or observation clears keyed projections at
the next policy check, including those of inactive sessions. A later opt-in
starts with fresh keys. Forgetting a session or removing it through retention
deletes its observation row. These operations do not erase external backups.

The owner-only database uses secure deletion and incremental vacuum. The
logical session ID and a keyed-mode flag are visible to SQLite. The cursor,
per-session key, digests and aggregates are encrypted together with
ChaCha20-Poly1305, using an owner-only local wrapping key in
`history/context.key`. Protect the whole home. Someone with both files can
decrypt the projections. The existing full-text search index in the same
database can independently contain conversation content.

## Why statistics retain their own reader

The test-only shadow comparison uses bounded synthetic fixtures. These
input/output pairs illustrate the differences between Senate's activity
statistics and observed generation accounting.

| Fixture | Existing statistics | Agentamer observations |
| --- | --- | --- |
| Codex duplicate snapshot | 150/35 | 150/35 over two requests |
| Codex total only | 150/35 | Reported 150/35 with zero observed requests |
| Foreign thread appended | Input rises to 999 | Reported input stays at 150 |
| Resumed prefix and a counter decrease | 150/35 | 70/19 over three requests, one counter reset |
| Claude late request ID and sidechain | 20/9 | One request at 20/9 including 2 creation and 8 read tokens |
| Claude downward correction | 20/9 | 15/4 |
| Claude missing cache creation | 20/9 | Unknown input and 9 output |
| Claude missing timestamp | No dated input | 20 input with missing-time flag |
| agy linked generation | 56/8 | 56/8 and one checkpoint |

The Codex and Claude timeline fixtures each contain two notices for one
semantic boundary. Timeline keeps the presentation records. Statistics
continue to use `stats/scan.rs` for dated usage, committee and repository
attribution, active intervals, turns and streaks. Shadow results never enter
the production totals. A switch would require reconciling the differences
above and preserving local-day attribution, including linked agy steps.

### Timeline content readers

Default builds use Agentamer 0.3.1 for authorized Codex, Claude Code and
agy history. The `senate-machine` default feature `transcript-content`
enables `timeline-codex`, `timeline-claude` and `timeline-agy`. To exercise
the native readers, build `senate-machine` with `--no-default-features`.
Add just the desired harness features to select a subset. Cargo unifies
features, so downstream builds must disable defaults on every dependency
that would otherwise enable these readers.

The content reader uses the registered session, authorized profile and
file identity. Sources outside that scope retain their existing Timeline
path. Content cursors live in memory only. Context metadata, usage, titles,
delivery checks, host evidence and recovery keep their own readers.
The IPC format and the people allowed to read transcripts are unchanged.
A new registration of the same file drops the previous content cursor.
Watch continues with the native reader under its existing reset rules.

| Harness | Default paths | Presentation policy |
| --- | --- | --- |
| Codex | Timeline, live Watch and fresh search scans | Show the selected file even when its header marks a child. Check explicit thread IDs against native scope and suppress notification mirrors. |
| Claude Code | Timeline, live Watch and fresh search scans | Keep the physical non-sidechain view. A stored summary's `leafUuid` does not select the active branch. Show a notice for the injected compact summary and hide the stored summary. |
| agy | Timeline, live Watch and search | Read content in pages of up to 64 steps, matching sparse indices and typed command directories against the verified SQLite snapshot. Keep native turn summaries, cursor checks and pending-step tracking. |

JSONL uses physical line offsets for alignment. The existing scan owns
newline completion, snapshot boundaries, resets and usage. A single plain
message with matching role and text can use the projection directly.
For complex lines and agy steps the ordered visible events must agree.
Senate fills omitted reasoning slots from the native row, including between
Claude blocks. Reasoning stays out of search. A missing row, unsupported
tool field, concurrent revision or other visible difference keeps that
whole native row. Only one sequence reaches the reducer or index writer.

These projections reproduce the existing Timeline. Agentamer 0.3.1 adds
no new visible fields here. The native Claude reader already reports
“Context compacted”. Agentamer omits reasoning and cannot locate its
original slot within a line. A summary's leaf ID identifies that summary's
branch but cannot choose an active branch. The native agy reader already
prefers executed command and directory evidence to requested values and
parses the request fields covered by `AgyToolArguments`.

A content read error ends projection for that scan. Resumed JSONL searches
use native byte checkpoints because an opaque Agentamer cursor cannot be
constructed from a byte offset. This preserves pending calls, Codex context
and the per-slice scan limit.

Each agy Watch retains its forward content cursor across appends. Search
retains the most recent agy reader and cursor across slices, retries and
background passes. It checks authorization, registration and file identity
again before reuse. When only a native checkpoint remains, or a pending
step invalidates the content cursor, the reader rejoins at the latest page.
Earlier rows outside that page and updates to pending steps use native
point or range reads. Only a cursor aligned with the SQL batch can advance.

#### Late agy revisions

Agentamer's `verify_agy_steps` covers only its cursor window. Senate also
checks the settled prefix. A Watch starting at a nonzero position reads
that prefix once. Each newly settled step contributes the SHA-256 of its
index, type, running flag and capped Timeline items to an XOR aggregate.
Metadata or status rewrites that leave the rendered items and running
state unchanged do not invalidate it. Pending steps are checked by index.
The aggregate detects changes in a local file and provides no authenticity
guarantee.

After a database or WAL change, each verification slice checks up to 128
old rows against a fixed end position. New writes during a sweep schedule
another sweep. Watch keeps checking on idle polls, and search continues
on subsequent background passes even if writes stop. A correction may
therefore take up to two sweeps to reach Watch and search. Queued settled
items are checked before a split frame drains. A mismatch resets Watch and
restarts search from row zero after invalidating that source's documents
and statistics in the same transaction. A populated checkpoint lacking
the new aggregate rebuilds once. The private index stores aggregate values
and sweep progress. No content cursor enters the metadata store. Changes
that preserve every observed file stamp can require a
[manual rebuild](workflow.md#troubleshooting).

Run the synthetic comparisons in an isolated home with the locked dependencies.

```sh
cargo test --locked --offline -p senate-machine --lib --features transcript-content timeline::
cargo test --locked --offline -p senate --features senate-machine/transcript-content --test suite timeline::
```

#### Synthetic release measurement

These measurements cover the candidate with incremental agy verification
and reader reuse. Each page measurement opens a fresh reader, requests a
tail page with turn previews and derives search bodies for 240 prompts of
4,096 bytes each. Elapsed time excludes setup. Peak RSS covers the whole
process, including fixture generation. The table shows medians on macOS
arm64 from 12 alternating pairs per harness. Only the reader changed within
a pair. These numbers cover warm files and exclude SQLite FTS writes and
live Watch latency.

| Harness | Native ms | Staged ms | Native peak MiB | Staged peak MiB |
| --- | ---: | ---: | ---: | ---: |
| Codex | 2.804 | 3.495 | 13.71 | 14.61 |
| Claude Code | 2.729 | 3.342 | 13.68 | 15.41 |
| agy | 4.403 | 7.274 | 16.58 | 18.23 |

A separate agy Watch measurement starts both readers at zero and drains
the same history of 4,096-byte prompts. Each row shows the mean time in
`updates()` for ten single-step appends. The readers alternate going first
on each write. Timing excludes setup, the initial scan and the write.
It includes the content reader's incremental check of older steps.

| Prior steps | Native ms per append | Content ms per append |
| ---: | ---: | ---: |
| 500 | 0.131 | 3.269 |
| 2,000 | 0.128 | 3.915 |

The extra reads and compatibility checks cost time and memory on all
three harnesses. To repeat the workloads, build once and set `BIN` to
the printed test executable. Compare `micros` and maximum resident set
size (bytes on macOS) for each page reader.

```sh
cargo test --release --locked --offline -p senate-machine --lib --features transcript-content --no-run
for runtime in codex claude agy; do
  for round in 1 2 3 4 5 6; do
    for reader in legacy staged staged legacy; do
      SENATE_BENCH_RUNTIME="$runtime" SENATE_BENCH_READER="$reader" \
        /usr/bin/time -l "$BIN" --ignored --exact timeline::comparison::measure --nocapture
    done
  done
done
"$BIN" --ignored --exact timeline::comparison::tests::measure_agy_append --nocapture
```

### Checking the reader upgrade

Although Agentamer 0.3 can decode 0.2.0 metadata cursors, an older
aggregate can include Codex child usage after a sparse resume header or
out-of-order agy generations. Senate rebuilds native projections from
the authorized source on the next enabled observation (projection version
4). This includes unfinished rebuilds. Large histories can report catching
up while the bounded rescan runs. Missing sources remain unavailable.
The first completed rebuild records a discontinuity. This change leaves
ACP occupancy and search documents alone.

With Python 3.12 or newer and a disposable `CARGO_HOME` containing the
cached crates.io archives for 0.2.0, 0.3.0 and 0.3.1 and their dependencies,
run `python3 -I scripts/check-agentamer-upgrade.py`. The published Rust
fixture creates synthetic Codex, Claude and agy sources. It saves 0.2.0 and
0.3.0 checkpoints and checks their bytes, incremental summaries and fresh
scans on 0.3.1 with the content feature off and on. The fixture compares
metadata only.

The macOS loopback test in `senate-machine/tests/context_real.rs` also
checks synthetic prompts in the installed tools' native transcripts when
run with `--features transcript-content`. It uses a bounded forward scan,
checks the native ID and verifies that polling again yields no records.
Follow the isolated harness setup in [release checks](release.md).
