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
and a 16 MiB byte budget per batch, with up to four batches on demand. A
background slice reads on until it has read 16 MiB, then writes the record
once, because every write replaces the whole record. Once a session's record
is up to date, the background leaves it alone for a minute. It can lag up to
five minutes behind a session that then goes quiet. A query reads the rest
of the transcript at that moment. The reader may need a complete record and
merge lookahead.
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

Codex, Claude Code and agy history is read only through Agentamer 0.4.0,
in every build: delivery checks, titles and usage need it. The
`senate-machine` default feature `transcript-content` adds the person's
transcript Timeline and search, with provider reasoning summaries. Without
it there is no transcript Timeline or search. Cargo unifies features, so downstream builds must
disable defaults on every dependency that would otherwise enable them.

Delivery checks and titles read the file the session's hook reported, as
the native reader did, without a session pin: Agentamer adopts the first
session ID it reads. The person's Timeline, Watch and search check first
that the file is the registered session's own transcript in its
authorized profile. Codex is then read with that session pinned
(`expect_session`): its own thread and unscoped rows show, rows that name
another thread do not, even before a header. Claude stays on the hook's
file without a pin, because pinned Agentamer rejects a Claude file whose
first content record has no session ID, such as a leading stored summary.
A Claude file resets if a second session ID follows. Provider reasoning
summaries (`reasoning_summaries()`) appear only in the authorized Timeline
and Watch. Search, titles and delivery checks read placeholders. Every agy reader
pins the conversation its database file names, as the native reader
required. Context metadata and host evidence keep their own readers.
Claude API-drop recovery classifies the last records Agentamer reads
backwards; an oversized last record leaves the turn unknown, as the native
64 KiB tail did. Live tool previews follow Claude and Codex transcripts
through Agentamer from the end, pinned to the session: a record from
another session restarts the preview at the new end.

[Transcript contract](transcript-contract.md) covers retiring the native
readers: the audit, the Agentamer contract, measurements and parity
fixtures.
The IPC format and the people allowed to read transcripts are unchanged.
If a session re-registers the same file during a live Watch, a Claude or
Codex or agy stream reopens and continues after the last item it sent.

| Harness | Default paths | Presentation policy |
| --- | --- | --- |
| Codex | Timeline, live Watch and search | Show the selected file even when its header marks a child. Suppress notification mirrors. |
| Claude Code | Timeline, live Watch and search | Keep the physical non-sidechain view. A stored summary's `leafUuid` does not select the active branch. Show a notice for the injected compact summary and hide the stored summary. |
| agy | Timeline, live Watch and search | A page reads every step, as a JSONL page reads every line. Watch follows the database 64 steps at a time with `AgyFollow`; search indexes up to 16 such batches a pass. Show typed command directories over requested ones. |

Claude and Codex use Agentamer's cursor. A search checkpoint stores the
reducer, the inherited Codex working directory and Agentamer's joint
content and usage cursor (`poll_both`), so search reads each line once.
Search reindexes each of them once after the upgrade (parser revision 3):
Agentamer gives every stored reasoning block a slot, including Claude
`redacted_thinking` and Codex reasoning with only encrypted content, which
the native readers skipped. A checkpoint without that cursor rebuilds.
Empty placeholders keep their position and are never shown or indexed.
Search still counts them as agent activity.

Visible changes from the native readers:

- A record too large to read (over 8 MiB) closes its tool call without
  output. The native reader showed the first 64 KiB.
- A Codex exit code comes only from the `Chunk ID:` header block, whose
  header Agentamer also removes from the output (`codex_shell_output`).
- A Codex message whose content is a plain string, not a list of parts,
  shows its text.
- A same-length rewrite of a line already read resets a Watch.
- Claude usage is keyed by Agentamer's request ID and excludes synthetic
  and API-error records. Codex thread totals are keyed by line start.
- agy planner thinking is no longer shown or counted as agent activity;
  a turn starts at the reply. Agentamer cannot establish that the stored
  field holds only summaries.
- An agy step Agentamer cannot decode, including another step format,
  shows a notice instead of making the whole Timeline unavailable. The
  schema check is Agentamer's rather than an exact column fingerprint.
- Deleting an agy step resets a Watch, and an in-place revision of one of
  the last two steps reaches it.
- An agy generation whose start time is text rather than a timestamp
  takes its first step's time only when both arrive in one read.

An agy step keeps fixed slots: the visible reply at one, an interruption
at two. Agentamer excludes planner thinking, so slot zero of a planner
step stays empty and every agy position is unchanged. agy search keeps its
checkpoints (parser revision 2). Claude still shows “Context compacted” for injected summaries. A
stored summary's leaf ID alone cannot select an active branch. Executed
agy command and directory evidence still takes precedence over the
requested values.

#### Live agy and offline revisions

An agy Watch or search scan uses `AgyFollow`. New scans start before the
first step. A nonzero Watch joins after the step that holds its cursor,
and a search checkpoint from the native reader joins at its high-water
index with `agy_follow`. This establishes a baseline from
row headers. Earlier edits already present at that first join cannot be
distinguished from the baseline. Search saves the follow with the private
checkpoint, so later refreshes can detect changes made while Senate was
stopped. Its identities and digests never enter the metadata store or IPC.

Senate drains `poll_agy` to the end of the table and groups records by
step, including both halves of a tool call. While a batch too large for
one IPC frame drains, polls stop at the follow's edge: revisions still
arrive, new steps wait. The last two steps and tracked pending steps can be revised
in place. A Watch keeps recent bodies in memory to suppress unchanged
updates. The checkpoint retains only the recent slot positions and search
categories for detecting retractions. Search upserts by session and slot.
A removed slot or a reset on an established follow invalidates Watch.
Search clears that source's documents and statistics and starts rebuilding
them in the same transaction. Later batches resume from the new checkpoint.

Writer contention (`Busy`) defers the poll. Any other error invalidates
the Watch, and the app pages again; search rebuilds that source. There is
no native fallback. A live follow keeps a read-only connection and page
cache while its Watch stream is open. Senate calls `release_cache()` once a
Watch has had no change for five minutes, and after each delivery check;
closing the stream drops the follow. The first change after a release
rebuilds the cache from the whole table. An unchanged database file and
WAL skip the next read altogether.

Outside the tracked set each poll scans row headers. A step insertion,
deletion or change of type, status, format or payload length causes a
reset. This check still scales with the row count but avoids reading old
blobs. Routine metadata updates do not reset settled history. **Equal-length
payload edits and metadata-only changes, including tool arguments, can go
undetected outside the tracked set.** Such edits or changes preserving
all observed file stamps may require a
[manual rebuild](workflow.md#troubleshooting).

The per-step limit is 8 MiB. The 16 MiB content budget covers
pending metadata and payloads outside the recent window. The private
follow stores each tracked step's index and the first 16 bytes of its
SHA-256 digest. The 256-step cap includes the latest two steps, leaving
room for up to 254 earlier pending steps. Agentamer maintains a separate
shape summary for all other steps. Pending steps beyond either budget
use that summary, so a status change can require a reset. Keep the byte
budget at least as large as the largest supported pending step.

Run the synthetic comparisons in an isolated home with the locked dependencies.

```sh
cargo test --locked --offline -p senate-machine --lib --features transcript-content timeline::
cargo test --locked --offline -p senate --features senate-machine/transcript-content --test suite timeline::
```

#### Synthetic release measurement

These measurements cover the Agentamer 0.3.2 candidate. Each run opens a
fresh reader, requests a tail page with turn previews and derives search
bodies for 240 prompts of 4,096 bytes each. Elapsed time excludes setup.
Peak RSS covers the whole process, including fixture generation. The
table shows medians on macOS arm64 from 12 alternating pairs per harness.
Only the reader changed within a pair. These numbers cover warm files
and exclude SQLite FTS writes and live Watch latency.

| Harness | Native ms | Staged ms | Native peak MiB | Staged peak MiB |
| --- | ---: | ---: | ---: | ---: |
| Codex | 2.678 | 3.254 | 13.54 | 15.32 |
| Claude Code | 2.482 | 3.029 | 13.50 | 15.32 |
| agy | 3.966 | 6.558 | 16.50 | 18.06 |

A separate agy Watch measurement starts both readers at zero and drains
the same history of 4,096-byte prompts. Each row shows the mean time in
`updates()` for ten single-step appends. The readers alternate going first
on each write. Timing excludes setup, the initial scan and the write.
It includes the content reader's check of older step shapes.

Before replacing the temporary reader on the rebased branch (`d625aef5`),
a probe paired native Watch with the same Watch plus a bounded 0.3.2
`poll_agy`, projection and comparison. Native and probe means were 0.139
and 0.427 ms at 500 steps, then 0.206 and 0.903 ms at 2,000 steps.
The table below measures the integrated Watch paths.

| Prior steps | Native ms per append | Content ms per append |
| ---: | ---: | ---: |
| 500 | 0.118 | 0.399 |
| 2,000 | 0.104 | 0.694 |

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
cached crates.io archives for 0.2.0, 0.3.0, 0.3.1, 0.3.2 and their dependencies,
run `python3 -I scripts/check-agentamer-upgrade.py`. The published Rust
fixture creates synthetic Codex, Claude and agy sources. It saves 0.2.0,
0.3.0 and 0.3.1 checkpoints and checks their bytes, incremental summaries
and fresh scans on 0.3.2 with the content feature off and on. The fixture
compares metadata only.

The macOS loopback test in `senate-machine/tests/context_real.rs` also
checks synthetic prompts in the installed tools' native transcripts when
run with `--features transcript-content`. It uses a bounded forward scan,
checks the native ID and verifies that polling again yields no records.
Follow the isolated harness setup in [release checks](release.md).
