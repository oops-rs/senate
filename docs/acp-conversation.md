# Interactive ACP conversations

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
- **Interaction.** A Unix raw reader and key parser or a plain line reader
  feeds `acp/tui.rs`. `acp/mod.rs` refreshes the hook, prefixes context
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
There is no schema migration, committee operation or new IPC message.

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
  moving window around the cursor. Bracketed paste is literal input. Only
  an ambiguous trailing Escape arms a short deadline for a split sequence.
- `View` owns unsent prompts, recall, plan, current approval list and the
  working reply. Reserving an in-flight slot before sending closes the
  double-Enter race. A verified push can win before the view sees it. In
  that order `Deferred` puts the unsent text back at the front. Only normal
  completion advances waiting work. Interrupting clears the pending queue
  while the local recall buffer remains available. Daemon-owned work is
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
  calls, independent of transcript paging.
- `Drawn` stores the last live rows and cursor. Stable geometry permits
  updates to individual rows. New scrollback, changed height or resize
  redraw the live region. Unix resize notifications replace the old periodic
  refresh. Only a busy view needs an elapsed-time wakeup. A read drains up
  to 32 ready events in order and never waits for a batch to fill.
- The writer publishes the request ID and range of visible options after
  flush. A keyboard answer must refer to that request and an on-screen
  choice. Enter has no default. A draft disables direct number shortcuts.
  The plain reader binds a line to a display generation. A replacement
  cannot inherit a prior request's answer. The broker still authorizes,
  settles and invalidates the operation. The screen is never evidence of
  authority. A session's tool options and host approvals stay distinct.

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
