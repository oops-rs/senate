# Running ACP agents with Senate

Use an ACP agent you trust. For example, in a disposable checkout with
a configured local agent and a committee called `demo`, try either command.

```sh
senate session acp --permission-mode read_only -- agy acp
senate spawn acp --committee demo --alias reviewer --require-resume -- agy acp
```

A local session displays its own terminal UI. A hosted session runs the same
client in a Senate terminal. Use the numbered options there or answer the
pending approval through Senate. A managed seat has no interactive approver.

## Interactive controls

On macOS and Linux, use a terminal with both input and output attached.
On Windows, the interactive view requires a console that accepts virtual
terminal input and output. Redirecting either stream selects line mode, as
does an unavailable Windows console. In line mode send one prompt per line.
Check the visible permission request before typing a number and Enter.

To verify a new Windows host, start a disposable session in Windows Terminal.
Paste Chinese text and an emoji, resize while editing, and check that the
draft survives PgUp and Ctrl-O. Deny a synthetic tool request, quit and
verify that the parent shell still accepts input and echoes normally.
Repeat with redirected input and check for line-oriented output.

Use `senate session acp --list-agents` to check local commands. For OpenCode
use `senate session acp --agent opencode --permission-mode ask` in a trusted
checkout. The [conversation guide](acp-conversation.md) includes an isolated
[OpenCode walkthrough](acp-conversation.md#manual-acceptance) and
[terminal frames](acp-frames.md).

| Action | In a terminal |
| --- | --- |
| Write a prompt | Enter sends. Ctrl-J inserts a line. Bracketed paste preserves newlines. |
| Edit | Arrows move. Ctrl-A/E jump to line boundaries. Ctrl-W erases a word and Ctrl-U erases to the line start. |
| Recall | Up at the first line opens local history. Down past the newest prompt restores the draft. |
| Continue while busy | Enter queues a prompt. Up to eight may wait, including one being submitted. `/clear-queue` discards waiting prompts. |
| Interrupt | Esc or Ctrl-C cancels a turn. Cancellation or failure pauses follow-ups. Use `/resume-queue` to continue or `/clear-queue` to discard. Up recalls submitted text for editing. |
| Answer a request | Check the operation and scope. Use arrows then Enter, or the visible option number with an empty draft. Esc declines. Ctrl-C cancels the turn. |
| Inspect | Ctrl-O freezes recent tools. Left and Right select a snapshot. `/tool` prints the latest retained result. `/tool 4` shows result 4 if still among the last eight. `/thoughts` toggles detail for provider-supplied reasoning. |
| Discover | Type `/` and Tab to complete, or use `/help`. `/mode` and `/config` list advertised choices. `/config <id> <value>` changes an offered setting. |
| Look back | PgUp opens a snapshot. Use arrows, PgUp/PgDn or Home/End. Esc returns to the draft. For older items use `senate session history --search <text>` and `senate session show <session>` for persisted history. |
| Leave | `/quit` ends the session. In a hosted session Ctrl-] detaches and leaves it running. |

A review page is a snapshot. Output can still reach scrollback while it is
open. A permission request closes the page before it accepts a choice.
The local review window retains up to 2,048 rows and 1 MiB of history text.
An oversized tool result is summarized without keeping its full detail.

Queued text and the draft are local to this client. An accepted prompt appears
in history. A `Senate waiting` indicator means the daemon tried delivery during
a turn. The message appears with its sender and thread on admission. The
`↺` marker identifies a replayed prompt supplied by the harness.

## Permissions

The agent may ask permission for a tool. Separately it can request a file
or terminal operation from the client. Senate advertises selected services
and authorizes each validated operation. The table shows the change from
the previous Senate client. A single value means the behavior is unchanged.

| Mode | Agent tool requests | Host reads | Host writes | Terminal creation |
| --- | --- | --- | --- | --- |
| `ask` | Ask | Workspace | Automatic → ask | Automatic → ask |
| `auto_edits` | Allow reads and edits, ask otherwise | Workspace | Automatic | Automatic → ask |
| `read_only` | Allow reads, refuse others | Workspace | Disabled | Disabled |
| `allow_all` | Allow all → ask for unknown kinds | Unrestricted → workspace | Unrestricted → workspace | Automatic, now with workspace cwd |

Agentamer treats read, search, think and fetch as reads, and edit, move and
delete as edits. Automatic answers use single-use options only. Previously
they could fall back to persistent grants. Only an explicit session decision
can select an agent's persistent grant. Host approvals always apply once.

File access stays under the canonical workspace. Writes require Unix.
Keep directory ancestors trusted, especially on Windows. Anyone granting
terminal creation permits execution with the host account's OS privileges.
The working directory does not sandbox the executable. Terminal output,
wait, kill and release use existing session-local terminal IDs.

An approval binds the Senate session and incarnation to the connection,
native session, turn, workspace and validated operation. Local and remote
answers compete for one reply. Expiry, cancellation or disconnect invalidates
a pending reply. Cancellation cannot undo completed work. Check the local
prompt for the exact write path and size, or the executable, literal arguments,
working directory and environment key names. Environment values and file
bodies are omitted. Protect the terminal and its scrollback. The remote
summary gives only the tool category and available decisions. It cannot
distinguish different commands in the same category. Inspect the local
request before granting access. Decline if you cannot verify the action.

Before reading a private push or approval answer, the adapter connects to
the configured local bridge. The two connections must identify the same
kernel peer. The bridge must also answer `acp_verify` on that connection
with its own PID after checking the live, published session, adapter process,
incarnation and socket. This lets an idle adapter recognize a restarted
daemon without waiting for keyboard input or draining the hook queue.
The daemon binds open and close notices to the live adapter PID, incarnation
and socket. A replacement invalidates pending requests. A remote answer
must match an offered option. The adapter acknowledges the effective choice
before sending the separate close notice. Agent-supplied titles, raw inputs
and command details stay out of routine approval IPC and the committee audit.

The optional `--trust-senate-tools` exception requires the Senate MCP
descriptor injected for this session and a recognized server prefix plus an
exact catalog entry. A bare server name or a claim in tool input is insufficient.
Only read, search, think and fetch qualify. Other kinds, including `Other`
and unknown values, follow the selected mode. A peer controls its tool
labels, so enable this only for a trusted agent. The daemon still verifies
the caller and its authority.

Managed ACP starts a fresh, read-only conversation on each launch. It disables
all host file and terminal services, including formerly available reads, and
cancels unresolved permission requests. Its process binding and restrictions on
administrative and person-only operations also apply to MCP. Only a normal
`EndTurn` with a substantive reply completes managed work. A cancellation,
refusal, token limit or empty response leaves it incomplete.

Senate strips configured secret variables using the active `senate.toml` or
legacy `bridge.toml`. An unreadable or invalid configuration blocks launch.
On Unix a standalone adapter owns cleanup of the agent's process group.
Agentamer owns the child and its pipes. Hosted agents remain in their
terminal host's group. A descendant that creates its own group can escape
this cleanup. The standalone group guarantee applies only to Unix.

Plain input accepts lines up to 256 KiB. Terminal history retains at most
64 prompts. A digit answers only the plain prompt visible when the line was
read. If output stops draining, shutdown can abandon the final frame. If the
frontend queue overflows, the session closes and an already accepted
decision stands.

## Restore and history

Fallback handoff projects the stored prompt origin before truncating each
excerpt to 1,200 characters. It omits ambiguous legacy recovery envelopes
and incomplete rows outside the 256 KiB tail. It cannot guarantee full
history recovery. Prefer strict resume when continuity is required.

The default restore loads the recorded native ID. Only an unsupported load or
a confirmed missing conversation permits a new session. The next accepted
prompt carries any available checkpoint and recent history once. With
`--require-resume` on spawn, later restores must load the same ID. The
equivalent launch field is `require_resume`, which defaults to false for
older records. To request strict restore directly, give `senate session acp`
both `--session <recorded-key>` and `--require-resume`.

The executable or preset and permission mode inherit independently from the
profile. A mode override preserves strict restore. A strict launch preserves
the configured command, permission mode and trust setting. Senate saves the
resolved command and normalizes older records containing a matching preset.
Fallback reads at most the last 256 KiB of history and the first 16 KiB of
each `.senate/PROGRESS.md` and `.senate/OPEN.md` under the canonical workspace.
It skips linked or nonregular notes.

Missing or invalid records, rejected loads, partial replay, timeouts,
identity mismatches and ambiguous failures stop restoration. Senate waits
for native readiness before registering or replacing the record. The hosted
launcher waits up to ten seconds after PTY readiness for the adapter to reach
registration. The adapter allows 15 seconds for its start request, covering
the seven-second publication phase including up to five seconds for alias
assignment. Publication checks that the child is alive and still waiting.
New and restored sessions receive current MCP configuration.

Senate keeps its JSON record and append-only JSONL under `$SENATE_HOME/acp`.
Replay is display-only. Timeline continues to fold tool results by ID and
read existing messages and reasoning under the same access rules. Usage
updates feed the UI. With [context observation](context.md) enabled, a new
daemon also sets `observe_acp` on registration. The client sends the latest
live snapshot via local `acp_usage` IPC. Older replies omit the flag and
leave reporting off. Neither usage events nor raw capabilities enter JSONL.
A delivery receipt confirms local acceptance of a prompt. Completion of a
Senate task requires separate application evidence.

## Delivery and rollback limits

A lost `Accepted` receipt after a successful write is ambiguous. The normal
hook queue may deliver that prompt a second time, without a redelivery
marker. Check the committee log and application state before repeating a
side effect. Preventing this across restarts needs a stable delivery identity
and durable reconciliation shared by the push and hook paths.

Upgrade the CLI, daemon and any remote node together before relying on
`--require-resume`. Spawn has no strict-restore capability negotiation. An
older daemon can ignore the optional field, and a rollback client can drop
it when rewriting a record and silently start a new conversation. Avoid
restoring a strict session on an older build.

Restart or restore surviving interactive and hosted adapters after a
coordinated upgrade. An older adapter can keep the old PID after daemon
replacement. A new adapter refuses private pushes and remote decisions
when the bridge lacks `acp_verify`, even if its hook returned a PID.
Undelivered prompts can remain queued for a later hook. Confirm the current
session and pending permissions before resuming work. Matching version
strings alone cannot establish these capabilities.

## Rust consumers

The published `senate-acp` package through 0.38.0 remains on crates.io.
It has left the workspace and release sequence. There is no compatibility
facade. Existing pinned builds can continue to use the published versions.
For new builds, use published `agentamer` 0.3.2 with default features off
and feature `acp`. The old and new Rust types have distinct identities.
Update code constructing Senate launch and permission values together with
the machine and bridge crates in a coordinated breaking release. Publish
machine before bridge and then their dependents.

| Old surface | Replacement and Senate responsibility | Regression coverage |
| --- | --- | --- |
| `senate_acp::spawn`, `start`, `AcpHandle`, `Spawned` | `agentamer::acp` equivalents. Managed and standalone Unix use `start` on Senate-owned pipes. Hosted and other local launches use `spawn`. | Managed driver and hosted lifecycle |
| `Config::resume`, session metadata | `Config::new` and `SessionStart`. Senate retains the launch record, fallback and registration. | Load failure matrix, strict restore and replay |
| `PermissionMode`, `Policy`, `Verdict`, permission and tool types | Agentamer types with Senate policy, approval routing and MCP binding. Serialized modes and kinds stay compatible. | Catalog, spoof, broker and old-record tests |
| `AcpCommand`, `AcpEvent`, `PromptOrigin::Senate` | Agentamer commands and events with `PromptOrigin::Host`. Senate keeps the visible `senate` label, delivery receipts, UI and timeline. | Queue, transcript and terminal tests |
| `rpc`, `fs`, `terminal` modules | Private Agentamer implementation. Use the client, capability flags and `Config::authorize_host`. | Service denial, confinement, approval and cancellation |
| `fake` feature | `acp-test-support` and `agentamer::acp::fake`. The e2e fixture extracts Senate delivery text and distinguishes fresh process IDs. | Hosted synthetic suite |

Run the synthetic checks in isolated test homes. The ignored macOS test also
requires Python 3.9+, `sandbox-exec` and a local `agy` on PATH or selected
by `SENATE_TEST_AGY`. It uses a temporary daemon, restricted agent profile,
loopback Gemini provider and disposable MCP proof tool. It checks fresh
tool results before and after restore and verifies a post in the isolated log.

```sh
cargo test --locked -p senate-machine --lib acp
cargo test --locked -p senate-e2e --test acp_lifecycle
cargo test --locked -p senate-e2e --test suite acp
SENATE_REQUIRE_REAL_HARNESSES=1 cargo test --locked -p senate-e2e --test suite acp::real::isolated_agy_round_trip -- --ignored --exact --nocapture
```
