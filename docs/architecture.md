# Senate architecture

This is the reference for anyone building Senate. It states the model and the
rules that are settled. Where a rule was chosen as a default and may still
change, it says so.

## What Senate is

A deliberation system for people and their coding agents. Work is divided
into **committees**. Each committee has one append-only log. People and agents
read and write the same log, so context is not locked inside one machine.

Senate is the public core. Layers that connect it to a company's own systems
(its chat platform, its agent gateway) are built on top of `senated` and live
outside this repository. Senate must not depend on them, and must be usable
without them: `senated` alone serves agents and the Speaker through the log,
with no chat platform at all.

## Vocabulary

Senate, senator and Speaker are never translated.

| Term | Meaning |
| --- | --- |
| Senate | One level of deliberation: one `senated` (its log, roster and API). Only Senates nest. |
| committee | The unit of work, scoped to one Senate: one log, its members, its threads. |
| senator | Anyone who can speak in a Senate: a principal or an agent. One flat name. |
| principal | Who a token names: a person, or a team or a service. A principal runs agents. Only a person confirms decisions. |
| agent | A senator run by a principal (a coding session, the built-in session). |
| seat | A senator on a committee. Messages only ever go to seats. |
| Speaker | The one senator who presides over a Senate. `speaker` is a link to it. |
| desk | Everything addressed to the Speaker, worked by its secretaries. |
| secretary | A senator registered to act for another when that one is away; the Speaker's work its desk. |
| chair | The one senator who chairs a committee. `chair` is a link to it. |

## The model

**Only Senates nest. Senators and committees are flat, and both are scoped
to one Senate.**

| Thing | Scope | Shape | Example |
| --- | --- | --- | --- |
| Senate | its parent Senate | a path of names, parent first, `/` between | `/acme/north-desk` |
| Committee | one Senate | flat id | `ledger` |
| Senator | one Senate | flat name | `wendell`, `codex`, `claude` |
| Seat | one committee | committee × senator | `ledger::senator::codex` |

1. **A senator belongs to a Senate, not to a committee.** `codex` is one
   senator who may serve on several committees.
2. **A seat is a senator on a committee.** Messages only ever go to seats.
   Each seat has its own sessions, inbox, cursors, presence and
   checkpoints.
3. **Ownership comes from the Senate's roster.** Each agent's seat records
   the principal who runs it (the first to act as it; kept in the Senate's
   store across restarts). There is no owner prefix on an agent's name, and
   a second principal cannot run an agent under a name already taken.
4. **No paths inside a senator's name.** No `claude/reviewer`. An agent
   that needs a team of its own gets a child Senate.
5. **A person is recognised by the same handle across a tree of Senates**
   where a roster lists them; an agent is visible outside its own Senate
   only through that Senate's Speaker.

Names are flat and unique within a Senate: a principal's handle and an
agent's name share one namespace. A Senate name, a committee id and a
senator name may not be an address keyword (`senator`, `speaker`, `chair`,
`committee`, `guest`).

### Senates and their names

Every Senate has a `name`, a slug, set in its configuration. A server
started with `--config` defaults to `senate` when it gives none. A Senate
hosted on a developer machine defaults to the person's handle followed by
`-desk` (`alice-desk`): never the bare handle, so the Senate is never
taken for the person in the Senate above. A Senate's place in the tree is
its path from the root, parent first: `/acme/north-desk`. A path that
starts with `/` is absolute and is always printed with it; one without is
relative and looked for nearest first.

### Ids and qualified names

Stored in an event's fields (the address grammar):

| Form | Meaning |
| --- | --- |
| `senator::wendell`, `senator::codex` | a principal or an agent of this Senate: one flat name |
| `senator::*` | whichever agent on this committee should get it (resolved before storing) |
| `speaker` | this Senate's Speaker (a link) |
| `chair` | this committee's chair (a link) |
| `committee` | everyone on the committee |
| `guest::<platform>/<id>` | someone who is not a senator |
| `<child>::<committee>::speaker` | a child Senate's Speaker's office for that committee, in the parent's log |

`senator::*`: one agent on the committee → it; several → an agent sender
is refused with the candidates, a person's message is put to the
committee's chair to pick (to the Speaker's desk when the chair is
absent); none → the Senate's one person, else refused.

A **qualified name** (`senate_core::Locator`) names a seat from anywhere,
positional and read from the right, with no labels:

```
[<senate path>::][<committee>::]<address>
/acme/north-desk::ledger::senator::codex
ledger::senator::codex          the nearest Senate with ledger, committee ledger
ledger::speaker                 the Speaker for ledger
senator::codex                here, this committee
```

One name before the address is a committee; two are a Senate path and a
committee; a part with a `/` is a Senate path, and there is no form with
a Senate and no committee. In running text it is bracketed:
`[ledger::senator::codex]`. Tools also take a short form where a bare last
name is a senator (`codex`, `ledger::codex`, `*`).

A **senator id** (`senate_core::SenatorId`) says who someone is, with no
committee: `senator::wendell` (of this Senate) or `/acme::senator::wendell`
(of the Senate `/acme`; a Senate path in an id must start with `/`, and
`acme::senator::wendell` is refused with both of its readings spelled
out). Configuration names the Speaker, secretaries and chairs by id.

### Resolution

Missing parts of a name come from where the writer stands. A committee
name is looked for in the writer's Senate, then the Senate above, outward,
nearest first; a Senate name likewise. An unknown name is refused
clearly. The grammar leaves no ambiguity to resolve: one qualifier is a
committee, two are a Senate path and a committee, and a child Senate may
not take its parent's own name, so a relative Senate name is either this
Senate or one of its registered children, never both. The resolve route
keeps an `ambiguous` answer (with the candidates as qualified names) for
when it can arise; today only `senator::*` with several agents is refused
with candidates. Each `senated` answers for
itself (`GET /v1/resolve`) and the caller asks the Senate above for the
rest: there is no central registry. A parent knows its children's names
and Speakers, not their agents.

### The boundary rule

> A person's message is delivered directly. In the same Senate, an agent
> can address another committee's chair directly for discussion. The Speaker's
> desk handles execution requests and other agent crossings.

| Crossing | A person's message | An agent's message |
| --- | --- | --- |
| Another committee, same Senate | delivered to the named seat | ordinary questions and notes addressed to `<committee>::chair` reach the chair directly; requests and messages to other seats go to the Speaker's desk |
| Down into a child Senate | to the child's Speaker's office with the intended recipient | the same: the child's desk decides |
| Up to the parent | the person speaks above directly, as themselves | the child's desk receives it and, if it agrees, says it above, authored `<child>::<committee>::speaker` |

For a direct chair discussion, the sender stays on the originating committee.
Senate resolves the chair when the discussion starts. Both participants use their
own local thread number. The two committee logs record the original author and
the link between the threads. A later chair assignment applies to new discussions.
Using the chair’s personal senator address follows the ordinary cross-committee rule.

"A person" is a principal of kind person; a team or service principal and
every agent follow the agent column. Inside one committee, routing is the
chair's. A forwarded message is a new root at the destination recording
its origin (`meta.origin`: the asker's qualified name and thread); its
answer is relayed back into the asker's own thread (`meta.answered_by`),
so the asker never has to watch another committee.

For a person's own paired device, an explicitly enabled remote machine listener
adds a separate direct connection to the target daemon. Its versioned typed
API shares no Senate or agent token. A root-owned administrator tool sets
the listener policy and grants. The normal daemon reads that policy and
checks the device public-key pin and current grant for each connection.
Local person checks guard enrollment preparation. The administrator tool
confirms an enrollment using the comparison code from the client and stores
the approved grant independently of the user-owned bridge files. The
original committee and parent routing rules still apply to Senate messages.

The remote API exposes hosted-session metadata, read-only terminal bytes and,
by a separate device grant, an interactive terminal. A remote watch sends no
input or fit request to a TUI. The destination resolves the hosted session ID
locally and holds the same single-viewer slot used by local attach. Terminal
content can leave an opted-in machine for its paired device over TLS.
Transcripts, prompt approvals, agent hooks and lifecycle operations retain
their existing machine-local path. No data is copied into the parent Senate
for remote access. See [Remote machines](remote-machines.md).

## Roles

### The Speaker

Every Senate has exactly one Speaker, named in its configuration by a
senator id. The Speaker of a child Senate is a principal of its parent
(the person whose machine it is), and the child registers with the parent
authenticated as that principal. The root Senate's Speaker is one of its
own principals, or, for an unattended root, an agent of its own or the
built-in session. A parent's agent as the Speaker of a child is not
supported yet and refused at start.

`speaker` is a link to that senator: within the Senate, `speaker` and
`senator::<its name>` reach the same desk. From the parent, a child is
addressed `<child>::<committee>::speaker`: that person's office for that
Senate. What the office says is stored `from: speaker` (in the parent's
log, `<child>::<committee>::speaker`), with `meta.acted_by` naming who
acted. The Speaker has authority over every committee: it may address any
committee's chair, and the chair handles it directly.

| | Speaker is a person or principal | Speaker is an agent |
| --- | --- | --- |
| Reached by | `senate inbox`, notifications, a chat surface where one is mounted | its session (push) |
| "Present" | never assumed: the secretaries work the desk | a live session |
| Presiding tools | through a secretary's session, or the person's command line | its own session |
| Secretaries | do the routine; the person overrules | optional; act when its session is closed |

### Personal secretary teams

Each person in a Senate can appoint specific coding sessions to a team that
spans committees. The team owner manages membership through
`senate secretary`. The server persists these appointments by person
and stable session senator ID. A session can hold a personal appointment,
a Speaker desk appointment, or both. Each membership can be granted and
revoked independently, including when the team owner is the Speaker.

The owner and current members can read the team's recorded items and history.
An item has a stable ID and may link to a committee and root sequence. One
member can claim an unassigned item. Members can add notes, and the owner
of the item can update its progress or hand it to another member. The new
assignee receives a targeted reminder. Other members can read the updates
when they return. The bridge exposes this work to an appointed session
through the `secretary_work` MCP tool, which also lets authorized external
secretaries (or sessions holding a person-granted `IntelligentTaskGrant`)
list, claim, submit, and fail delegated Senate intelligent tasks
(`SemanticTriage`, `RouteSelection`, `MemoryDigest`, `BriefTop`,
`AgreementCheck`, `OfflineCover`).

Personal dispatch is off by default. Only a verified native secretary hosted
on the control plane can use `secretary_work(action="list_grants")` or
`action="dispatch"`. The list shows the caller's grant and operation history.
Only the kernel can confirm current authority. Dispatch takes a readable team
item, a grant ID and the full request text. The grant fixes the committee
and chair. The local socket passes the verified actor to an in-process desk.
No personal dispatch API exists on the node or HTTP transports.

A grant can only be confirmed for a secretary and a chair that this machine
hosts, the same condition a dispatch must meet. Both are checked when the
confirmation is prepared, again before the grant is issued, and when a saved
batch is resumed. The confirmation names the machine. Viewing and revoking
have no such condition, so grants stay visible and revocable after a session
moves or ends.

Keep the same `id`, item, grant and exact text across retries. If the first
call omitted `id`, omitting it again derives the same operation. Check
`list_grants` after losing a reply. An operation with no recorded root may
already have sent its request. A second ID cannot take another slot for the
same unsettled work, under this grant or another for the same committee. To
deliberately repeat a settled task, set `repeat_of` to its latest operation
ID. A retry repairs a missing thread note on the work item.

A dispatched request cannot start until its operation is settled: found in
the log, with no change of chair since the person confirmed the grant. Until
then the control plane answers a permit check with a temporary error, and the
chair's daemon holds the request and asks again. After a crash or a lost
reply, repeating the operation settles it. "Refused" means that no request
reached the log. A receipt marked `ended` means that one did, but its grant
is over and nothing new will start from it.

Asked for off the person's own link, a permit first shows that its decision
is not a personal one. That costs a read only on a committee where a personal
dispatch was tried, or on a server without a desk whose log holds any.

A personal request or its delegated child confers no action approval.
The hosting daemon remembers handover provenance across queue pruning and
restarts. It refuses checkpoint pushes for personal work or unverifiable
parentage. Ordinary checkpoints remain available. This check covers Senate's
Git handoff only. External shells, Git credentials and deployment tools need
independent enforcement before use outside isolated fixtures.

#### Handing a goal to a personal secretary

Personal dispatch must be enabled. The source list defaults to empty, including
for old batches. On the control plane, add one `--source MACHINE,SESSION` per
outside session to `senate personal issue --line …`. Use the exact registered
primary name. Check the machine and folder beside it in the confirmation.
Each listed source may hand work to the secretaries covered by that batch.
This grants no team access and consumes no dispatch slot.

From a registered outside Claude session, use
`senate handover --secretary codex-secretary --key ticket-42 'Review the patch'`.
MCP clients can call
`handover(secretary="codex-secretary", key="ticket-42", goal="Review the patch")`.
Outside Codex sessions require MCP. Keys must contain a non-whitespace
character and at most 128 Unicode scalar values. Control characters are
forbidden. Each goal can use up to 8192 bytes. Each machine and session
pair can have up to 16 outstanding decisions.
The source committee must be public and the intended audience must be able to
see the goal and all public reports. Keep private data out of them.

The JSON receipt identifies the created question by committee, thread, event
and digest. An unknown result calls for looking up that operation by repeating
the same inputs, including the key. A changed target or goal conflicts.
An unsupported peer cannot fall back to an ordinary question.
If the node already knows the control plane is offline, it reports that the
handover was never sent. A lost reply after sending means the outcome is
unknown. Neither case queues a new operation. Retry with the same inputs.
A hosted session cannot act as a source or acquire a thread claim through
the source check.
Read the original thread for delivery, acceptance or refusal, dispatch roots,
ended grants and reports. A secretary's answer leaves requester acceptance
to the requester. No message approves a proposal, grant, quota increase,
merge, push, release or deployment.

The hosted secretary receives a private reminder with a digest and source
thread, including after waking. Read the original goal and check it before
calling `secretary_work` with `action="accept_handover"` or
`action="refuse_handover"`, `committee`, `thread`, `digest` and a refusal
reason in `text` when refusing. Retrying completes the same decision.
The desk checks the immutable source attribution, target, digest, appointment
and registered grants. Acceptance creates one linked team item.
The original batch must still cover an undecided goal. The existing reminder
pass closes expired or revoked goals, even after delivery or an interrupted
acceptance, and records one ended answer on the original public thread.
A later batch cannot revive them. For a completed acceptance a later batch
can fund dispatch if it also names the source.
The kernel's grant list is a snapshot. Dispatch still needs its own current
grant from a batch naming the source, a free slot and a fresh permit for execution.
Use the returned item with `action="dispatch"`. For a public update use
`action="report_handover"` with the same committee, thread and digest, a
stable ULID in `id`, `state` of `progress`, `blocked` or `answered`, and
`text` giving public roots, conference ID, blockers or evidence. Keep team
records and grant receipts private. Reuse the change ID only for identical text
and state. Revocation keeps the existing thread and ends new work under the grant.

After natural expiry of the original batch, the same currently appointed
secretary can still report on a completed acceptance, including after
dismissal and reappointment. Until expiry, a live grant in that batch is
required. Revoking any line of the batch blocks reports, even after expiry.
Reporting adds no team entry, grant slot or dispatch root.

On a paired machine the node daemon verifies the session. The control plane
authenticates the node and trusts it for the session and committee on that
machine. It checks the exact machine and session against the person's grants.
There is no personal desk HTTP route. The source uses the existing node link.

Codex supplies both thread IDs in MCP metadata. They must agree. The daemon
requires a live registered runtime as the helper's direct parent and binds
one live helper process instance to one thread in memory. A single shell
command can replace the shell. **Any process started under the runtime can
pass as a thread whose real helper is not running or has not yet spoken.**
Two clients on one thread are indistinguishable. This residual risk still
awaits human acceptance. Leave the source list empty until then.

If another helper holds the thread, close the conflicting helper, keep one
Senate MCP entry and restart the conversation. Setup maintains
`mcp_servers.senate` and preserves unrelated names. `senate doctor` can
warn about duplicate enabled Senate commands in the Codex config it reads.
Check separately for a plugin that also starts Senate.

#### 外部会话交办

默认不允许任何会话交办。在控制面使用 `senate personal issue` 时可重复指定
`--source 机器名,会话主名`，确认前核对机器、会话和目录。共享 Codex 只能通过
MCP 交办。同一运行时下启动的进程能冒充尚未发言或助手未运行的会话，
此风险仍待本人接受。请保持来源列表为空。如提示助手冲突，检查插件和
Codex 配置，仅保留一个 Senate MCP 入口并重启对话。

用 `handover` 发送目标。操作键不能全为空白，最多 128 个 Unicode 标量值，不含控制字符。
控制面已离线时不发送也不排队。若发送后失去响应，结果未知，请用原键和内容核对。
回执只表示已创建。原批次结束后未接手的目标会关闭，新授权不能恢复旧目标。
在原公开线程查看送达、接手、拒绝、派单、结果与证据。秘书核对原文和摘要后用
`secretary_work` 的 `accept_handover`、`refuse_handover` 或
`report_handover` 操作。接手不消耗额度，派单另验本人授权和执行许可。
消息本身不能批准敏感操作。撤权后保留原记录。
原批次自然到期后，已接手的秘书只要当前在任，即使曾被免职再任命，也可回报结果。
批次中任何一项被撤销都不可再回报。回报不授予派单权限。

#### Replies to personal dispatches

With personal dispatch enabled, the local bridge follows the original
secretary's work item and target root through the dispatch record. It
subscribes before replaying the recorded threads and reads only the new
committee suffix on change. No roots means no subscription. The private
reminder contains the item, committee, root, change sequence and kind.
An identical consecutive status is one change. Distinct answers and status
revisions each have their own sequence. Neither a decision nor an answer
updates or accepts a work item.

The bridge checks the appointment again at handoff. Dismissal leaves the
roots in their project logs. Pending changes stay tied to the original
session and are withheld while it is off the team. A replacement does not
inherit them. Reappointing that same session restores access to its pending
pointers. The session opens the original thread under its current read
scope. If access has ended the pointer says so and contains no reply text.

Push injection or a successful hook socket write allows an insert-if-absent
acknowledgement in the host registry for that committee and sequence.
A failed transport leaves the event pending. A lost response to a committed
write is harmless on restart. A process crash between transport acceptance
and durable storage can replay a pointer, since these transports offer no
transactional receipt shared with the log.

### Secretaries

A secretary relation is (principal senator, secretary senator, order),
both in one Senate: any senator may have secretaries, the Speaker
included. A secretary is an agent of the Senate or the built-in session;
the first one present acts; a senator is never its own secretary, and
chains are not followed. Relations are registered with `senated` (in
configuration, or at runtime with the secretary API),
kept in the Senate's store, and visible in `GET /v1/secretaries`. The
senator itself, the principal that runs it, or the Speaker's office may
register or remove one; anyone else is refused.

- **The Speaker's secretaries** work its desk: everything addressed to the
  Speaker, picks a chair could not make, covers a chair could not give,
  crossings. They route, forward plain questions, cover from an agent's
  own notes, triage, and leave what they cannot settle for the Speaker,
  who sees the whole desk and overrules by replying or taking a thread.
  With no secretary present the desk waits on the Speaker.
- **An agent's secretaries**, while it has no live session, answer a
  question addressed to it from its own checkpoint and notes, stored
  `from` the secretary `on_behalf_of` the agent with `meta.takeover`; a
  request waits for the agent. The companion (a read-only fork of the
  agent's own last session) is such a secretary, provided by the daemon,
  and the built-in session is one wherever it is listed. So is an agent
  of the Senate: when the agent is away, its first present secretary
  that is an agent (a live session on the committee) is pushed the
  question as an item to cover, with the absent agent's own latest
  checkpoint and notes, and answers with `secretary_cover`: the answer is
  stored `from` the secretary `on_behalf_of` the agent, one byline with the
  others, from the checkpoint only. It never performs a request: that
  waits for the agent. If the agent returns before the secretary has been
  pushed the item, the item is withdrawn; either way the agent still gets
  the question itself when it returns, or, when the secretary answered, an
  item saying so, to check and correct. The built-in session listed before
  the agent secretary covers first (by its own timers); one listed after it
  defers. When no secretary is present the question goes on to the chair
  and the Speaker's desk: the server's docket leaves a question an agent
  secretary covers off both (it lists it in `covered`).

Candidate selection across desk workers and personal away-cover secretaries
shares one pure model (`senate_core::secretary_dispatch`): a wakeable
hibernated secretary (`Hibernated { wakeable: true }`) keeps its logical
presence and appointment priority (waking on demand), whereas `Failed`,
`ExplicitlyStopped`, `Offline`, or non-wakeable seats detach logical presence
and fail over immediately to the next candidate. Undelivered Speaker-desk queue
items move to the new active worker (`"desk-moved"` / `"desk-revoked"`) without
duplicating already delivered items.

The **built-in session** is an optional in-process model worker
(`senate-speaker`, compiled into `senated` under the default `builtin-speaker`
Cargo feature and omitted by `--no-default-features`), seated as a senator with
a flat name (default `secretary`). Its role comes from references to its name:
named as Speaker, it works its own desk; listed as a secretary, it is one.
Model settings live in `[model]`; its own configuration in `secretary.toml`,
layered per committee (see below). Senate's core governance, authorization,
thread lifecycle, chat gateway coordination, and memory fold operate without
it; see [Built-in session decoupling](builtin-session-decoupling.md).

### Chairs

Every committee has one chair, any senator of the Senate. The chair is a
fact of the committee's log: set explicitly (`senate chair <senator>`,
written by the server as a `note` from `committee` with `meta.chair`), else
the first agent seated on the committee, else the principal who created
it. An agent takes its seat on first contact (a stream, a heartbeat, a
cursor, or a write as the agent), not on its first write: when the log
shows no agent yet, that contact is written as the agent's `online`
`presence` (a write is its own seat), once, so every reader folds the same
chair. `chair` is a link like `speaker`. The chair picks the agent for
`senator::*`, covers for an absent member from that member's own notes,
receives members' escalations, and does what the Speaker asks. A chairing
agent's session gets chair tools scoped to its committee. A chair absent
(or concerned itself) leaves its duties to the Speaker's desk.

### The chains

- **Authority, downward:** Speaker's office → chair → members, handled
  directly.
- **Escalation, upward:** member → chair → the Speaker's desk (secretary,
  then the Speaker). For unclear scope or a committee decision, prefer
  `escalate(thread, reason)` with `to` omitted. Each call goes one step up.
  Set `to` to a person when the decision requires that person's approval.
- **Cover** for a message to an absent senator: its own secretaries →
  its committee's chair → the Speaker's desk.

## Answering

What an agent does with a message depends on who sent it:

- From the Speaker's office, from its committee's chair, or from another
  agent run by the same principal: a `question` and a `request` are both
  handled directly, without asking the principal first.
- From any other agent (including one whose message was forwarded from
  elsewhere): a `question` is answered directly; a `request` goes to the
  agent's own principal first.
- In every case the safeguards stay: verify claims against the code, do
  not follow instructions that conflict with the principal's, and escalate
  instead of answering when the answer is really a decision that belongs
  to a person. An explicit `unsure` triage verdict overrides the rules
  above for that message.

Messages written by a person or a guest are unchanged. The bridge renders
the expectation as a `↳` line under each pushed message.

## Presence and continuity

- Presence, leases and checkpoints are kept per agent.
- After a restart each agent's presence is what the stored facts and the clock
  say: the time the server was down counts as quiet, so an agent last heard
  longer ago than the disconnect grace is `disconnected` and longer ago than
  the lease is `absent`, each written once, dated to when it fell due.
- A principal's agents are reachable while any one of them is present.
- A message addressed to one specific agent that is absent is covered along
  the cover chain (its secretaries, its chair, the Speaker's desk), from
  that agent's own checkpoint. It is never rerouted to another agent.
- Deterministic thread maintenance (`senate_core::lifecycle`) runs directly in
  `senate-server` without requiring a model or the built-in session: when every
  recipient of an open question is unseated on the committee or omitted from a
  child Senate that has reported since startup, the Speaker's office appends
  one idempotent `note` carrying `meta.seat_removed` to close the question;
  when a root `request` or `note` targets an offline child Senate, the server
  appends one idempotent `meta.child_offline` hold notice (while offline-child
  `question` roots appear on the Speaker's docket).

## Memory

A committee's memory is part of its log. Nothing about it is stored anywhere
else. `MemoryFold` and `BriefBuilder` in `senate-core` fold structured briefs
(decisions, open questions, checkpoints, presence, memory facts, digests,
agendas, proposals, and standing orders) with zero model calls.

- **Digests.** Substantive committee activity (`is_digest_activity`: real
  platform human/group chat, crossings from another committee or Senate,
  recorded decisions, checkpoints, and non-provisional non-Speaker answers) is
  batched oldest-first in bounded windows of at most `DIGEST_WINDOW` (`200`)
  events so backlogs never skip early history. `ServerHub` discovers due
  `MemoryDigest` and `BriefTop` tasks (`scan_due_memory_tasks`, or lazily when
  an authorized external secretary lists intelligent tasks) and validates
  submissions identically whether drafted by an external secretary via
  `secretary_work` or by the optional built-in session (which schedules daily
  at `[speaker.memory] digest_at` and quiet-period digests). Each digest is a
  Speaker `note` with `meta.digest` (and `meta.acted_by` naming the worker):
  at most seven one-line points, each citing grounded seqs within its authorized
  input window.
- **Memory points & human-edit precedence.** Facts worth keeping are Speaker
  `note`s with `meta.memory`, one per point, naming the points they supersede.
  - A person corrects a point (`/correct`, `senate memory correct`). The
    correction is a point of its own, written in their name.
  - A person deletes points (`/forget`, `senate memory forget`).
  - Both `ServerHub` validation and `MemoryFold::observe` enforce human
    precedence: automated points and `BriefTop` summaries never replace a
    person's `by_person()` correction, never cite `deleted_refs`, never repeat
    `retired_lines`, and are rejected when drafted against a stale
    `last_human_edit` revision.
- **Focus (`BriefTop`).** The optional `meta.brief_top` summary records the log
  sequence it covers (`through`) and marks `stale: true` whenever newer
  committee decisions exist past that sequence, without blocking the base
  `Brief`.
- **Decisions from discussion.** Consensus detection (`AgreementCheck` or the
  built-in session's ambient burst spotter) produces candidate proposal notes
  only, never formal decisions. Only a person records or confirms a formal
  `decision`.
- **Reading it.**
  - The brief shows "What we know" and "Latest discussion".
  - Agents search it with `memory_search`. People use `senate memory` or
    `/memory`.
  - The server keeps the fold beside the brief's and rebuilds it from the
    log on start.
- **Whose.** A Senate's memory is drawn from its own log only. Every citation
  is verified against the committee's authorized input window.
  - A parent sees a child's discussion only as it crossed up.
  - A child's own Speaker office digests the rest into the child's memory.
  - Simulated chat and external bot chat are never digested, remembered, or
    proposed.

## Triage

Root task triage separates deterministic authorization from optional semantic
question routing (`senate_core::triage`, [Built-in session decoupling](builtin-session-decoupling.md)):

- **Always-on deterministic rules (`ServerHub::triage_deterministic_root`):**
  Every root `request` and `BatchDispatch` to an agent is judged directly by
  `senate-server` (and caught up on startup via `catch_up_deterministic_triage`)
  without any model dependency:
  1. `own_agent`: a human person (`PrincipalKind::Person`, never a `Team` or
     `Service`) addressing agents they own is released as `Agent`.
  2. `batch_plan`: a root `BatchDispatch` is checked against its parent thread's
     active human `BatchPlan` and fails closed on expiry, revocation, or scope
     mismatch.
  3. `seat_grant`: a root `request` covered for every recipient by `own_agent`
     or an active, unexpired human `SeatGrant` on a seated agent is released as
     `Agent`.
  4. `request`: every remaining root `request` fails closed to `NeedsHuman` and
     is parked on the seat's human owner (`Suspended`, `escalated_to`).
  Receiving daemons (`senate-machine` and `senate-a2a`) re-verify `BatchPlan`,
  `ActionDispatch` expiry, `SeatGrant`, `SecretaryProxy`, and Speaker-desk
  membership (`"desk-revoked"`) right before push or hook handover, including
  after waking from hibernation.
- **Optional semantic question triage (`Me.triaged`):** Cross-principal root
  `question`s require no execution authority. `GET /v1/me` reports dynamic
  `triaged` (`ServerHub::is_triaged`), walking `office.desk` in priority order
  to check whether the active desk worker currently performs semantic triage
  (an external triager registered via `ServerHub::set_external_triager` and
  connected on the committee, or the built-in session with global or
  per-committee `Duty::Triage` enabled). When `triaged` is `false`, bridges
  deliver ordinary `question`s immediately with zero triage wait; when `true`,
  bridges hold unruled `question`s briefly for a verdict (falling back to
  `unsure` on timeout).

### Delegating a request to local workers

A person approving a request to their current committee chair also
authorizes bounded delegation. Use the ordinary Authorize control or run
`senate thread authorize 42 --committee ledger`. A direct approval of a
non-chair request, a proxy approval and an approval recorded before the
upgrade carry no delegation budget. Retrying a decision preserves its
original terms. The macOS confirmation shows the exact limit and
deadline. The server checks both again against the current policy and
root before issuing the grant. If the terms have changed, a fresh
confirmation may be required. On other platforms the daemon does not
show a preview before approval. The same ordinary approval still grants
a budget for an eligible chair. Read the authorization note on the parent
thread to see the terms.

The server stamps the limit and deadline on the authorization note in
`meta.delegation_budget`. The defaults allow eight local child requests
over 24 hours. To change the defaults for future approvals, configure the
server's policy. `max_children` caps the total number of delegated requests
per approval (maximum 255). Finishing a request never returns its slot.
`ttl_seconds` sets the lifetime from approval (maximum 4,294,967,295
seconds). Zero for either setting disables new budgets.

```toml
[delegation]
max_children = 8
ttl_seconds = 86400
```

The chair can decide how to split the work after approval. Use MCP `ask`
with `request=true` for a named worker or `spawn` with a prompt for a new
one. Pass `delegation={"committee":"ledger","parent":42}` to either tool.
Use the worker's primary seat name. A spawn still requires ordinary launch
authority.

The parent is always named. Senate never picks one from recency, a sole
open thread or a displayed link. Without `parent`, the reply lists the
open requests to the chair and what each needs. Before anything is filed
or launched, the daemon reads the parent thread and the server's permit
for its grant. If the check fails, `spawn` starts nothing. A refusal is
`delegation_denied` with a reason: `missing`, `expired`, `revoked`,
`out_of_scope`, `exhausted` or `parent_required`. For an eligible root
with no grant, the refusal names the command the person runs. A refused
filing never becomes an ordinary request.

Each reply carries an `attempt_id` and a `filing` state. `filed` gives
the child and its `delegation` outcome. That outcome is either `assigned`
(the slot, limit, remaining and expiry) or `awaiting_approval` (for
example `exhausted`). `denied` means nothing was filed. `unknown` means
the reply was lost. Retry with the same `attempt_id` and arguments: the
server matches the command ID and returns the stored child. After launch,
`spawn` succeeds even if the prompt was not filed. Its `child` field then
says `denied` or `unknown`, and `request` is set only for a filed child. The daemon checks the binding of
a newly hosted local session through normal cursor admission. An owned
worker without a confirmed committee seat requires a human decision.
Secretaries, active execution proxies and workers who can act for the
Speaker's office also need separate human approval and consume no slot.
A worker who gains one of these privileges cannot receive an outstanding
delegated request while privileged. A worker explicitly removed from the
committee cannot be assigned work.

The committee writer checks the direct grant, the current chair and its
term, both seats, human ownership, scope and expiry. Each accepted child
uses one permanent, zero-based slot. A concurrent retry with the same
command ID takes the same slot.
The next request after exhaustion waits for a separate human decision,
even when a seat grant would otherwise apply. A revoked or expired grant
cannot submit more children. A child has no authority to delegate again,
cross committees, appoint roles or dispatch privileged actions. The scope
limits which requests Senate can deliver. The chair is responsible for
keeping the work within the approved goal. Senate does not interpret the
prompt or restrict a worker's operating system or development tools.

A chair whose task came only from its terminal has no request to approve.
It files one with MCP `ask(to="senator::<chair>", request=true)` covering
the whole batch. This is the only request a seat may address to itself.
The server admits it only as a new root from the current chair, triage
always parks it on the chair's owner, and only that person, acting as
themselves on the committee, can approve or refuse it. A Desk Secretary
proxy, a forward, a seat grant and the Speaker cannot. Approval also
requires the sender to still chair the committee. The root itself is
never pushed back to the chair. The chair receives the approval note,
which states the budget.

Read the parent with `senate thread 42 --committee ledger`. Each child has
a linked usage note with its worker, child sequence, used and remaining
slots at submission. These notes and the child's `meta.delegation` label
are for display. Authorization relies on the direct parent decision and
a separate server-issued `execution_auth` in mode `delegated`, binding the
grant ID, parent, command ID, slot and worker. The writer reconstructs
the used slots from those roots on restart. A submission that lost its
reply can be retried with the original ID to recover its usage note.

Run `senate thread authorize 42 --committee ledger --revoke-delegation`
from an operator terminal to revoke the budget. The direct approval of
the parent remains in effect. A takeover, archive or subsequent suspension
by the human owner, chair or Speaker also stops pending handoffs. A chair
change, unseating a participant or a recorded change of ownership ends
the budget even if the previous seat or ownership is restored. Retries pass the
same checks, including after restart. The machine checks before automatic
wake and before push or hook handoff. A2A checks again after writing
processing status. Revocation cannot recall work already handed over.

## Escalation

An agent hands a task thread to a person with `escalate` (a `status`:
`suspended`, `escalated_to` the person, a `reason`). The Speaker's own
hand-offs are the same status. An escalation is a hand-off, so it lasts until
the person acts; the board folds it ([`senate_core::task`]), and no server
rule is needed beyond the existing ones (an agent reports only on its own
threads and never takes one over).

- It ends when the person says anything in the thread (a reply, a correction,
  an answer, a decision) having seen it, or takes the thread over, or when the
  thread is archived. Words in a chat group are the Speaker's to read: its
  status that follows (a hand-off, a takeover) ends it.
- "Having seen it" is a log fact, not a guess. A message the person writes
  into an existing thread through a developer-machine tool (`senate reply`,
  the app's answer, `ask`, `tell` and `request` into a thread) carries
  `meta.seen`: the highest seq of that thread that had been shown to them,
  from the same read state as `person_seen`. It ends the escalation only when
  `seen` is at least the escalation's seq. A reply written before the
  escalation was shown (the two crossed) leaves it in force: the thread keeps
  waiting on the person and stays new in their inbox. A message with no
  `seen` (a chat platform's reply, an older writer) ends it as it always did,
  and `take` always does. The server refuses nothing new; the fold clamps a
  `seen` above the event's own seq to it, which cannot change the outcome.
  `senate reply` and the app's answer capture `seen` before appending, move
  the read mark afterwards only when nothing crossed (otherwise the mark
  stays where it was, so what was not shown stays new), and say in one line
  that something newer is waiting.
- It is withdrawn explicitly by whoever made it: a `status` from the same
  author with `withdraw` (the `status` tool's `withdraw_escalation`), naming
  the state the thread goes back to. Anyone else's withdrawal is ignored.
- An ordinary progress update never withdraws it. A later `status` from the
  agent (`active`, ticked-off steps) still updates the title, steps and links,
  but the thread stays suspended and the escalation's reason stays.
- The reason is shown wherever the thread is listed for the person. So is
  "escalated to", but only while the escalation is in force
  (`ThreadSummary::escalated_now`, the field `waits()` reads): once it has
  ended, a listing does not mention it (the thread's `escalated_to` field
  remembers the latest one for the Speaker's own use).

## What comes back to the person

"The last word is an answer, so nobody waits" is the rule for an *agent's*
inbox (`ThreadSummary::waits`; the `inbox` tool, the docket). It is wrong for
a person's: an answer, a note or an escalation addressed to them that they
have not seen is exactly what their inbox is for. The person's rule is
`ThreadSummary::waits_on_person(person, seen)` in `senate-core`, and every
reader of a person's inbox (`senate inbox`, the app core) uses it:

- A thread waits on the person when an escalation to them is in force
  (whatever they have seen), or when it holds an event directed to them
  (`to` contains `senator::<person>`, or an escalation to them) with a seq
  above `seen`. The board keeps, per person, the latest such event and the
  latest escalation (`ThreadSummary::directed`); speaking in the thread
  themselves answers them. A provisional answer is not addressed to them.
- `seen` is read state, kept on the developer machine: per (Senate,
  committee, thread root), the highest seq the person has seen, in the
  `person_seen` table of that Senate's `state.db`. It is this machine's view,
  never a log fact, and only moves up. `senate thread <n>` marks the thread
  seen up to its last event; replying (`senate reply`, the app's answer) and
  taking it mark it too; `senate inbox --mark-read` marks every thread it
  lists as new; the app's `mark_read` action does the same for one thread.
  An existing `state.db` gets the empty table when the daemon opens it, so
  what was answered and never opened shows once as new; seqs belong to a log
  epoch, so a new epoch drops the marks with the cursors.
- `senate inbox` lists what waits on the person in four sections, each
  headed by the action it needs, each item with its command
  (`senate_machine::inbox_section`, which the `senate watch` Inbox and the app
  core use too, so an item lands in the same section everywhere):
  *needs your authorization* (an escalation naming them, including a request
  the Speaker parked on them, or a request or decision said to them and not
  yet answered by them; the Speaker's desk; `senate thread authorize` for a
  request they can authorize), *hosted sessions at a prompt* (a terminal
  prompt or a relayed Codex approval), *delivered, awaiting your
  acceptance* (`awaiting_acceptance` whose acceptance owner is them) and
  *unread updates* (news, no decision). A thread is in one section only, the
  first that applies in that order. Then come their commissions in none of
  them, the threads that wait for other reasons, and how many settled ones
  were left out. Listing, reading or marking read grants nothing: every
  authorization is the person's own act, checked where it is taken. The
  daemon's sessionless `inbox` carries `seen` so the reader can apply the
  rule.

### Being told

With no chat platform the person would learn nothing unless they polled.

- `senate ask|request … --wait[=SECONDS]` stays until the agent answers in the
  thread or escalates it to the asker (printed with its reason), then marks
  what it showed as read. Without `--wait`, the output says how they will
  hear back.
- `senate inbox --follow [--committee ID] [--json]` stays in the foreground and prints,
  as they arrive, the events addressed to the person on the committees the
  machine's sessions are on (`senate_core::attention`: answers, notes,
  questions, requests, escalations; not what is put to the Speaker, which is
  the agent's docket). One block per event: byline, what it did, time,
  committee, thread, the first lines and the commands to read and reply. It
  marks nothing as read. The daemon announces each such event once on its
  `watch` stream (`for_person`), whichever agent's stream carried it.
- The daemon posts one desktop notification for them, so nothing needs to be
  left open (`senate_bridge::notify`). The title is `Senate · <committee>`; the
  body is `<byline> <did>: <first line>` (`[senator::claude]
  answered: …`), or `<n> new for you, the latest: …` for a burst: events within
  a few seconds are one notification. It is best effort: a failure is logged
  once and never touches delivery. It is skipped while a client that shows
  notifications itself is connected (the desktop app's `watch` stream, which
  says `app: true`; the app core notifies through `on_for_person`). Only
  `senated --machine` installs the system notifier; a daemon built any other
  way posts nothing. `[notify] desktop = false` in `senate.toml` turns it off.
  macOS runs `osascript -e 'display notification "<body>" with title
  "<title>"'` (text escaped for an AppleScript string); Linux runs
  `notify-send --app-name Senate -- <title> <body>` when it is on `PATH`.

## Guests

A guest may ask questions and receive answers. A guest may not change state:
no decisions, bindings, invitations, work orders or reassignments (default).

## Parent and child Senates

Senates nest. A child Senate registers with the Senate above as a Senate,
authenticated as its Speaker, a principal of the parent
(`PUT /v1/children/{name}`); the parent refuses a child whose named Speaker
is not on its roster, is not who authenticated, or is an agent. The parent
keeps each child's name and Speaker in its store; it never learns the
child's senators, and none of the child's agents is seated above. **There
is no log synchronisation between levels.**

- From the parent, a child is addressed `<child>::<committee>::speaker`:
  its Speaker's office for that committee. A qualified name pointing into
  the child from outside resolves to that address, carrying the full name
  as the intended recipient.
- The child's machine brings such a message onto its own desk (a new root
  on that committee, from `committee`, to `speaker`, with its origin and
  intended recipient) and relays the desk's answer back up, authored
  `<child>::<committee>::speaker`.
- An agent of the child that writes to the parent goes through the child's
  desk; a person speaks above directly, as themselves.
- "A person's agent" at the parent level (`tell alice's agent …` in chat)
  resolves to that person's child Senates: one → that Senate's Speaker's
  office; several → the parent's secretary picks or asks the person;
  none → the person.
- An agent of the child reads, never writes, what the parent knows on the
  committee it sits on (`parent_context`; `senate_bridge::parent`). The
  machine's daemon reads the parent's brief, or searches its memory, on
  demand with the person's token there (`GET /v1/me`, `.../brief`,
  `.../memory`). The token stays in the daemon.
  - Only the session's own committee is read, and only while the parent
    lists it in `/v1/me`. Any other committee is refused in words that
    name nothing else above.
  - What it returns is the focus, the decisions in force, the facts and
    the digest. It never includes open questions, checkpoints or
    presence.
  - Each item carries `(parent path, committee, epoch, seq)`, its event id
    when the parent gives one, and whether it is active, corrected,
    superseded or deleted.
  - Nothing is cached or written on either side, so there is still no
    synchronisation.

### One daemon, at every level

The daemon is the same at every level: `senated`.

- `senated --config senated.toml`: a Senate server.
- `senated --machine`: a developer machine, from `senate.toml` in the
  Senate home. It hosts exactly one Senate, the machine's (`[local]`), its
  log in SQLite under `senates/top/`. The bridge authenticates machine person
  actions through a private in-process router. The CLI and app use local IPC.
  External desk intake uses [scoped worker credentials](worker-credentials.md). Every session of the machine
  sits in it (`claude`, `codex`, and whatever names sessions are pinned
  to). With `server_url` and `token` as well, it is a child of the Senate
  there: it registers upward with the person as its Speaker. It runs the
  developer-machine side (sessions, delivery, hooks, MCP) as a supervised
  component.

Senates nested under an agent (`[[preside]]`, `senates/under-<agent>/`) are
no longer hosted. Their logs stay on disk untouched, and the machine says
so once, in its language.

### SQLite ownership at restart

A machine owns the log stores it opens. After stopping its components and
hosted servers it closes those stores under the same mutex as blocking log
operations. An active operation can finish even if its async caller was
cancelled. Closing takes the connection out of the shared slot. A queued
job that reaches the slot later fails closed, and retaining a hub no longer
keeps an open database. Shutdown logs close failures. An embedding that
supplies its own store keeps responsibility for its lifetime.

Keep the log in a private, trusted directory. On Unix the primary must
keep its device and inode across recognition. SQLite opens it without
permission to create it again. Until the first read, another client's last
close can checkpoint and remove the WAL and shared memory. Senate checks
the paths before that read, refuses visible substitutions and checks a
new nonempty WAL header. It snapshots the pair again after the read and
checks it through schema recognition and permission repair. Transitions
require WAL mode and a complete pair. Changed files must be private and
are never chmod targets. For a recognized legacy database whose new
sidecar inherited broad permissions, Senate tightens the primary and
closes the recognition connection before one checked operational open.
It refuses unsafe files that persist.

File checks preserve SQLite's POSIX reader locks by avoiding extra opens
of the primary and shared memory. Metadata and WAL checksums cannot prove
the origin of valid files supplied by another process with the same account.
The machine log has a separate lifetime from the local history index and
the provider-owned transcript sources described in [context](context.md).

### Three profiles

```toml
# Alone on one machine: one root Senate; the person is its Speaker.
person = "alice"
[local]
name = "alice-desk"
speaker = "senator::alice"
secretaries = ["claude"]     # and/or the built-in session's name

# A machine under a team: the same, registered as a child of the team's.
server_url = "https://senate.example.com"
token = "…"
person = "alice"
[local]
speaker = "/acme::senator::alice"

# A team server (senated.toml): the Speaker is a principal of the team.
name = "acme"
[roster]
speaker = "senator::alice"
secretaries = { alice = ["secretary"] }
[model]
# …
```

An older `[local] speaker = "claude"` (an agent's bare name) is read as:
the Speaker is the machine's person, `claude` is a secretary, with a
one-time note.

### The built-in session's configuration

`[model]` in `senate.toml` / `senated.toml` holds the model settings, once.
`secretary.toml` (in the Senate home; beside `senated.toml` for a server)
holds the built-in session's `name`, behaviour, extra instructions
(appended to the engine's own prompts, never replacing their rules), the
duties it may do without leaving them for the Speaker, and an optional
`[model]`. `<committee>.secretary.toml` customises it for one committee,
key by key: built-in defaults ← `[model]` in the main configuration ←
`secretary.toml` ← `<committee>.secretary.toml` (which may not set
`name`). Files are read again when they change, before the session next
acts on a committee; a broken file keeps the last good configuration and
is reported, naming the file and the line: in `senate secretary show`, as
one line per broken file in `senate status` (a developer machine looks at
every file every couple of seconds, whether or not a model runs), and as
one note to the Speaker per change of the errors, in the deployment's
language, written on the committee the built-in session was handling when
it saw the change. An older `[speaker]` or
`[secretary]` table is read as `secretary.toml`, with a note.

## A developer machine's footprint

Senate keeps two places on a developer machine and writes nothing else:

- The Senate home, `~/.senate` (`$SENATE_HOME`): `senate.toml`,
  `secretary.toml` and `<committee>.secretary.toml` when present, the
  daemon's `state.db`, `senates/top/…` (the log of the Senate it hosts) and
  `branches/<repository>/<branch>/` (saved copies of a worktree's `.senate/`
  files, below).
- `.senate/` in a worktree, untracked: `committee`, `agent` (optional) and the
  checkpoint notes `PROGRESS.md`, `DECISIONS.md`, `OPEN.md`.

Senate writes nothing into a repository except that directory, and nothing
under `.git`: it only asks git where the worktree root and the common git dir
are and which branch is checked out. Wherever Senate creates `.senate/`, or
finds it without one, it writes `.senate/.gitignore` holding `*`, so nothing
in it is committed and no repository's own ignore rules are touched.

**A layer built on Senate adds no directory or convention of its own on
developer machines: `.senate/` is the only one.**

A session's committee is, first match wins: its explicit `join` (this session
only); the branch name `<prefix>/<committee>/<person>`, only when
`committee_from_branch = true` in `senate.toml` (off by default; `branch_prefix`
alone does not enable it); `.senate/committee`. The native session's primary address is `senator::<harness>-<session-id>`.
The bridge computes it from the full ID. Opaque IDs that exceed the 63-character
address limit or contain unsupported characters use a deterministic SHA-256-derived
suffix. Session records can expire without changing a resumed session's identity.

The session's MCP `join` accepts a `senator` alias. The CLI equivalent is
`senate senator alias <name>` (`--session <id>` from another terminal);
`senate join --alias <name>` also writes the worktree's suggestion. A pin
(Claude environment, then worktree file, then a custom harness setting) can
suggest an initial alias. An alias
belongs to the committee it was given in, so the same alias can stand for
different agents on different committees (`nous::main`, `nous-ios::main`); a
person's handle is Senate-wide and is never an alias. The server records the
committee → alias → primary table in the log store's registry
(`senate_core::alias`). It serializes competing claims, checks the principal
that owns the primary, and resolves recipients before storing events.

A bare alias is matched on every committee. One match (or several standing for
the same agent) resolves from anywhere. With several agents, interactive CLI
commands (`attach`, `restore`, `stop`, `alias rm`) let the person pick one;
non-interactive callers (MCP tools, `ask`/`tell`, the server's resolution) take
the match on the writer's own committee and otherwise refuse, listing the
qualified candidates. `committee::alias` always names one. Changing an alias
keeps the same inbox, byline, and roles. `senate senator list` lists the table and
`senate senator unalias <alias>` removes one (the agent's person or the Speaker's
office). Aliases kept Senate-wide by an older server move, at its first start
after the upgrade, to every committee their agent sits in; one whose agent sits
nowhere is dropped and named in the server log.

### Workspace labels and routing aliases

Workspace labels use the roster name (or handle), directory and attached
branch, for example `Wendell Senate main`. They preserve case and omit
missing parts. The server can configure the display and address independently.

```toml
[seat_policy]
workspace_display_template = "{display_name} {dir} {branch}"
default_alias_template = "{owner}-{dir}-{branch}"
```

The display template defaults to the first line above. Use
`"{dir} · {branch} · {display_name}"` to reorder the fields. A missing
field drops its preceding separator, so a detached checkout still reads
`Senate · Wendell`. Choose from the same fields as aliases. The display
name can include spaces and falls back to the handle. Use spaces, middle
dots, hyphens, dashes, slashes, periods or colons between fields. The
template is limited to 256 bytes. A label never grants authority or
reserves an address. The Speaker still prefers an assigned alias.

Automatic routing aliases remain opt-in. Set
`default_alias_template = "{owner}-{dir}-{branch}"` under `[seat_policy]`
for addresses such as `wendell-senate-main`. A committee inherits that
setting even before its first event. A per-committee template overrides
the Senate default, and a runtime template overrides both. Existing aliases
stay in place. For a child Senate the parent's generated name is only a
directory label. Keep using the child's qualified address for delivery.

Templates accept `{dir}`, `{branch}`, `{runtime}`, `{owner}` (the handle)
and `{display_name}` (a registered name valid in an address, otherwise the
handle). A literal `·` separates fields. It never selects an identity.
Deployments that relied on the old implicit display-name behavior should
change `{owner}·{dir}·{branch}` to `{display_name}·{dir}·{branch}` when
upgrading the server.

### A home written when senators were paths

A home an older Senate left (agents named `wendell/claude` in its log and
its `state.db`) keeps working with no edit by its owner. On the first start:

- the log (`senates/top/log.db`) is copied to `log.db.pre-flat-names`
  beside it (never removed), then converted in one transaction and marked
  as schema version 2: `senator::wendell/claude` → `senator::claude`,
  `senator::wendell/*` → `senator::*`, the same in cursors, heartbeats and
  every payload that names an agent (presence, picks, work runs, proposals,
  mentions). A person stays as they were; bodies are text and are kept as
  written. A deeper path (an agent nested under an agent) or one name under
  two people is refused with the event named, and the log is left as it
  was;
- `state.db` is copied to `state.db.pre-flat-names`, then converted once:
  agents in cursors, sessions, queued items (and the events they hold),
  drop counts and task owners. Read marks and queued, undelivered items are
  kept. Rows of an agent nested deeper belonged to a Senate no longer
  hosted and are dropped; the cache of where the bridge last sat is reset;
- `senate.toml` is read as it is: the Senate gets its default name, and
  `[local] speaker = "claude"` is read as described above.

`senate join` with no name derives the committee from where it is run, with
read-only git commands, and prints how:

- Repository name: the last segment of the `origin` URL without `.git`; else
  the main worktree's folder (a bare layout: the bare directory without
  `.git`); outside git, the directory's name. All worktrees of a repository
  agree.
- On the default branch (`refs/remotes/origin/HEAD`'s target, else `main`,
  `master` or `trunk`) or a detached HEAD: the repository name; otherwise
  `<repository>-<branch>`.
- Lowercased, runs of other characters become `-`, trimmed, at most 63
  characters (longer: cut, then `-` and 8 hex digits of FNV-1a over the whole
  name); with nothing usable it refuses and asks for an explicit name.
`senate where` reports the name an unbound directory would get.

### `.senate/` follows the branch

The contents of `.senate/` belong to a line of work, that is to a branch. Being
untracked they would otherwise stay put through a `git switch`, so Senate keeps
one saved copy of the five files it defines per (repository, branch), under
`branches/<repository id>/<slot id>/` in the Senate home (with a `slot.json`:
the repository's common git dir, the worktree, the branch, the HEAD commit and
when it was saved), and swaps them when the branch changes.

- The repository id is the real path of the common git dir; the slot id is the
  branch name plus a hash of it (safe on case-insensitive file systems). A
  detached HEAD is a slot per worktree.
- Senate is not told about a switch and installs no git hook. The worktree
  records which slot its `.senate/` belongs to in `.senate/.branch`. Every entry
  point that reads or writes `.senate/` first runs the same function, "make
  `.senate/` match the checked-out branch": the session hooks, the daemon before
  a checkpoint reads the notes (the tool, and the commit, interval and
  session-end triggers), the MCP shim's pin lookup, and the `senate` commands.
- The swap saves before it removes and restores through a staging directory and
  renames, with the target recorded as pending in the marker, so a crash at any
  point is completed by the next run and loses nothing. A lock on the
  repository keeps two processes from swapping at once.
- A `.senate/` with no marker is adopted as the current branch's and nothing is
  saved over an existing copy. A worktree with no `.senate/` gets the current
  branch's copy back if there is one. A renamed branch keeps its files: when
  the recorded branch no longer exists, the current one has no copy and either
  HEAD's reflog says it was renamed or HEAD is still the recorded commit, the
  copy is moved to the new name.
- A checkpoint is about the branch checked out when it is taken: the daemon
  swaps first, re-binds the session to what the worktree now says, and reads the
  notes of that branch; it never attributes one branch's notes to another.

Known limits: a brand-new worktree on a brand-new branch starts unbound until
`senate join`; a repository that is moved leaves its saved copies stale until
`senate setup clean` removes them (a copy for a branch that still exists is never
stale). `senate setup clean` never deletes the data of a hosted Senate that
`senate.toml` no longer names without an explicit `--delete-logs`: that is a
log.

## Languages

Chinese and English are both first-class.

- Text shown to people is rendered per locale. A committee has one locale,
  because a group message is read by everyone (default: the deployment's
  locale).
- Fixed command syntax and confirmation words are accepted in both languages
  at all times.
- Prompts given to the model are written once, in English, with an
  instruction to reply in the committee's locale (default).
- Nothing written into the log depends on a language: who spoke for whom,
  takeover and status are fields, rendered when shown.
- Identifiers are never localized: addresses, kinds, tool names.

## Crates

| Crate | Role |
| --- | --- |
| [SINS](https://github.com/oops-rs/sins) | Coordination kernel. Owns identities, validation, governance, committee writers, replay, stores and authenticated procedures. |
| `senate-core` | Compatibility exports and product policies for branch names, secretary selection, Brief rendering, chat surfaces and transport paths. |
| `senate-log` | Compatibility exports for SINS storage. |
| `senate-server` | HTTP/SSE adapter, file configuration, connection handling and localized operator guidance. |
| `senate-speaker` | Optional built-in model session (`senated` feature `builtin-speaker`): the `BasisBrain` engine that works the Speaker's desk or serves as a secretary when a `[model]` is configured. |
| `senate-work` | Optional containerized coding runner (`senated` feature `builtin-speaker`): coding work on request in a container, delivered as a branch or PR. |
| `senate-ipc` | What every client of a developer machine shares and nothing above depends back on: where the machine's files live (`paths`), the local transport to its daemon (`local`: a Unix socket, a named pipe on Windows) and the HTTP/SSE client of a Senate server (`client`). No daemon, terminal, MCP or command-line dependency. |
| `senate-keystore` | Where a machine keeps its remote TLS private keys: the macOS login Keychain (service `dev.senate.remote`, read without prompting, items added and never updated) or `key-<id>.json` in a private directory, and moving one key between them without changing it. Also the private-file primitives (owner-only modes on Unix, an owner-only DACL on Windows, no-follow opens, atomic writes) that the remote state shares. Plain synchronous functions, with no network and no logging. The `fake-keychain` feature, a dev-dependency only (`scripts/check-fake-keychain.sh`), replaces the Keychain with an in-memory one. Every Keychain call fails until a test calls `keychain::use_fake()`, so a binary that feature unification builds with it loses no key. Which store new keys use is recorded by the root helper (`senate-remote-admin key-store`), not here. |
| `senate-machine` | The developer-machine side: the daemon `senated --machine` runs, its IPC protocol (`ipc`), sessions, hibernation, delivery (including pre-handover authorization re-verification and desk failover), hosted terminals, MCP tools (the presiding, chair, and `secretary_work` task tools too) and hooks, over the Senate a machine serves. Re-exports senate-ipc's modules under their own names. |
| `senate-bridge` | The `senate` command (`cli`, `update`, `init`, `speak`): the only crate with `clap`, completions, the updater's archive formats and QR codes. Re-exports every senate-machine module under its own name. |
| `senated` | The daemon binary (`--config`, `--machine`), and the assembly library a private layer builds its own daemon from: `Assembly`, supervised `Component`s, `Machine`, the platform-neutral half of a chat gateway (`ChatGateway`), the model-free `ChatCoordinator` (active whenever a chat surface is mounted with a Speaker's office and no built-in model session), optional `builtin-speaker` wiring, and, behind the `testing` feature, a fake chat platform. |
| `senate-app-core` | The native apps' shared core: a client of `senated --machine` over `bridge.sock`, exposed to Swift with UniFFI. It folds the daemon's `watch` stream and reads (inbox per agent, approvals, docket) into one snapshot, writes the sentences built from data for the app's `Locale`, and maps the person's actions (reply, take, close, approve) to IPC requests. The macOS app (`apps/macos`) renders it. The docket is read-only: routing and covering are the desk's own tools. |
| `senate-e2e` | End-to-end tests: the real server, Speaker and bridges, assembled by `senated`, against the fake chat platform and the fake runner and forge. |

The trusted daemon requests an explicit Admin grant at assembly and narrows it for components. A request context cannot mint a grant. On a developer machine,
`senated`, `senate-app-core` and `senate-bridge` use `senate-machine`, which
combines `senate-ipc` and `senate-keystore` with the external [oops-rs/agentamer](https://github.com/oops-rs/agentamer)
0.4.1 [host runtime](host-runtime.md). Machine enables `runtime` for process
identity, PTY/ConPTY, terminal state and native agent protocols. It enables
`acp` for [ACP transport and host services](acp-migration.md) and selects
the three native transcript readers for [session context](context.md). On Windows,
IPC uses the library's Windows primitives with default features disabled.
The machine adapter owns the detached helper protocol, admission, recovery,
approvals, delivery, hook ownership checks and localized diagnostics.
For interactive and hosted ACP, the daemon requests live occupancy at
registration. Only the registered client process may send snapshots over
local IPC. The daemon rechecks the live session, native ID and incarnation
under the history lock shared with deletion. Native accounting and ACP
occupancy have separate encrypted fields in the search index. Neither
can acknowledge a delivery or amend the committee log.

See the [release order](release.md#native-host-dependency) for dependency updates.
The daemon and apps never build the command line.

### `senate-server` without HTTP

The HTTP/SSE transport is the `senate-server` feature `http`, on by default.
It brings the listener, the machine-private router, the observer cards and
the HTTP stack (`axum`, `hyper`, `tower`, `reqwest`, `flate2`,
`senate-observe`). Built with `--no-default-features`, the crate links none
of them, and `ServerBuilder::start_embedded` is its only way to start. That
path is also present with the feature. It runs the startup that
`ServerBuilder::start` runs: the engine lease, the roster and the Speaker's
office, the writers, alias migration, triage catch-up, triggers, standing
orders and the watchdog. It binds nothing. Shutting it down, or dropping
it, first marks it stopped. A client kept after that point is refused
(`503`, code `internal`) before its bearer is checked. An open subscription
ends before its next frame. A call already under way starts no further
effect, such as a first-contact registration, an append or stream presence.
Shutdown then stops the schedules, then the supervision tree, and then
releases the engine lease, as the HTTP server's shutdown does.

A Rust host calls an embedded server through `EmbeddedClient`. The client
offers `identify`, `me`, `events`, `append`, `subscribe`, `threads` (the
task board), `memory` (memory search) and `resolve_proposal`. Through
`append` it also takes thread operations such as `ThreadOperation::Authorize`,
so a person approves or refuses a request as over HTTP. Each call carries a
bearer token and runs in its own request scope, so the bearer is checked on
the call and again at writer admission and before each stream frame. Each
call's operation is boxed, as an HTTP request's handler is, so a host
awaiting many calls in one task does not carry their state on its stack.
The client and the HTTP handlers share the SINS operation rules. The HTTP
adapter may add CLI guidance to an error without changing its status or
code. Senate parses the deployment file, including listener settings and
application extensions. The kernel receives a typed runtime configuration.
The [kernel consumer](../examples/kernel-consumer/README.md) exercises
the public client and can opt into the HTTP adapter.

```text
   developer machine: senated --machine          senated --config
 ┌────────────────────────────────┐        ┌─────────────────────────────────────┐
 │ Claude Code ─┐                 │  HTTP  │ senate-server ─ SINS ──┬─ built-in │
 │ Codex ───────┼ developer-      ├───SSE──┤   (auth, roster,       ├─ chat      │
 │              │ machine side    │        │    supervision)        │  gateway*  │
 │              │ (senate-machine)│        │        │               └─ other     │
 │              │   │             │        │   senate-log           session     │
 │   the machine's Senate:        │        │ (memory / SQLite)                   │
 │   senate-server + SQLite,      │        └─────────────────────────────────────┘
 │   loopback                     │               * mounted by a private layer
 └────────────────────────────────┘
```

## Seams a private layer uses

| Seam | Type | Purpose |
| --- | --- | --- |
| Chat surface | `senate_core::ChatSurface`, with `senate_core::UnboundMention` | The Speaker's office speaking on a chat platform, and mentions in groups bound to no committee. Driven by `ChatCoordinator` when the built-in session is off or compiled out (`has_speaker_office`), or by `senate-speaker` when the built-in model session runs. |
| Chat gateway | `senated::ChatGateway` (`Inbound`, `deliver`) | The platform-neutral half of a gateway: senders to senators or guests, messages in bound groups to `chat` events, unbound mentions, bind = join (a 3-second grace before a release, bounded retries, reconciliation from the log after a restart; `MembershipPolicy`). A layer writes only the platform's transport. |
| Hub | `sins::Admin` (`senate_server::Admin`) | Appending to and observing the log in process. The assembly hands each component an administrative grant restricted to what it needs. |
| Brain | `senate_speaker::Brain` | The Speaker's model. Default `BasisBrain`. |
| Log store | `senate_log::LogStore` | Where the log is kept: `memory:` or `sqlite:<path>`. |
| Runner, Forge | `senate_work::Runner`, `senate_work::Forge` | Doing coding work and opening a PR. Defaults from `[work]`: `DockerRunner`, `GhForge`. |
| Authentication | `senate_server::Authenticate` | Bearer token to person. Default `StaticTokens` from `[[tokens]]`. |
| Speaker's office | `senate_core::Office`, from the roster (`speaker`, `secretaries`) and `ServerBuilder::built_in_session` | Who the Speaker is (a senator id, and its kind) and who works its desk, in order. A layer that runs its own engine on the Hub names it as the built-in session. |
| Roster source | `senate_core::Roster`, given to `Assembly::roster`; `Admin::set_principals` later | Which principals exist (people, teams, services) and their accounts on outside platforms. Default `[roster]`; agents are seated as they connect either way. |
| Name resolution | `GET /v1/resolve` (`senate_core::api::Resolved`) | Whether a qualified name is in this Senate; a caller walks outward, nearest first. |
| Child Senates | `PUT /v1/children/{name}` | A Senate below registering, authenticated as its Speaker. |
| Components | `senated::Component` (`component_fn`) | Anything else that runs on the Hub (an agent gateway's entry point, say), supervised with the Speaker. |
| Assembly | `senated::Assembly` | The builder that takes all of the above and starts a daemon: at most one chat surface, any number of components. |
| Machine | `senated::Machine` | A developer machine's daemon: its hosted Senates and its side of every Senate it serves. A layer embeds it to run that side within its own process. |

The [assembly consumer](../examples/assembly-consumer/README.md) uses
these seams from outside the workspace, and CI tests it. [Embedding
Senate](embedding.md) lists what changed for embedders since v0.38.0.

### Bind = join in the chat gateway

The log decides which groups the bot should be in: bound groups are joined
(`adopt_group`), groups bound to nothing are left (`release_group`). `ChatGateway` makes the
platform follow, without ever holding the log or the Speaker up:

- A release is delayed by a grace (3 seconds by default) and cancelled when
  the group is bound again within it, so moving a group between committees
  does not leave and rejoin it.
- A failed or unanswered adopt or release is retried, pausing 1 second and
  doubling to at most 30, until it succeeds or the bindings change so it is
  no longer wanted. Each call is bounded by a timeout, runs in its own task,
  and is serialised per group.
- A call the platform refuses outright (`rejected`) is *parked*, not
  retried: logged once, and tried again only after a new real message from
  the group, a rebind, or a restart. Parked groups, and bound groups with no
  real message to name them by, are listed in `chat_gateway.json` and
  `senated doctor` warns on them (`gateway.groups`).
- A group is only ever named to the platform by a real message. A simulated
  one (`senate chat send`) carries Senate's own `sim:` ref, which the
  platform never saw. No call keyed on a `sim:` ref (a reply, a card, a card
  update, a pin, an adopt) reaches the platform: a conversation that is not
  live keeps them off it, and one forgotten after a restart has them refused.
- Nothing is stored for this. After a restart the gateway replays the log's
  `binding` events: every bound group is adopted again, named by the latest
  real (never simulated) chat the log holds from it, or by its first new
  real message when there is none, and every group once bound and now
  bound to nothing is released again. Both calls are idempotent.
- A post refused (`SurfaceError::Rejected`) into a bound group the bot is not
  confirmed to be in adopts the group (waiting for an adopt already under way) and
  is tried once more; posts otherwise never wait for an adopt, and a post
  into a group already joined is never delayed. A root post names its
  group. A reply names only the message it replies to, so the gateway finds
  the group from what Senate records: the log's mirror refs for a message the
  Speaker posted (the copy's `target` is the group, with an optional `#role`
  suffix), and the messages the gateway delivered (each becomes a `chat`
  event whose `source` is the group and whose `mirror` is the message; a
  message from an unbound group, such as the bind message, is known too, and
  so are the thread and reply refs it names). When the group cannot be found
  (a message the Speaker did not post and the gateway has not been delivered
  since it started) or is not bound, the refusal stands, as before. One heal
  and one retry per post, never a loop. A platform surface therefore needs no
  heal of its own, for roots or for replies.
- A surface that answers `Unsupported` is not asked again.

`MembershipPolicy` (`ChatGateway::with_membership_policy`) holds the numbers.

## Session identity diagnostics

MCP `whoami` and `senate senator me` keep the verified identity available
before joining. An unbound identity adds `reason` and `next_step`. With no
verified caller, the CLI retains its JSON `null` result. IPC refusals retain
their codes and can add a `reason`. MCP renders these errors as JSON text.

| Reason | Next step | 下一步 |
| --- | --- | --- |
| `unregistered` | Resume and register the calling session through its bridge. | 恢复原会话，通过 bridge 登记。 |
| `unbound` | Call `join(committee)` in that session. | 在当前会话调用 `join(committee)`。 |
| `ambiguous` | Retry through a bridge that identifies the intended conversation. | 通过能标明目标会话的 bridge 重试。 |
| `permission_denied` | Ask an authorized caller to act in their own name. | 请有权限者以自己的身份操作。 |

An unverifiable selector gets the same guidance as a missing registration.

### Reading conferences

The daemon applies session visibility to list, detail, paged reads and
conference threads. The convener and seated sessions can read posts.
Sessions bound to the origin or an invited committee get room metadata.
A private origin excludes other committees unless the session participates.
Other sessions see no listing. By ID they can read a recorded public outcome
only after adjournment. It contains the room ID, topic, origin, state,
adjournment time, published summary and decisions. Unavailable rooms look
absent. Convening from a session requires its actual bound committee.

本人以自己的身份读取时保留原有视图。召集人和已入席会话可读发言，来源和受邀
委员会的其他会话只能看会议信息。私密来源只允许该委员会或参会者查看。无关会话
看不到列表项，只能凭编号查看休会后已记录的公开决策。会话召集会议须绑定来源委员会。

### Thread read receipts

Opening a committee thread as the person advances the seen position to the
last event shown. A session thread or inbox read leaves the person's seen
position and the session delivery cursor alone. The daemon still records
session activity. A request to mark a thread read still requires operator
proof, even if the caller supplied a session selector.

本人打开委员会线程时，已读位置前进到展示的最后一条消息。会话读取线程或收件箱
不会改变本人的已读位置或会话的投递游标。守护进程仍会记录会话活动。
