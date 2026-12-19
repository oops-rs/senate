# Interactive ACP conversations

See [integration and measured trade-offs](acp-integration.md) for the combined terminal.

## Architecture audit at 4a1e0e89

This section describes the original checkout. Paths without a crate name refer to
`crates/senate-machine/src`. Dependency observations come from the locked
sources of SINS 0.2.0 and Agentamer 0.4.1.

```text
person → raw TTY or line reader → tui::View → AcpCommand ──┐
committee → SINS log → daemon delivery → private socket ──┤
orientation / handoff → context prefix ───────────────────┤
                                                         ↓
                              acp::run → AcpHandle → session/prompt
                                                         ↓
                         local UI ← events ← Agentamer ← agent
                                      ├→ transcript → JSONL → Timeline → app / CLI
                                      ├→ usage reporter → local context index
                                      └→ approval broker ↔ daemon ↔ other clients
```

### Ownership and paths

- **Identity.** SINS provides `SenatorName`, `Address`, `Roster`, the
  authenticated committee operations, event validation, writers, storage and
  replay. See `senate-core` and `senate-log` re-exports and
  `senate-server` transport. A principal may run an agent. A committee
  seat, an alias, an acting role and a session incarnation identify different
  things. Neither a terminal title nor a prompt identifies an authorized
  person. The machine store owns local process and seat associations.
  `daemon/dispatch.rs` checks hook callers. `daemon/session_ops.rs`
  resolves workspace facts, registers the runtime and primary senator,
  coordinates publication with the host and refreshes the binding on hooks.
- **Launch.** `senate-bridge/src/cli_session.rs` resolves local options.
  Hosted spawn goes through `daemon/hosts.rs` and `host.rs`. Agentamer
  supplies PTY, process, terminal state and native harness primitives. Senate
  runs its own `session acp --session …` inside the PTY. The adapter uses
  a distinct native ACP ID, a canonical cwd, filtered environment, per-session
  stdio MCP descriptor, policy and host authorizer. Standalone Unix clients
  own a child process group. Managed ACP (`managed/acp.rs`) uses a separate
  fresh read-only driver with no interactive approver. Native Claude, Codex
  and agy run their own front ends and hooks. Their transcript content comes
  through Agentamer's native readers.
- **Setup.** Agentamer `acp/client/setup.rs` exchanges version 1,
  advertises enabled file and terminal services, checks MCP capabilities,
  opens new or loads the recorded ID, validates replay and returns
  `SessionInfo` with modes, config and load support. Senate registers
  on Ready, then saves launch and actual native ID under
  `$SENATE_HOME/acp/<key stem>.json`. Hosted restore reuses this record.
  Prefer-resume permits fresh fallback only on unsupported load or confirmed
  missing ID. Strict restore fails. A bounded handoff from historical text and
  workspace notes waits for an accepted prompt. Pause/resume and replacement
  are machine operations (`daemon/hosts.rs`, `daemon/replace.rs`).
  Automatic hibernation excludes ACP in `daemon/hibernation.rs`.
- **Interaction.** Unix raw input, Windows console events or a plain line reader
  feed `acp/tui.rs`. `acp/mod.rs` refreshes the hook, prefixes context
  and awaits local admission. Agentamer `acp/client.rs` writes a single
  text block, emits TurnStarted, then replies with the turn number. This
  establishes submission, never proof of inference. It checks session IDs,
  merges partial tools by ID, cancels pending approvals, and emits TurnEnded
  on response. Outside turns it filters most content updates. Its event
  channel and Senate's UI channel each have 128 slots and fail on overload.
- **History.** `acp/transcript.rs` coalesces contiguous assistant and
  reasoning chunks, flushes on boundaries and drop, appends prompts at
  TurnStarted, tool starts/results, plans and notices. Replay is display-only.
  Usage goes separately to optional local observation. `timeline/acp.rs`
  maps complete JSONL lines into the shared reducer in `timeline.rs`.
  Pending calls retain their sequence on replacement. Pages and the
  `daemon/session_timeline.rs` watch use file identity, offset and anchor
  checks, emit resets on discontinuity and batch updates within a byte
  budget. `host/view/timeline.rs` merges by sequence for read-only navigation.
  The app and CLI can reconstruct conversation history without restoring
  the agent. No JSONL file restores model state.
- **Collaboration.** Machine delivery checks the seat and authority,
  formats a batch and sends an expiring push through `delivery/acp.rs`.
  The private socket verifies the daemon peer and current adapter binding
  via `AcpVerify`. Busy refusals leave work in the daemon. Its delivery
  pass retries held pushes. The turn-end hook resets retry state and
  signals work. Despite the shared hook interface, `hook_items` admits
  only Claude and agy. ACP hook context can include orientation and notes,
  while actual committee batches arrive as host prompts.
  Receipt loss can still lead to redelivery. No terminal operation appends a
  committee event or acknowledges completion.
- **Permissions.** Agentamer asks policy about tools. Validated host
  services have separate requests. `acp/broker.rs` binds host operations
  to the workspace, incarnation, connection, session, turn and operation.
  The daemon checks live PID, socket and incarnation (`daemon/acp_approvals.rs`).
  A remote answer and the keyboard compete for the same outstanding ID.
  The resolver owns the outcome. A typed digit alone establishes no grant.
- **Terminal.** The primary screen holds committed scrollback plus a
  replaceable tail. The host's attach and watch sockets are separate.
  `daemon/session_terminal.rs` routes authorized local and node viewers.
  Attach can own the keyboard. Watch is read-only. Terminal snapshots and
  the semantic Timeline have different retention and redraw semantics.

### Problems found by tracing the original implementation

- The busy hint promises automatic sending but submit requires a second
  Enter. Two immediate submissions can race TurnStarted. Refusal is lost
  when the command has no reply channel.
- The person and injected context share one string. The Timeline's native
  envelope heuristic can lose the person's suffix. Showing the last six
  host lines can omit the sender. Live user echoes can duplicate prompts.
- The old view scans the entire unfinished fence per chunk, wraps its full
  contents per frame and erases the live region on every event and every
  120 ms even at idle. `Document::update` also reparses its whole input.
- Scalar editing splits graphemes. A long draft displaces the permission
  prompt or its own cursor. Plain input tracks displayed request identity,
  while raw input uses whichever request is current at processing time.
  Some tool and metadata fields bypass control filtering. An unfinished
  tool gets a success mark when a turn stops.
- The agent protocol, durable reducer and terminal have separate lifetimes.
  Rebuilding the TUI from Timeline alone would lose drafts, live tokens and
  active requests. Reimplementing the Markdown renderer or parsing raw ACP
  again would duplicate working code.

## Design decision

| Candidate | Correctness and native compatibility | Complexity and maintenance | CPU and memory | Extensibility, tests and graphical clients |
| --- | --- | --- | --- | --- |
| Extend the original monolithic View | Keeps PTY semantics, still guesses prompt boundaries | Small initial diff, coupled input and rendering | Full-tail scans, idle writes | Easy frame tests, no shared provenance |
| Use only the Timeline viewer | Reuses native navigation, misses in-flight interactions | Needs a live overlay, reconciliation and a second IPC reader | Duplicates active history, polling latency | Useful for observers, hard to test races between streams |
| Introduce a new common event store | Needs new ordering, recovery and compatibility contracts | Largest change across native and ACP | Additional retention and conversion | Flexible for future clients at considerable migration cost |
| Keep one adapter, share prompt projection and Markdown, separate local editing and drawing | Preserves existing host, broker and replay boundaries | Small independent pieces within the existing crate | Bounded working sets and input-driven paints | Tests can drive events and inspect frames. Graphical clients keep Timeline |

The last option changes only the paths where the available representations
lose information or do excess work. The remaining sections describe the
implementation and measurements.

## Implementation

```text
keys / lines → composer → pending person prompts ─────┐
                                                     ↓
committee → verified push ────────────────→ adapter → Agentamer → agent
                │ busy                        ↑          │
                ├→ daemon retains work        │          │ ordered events
                └→ waiting hint only          └──────────┘
                                              │
                           admitted TurnStarted + known origin and byte offset
                                              │
                          ┌───────────────────┴───────────────────┐
                          ↓                                       ↓
              prompt_items → live View                 full text + parts → JSONL
streams / tools / plan ──→ View                         records ↓             │
                          ↓                                 Timeline ← prompt_items
                    terminal frame                           ↓
                    ├→ scrollback                 history / search / watch / app
                    └→ replaceable rows
approval broker ↔ local decision for displayed ID or authenticated remote answer
```

### One boundary shared by two readers

The adapter already knows which prefix it added. It now remembers one
accepted turn number and byte offset until the matching `TurnStarted`.
Agentamer emits that event before acknowledging the prompt. The adapter
awaits the acknowledgment inside the same loop that drains events, so it
can pair them without another queue or a new event stream. The adapter
checks the turn number. It clears one-shot context only on admission.

A new JSONL user record can look like this.

```json
{"type":"user","text":"notes\n\n修复","parts":{"origin":"person","start":7}}
```

`start` is the byte count before the actual input. The full `text` is still
the accepted model input. The timestamp is omitted from this example.
Both viewers project the suffix through `timeline/acp.rs::prompt_items`.
A person quoting a Senate header is still the author. A host prompt uses
the existing delivery parser to retain committee, thread, sequence and sender.
Opaque host text is attributed to Senate. Invalid boundaries or unknown
origins produce no invented speaker. Old records without `parts` keep the
legacy parser, including its ambiguity. Existing readers can ignore `parts`.
There is no database schema migration, committee operation or new IPC message.

ACP records a `turn_end` boundary for turns that started tools. Timeline
preserves the original ordinal, closes unfinished tools as failed, and
suppresses duplicate completed snapshots within a turn. Search checkpoints
for ACP use revision 4. Existing transcripts are read in place. On older
logs a new prompt or the legacy interruption notice closes pending tools.
A truncated log without a boundary may still show a running tool.

Transcript recording, live token layout and native replay have different
clocks. JSONL remains append-only and coalesces chunks. A native load can
supply the entire original prompt including instructions. That echo is
marked `↺` during replay because the harness cannot certify the original
boundary. Live user echoes are suppressed. Neither path appends the same
prompt again. A search result arriving after another message now fills the
original call's `output` on the same sequence. Shell output remains in its
typed detail. The reducer still applies its field limits.

### Terminal ownership

- `acp/tui/composer.rs` owns the prompt and a byte cursor at a grapheme
  boundary. Vertical navigation uses terminal cells. The layout keeps a
  moving window around the cursor. Sparse checkpoints every eight rows
  skip unchanged text. Resizing invalidates the layout. Bracketed paste is literal input. Only
  an ambiguous trailing Escape arms a short deadline for a split sequence.
- `View` owns unsent prompts, recall, plan, current approval list and the
  working reply. Reserving an in-flight slot before sending closes the
  double-Enter race. A verified push can win before the view sees it. In
  that order `Deferred` puts the unsent text back at the front. Only normal
  completion advances waiting work. Interrupting or failing pauses pending prompts. Explicitly resume
  or clear the queue before starting unrelated work. Daemon-owned work is
  independent. Busy receipt text never becomes a transcript message.
- `Reply` scans only completed new lines for paragraph and fence boundaries.
  It shows short Markdown in progress and bounds the preview of large blocks
  to eight lines. Closed blocks go through the same `senate-markdown` renderer
  as history. It handles headings, lists, inline code, links, tables and
  language-aware code styling. The client uses the terminal palette or
  disables color for `NO_COLOR` or `TERM=dumb`.
- `acp/tui/tools.rs` consumes Agentamer's merged tool snapshots. A partial
  update replaces the current call. A final call gets a number, result mark
  and up to six rows. Identical finals in the current turn's recent window
  are suppressed on screen. An interrupted running call is unfinished.
  `/tool` expands locally retained content. The view keeps eight completed
  tool slots, independent of transcript paging. Each retains up to 256 KiB
  of estimated payload or a digest for oversized results. PgUp and Ctrl-O
  freeze bounded views. Permission prompts take precedence over both.
- `Drawn` stores the last live rows and cursor. Stable geometry permits
  updates to individual rows. New scrollback, changed height or resize
  redraw the live region. SIGWINCH on Unix and console resize events on Windows
  trigger reflow. Only a busy view needs an elapsed-time wakeup. A read drains up
  to 32 ready events in order and never waits for a batch to fill.
- The writer publishes the request ID and range of visible options after
  flush. A keyboard answer must refer to that request and an on-screen
  choice. Enter has no default. A draft disables direct number shortcuts.
  The plain reader captures the request ID when the first bytes arrive. A replacement
  cannot inherit a prior request's answer. The broker still authorizes,
  settles and invalidates the operation. The screen is never evidence of
  authority. A session's tool options and host approvals stay distinct.

The interactive client shares a keyboard mode flag with the supervisor.
On normal exit the UI pops its own keyboard mode. If the UI is aborted
before cleanup, the supervisor takes the outstanding reset. A second pop
could change the enclosing terminal's keyboard settings.

History replay borrows common ACP text fields from each JSONL line. Escapes
can require allocation. Unknown fields, duplicate keys and malformed
boundaries fall back to the general decoder. Both paths preserve the
accepted prompt boundary and close pending tools at turn boundaries.
See [Agentamer compatibility](acp-agentamer.md) for native reader checks.

### API and operational scope

`senate_machine::acp::tui::Input` gains `Prompt { origin, items }`,
`Deferred(String)` and `Waiting`. Exhaustive downstream matches must
handle them. `View::busy()` includes a prompt in admission. `View::on_event`
still accepts direct ACP events. Existing text-only `AcpCommand`, native
harness APIs, public CLI flags, permissions, wire messages and dependencies
are unchanged. No global agent configuration, telemetry, process or
additional runtime endpoint is introduced. The optional validation script
uses a disposable local daemon and an HTTP fixture bound to loopback.

See the [interactive controls](acp-migration.md#interactive-controls) and
[recorded terminal frames](acp-frames.md).

## Manual acceptance

Build both debug binaries. Point the script at a trusted OpenCode executable
that supports `acp --pure`. It creates temporary homes and a work directory,
uses an empty environment apart from the fixture settings and PATH, and
serves a synthetic OpenAI-compatible chat response on `127.0.0.1`. It
requires neither an account nor a model. It starts no installed service.

```sh
cargo build --locked -p senate -p senated --bin senate --bin senated
agent=$(command -v opencode)
"$agent" --version
"$agent" acp --help
python3 -B scripts/perf/acp_opencode.py "$agent" --refuse-tool
python3 -B scripts/perf/acp_opencode.py "$agent" --terminal --refuse-tool
python3 -B scripts/perf/acp_opencode.py "$agent" --terminal --stream-code
```

For a reproducible Linux x86-64 executable, these commands obtain the
optional test binary in a temporary directory. Only this installation
step needs npm registry access. Use its path as `"$agent"` above.

```sh
fixture=$(mktemp -d)
npm install --prefix "$fixture" --ignore-scripts --no-audit --no-fund opencode-linux-x64@1.19.6
agent="$fixture/node_modules/opencode-linux-x64/bin/opencode"
```

Expect a model and session mode from `/config`, a first reply containing
`你好`, strict restoration of that conversation, then a second reply.
The script checks the two exact assistant records and prompt order. With
`--refuse-tool` a third turn offers a harmless `printf` call. The script
finds and selects the single-use denial and checks for one failed result.
The PTY trace uses escaped bytes so it can be saved safely. `--stream-code`
adds 96 different Rust lines to each answer.

For an optional hands-on check, use a disposable Senate instance with a
trusted agent configured **only for a local provider**. Review the
[permission model](acp-migration.md#permissions) first.

1. In a scratch checkout run `senate session acp --agent opencode --permission-mode ask`.
   Try `/help` and `/config`. Choose only a listed setting. Ask for a short
   Rust example describing 空路径. Paste several lines, move through an emoji
   and resize during streaming. Queue another prompt, then try cancelling
   a separate turn with Esc.
2. Ask for a harmless command. Check the arguments and scope. Press Enter
   with no selection, then Esc to refuse. Confirm the tool outcome and
   recall a draft. Run `/tool` and `/quit`.
3. Search via `senate session history --search 空路径`. Feed the resulting
   session ID to `senate session show`. Look for one copy of each admitted
   prompt and no queued-only text.
4. With an existing scratch committee named `demo`, use
   `senate spawn acp --committee demo --alias reviewer --require-resume -- opencode acp`.
   Compare `senate attach --read-only reviewer` and `senate attach reviewer`
   from separate terminals. Detach with Ctrl-]. Observe with
   `senate watch --committee demo`. Submit work from another authorized
   seat during a turn. Verify that a refused busy delivery creates no
   historical message and that admitted work retains its sender and thread.
   Once the session has had no keyboard input for five minutes, stop it
   with `senate session stop reviewer` and restore it with
   `senate session resume reviewer`. Check the resumed banner.

These last four steps are a manual checklist. The automated OpenCode run
exercises standalone load, and the simulated harness covers hosted lifecycle.

## Review and limits

- **Why retain a separate live view?** The persisted reader has no cursor,
  request IDs or uncommitted chunks. A second full history cache would
  duplicate native storage. Removing only the prompt boundary loses a
  quoted envelope's author. The regression test first reproduced this
  ambiguity, then checked both projections, old records and invalid UTF-8
  offsets. Prefix instructions stay in the full record for compatibility.
- **Which parts were simplified?** Tracing `hook_items` ruled out another
  source of ACP delivery bodies. The adapter needs only a byte offset and
  origin. The existing envelope parser, Markdown renderer, approval broker,
  timeline pager and PTY host remain the authoritative implementations.
  No provider catalog, GUI model or new service is needed.
- **Ordering and permissions.** One admission slot protects the gap before
  the first event. If a daemon push wins, the local text remains pending.
  A terminal may shrink between requests, so approval input is bound to
  visible choices too. An early pipe reply exposed a gap between flush
  and frontend scheduling. Publication now occurs in the writer. A truly
  stale answer is discarded. The default policy has no implicit grant.
  Approval by a different client still settles through the existing broker.
- **Retention.** Active assistant text, thoughts and running tools still
  accumulate until a boundary. A very large unfinished block can cost
  memory and a final syntax pass. Very large drafts can require a scan to
  the cursor on layout. The prompt queue and the last 64 local inputs
  vanish on exit. No synthetic turns are written for lost drafts. Existing
  durable history and terminal scrollback provide navigation. There is no
  new full-screen history browser. An unflushed chunk can be lost on a hard
  kill. Receipt loss can still cause a daemon retry.
- **Fidelity.** The inline preview uses simple paragraph and fence
  boundaries. Complex nested Markdown can reflow differently on completion.
  Terminal width for joined emoji can vary by emulator. Tiny permission
  screens require resize to choose. ANSI palette choices follow the user's
  terminal. Some pre-existing notices and tool labels remain in English.
  Inspection is bounded to the last eight tool snapshots and the content
  the peer actually exposed. Identical final updates outside this window
  can repeat on the live display. Replay deduplication spans the turn.
- **Protocol.** Raw file paths in a prompt are text. The adapter sends
  no binary attachments. Agentamer's published prompt command accepts one
  string even when a peer advertises image or embedded-context input.
  Config selection follows advertised options. Unsupported modes, usage,
  thoughts or plans cannot be inferred. Generic MCP tools use the peer's
  labels and content. Capability advertisement alone says nothing about
  the result of a particular model call.

### Upstream opportunities

Agentamer is the appropriate home for typed multi-block prompt content
with negotiated input support, stronger provenance on replay if the protocol
allows it, and explicit late-tool revision semantics. Senate should consume
those public APIs when available. SINS already owns durable committee
identity and event replay. Moving display state or a per-session draft there
would make private keyboard input part of a distributed log. No SINS change
is needed for this work.

For Senate itself, prioritize an optional local history picker over the
existing paged Timeline, a streaming Markdown block API inside
`senate-markdown`, and cross-terminal checks for width, focus and slow
output. Native harnesses can reuse the same history viewer without giving
up control of their keyboards.

## Original B candidate capability and evidence matrix

| Client or harness | What ran | What the evidence supports | Still unverified |
| --- | --- | --- | --- |
| Senate view and Timeline | Rust unit tests, VT100 emulator, isolated JSONL | Graphemes, width, paste, resize, busy queue, host race, stale approval input, partial tools, plans and settings, cancellation, origin, old records, late replacement and reset | Behavior in every emulator and physical keyboard layout |
| Agentamer test ACP peer | Senate CLI, local daemon, hosted PTY, sockets and fake agent | Admission and follow-up after permission, local cancellation, remote one-shot decision, committee delivery and Timeline, pause/restore, checkpoint fallback, strict refusal, saturation and idle replacement | Behavior of a specific paid model |
| OpenCode 1.19.6 on Linux x86-64 | Real executable, temporary homes, synthetic loopback provider, both pipe and PTY | Protocol 1, model and session mode via config, build/plan options, streamed Unicode replies, native load, replay without repeated JSONL, real tool request and explicit rejection | Other releases, successful real tool execution, account auth, model inference, remote answers to this harness |
| Pi and agy ACP | No executable installed for the experiment | Generic preset and fallback paths only | Handshake, settings, tools, load and display with either executable |
| Native Codex, Claude and agy | Existing fixture tests and source review | Same hosting and hook entry points, separate native transcript readers and PTY viewer | Real native sessions and cross-platform UI parity |

The OpenCode initialize response advertised `loadSession`, embedded context,
image input, HTTP and SSE MCP, and session close, fork, list and resume.
`session/new` returned config select IDs `model` and `mode`. The loopback
provider offered `loop/demo`. Only the tested subset above is claimed.
The protocol fixture is intentionally specific to OpenCode. No such model
or mode identifiers appear in the generic terminal changes. No inference,
personal credentials or production histories were used.

## Original B candidate performance and ablation

These historical results refer to `5a9fa483` before integration.
They are local Linux x86-64 debug measurements with Rust 1.100.1 and a
four-CPU quota. The initial benchmark was added at `3d1807cf` before
production edits. Its source is byte-identical on the branch. The synthetic
test drives `View` and the ANSI frame encoder in memory. The OpenCode test
also includes pipes, process scheduling, protocol handling and a PTY.

### Per-event drawing

Five pairs of fresh processes were run for each setting. The order was
reversed on alternate rounds. Each cell shows the median of each run's
p50 or p95 in microseconds. Volumes are total bytes passed to the in-memory
terminal for a workload, with one paint per event. These costs exclude
terminal I/O and model execution. A history query includes opening a fresh
reader and requesting its last 50 items.

| Operation | n | Base p50 | Branch p50 | Base p95 | Branch p95 | Base bytes | Branch bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Unchanged frame | 100 | 3.3 | 4.4 | 6.5 | 8.5 | 35,400 | 0 |
| First greeting | 200 | 34.4 | 32.7 | 93.6 | 122.6 | 84,800 | 80,200 |
| Markdown document | 30 | 6,763.6 | 6,077.9 | 12,630.9 | 9,040.2 | 388,500 | 388,500 |
| Open code fence | 1,024 | 883.5 | 54.4 | 1,857.4 | 124.7 | 597,516 | 3,453 |
| Key during stream | 100 | 1,527.2 | 81.0 | 2,168.7 | 148.6 | 53,800 | 24 |
| Resize during stream | 50 | 1,355.7 | 55.5 | 1,835.8 | 142.5 | 27,975 | 28,350 |
| Large tool snapshot | 256 | 8.0 | 10.4 | 11.7 | 14.5 | 227,328 | 68,107 |
| Short turn at 32 columns | 2,000 | 34.6 | 48.7 | 101.9 | 130.8 | 614,000 | 614,000 |
| Tail of 10,000 records | 20 | 28,621.2 | 28,747.4 | 73,283.0 | 80,432.7 | 0 | 0 |

The clearest gains were typing and resizing during a growing code block.
A key plus frame dropped from 1.527 ms to 0.081 ms at the median.
The trade-offs include higher first-greeting p95, 14.1 µs more per
short turn at narrow width and 2.4 µs more per large tool update at
the median. Resizes emit slightly more bytes. The history reader saw
little median change. A forced, unchanged paint costs more CPU, but an
idle terminal no longer schedules those paints.

- The first-output workload starts a turn and paints a short mixed-language
  greeting. Its time starts inside the view, after protocol delivery.
- One Markdown document contains 100 repetitions of a heading, list,
  link, emphasis and inline code. Each fenced-code increment adds the same
  Chinese and English Rust line. The last eight rows eventually stop
  changing. The key workload inserts a character, paints, then backspaces
  without painting. Repeated visible frames therefore exercise no-op
  suppression. The real PTY comparison below varies every line.
- The resize workload alternates 28 and 120 columns during that unfinished
  block. The tool workload repeatedly submits a 112,000-byte partial result.
  Its first paint also commits the prior code block. The long session sends
  2,000 short mixed-width turns at 32 columns. The same 10,000-record file is
  reopened for each history sample. Historical navigation uses the existing
  Timeline reader.
- With a paint per event, peak and final resident memory both measured
  31,308 KiB on the base and 34,892 KiB on the branch. These Linux
  process measurements include the test binary, allocator and reader. They cannot isolate
  per-frame allocations or establish the absence of a leak. Allocation
  counts were not measured.

### Ablation

The same microbenchmark paints every event or groups 32 ready events. Only
the code and partial-tool phases change with this setting. Production
drains **up to** 32 ready events without waiting for a batch to fill.
Total elapsed time in milliseconds is the median of five runs. Percentiles
of batched increments would mostly measure steps without a frame.

| Renderer | Events per paint | Code stream, ms | Code bytes | Tool updates, ms | Tool bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Base | 1 | 931.61 | 597,516 | 2.82 | 227,328 |
| Base | 32 | 131.51 | 18,710 | 1.06 | 96,384 |
| Branch | 1 | 67.88 | 3,453 | 3.69 | 68,107 |
| Branch | 32 | 2.84 | 607 | 1.21 | 68,107 |

Disabling batching in the branch raises the code phase from 2.84 to
67.88 ms. Even without batching, incremental fence scanning, the bounded
preview and changed-row painting together reduce the base's 931.61 ms
to 67.88 ms. Batching the old renderer alone still costs 131.51 ms.
Those comparisons isolate batching from the renderer changes as a group.
They do not assign individual gains to each change. Batching also lowers
the branch's tool cost, although the old renderer was slightly quicker
for identical partial snapshots at the same batch size.

There is also a functional ablation. Before recording the adapter's
boundary, the quoted-envelope case failed. A new-format record with the
same text and a person origin keeps the quote. A host origin exposes the
sender and thread. Omitting `parts` deliberately exercises the old parser.

### OpenCode and hosted traffic

In three alternating pairs of fresh and restored sessions (six turns per
build), the real OpenCode executable streamed 96 distinct Rust lines
through a 100 × 24 PTY. We measured from sending each prompt to reading
the completed frame and checked the full text in JSONL. Median bytes
fell from **81,320 to 9,954** per turn (87.8%). Median time to the
first greeting was 1.419 s versus 1.132 s. Median time to the completed
frame was 1.546 s versus 1.187 s. Sessions were local and the replies
were synthetic.

Timing was sensitive to scheduling. During an earlier comparison under
heavy compilation load, first greeting medians went the other way
(2.087 s versus 2.629 s). That trial measured to the Done marker and
could omit the last status row. The reported comparison waits for the
completed frame after the builds finished. Small sample size and concurrent
tests limit latency conclusions. The drop in terminal traffic was
consistent across both sets.

The idle test starts after the terminal restores its cursor. In two
five-second windows, fresh and restored, the baseline emitted 19,740 bytes
each, spent 70 and 50 ms of process CPU, and had 314 and 367 thread
context switches. The branch emitted zero bytes in both, with zero
observed switches and less than one reported CPU tick (10 ms resolution).
The client RSS samples were 52.07 and 51.99 MiB before and 48.98 and
49.41 MiB after. These are short client-only observations. The harness
and daemon are separate processes. Context switches indicate activity.
Kernel wakeups were not traced.

The existing hosted stress test passed with four 100 MiB synthetic histories
and two simulated agents. On one loaded run the scanner took 8 queries
and 9.75 s. Concurrent delivery reached the Timeline in 305 ms, approval
took 31 ms and a resized hosted terminal sent a prompt to the Timeline in
128 ms. The test also checks that usage and the outstanding decision stay
with their original sessions. A separate 100-transport simulation passed.
These times describe one run.

### Reproducing the measurements

Run from the branch root. The comparison commit contains the baseline
production code and the same measurement module. Use fresh temporary
directories and the same toolchain and profile on both sides.

```sh
tmp=$(mktemp -d)
git worktree add --detach "$tmp/before" 3d1807cf
for tree in "$tmp/before" "$PWD"
do
  (
    cd "$tree" || exit 1
    cargo build --locked -p senate -p senated --bin senate --bin senated
    for batch in 1 32
    do
      ACP_BATCH="$batch" cargo test --locked -p senate-machine --lib \
        acp::tui::perf::conversation -- --exact --ignored --nocapture
    done
  )
done
```

For paired measurements repeat the test commands five times, reversing
order on alternate rounds. On this machine the prebuilt Rust test binaries
were pinned to logical CPU 4 with `taskset -c 4`. For the real comparison
set `agent` as in [manual acceptance](#manual-acceptance). Run the
branch's Python script for **both** targets.

```sh
for bins in "$tmp/before/target/debug" "$PWD/target/debug"
do
  python3 -B scripts/perf/acp_opencode.py "$agent" --bin "$bins" --terminal --stream-code
  python3 -B scripts/perf/acp_opencode.py "$agent" --bin "$bins" --terminal --idle 5
done
cargo test --locked -p senate-machine --lib context::tests::context_acp_costs -- --exact --ignored --nocapture
cargo test --locked -p senate-e2e --test suite acp::large_context_during_hosted_work -- --exact --ignored --nocapture
```
