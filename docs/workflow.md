# Workflow & CLI Guide

This guide covers everyday Senate usage: speaking with agents, workspace bindings, hosted sessions, scratch terminals, the default secretary, archiving, cleanup, delivery tracking, launch profiles, stats, simulated chat, and troubleshooting.

## Speaking with Agents and Inspecting Threads

Speak directly to your agents, ask questions, leave notes, and monitor deliberative threads without manual polling or token friction:

```sh
# Ask whichever agent is active on the current committee (waits for answer)
senate ask '*' "Which header carries the idempotency key?" --wait

# Ask a specific agent directly (returns immediately)
senate ask claude "Where is the retry limit set?"

# Leave a persistent note (no reply expected)
senate ask --note codex "The retry limit is set to 3 for now."

# Reply to an ongoing thread
senate reply 12 "No: I meant the webhook retry backoff."

# View the full transcript of a thread
senate thread 12

# Check unhandled threads waiting on humans or agents
senate inbox
senate inbox --all
```

Assign work with `senate ask --work codex "Review this change" --wait`. Use `senate thread show 12` to read a thread, `senate thread take 12` to take it over, and `senate inbox close 12` to archive it.

### Retry a request or question

```sh
senate ask --work --committee refund --idempotency-key review-43 codex "Review this change" --wait --json
```

Choose a new nonblank key for each new message. Keys contain 1 to 128 Unicode
characters with no control characters. If creation is unknown, repeat
the same command with the same key, including the same input bytes for stdin.
Keep the Senate, log epoch, authenticated person, sending identity and source
committee fixed. A different scope starts a separate request. The CLI requires
`--committee` and an explicit recipient (no `*`). A person names the destination
committee with `--committee`. An agent names its bound source committee and can
address another committee with a qualified recipient.

For a question, omit `--work`. A key belongs to one message: using it for
both a question and a request conflicts. Notes take no key.

In MCP use `ask` with an explicit `to` and `idempotency_key`, and
`request: true` for work.
The session supplies the author and source committee. Delegation keeps its
own `attempt_id`. Keyed messages omit the session's default branch. Supply
`refs.branch` explicitly if needed. A changed effective target, text, root
thread or code reference conflicts. A retry rechecks current authority.
The key never grants permission. Older daemons cannot decode a keyed ID.
Upgrade a daemon that refuses the key. If the connection repeatedly closes
without a readable reply, check daemon support and the original thread before
retrying again. Never drop the key to recover from an error.

Answers, notes, status changes and questions without a key need none. If
nothing confirms one sent through MCP, for example because the link between
two machines broke, Senate sends it again for a few seconds under the same
event ID, which the log keeps only once. If that does not settle it, the tool
says that it may be recorded. Repeat the call later with exactly the same
content: within an hour, in the same session, it counts as the same message.
Changed content is a new message. The CLI mints a new ID for each command, so
read the thread before you run it again.

If the sending session ended or lost permission, do not retry as another
identity. From a person terminal with read access, run
`senate inbox --all --committee refund` and match the original sender,
recipient and request text. Open the recorded seq with
`senate thread show <seq> --committee refund`. If the thread is absent
from your inbox, an authorized session can use MCP `search` on the source
committee with distinctive words from the request. If you no longer have
read access, ask the chair to verify the original thread before sending
anything else. The key itself is not searchable in the log.

The creation receipt reports the committee and seq. It leaves later stages
unknown. Delivery means the runtime took the message, take-up means the
recipient began work, and requester acceptance requires the requester's
own confirmation. Check `senate debug receipt <seq> --committee refund` for
local delivery and `senate thread show <seq> --committee refund` for activity.
An answer alone does not establish acceptance.

* Text prints the creation receipt to stdout before waiting. MCP returns
  the receipt as text. A lost reply reports unknown with instructions to retry.
* JSON without waiting adds `state: "created"`, `delivered: "unknown"`,
  `taken_up: "unknown"` and `accepted_by_requester: "unknown"` to the posted
  object. A replay has the same seq and `duplicate: true`.
* With `--wait --json` the early receipt is one JSON line on stderr. A completed
  wait prints the original single `{"posted": …, "answer": …}` object on stdout.
  A wait timeout leaves the recorded request intact.
* Unknown creation exits with code 6 and prints `{"state":"unknown","message":…}`
  on JSON stdout. MCP returns text beginning with `UNKNOWN `. Repeat the
  same command with the same key. A definitive refusal or conflict returns an error.
  Unkeyed commands retain their existing output and create fresh requests.

### CLI exit codes

| Code | Meaning |
| --- | --- |
| 0 | Command completed |
| 1 | Other error, including a wait timeout after creation |
| 2 | Invalid arguments |
| 3 | Missing or ambiguous selection |
| 4 | Daemon unreachable or stopped answering, including before a keyed send |
| 5 | Authorization refused |
| 6 | Keyed creation unknown. Repeat the same command with the same key |

### Routing

Root questions and requests follow deterministic server rules even when no built-in model session is configured ([Built-in session decoupling](builtin-session-decoupling.md)):

- **Zero-wait question delivery (`!triaged`):** When no semantic triager is active on the Speaker's desk (`/v1/me` `triaged: false`), ordinary root questions (`senate ask`, MCP `ask`) deliver to the recipient seat immediately without waiting on a triage timer.
- **Fail-closed requests (`NeedsHuman`):** Root change requests (`senate ask --work`, or MCP `ask` with `request: true`) are checked deterministically by `senate-server`. Requests from a human person (`PrincipalKind::Person`) to their own agent (`own_agent`) release immediately; every other root request fails closed to `NeedsHuman` (`rule: "request"`) and parks on the target seat's human owner until approved.

Each command works on the committee this directory is bound to, or the one named with `--committee`. Outside a bound worktree, `ask`, `ask --note`, and `ask --work` to an alias that exists on exactly one committee go to that committee, and say so on stderr (`on committee refund (where rev is an alias)`); the commands they suggest then carry `--committee`. Otherwise the error lists the committees to choose from.

On a terminal, `senate thread` and `senate inbox --follow` lay message bodies out as Markdown, wrapped to the window (in colour unless `NO_COLOR` is set or `TERM=dumb`), and print times in the local zone, naming it once (`local times (UTC+01:00)`). Piped, they print the text exactly as written, with every time in UTC.

## Zero-Pollution Workspace Management

Senate keeps your repositories clean:

| Path | Purpose |
| :--- | :--- |
| `~/.senate` (`$SENATE_HOME`) | Stores `senate.toml`, `state.db`, hosted logs (`senates/`), and saved branch caches (`branches/`). |
| `<worktree>/.senate/` | Untracked directory holding `committee`, optional `agent`, and agent notes (`PROGRESS.md`, `DECISIONS.md`, `OPEN.md`). |

```sh
# Bind this worktree to a committee (writes .senate/committee)
senate join refund-v2

# Automatic committee derivation based on origin repository and branch
senate join

# Offer sessions started here the alias reviewer (and give it to this one)
senate join --alias reviewer

# Inspect current binding, agent role, and branch context
senate committee where

# List all saved branch states across your machine
senate committee where --all

# Clean up stale session logs and deleted branch caches
senate setup clean --yes
```

- **Branch swapping without git hooks:** Senate saves branch notes into `~/.senate/branches/<repo>/<branch>/`. When you run `git switch`, Senate automatically swaps `.senate/` to match the target branch at the next command or hook execution. Nothing is ever added to `.git` or committed to your repo.
- **Branch prefix default:** Branches Senate reads and writes are named `<branch_prefix>/<committee>/<person>` (and `<branch_prefix>/<committee>/speaker-<n>` for work runs). The default `branch_prefix` is `senate` (previously `feature`). If your branches follow `feature/<committee>/<person>`, set `branch_prefix = "feature"` in `senate.toml` and under `[speaker.work]` in `senated.toml`.

## Session Aliases & TUI Approvals

Use a short role alias for each coding session. Hosted sessions without an explicit alias get a name such as `claude1` or `codex2`. Older sessions without an alias display the runtime and the first eight hex digits of their ID. When an alias names different senators, Senate displays it as `committee::alias`. Use `-v` to display complete IDs, which commands also accept.

```sh
# Inside a coding session (or via MCP join): name this session reviewer
senate senator alias reviewer

# Name or rename a session from another terminal
senate senator alias docs --session <session-id>
senate senator alias docs --session <session-id> --committee refund-v2

# List active senators by committee (add --all for inactive senators)
senate senator list

# Remove one; nous::main names the alias on one committee
senate senator unalias nous::main

# Say what a session does on its committee
senate senator duty "reviews the server crate"

# Attach to an unattended session's interactive approval prompt
# (an alias on several committees lists them; name one as committee::alias):
senate attach reviewer
```

## Hosted Sessions

To free an idle terminal and keep the seat available for new work, see
[Hosted session hibernation](hibernation.md).

Senate can run coding agents in terminals it owns, so they keep working when no one has them open:

```sh
senate committee                                 # chairs, active members and pending threads
senate status --all                               # include inactive entries
senate spawn claude --alias reviewer              # seat a member on this committee
senate spawn codex --chair --alias lead --attach  # appoint the chair and open its terminal
senate spawn claude --dir ../ledger               # on the committee bound in ../ledger
senate spawn claude --secretary --alias desk      # add a Speaker's desk secretary
senate attach reviewer                            # restore or resume as needed (Ctrl-] detaches)
senate session find reviewer                      # which panel holds it? its terminal rings and flashes
senate attach ledger::chair                       # open the current chair's hosted session
senate session list                               # active hosted sessions, activity and waiting counts
senate session list --all                         # include stopped and paused sessions
senate session history --committee project        # past sessions
senate session history --search "build error"     # search local conversations
senate session show <session-id>                  # read one past conversation
senate watch                                      # live terminals grouped by committee
senate watch --all                                # also show stopped sessions
senate watch --committee ibot                     # focus on ibot and keep the secretary pinned
senate session approve reviewer                   # answer its permission prompt (--always, --deny)
senate session approve --once                     # the one prompt waiting, whoever's it is
senate session stop reviewer                      # checkpoint, then end its terminal...
senate session resume reviewer                    # ...and bring it back where it was (add --attach to enter)
senate session stop reviewer --force              # stop at once, without waiting for a checkpoint
senate session stop --all                         # stop every running session...
senate session resume --all                       # ...and resume each one a graceful stop left
senate session replace reviewer                   # a fresh session takes the seat
senate session replace reviewer --runtime claude --model opus --effort high   # ...on another runtime
senate session replace reviewer --with helper     # a session already connected takes it
senate senator chair main --committee ibot        # make an existing senator the chair
```

`senate session restart reviewer` stops a session and brings it back in the same conversation. If something would be lost, it says what (someone attached, unsent text, an open question, a running turn) and stops nothing; `--force` goes ahead. A session may switch branches in the worktree Senate made for it and still come back. Senate then no longer removes that worktree for you.

On a Mac, logging out cuts running sessions off from DNS and from Senate, though they keep running. After the next login `senate session list` shows them as **restart needed**, and `senate session restart --all-outdated` restarts every one that is idle. If a terminal can no longer verify `senated`, attach, stop and restart say so; `senate session restart NAME --force` then continues its conversation in a new terminal. That interrupts what it is doing, and unsent text is lost.

Run `senate watch` to see running, attached and paused sessions. The secretary stays pinned when stopped. The current worktree’s committee is selected on entry. Select a committee for its terminal grid or a session to zoom. Use `j`/`k` or the arrows to move, `h`/`l` to collapse or expand a group, `gg`/`G` for the first or last item, and `Tab` to switch panes. The sidebar folds on narrow terminals. `b` toggles it, `g` switches between grid and zoom, `s` selects the secretary, and `A` toggles stopped sessions.

### Writing in Chat

In `senate watch`, focus a hosted session in Chat. The **Direct** bar sits
under the timeline. Click it or press `i` or Enter to edit. Type `/` to
start a harness command immediately. The harness decides which commands it
supports. Use Ctrl-P from navigation to search sessions instead.

- Enter submits. Ctrl-J or Shift-Enter (on terminals that report it) inserts
  a newline. Bracketed paste keeps multiple lines together.
- Left and Right move by grapheme. Home and End jump to either end. Esc
  returns to navigation and keeps the session's draft.
- A direct send needs writable terminal access. The host must support
  direct input and bracketed paste. Resolve outstanding prompts or drafts
  in the terminal first. If the receipt is missing, check the session
  before resending. A receipt confirms terminal input, not model completion.
- Input is UTF-8 text up to 8,192 bytes. Newlines and tabs are allowed.
  Pasted CRLF and CR are normalized to LF. Other terminal controls are
  not accepted as prompt text. Slash commands can perform actions.
- A session without a hosted terminal uses the explicitly labelled
  **Committee thread** composer. Secretary and Conference keep their
  respective message paths. Direct input never falls back to a thread.

Press `o` to attach, or Enter in Terminal view. Detach with Ctrl-] to return.
On a session, `r` resumes, `x` then `y` stops (checkpoint first), and `a` opens a pending approval with choices for once, for this session, or deny. `?` shows the keys and `q` quits.

Use `--machine NAME` for a paired machine. Its grants determine which metadata and actions are available. Basic watch pairings support viewing and use a separate grant for attaching. Lifecycle actions require app control. Speaker approvals require verified user presence on a supported device.

Session commands accept `<committee>::chair` for that committee's current chair, and `chair` for the committee shown by `senate committee where` in this directory. `secretary` selects a hosted agent working at the Speaker's desk (also `<committee>::secretary`, or qualified with the Senate path). `speaker` selects the Speaker when an agent holds the office. `senate attach` finds the machine a role holder (or any named senator) runs on and connects there; `--machine <machine>` names one yourself, and `--local` keeps to this machine. On the local machine, interactive attach can reopen a stopped role holder's session.

`senate spawn` seats the session on `--committee` when given, else on the committee bound in `--dir`, else on this directory's; when `--dir` binds none, it says on stderr which committee it used.

To start in an isolated checkout, run `senate spawn codex --dir /projects/ledger --worktree review`. Senate creates branch `feat/review` from the source checkout’s current HEAD, under `$SENATE_HOME/worktrees/ledger/review` (normally `~/.senate/worktrees/ledger/review`). Use `--base main` to select the integration branch and `--branch <unused-name>` to name the new branch. Each checkout has its own committee binding. Existing destinations and branch names are preserved.

Configure the daemon in `senate.toml` to choose a different absolute root or allow agents to work on additional repositories.

```toml
[worktrees]
root = "/projects/senate-worktrees"
trusted_repos = ["/projects/ledger"]
```

A person can launch in any local Git checkout. Agent launches require a trusted repository. Managed checkout refuses repositories with external Git filters or config includes. Worktree names start with an ASCII letter or digit and may contain letters, digits, dots, hyphens and underscores. Two consecutive dots are reserved.

`senate session stop review` preserves the worktree. Add `--cleanup-worktree` to remove a clean checkout whose tip is reachable from its recorded base. A detached base uses its original commit. Add `--force` to discard edits and unmerged commits. `senate session cleanup --dry-run` lists each eligible ended session’s worktree and any reason for preserving it. Apply with `--yes`. Add `--force` to include dirty and unmerged worktrees. Removing a managed worktree also removes its branch and ends the ability to restore that checkout.

A senator is active while present online or while its hosted terminal is running. `senate committee` shows every committee, even without active members. The pending column counts the open threads in your inbox for that committee. Only the Speaker's office can appoint a chair or desk secretary through `senate spawn`.

Interactive attach asks the terminal whether it supports the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status). A supporting terminal can show when a hosted session is working, needs you, has finished or is idle, even in a background tab. Senate sends the status, runtime and attach label, which the terminal may save or sync. It clears the status on detach.

While a terminal is attached, its title is the session's name (the agent's own title changes are kept from it), and it is restored when you detach. A second `senate attach` of the same session is refused, naming the terminal that holds it (its device and when someone last typed there) and offering `--read-only`; that terminal rings and flashes `"Senate: this terminal"` in its title for a few seconds, as `senate session find` makes it do. Only the viewer's own title and bell are touched, never the agent's screen or input.

Attach also tells the terminal the session's folder (`OSC 7`), so a terminal that opens new tabs in the current folder opens them in the session's worktree. It gives your own folder back on detach. A session on another machine has no folder here, so none is sent.

`senate watch` titles its tab with how many things wait for you: sessions at a prompt, and what your Inbox lists for you to decide or accept. Unread news is not counted. A terminal with the Program Status Protocol also gets one status for all the sessions together: blocked when something waits for you, then working, done or idle.

At a terminal, `senate status`, `senate session list`, `senate committee list` and `senate inbox` print session names, committees and threads as links (`OSC 8`) that open the Senate app. Set `FORCE_HYPERLINK=0` if your terminal shows them badly, or to see the address of a link in a message.

Senate starts Claude Code with `CLAUDE_CODE_NATIVE_CURSOR=1`, so your terminal draws the cursor at the input instead of Claude Code painting a block there. To keep the painted block, set the variable to `0` under `env` in Claude Code's settings.

A hosted session has two lifecycle verbs: `stop` and `resume`. `senate session stop` is graceful: it sends each session a Senate note asking it to finish its current step and leave a short checkpoint, and waits up to 30 s for it (`--timeout` changes that), or until the session has been quiet for 10 s after writing it. Whether or not the agent wrote one, the daemon also records its own zero-token snapshot as it stops (branch, commit, the last commit's subject, and `.senate/PROGRESS.md`, `DECISIONS.md` and `OPEN.md` when they exist; they are optional). Then it stops the terminal and records the session as stopped to be resumed (`paused` in listings). A session someone typed into in the last 5 minutes is skipped. `--force` (`-f`) stops at once, without the checkpoint wait and even when typed into lately; it still takes the snapshot. `--dry-run` lists what would be stopped. Set `auto_checkpoint = false` in `senate.toml` to never ask the agent (it costs the agent a turn); only the zero-token snapshot is recorded then.

`senate session resume <name>` reopens a stopped session in the same conversation, however it stopped, and points it at its last checkpoint; `--attach` (`-a`) enters it. `resume --all` and `resume --committee` bring back only the sessions a graceful stop left, never every session that ever ended. The former verbs `session pause` and `session restore` still work for scripts. In `senate.toml`, `pause_on_shutdown = true` gracefully stops every session when the service stops (90 s at most; off by default, since it costs each session a turn). When the service starts, it resumes each session recorded as stopped to be resumed, from Senate's own launch record (`resume_on_start`, on by default; `false` opts out). It tries each such stop once: a session that does not come back is not tried again on the next start, and waits for `senate session resume`. The relaunch leaves out permission-skipping flags such as `--dangerously-skip-permissions`, `--yolo` or an ACP `allow_all` permission mode unless `resume_keep_permission_skips = true`. `senate status` shows, under "Auto-resume on start", why each session did or did not come back (`resumed`, `already_attempted`, `disabled`, `dir_missing`, `already_running`, `failed:<summary>`) and any flag it left out.

`senate session replace` starts a new session of the same runtime in the same directory and committee. Once connected, it hands over the old seat's alias, duty, place among the desk workers, the chair (if the old seat held it), and its open questions and requests, then stops and unseats the old session. It reports each step; if one fails, running the command again resumes from that step.

`--runtime <claude|codex|agy>` starts the new session on another runtime in the same directory. Only the `--model`, `--effort` and `--speed` given apply there; the old runtime's settings do not carry over, and the review mode is the one `senate.toml` sets for the new runtime. To move a seat to an ACP agent, start it with `senate spawn acp` and use `--with`.

`--with <senator>` starts nothing. A Senate-hosted session you already run, connected on the same committee, takes the seat and keeps its own work and threads. Its name or alias is resolved to its stable senator name, and it is checked before anything moves. The command is refused when the target is the old seat itself, sits on another committee, is not running here, is stopped to be resumed, is run by someone else, already chairs a committee, works a desk or holds the Speaker's office, or is part of another replacement. `--with` does not combine with `--runtime`, `--model`, `--effort` or `--speed`. The seat's alias replaces the target's own alias, which is released, and the seat's duty replaces its own; the report names both. When the command is resumed, the target is checked again before the next step. If the target cannot be verified, nothing is handed over and the target is left as it was. The replacement never stops the target.

In every form, a handed-over request that someone other than you made arrives as a note naming who asked. Handing it over does not give it your authority. Messages that were waiting for the old seat and not yet delivered go to the new seat once each, from their original sender, with the same rule for another person's request. The duty moves too: it is cleared from the old seat before the new seat gets it, because the server refuses a duty that a seat still online holds. The old session is stopped only after every earlier step succeeded, and no step waits for the old model to respond. Running the same command again resumes an interrupted replacement. A run that names another successor is refused until the replacement under way finishes.

`senate session replace` 默认在同一目录、同一委员会启动同一 runtime 的新会话。加 `--runtime <claude|codex|agy>` 时，新会话在另一个 runtime 上、同一目录里启动，只使用这次给出的 `--model`、`--effort`、`--speed`，旧 runtime 的设置不会带过去；review mode 按 `senate.toml` 对新 runtime 的设置。要换到 ACP 智能体，先用 `senate spawn acp` 启动它，再用 `--with`。

`--with <senator>` 不启动任何会话：由你已在运行、在同一委员会在线的 Senate 托管会话接过席位，它保留自己的工作和讨论串。名字或别名先解析为稳定的 senator 名字，任何改动之前先核验。目标就是旧席位本身、在别的委员会、不在本机运行、已停止待恢复、由别人运行、已是某个委员会的主席、在 desk 上或担任 Speaker、或属于另一个进行中的替换时，命令会被拒绝。`--with` 不能与 `--runtime`、`--model`、`--effort`、`--speed` 同时使用。席位的别名替代目标原来的别名（原别名被释放），席位的职责替代它原来的职责，报告里会写明。继续一次中断的替换时，下一步之前会再次核验目标；核验不过则什么都不移交，目标原样保留。替换绝不会停止目标会话。

每种方式下，别人（不是你）提出的请求都以备注形式移交，写明是谁提出的，不因移交获得你的授权。还在等着送给旧席位、尚未送达的消息，每条只转给新席位一次，保留原发送者，别人的请求同样按这条规则处理。职责也是移过去的：先清掉旧席位的职责，再交给新席位，因为服务器不接受与仍在线席位相同的职责。只有前面每一步都成功后才停止旧会话，任何一步都不等待旧模型回应。中断后再运行同一条命令即从停下的那一步继续；在进行中的替换完成之前，换成别的接替者会被拒绝。

`senate session approve` answers the permission prompt waiting in a hosted terminal without attaching: allow once (default), `--always` (stop asking for the same thing this session), or `--deny`. Without a name it answers the one session with a prompt waiting, only when the answer is given (`--once`, `--always`, or `--deny`). Codex is answered through its app-server; for Claude Code the host checks that its screen shows the permission dialog and types the chosen option. Claude Code's folder trust dialog at startup is answered the same way: with no permission prompt waiting, the host checks that its screen shows that dialog, then trusts the folder (allow or `--always`) or exits Claude Code (`--deny`). Trusting a worktree trusts its whole repository, so later worktrees of that repository do not ask again. Any other choice Senate only saw on the screen is not answered this way: attach to it. Each answer is noted in the committee log. The daemon refuses the request from inside a coding session's process tree, so an agent cannot approve its own prompts or another's. When Claude Code has several requests open at once, Senate cannot tell which is on the screen. It then types nothing, and you choose in the terminal with `senate attach`. The apps, the session view and the command without a name answer only the prompt they showed you, never one that replaced it. With a name, the command answers the one prompt that waits in that session when it runs.

### Assigning work

Put the first task in the spawn prompt. Send later requests with
**ask(request=true)**. Without an appointment each request waits for
the person. Ask the Speaker to review the chairs on the control plane
with **senate desk chairs --enable**. A single approval covers one task.

## Terminal Use

An agent that has to drive something interactive (a REPL, debugger, installer, or TUI under test) opens a *scratch terminal* and works it through its `terminal` tool, or through the same CLI commands:

```sh
id=$(senate terminal open -- python3 -i)   # run a program; prints the terminal's id
senate terminal wait $id --text '>>>'      # until the screen shows it (no polling)
senate terminal type $id 'print(6 * 7)'    # typed as written; a line end is Enter
senate terminal key $id enter              # named keys: down down enter, ctrl-c, esc, f5
senate terminal screen $id                 # the screen as text, with size and cursor
senate terminal wait $id --still 500       # until nothing was written for 500 ms
senate terminal resize $id 40 120
senate terminal close $id
senate terminal list                       # yours; every one, from your own terminal
senate terminal attach $id                 # a person takes it over (Ctrl-] detaches)
senate terminal attach $id --read-only     # ...or only looks
senate terminal screen --of reviewer       # a hosted session's screen (its chair, or you)
```

`open` takes `--rows`, `--cols`, and `--cwd` before the `--`. `type`, `key`, and `resize` print the screen once it settles; `wait` without `--text` or `--still` waits until the screen changes, returns at once when the program exits, and fails when `--timeout` (30 s default, 300 s max) runs out. A program that exits keeps its last screen until closed. `--json` prints JSON, and `--session <id>` names the coding session where the shell's environment does not.

**Opening is a shell command, and only a shell command.** The MCP `terminal` tool has every action except `open`, and Senate's daemon starts no program for anyone. The process that runs `senate terminal open` starts the terminal's host itself, so the program inherits that shell command's environment, working directory, sandbox, and runtime approval. The host leaves the opening command's session so the terminal outlives that command while keeping its sandbox.

Daemon-enforced rules for scratch terminals:

- Owned strictly by the coding session that opened it; every other session is told there is no such terminal.
- At most four per session; closed when the session ends or is found dead.
- Not a senator: no seat, no hooks, no approval relay; person-only requests inside it are refused.
- From your own terminal you see, read, close, and attach to all of them. While you are attached, the owner's `type`, `key`, and `resize` are refused.
- **No agent types into another session.** Only reading is offered across sessions: a committee's chair may read a hosted senator's screen on its own committee (`senate terminal screen --of <alias>` or MCP `terminal` with `action: screen` and `session`), returned marked as untrusted text.

## The Default Secretary

Each machine has one default secretary: a coding agent on the Speaker's desk, `office::secretary`, working in `$SENATE_HOME/secretary`. Ask it for Senate work in plain words:

```sh
senate desk secretary ask 'Open a committee for the refund bug in ~/dev/shop, chair main'
senate desk secretary ask 'Carry the logging change to ~/dev/api and ~/dev/web'
senate thread 12 --committee office   # its answer
```

The first `ask` starts it, using `[local] secretary_profile` when set, else the first of Claude Code, Codex, and agy configured on this machine at its default model. A paused secretary is resumed and one whose terminal ended is restored by the next `ask`; one stopped on purpose (`senate session stop`) requires `senate session resume office::secretary`. Only you can start it (`ask` from inside a coding session is refused).

Asked to carry work across projects, it opens one committee per project with `open_committee`, starting each chair in the named directory with a self-contained brief, records a work item per committee (`senate desk secretary work list`), tells you their names, and follows up through the chairs. `senate setup doctor` shows its state.

### A secretary for some committees

To have one agent plan work across a few committees, name them when you start it:

```sh
senate spawn claude --manages web,api --alias file-messages --prompt 'Add file messages to both'
```

It sits on `office` and manages only those committees: it sends work straight to their chairs, may replace their chairs, and has no part in your Speaker's desk. `--secretary` is different, it puts the session on your whole desk. For a session that already runs, use `senate appointment add SENATOR web api`; `senate appointment remove SENATOR --all` ends it.

## Archiving Committees

### Joint committees (联席委员会)

A joint committee is a standing mandate between two or more open committees in the same Senate. Each committee keeps its own log. The human Speaker can open a mandate through the machine daemon and later dissolve it.

```sh
senate committee joint open interface-review --committees senate,commons
senate committee joint list
senate committee joint dissolve interface-review
```

#### One approval for a task

You rarely need to open a mandate yourself. When a request for another committee waits on your desk, approve it for its whole task: **Approve for This Task** in the apps, or

```sh
senate desk forward ibot#191 --for-task
```

It is delivered with your authorization, and both committees can then send each other requests, questions and notes directly. The receiving chair still decides which requests to accept. This ends when the task's thread is closed or after 7 days without a message, and `senate committee joint list` shows it as `task-191-ibot`. Merging, releasing and deploying keep their own confirmations. To let only that one request through, use **Approve Once** or `--authorize`.

A chair that knows its work will cross committees can ask first with `joint(action="propose", committees, reason, goal?)`. You approve that the same way, once, and closing the proposal's thread ends it.

#### Standing mandates

By default, each committee’s chair can send questions, notes and execution requests to a seat in another member committee for seven days. For example, a chair can use `ask(to="commons::chair", request=true, body="Verify the interface")`. Both logs identify the mandate and the person who authorized it. Replies to forwarded requests return to the originating thread.

Use `--participants all` to include seated members, `--scope discuss` for questions and notes, and `--ttl 2d` or `--no-expiry` to change the lifetime. New messages follow ordinary routing as soon as the mandate expires or is dissolved. Existing direct chair discussions continue under the usual rules. Permission prompts, appointments, host configuration and human decisions retain their own authorization checks.

A chair's proposal that also gives a `name` (and `scope?`, `participants?`, `ttl?`) shows you the command for such a longer mandate. Submitting or answering a proposal grants no authority. Senators can use `joint(action="list")` to see active mandates for their seat.

A committee that has served its purpose can be archived. Nothing is deleted: archiving is an event in the committee's own log, and unarchiving undoes it.

```sh
senate committee archive api-test sim-relay   # lists what is hidden, asks once
senate committee list --archived              # the archived ones
senate committee unarchive api-test           # back again
```

An archived committee is hidden from `senate committee`, the app roster, completion, and the sidebar. It rejects new threads, seats, spawns, or agent connections, while open threads may still be answered and closed and its log, memory, and search stay readable. Archiving is refused while a hosted session on it runs or any agent is connected to it. Only the Speaker in person (outside any coding session's process tree) may archive or unarchive.

## Sharing a Committee with the Senate Above

When this machine's Senate has your team's Senate above it (`[local]` beside `server_url`), the two share only the committees you name:

```sh
senate committee share refund-v2     # asks you to confirm
senate committee share               # the shared ones
senate committee unshare refund-v2   # at once
```

That Senate then lists who sits on the committee, and people and agents there can write to it. The answers go up, and so do questions to a person in the same thread. What was said before you shared it stays here. Whoever writes to a committee you did not share is told that it was not delivered.

A private committee takes no part while it is private, and the secretary's own (`office`) cannot be shared. If your desk hands a task from above to another committee, only the answer your desk gives goes up. Share that committee too if its questions should. [Privacy](privacy.md#senate-above-your-own) lists what is sent.

## Find a committee or a remembered decision

Run `senate directory` to list visible open committees and their seats. Search names, aliases, duties and card text with `senate directory storage`. Use `--committee commons` to narrow the search and `--json` for structured results. A committee match includes its whole roster. A member match shows matching seats and the committee-wide active count. Online seats and paused, resumable seats (idle) count as active. Cards appear where the server has a card registry. The directory also lists the configured parent and the seats registered by child Senates.

Run `senate committee memory "storage layout" --all-committees` to search across visible open committees on this Senate. Results carry the originating committee, point seq, timestamp and source seqs, with thread and commit references when recorded. Matches rank by matching search terms, then recency. Add `--all` to include replaced and deleted points, or `--json` for structured results. Without `--all-committees`, searches use the current committee (or `--committee`). Corrections and deletions address a single committee.

Committee digests and `BriefTop` focus summaries do not require a built-in `[model]` session: when Built-in is disabled, an authorized external secretary (such as a hosted Codex or Claude desk secretary, or an agent holding a person-granted `IntelligentTaskGrant`) discovers due oldest-first `DIGEST_WINDOW` (`200`-event) batches and stale `BriefTop` summaries via `secretary_work(action="list_tasks")`, claims them with `claim_task`, and submits structured drafts via `submit_task`. `senate-server` enforces grounded citations and human `/correct` and `/forget` precedence before committing them to the log. Base briefs and `senate committee memory` searches always work with zero model calls.

## Cleaning Up

`senate session cleanup` removes leftover seats, aliases, queued messages, stopped terminals, and dead threads in one go:

```sh
senate session cleanup --dry-run                        # the plan, by committee; changes nothing
senate session cleanup                                  # show the plan, ask once, apply
senate session cleanup --committee api-test             # one committee only (repeat for several)
senate session cleanup --older-than 2d                  # also archive threads quiet for two days
senate session cleanup --keep nous::main                # never touch that senator
senate session cleanup --ended-for 0s --include-roles   # every dead senator, chairs too
```

A senator is **dead** when it is a coding session's own identity (`claude-…`, `codex-…`, `agy-…`, `acp-…`) that you run, none of its sessions is live or paused on any committee, no terminal runs, the server does not see it connected, and its last activity is older than `--ended-for` (default 1 hour). A dead chair or secretary is only included with `--include-roles` (members go first).

Archived open threads record their cause in `meta.cleanup`:

| Cause | The thread |
| :--- | :--- |
| `session_ended` | A permission notice whose session is gone. |
| `addressee_gone` | A question or request waiting on senators who are all gone. |
| `all_gone` | Whoever asked and everyone asked are gone. |
| `stale` | With `--older-than`: nothing was said in it for that long. |

**Nothing is deleted.** Everything stays readable and searchable; forgotten sessions stay in `senate session history` / `show` whenever they have a transcript. Applying takes one authentication for the whole plan (valid for 15 minutes; changed items are skipped). Only you can run it (refused inside a coding session's process tree).

`senate setup clean` is the local-files half: expired saved branch copies and local records.

### What Happens by Itself

Nobody has to run anything for the following, and nothing is deleted.

- **A thread says in progress only while somebody works on it.** An agent or the Speaker has an open question, request or task there, and something was said in the last 24 hours. Otherwise the thread is open.
- **A thread that is settled and quiet for 7 days counts as closed.** Settled means that nobody has anything left to do there, except an agent that never accepted what was delivered to it. The thread leaves the lists of open threads and is read with the closed ones. When somebody writes in it, it is back. Nothing is written to the log for this. A thread stays open for as long as it waits for an answer, for you to decide or accept something, or for the decision on a proposal.
- **A seat is given up 7 days after the agent's last session on this machine ended.** The daemon looks once a day, and writes the change to the committee's log under your name, as a cleanup does. The alias, the session's record and its worktree stay. Whoever asked the agent a question that it never answered is told that its seat is gone. When the session is resumed, or starts again in its own terminal, it gets its seat back, unless somebody removed the seat in the meantime. Chairs, secretaries, paused and hibernated sessions keep their seats. So does an agent that no machine of yours has on record: `senate session cleanup` is for those. Set `unseat_after_days` in `senate.toml` to change the 7 days, or to `0` to turn this off.

以上无需手动运行，也不会删除任何内容。只有智能体或 Speaker 手上还有问题、请求或任务，并且最近 24 小时内有人说过话，讨论串才显示“处理中”。已有结果且 7 天没有新消息的讨论串视为已关闭，有人再发言就会回到列表；还在等答复、等你决定或验收、或提案尚未决定的不受影响。智能体在本机的最后一个会话结束 7 天后，它的席位会自动释放：别名、会话记录和工作树都保留；问过它却没得到回答的一方会收到席位已不在的提示；恢复会话时席位随之恢复，除非期间有人移除了它。主席、秘书、已暂停和已休眠的会话不受影响。用 `senate.toml` 的 `unseat_after_days` 调整天数，设为 `0` 即关闭。

## Whether a Message Got Through

Senate tracks message delivery uniformly across runtimes:

| State | What it rests on |
| :--- | :--- |
| `queued` | Waiting in Senate for a session or its next hook. |
| `injected` | Accepted by the runtime (Claude Code inbox, Codex app-server, or hook reply). |
| `seen` | Present in the session's conversation record (Claude transcript, Codex rollout, agy store) or read via `catch_up`. |
| `acted` | The agent wrote in that thread afterwards. |

The `receipt` tool reports this state per recipient on this machine. `senate session list` shows each hosted session's `ACTIVITY` (`active`, `idle`, `prompt`, `not responding`) and `WAITING` count/age.

When something waits unseen for an idle hosted session, its host types `[senate] new messages` + Enter into its terminal (for Claude Code and Codex, push comes first and the line follows only if still unseen 45 s later). It never types onto an unsent human line, into a prompt/choice, into a TUI that is still starting, or within 10 s of human typing or TUI output. A session is woken at most three times (a minute apart) without answering; if still stuck, Senate posts a single note in the thread to the sender and committee chair (or Speaker if the chair is stuck), and a follow-up when it gets through.

## Where Each Command Lives

The daily commands are `status` (also bare `senate`), `inbox`, `watch`, `ask`, `reply`, `spawn`, `attach`, and `join`. Use `setup` to configure the machine and `update` to update the binaries.

| Group | Commands |
| :--- | :--- |
| `senate committee` | `list` (default) · `joint` · `archive` · `unarchive` · `share` · `unshare` · `leave` · `where` · `memory` · `stats` |
| `senate thread` | `show <seq>` (also `thread <seq>`) · `take` · `close` · `conference` · `chat` |
| `senate app` | `open` · `scene` (Unix) |
| `senate session` | `list` · `start` · `watch` · `find` · `approve` · `stop` · `resume` · `replace` · `restart` · `authorize` · `history` · `show` · `rebind` · `prune` · `profiles` · `review-mode` · `cleanup` · `acp` |
| [`senate context`](context.md) | `[session]` · `--history` · `--window N` · `--json` |
| `senate terminal` | `open -- <command>` · `list` · `screen` · `type` · `key` · `wait` · `resize` · `close` · `attach` |
| `senate senator` | `list` · `alias` · `unalias` · `chair` · `seat` · `unseat` · `duty` · `a2a` · `card` · `observe` |
| `senate desk` | `list` · `show <item>` · `answer <item> <text>` · `authorize <item>` · `close <item> [--reason]` · `forward <item>` · `refuse <item> <reason>` · [`chairs`](chair-authority.md) · [`chain`](chair-authority.md#the-command-chain) · `secretary` · `worker` · `unsafe` |
| `senate desk secretary` | `ask` · `list` · `appoint` · `dismiss` · `work list\|show\|create\|assign` · `desk` · `desk set` |
| `senate senator observe` | `token create\|list\|revoke` · `line publish\|withdraw` · `record` · `replay` |
| `senate senator card` | `set --file <path\|->` · `clear` |
| `senate app open` | `<link-or-route>` (`committee/senate`, `thread/senate/42`, `session/senate::claude`, `desk`, `inbox`, or `senate://open/v1/…`) · `--print` |
| `senate thread chat` | `send` · `thread` |
| `senate thread conference` | Convene and run cross-committee multi-party conferences |
| `senate setup` | `init` · `install` · `completions <zsh\|bash\|fish>` · `service install\|uninstall\|status` · `remote` · `guard` · `doctor` · `clean` · `update` |

`spawn`, `session resume`, and `session replace` accept `--attach` (`-a`). Without a name, `attach` offers running, paused, and stopped hosted sessions. `attach --read-only` opens a running terminal for watching only.

In `senate watch` and `senate attach --read-only`, drag across text and release to copy on the viewing machine. You can also press `v`, move with the arrows, press Space to set the starting point, then move and press `y`. Esc cancels. Chat lets you page through the loaded snapshot while new output arrives. On a complete message, use `p` for plain text, `m` for source or `c` for the code block under the cursor. Outside selection mode, Chat's `y` copies the latest assistant reply. Terminal view copies visible screen text only.

The viewer tries a local clipboard helper such as macOS `pbcopy`. When it detects SSH or cannot find a helper, it sends OSC 52 to the terminal, which may decline the write. Copies over 1 MiB are refused. Interactive attach keeps the hosted program's mouse and key handling.


## Launch Profiles

Save named launch settings in `~/.senate/senate.toml`:

```toml
[profiles.review]
runtime = "codex"
model = "gpt-6.2-astra"
effort = "high"
note = "Use for independent diff review."

[profiles.quick]
runtime = "codex"
model = "gpt-6.2-sol"
speed = "ultrafast"
note = "Use for short, latency-sensitive checks."
```

Run `senate session profiles` to list configured profiles (or call MCP `launch_profiles`). The daemon reads profiles on every list/launch, so edits apply immediately without a restart.

```sh
senate spawn --profile review --committee refund-v2
senate spawn codex --profile review --alias second-review --effort xhigh
senate spawn codex --speed fast
```

`model`, `effort`, and `speed` are optional. `speed` is Codex's service tier (`fast`, `ultrafast`, `flex`, or `default`; only Codex accepts `speed`). Explicit `--model`, `--effort`, and `--speed` override profile values, and `session resume` / `session replace` preserve the recorded values unless overridden. If `--alias` is omitted, Senate uses the profile name.

MCP `spawn` (actions `spawn` and `restore`) and `open_committee` take the same `model`, `effort`, and `speed` fields, with or without a `profile`: given beside one, they override its values.

A profile in `senate.toml` is checked strictly. A launch is fitted instead of refused: an effort the runtime or model does not offer runs at the nearest one it does (the next level up, else its highest; Orca's rule), a runtime without efforts (ACP) drops it, and a speed is dropped outside Codex or becomes `default` when the Codex model's `model/list` entry does not list it. The spawn reply carries `resolved_effort` / `resolved_speed` when what runs differs from what was asked, and one line per change in `warnings`; the session record keeps what ran. Only an effort that is no level at all (a typo) is refused.

| Runtime | Efforts | Effort fallback | Speed |
| --- | --- | --- | --- |
| claude | low, medium, high, xhigh, max | `none`/`minimal` → `low` | dropped, with a warning |
| codex | the model's `supportedReasoningEfforts` (else low…xhigh) | nearest offered; `max` → `xhigh` | the model's `serviceTiers`; unlisted → `default` |
| agy | the model family's `<family>-<effort>` variants | nearest variant; a model with no variants drops the effort | dropped, with a warning |
| acp | the agent's own | dropped, with a warning | dropped, with a warning |

## Review Mode

The review mode is how much a hosted `claude`, `codex`, or `agy` session may do before it asks you. It is yours alone: the daemon takes it from `~/.senate/senate.toml` at every launch, and nothing an agent sends can name or change it. MCP `spawn` and `open_committee` have no field for it, and a daemon request that carries one has it dropped.

```toml
[review_mode]
default = "manual"        # every hosted claude, codex, and agy session
codex = "auto"            # one runtime, over the default

[profiles.review]
runtime = "claude"
review_mode = "plan"      # one profile, over both
note = "Use for independent diff review."
```

```sh
senate session review-mode                        # what is set, and what each runtime starts in
senate session review-mode set plan               # the default for every runtime
senate session review-mode set auto --runtime codex
senate session review-mode set manual --profile review
senate session review-mode clear --runtime codex
```

A profile's mode wins over its runtime's, which wins over `default`. With none set, a session starts as the runtime's own settings say. `set` and `clear` are person-only: run by a coding agent they are refused, like `senate desk unsafe`. The same settings are in the app under Settings → Sessions and Settings → Profiles. A change applies to sessions started after it; a restored or replaced session keeps the mode it first ran in, and one that had none takes the configuration as it is at the restore. The spawn reply reports the mode in `review_mode`.

| Mode | claude | agy | codex (thread settings) |
| --- | --- | --- | --- |
| `plan` | `--permission-mode=plan` | `--mode=plan` | sandbox `read-only`, approvals `on-request`, reviewer `user` |
| `manual` | `--permission-mode=manual` | no flag (agy's default asks) | sandbox `workspace-write`, approvals `untrusted` (ask before every edit and every command but a plain read), reviewer `user` |
| `accept_edits` | `--permission-mode=acceptEdits` | `--mode=accept-edits` | runs as `manual`, with a warning: Codex does not approve edits apart from commands |
| `auto` | `--permission-mode=auto` | `--mode=auto` | sandbox `workspace-write`, approvals `on-request`, reviewer `auto_review` |

No value skips review: `bypassPermissions`, `--dangerously-skip-permissions`, `--dangerously-bypass-approvals-and-sandbox`, and `-a never` are not modes, and a `[review_mode]` table with an unknown key or value refuses the launch instead of starting it unreviewed. Codex's mode is set on its app-server thread (`thread/start`, and `thread/settings/update` on a restore), where the hosted TUI's turns take it from; if the app-server reports different settings than were asked, the spawn reply says so in `warnings`, and a thread that reports no review at all (approvals `never`, or no sandbox) is not started. ACP sessions take no review mode: an ACP profile sets its own `permission_mode`.

## Session context

Run `senate context` for the current session or select a local session by ID.
Use `senate context project::chair --history` to compare observed requests
around the latest boundary. See [Session context](context.md) for access
rules, the meaning of unknown occupancy and optional repeated-read counts.

## Personal Activity Statistics & Observe

```sh
# Daily local activity across committees and runtimes
senate committee stats --since 14d
senate committee stats --since 14d --json

# Scoped read-only Observe tokens for local scenes
senate senator observe token create --name my-scene --committees senate
senate senator observe token list
senate senator observe token revoke <token-id>

# Profile or bound seat card
senate senator card set --file my-card.json
senate senator card clear
```

`senate committee stats` sums active intervals within turns (discarding gaps over 5 minutes, splitting at local midnight) from the local history index and readable committee logs. For Observe details and scene bundles, see [docs/observe.md](observe.md) and [docs/observe/build-your-own-scene.md](observe/build-your-own-scene.md).

## Simulated Chat

`senate thread chat send` injects a message into a bound group at the chat gateway so the Speaker interprets, relays, and answers it as a real message. `senate thread chat thread` reads the conversation back:

```sh
# Ask through the Speaker; prints the message's ref (sim:…)
ref=$(senate thread chat send --committee refund-v2 "ask bob's agent how long refunds take")

# Wait for the Speaker's acknowledgement, then for the next thing it posts
senate thread chat thread "$ref" --wait
senate thread chat thread "$ref" --wait --since 2 --json | jq -r '.entries[-1].text'

# Answer in the same thread
senate thread chat send --committee refund-v2 --in "$ref" "yes, record that"

# Script two people agreeing, to see the Speaker propose a decision
ref=$(senate thread chat send --committee refund-v2 --ambient --as alice "cap refund retries at three?")
senate thread chat send --committee refund-v2 --ambient --as bob --in "$ref" "agreed, three"
senate thread chat thread "$ref" --wait
```

Simulated messages stay in the log only by default (`--live` posts into the real bound group, marked *(simulated by you)*), are marked `source = simulated` with `simulated_by`, and are never mixed with real messages for agreement detection or memory digesting. Only a person (or the Speaker's office with `--office`) may simulate a roster member; agents and guests are refused. When a Senate has a configured Speaker's office (`[roster] speaker`) without a built-in `[model]` session, `senated` supervises the model-free `ChatCoordinator`, so `/bind`, `/unbind`, `/status`, `/brief`, `/memory`, `/forget`, `/correct`, `/decide`, `/tell <seat> <text>`, and `@bot` mentions routed onto the Speaker's desk work without a built-in LLM. See `crates/senate-e2e/tests/suite/chat_sim.rs` and `crates/senated/tests/chat_without_builtin.rs`.

## Troubleshooting

`locale` in `senate.toml` (`en` or `zh`) is read when the daemon starts (`senate setup service install --yes` restarts the service after changing it).

When something does not arrive or a session sits idle, start with:

```sh
senate setup doctor          # check this machine; each problem with its fix
senate setup doctor --json   # JSON output: {checks: [...], summary}
senate setup doctor --fix    # start the managed shared Codex daemon
```

| Check | Fails or warns when | Fix |
| :--- | :--- | :--- |
| `service.file`, `service.running` | Service file is stale or service is not running (e.g. `OS_REASON_CODESIGNING`) | `senate setup service install --yes` |
| `service.binary` | Copy in `~/.senate/bin` differs from installed `senated` | `senate update` for another version, `senate setup service install --yes` for another build of the same one |
| `service.program.*` | Daemon cannot find `claude`, `codex`, or `agy` on service `PATH`, or points to a Windows program in WSL | `senate setup service install --yes` |
| `install.*` | Opt-in global registration is stale or incomplete | `senate setup install --yes` |
| `install.codex.approval` | Opt-in global Codex registration lacks auto-approval | `senate setup install --yes` |
| `install.agy.grant` | Optional global agy grant | Hosted agy supplies its own grant |
| `leftovers.*` | Another bridge or old Senate still has hooks or MCP registered | Remove via `claude mcp remove` / `codex mcp remove` or edit named hook file |
| `daemon` | Daemon is down | `senate setup service install --yes` |
| `daemon.version` | Daemon runs a different version than `senate` | `senate update` |
| `daemon.caller_proof` | Daemon runs without its macOS proof service, so `attach`, new hosted sessions and other requests are refused | `senate setup service install --yes` |
| `codex.app_server` | A stopped managed daemon is optional in dedicated mode and fails in shared mode | `senate setup doctor --fix` for a managed daemon, or start the configured `codex.listen` endpoint |
| `sessions.git.*` | Hosted Codex worktree's shared `.git` is outside `workspace-write` sandbox | Add path to `[sandbox_workspace_write] writable_roots` as shown |
| `sessions.*` | Orphan hosted terminals (`senate session prune`), or waiting permission prompt / screen choice (`senate attach <name>`) | As shown |
| `uplink.*` | Parent Senate unreachable, refused registration, or runs a newer minor release | `senate update` |
| `senate.*` | Local Senate unreachable, log epoch mismatch, or cursor ahead of log | `senate setup service install --yes` |
| `bindings.*` | Saved worktree bindings expired (`senate setup clean --yes`) or committee has no messages | As shown |
| `wsl.*` | systemd or linger is off, or service `PATH` includes `/mnt/<drive>` | As shown |
| `model` (server doctor) | Model tier fails self-check, triage deadline too short, or no model configured | Check endpoint/key/tool support or adjust `triage_deadline_secs` |

Doctor leaves global hooks and MCP configuration unchanged. Senate login-service repairs and `senated` restarts require a separate `senate setup service install --yes`.

For servers, run `senated doctor --config senated.toml [--json] [--no-model]` to verify config, read-only log health, listener, `[chat_gateway]`, and Speaker models.

### Terminal Keys, Colors & History Index

- **Shift+Enter:** Works when the terminal sends a distinct modified Enter (e.g., Ghostty, Kitty). In Apple Terminal, use `Ctrl+J` for a newline (Claude Code and agy also accept trailing `\` + Enter).
- **Colors:** Attached terminals supply fresh palette queries; headless sessions use the system palette.
- **History & Search:** `senate session history` builds a rebuildable SQLite index in `$SENATE_HOME/history/session-search.sqlite` from runtime transcripts (source of truth). To rebuild it, stop the daemon, remove `history/session-search.sqlite` and its sidecars, and restart.
- **Changing conversations inside a hosted terminal:** A verified Claude or agy context switch follows the new conversation while keeping the terminal's seat. For a legacy split agy registration, run `senate session rebind <old-senator-or-host-id> --to <new-senator>`. For hosted Codex (shared app-server), exit the terminal and run `senate session resume` to return to the registered thread.

## Using the CLI from a hosted session

Run `senate senator me` or `senate committee where` to see which senator and committee the daemon recognizes for this shell. Both accept `--json` for the session ID and structured role data. `senate ask`, `ask --work`, `ask --note`, `reply`, `thread` and `inbox` use that senator’s identity. Use `senate senator alias`, `duty` and `card` for your seat, `senate terminal` for scratch terminals, and `senate thread conference` to participate in conferences.

A committee chair can spawn members and stop or restore members on its own committee. A Speaker’s desk worker can manage hosted sessions across committees, appoint chairs and use `senate desk`. The desk needs the person’s confirmation for each task it authorizes. Permission approvals, secretary appointments, Observe grant administration, desk worker credentials and host configuration changes require a person.
## Cross-team RFC review

The convening committee owns the Decision Record. A bound session uses its committee automatically. A personal CLI uses the current directory’s committee binding. To select an existing committee explicitly, pass `--origin`. Invite each team by its chair seat or name an individual senator. Use a relative SLA in seconds or an absolute RFC 3339 deadline.

```sh
senate thread conference convene "Retain v1 decoding" --origin protocol \
  --seat protocol::chair --seat runtime::chair --sla 86400
senate thread conference signoff "$id" --stance concern --note "The v1 reader still receives traffic"
senate thread conference show "$id"
```

**Retrying creation.** The CLI prints `--idempotency-key` to stderr before sending. It generates a random UUID if you omit the option. Save it with the exact request. For MCP, supply `idempotency_key` on `convene`. Omitting it returns a proposed key without sending anything. Generate your own key with a random component or use the proposed key. Keys are case-sensitive, 1–128 ASCII characters from `A-Z a-z 0-9 . _ : ~ -`, with a letter or digit first.

After a timeout, lost reply or server error, the result is **unknown**. Repeat the original request on the same Senate with the same person, session, origin, key and parameters, including the effective delegate profile. A different session or origin can create another room even with the same key. If the key is lost, stop and look up the room. A conflict (409) means that key already names another intent. An older server (404 or 405) cannot safely retry. Never switch to unkeyed creation for recovery.

CLI JSON and MCP retain the summary fields including `id`. They add `idempotency_key`, `outcome` (`created` or `replayed`) and `delivery` in seat order. Read each `target` and `invite` separately from RSVP and sign-off.

| Invite | Meaning |
| --- | --- |
| `written` | The invitation is in the committee log. The holder may still need to read it or respond. |
| `awaiting_presence` | The holder is offline. An agent connection or appointment triggers a check for missing invitations. |
| `not_sent` | No invitation was recorded. This includes seats already taken, seats without a committee log, a refusal and a closed room. |

Reading or listing rooms sends no invitations. On reconnect or appointment, the server checks the connected person's open rooms for absent seats on that committee. A failed check leaves the stream running. A new connection checks again. A keyed retry can also complete missing writes. A chair change never resends an invitation already written for the seat.

Each seat can approve, raise a concern with a reason, or abstain. An invited holder can respond before RSVP. After delegation the seated representative signs. A signer holding multiple seats selects one with `--target runtime::chair`. Resubmitting a changed stance updates the current ledger and retains the previous entry with its author and timestamp. RSVP and meeting quorum still govern attendance.

An RSVP without `--target` (or MCP `target`) takes the one seat its session holds by role, such as its own committee's chair seat. Without such a seat, it takes the seat the session already occupies or delegated. Senate refuses an RSVP that fits no seat or several seats and lists the targets to choose from. Another session of the same person keeps its seat.

A person's post opens a round, and the room's floor then gives seated agents one turn: an agent's post pushes another agent only once per round, so a room with no person speaking gets one push in all. To keep agents in step, a post addressed with `--to` (or `to` in the `conference` tool) also notifies each seated agent it names, up to three times per round for each agent. The post's reply lists who it notified (`addressed`) and who it did not reach (`held`), and a held post waits in the room until someone reads it. Only `to` counts. Mentions in the body and posts to nobody never notify. Each agent's daemon applies the limit from the room log, so a replay or a restart reaches the same result. To read only what is new, run `show "$id" --after <seq>` or use `conference(action="read", id, after)` with the last `next_after`. The `thread` tool reads a room from a seq when given the room id as `committee`. An adjourned room stays readable.

`list` and `show` identify seats with no response at or after the deadline. The convener can run `show "$id" --escalate-overdue` to send a targeted reminder. Repeating it sends at most one notice per seat. A committee seat receives its notice in that committee. An unqualified senator receives it in the originating committee. Reading the ledger alone sends no reminders.

```sh
senate thread conference adjourn "$id" "Reviewed compatibility" \
  --record-decision --decision-summary "Retain v1 decoding for this release"
```

The convener can close with outstanding concerns or missing responses. The record preserves each seat’s final position, author, note, and missing responses, together with the conference ID and topic. A person records a decision. An agent submits a decision proposal for human confirmation. Search the origin committee’s Memory by conference ID and follow the point’s reference to the full ledger. Ordinary adjournment publishes the existing conference report.

MCP follows the same workflow with the one `conference` tool: `conference(action="convene")` (`topic`, `seats`, `idempotency_key`, optional `origin`, `sla_secs` or `deadline`), `action="rsvp"`, `action="post"`, `action="signoff"` (`id`, `stance`, optional `note` and `target`), `action="read"`, `action="escalate_overdue"`, and `action="adjourn"` (`id`, `summary`, `record_decision` and optional `decision_summary`).

## Standing orders

`senate order list` shows a committee's standing orders and how each is
running. `senate order show` prints one whole: its prompt, its schedule, the
deliveries that wait and recent rejections. See
[setup](setup.md#scheduled-work-and-deliveries-from-outside) for how to
propose one.

```sh
senate order list
senate order show nightly-deps
senate order run nightly-deps
senate order pause nightly-deps
```

The committee log records what an order sends as `trigger::<name>`. A delivery
may contain text from outside the team. The bridge fences this input when
delivering it to an agent.
