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
  can repeat. Dedupe is local to the display.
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

## Capability and evidence matrix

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
