# Session appointment requests

The daemon enables these requests with the appointed authority rules
(`require_appointed`). When the rules are off, it rejects calls with
`appointments_off` and the inbox omits this section. There is no separate
switch.

## Request

A session can run `senate appointment request senate sins agentamer` or
call `request_appointment` with
`{"role":"secretary","committees":["senate","sins","agentamer"]}`.
Use `--chair` or role `chair` with one committee. An optional `note` belongs
to the requester. The CLI asks the local daemon which session called it.
The daemon verifies the socket peer against the session. A node relays the
verified session ID and generation over the authenticated node connection.
The control plane looks up the registration on that node, pins its paired
device ID, and checks the generation. An offline node queues nothing.

The request lives in the control plane's SQLite store. It has no committee
event or sequence number. Ordinary desk workers cannot see or close it.
Repeating the same role, committees and note returns the original card.
A second scope must wait. The question names
only new committees and lists the current ones on a second line. If all
are already managed, the session gets an immediate explanation and no
card. A session can only request additions. Existing private
appointments stay. The question separately lists any archived committee
whose appointment will end with this change. A change to that archive
status requires a fresh review.
The control plane rechecks the current roster, office, committee coverage
and private flags. A first write must start within 24 hours. The session ID,
senator and device identify the requester across process restarts, including
for refusal blocks. A live call also requires the current process generation.
The Speaker can approve and apply while the requester sleeps, pauses or
restarts. A reported end, explicit stop, deleted session or lost seat closes
the request. The Speaker can read and refuse an open request
while the requester is offline. Approval waits for a live connection.
If a different paired device takes the same machine name, the original
request ends. Disconnection alone leaves it pending until the node answers
again or the request expires. If the same session ID, senator and device
register again before the next sweep observes an end, the conversation
keeps its request, while a lasting end closes the card.

Poll `senate appointment status ID` or `appointment(action="status", id=…)`
as the originating session. The current AI Speaker uses `appointment` with
`list`, `show`, `approve`, `refuse` or `allow_retry`. The person uses
`senate appointment list`, `show ID`, `approve ID`, `refuse ID` or
`allow-retry ID` on the control plane or a paired compute node. The node
fetches the confirmation question from the control plane and forwards the
person's decision and presence flag over the authenticated link. Both
machines enforce their presence settings. Approval and refusal are final.
Allowing another request explicitly releases the block on that refusal ID.
A new session or hosted child can ask independently. A card flags overlapping
requests refused for the same person in the preceding 24 hours.

The Speaker can also name a secretary without a request from its session.
`senate appointment add SENATOR COMMITTEE...` and `senate spawn --manages`
prepare the question and send the approval through the ordinary confirmation
path. The session does not have to run. An identical open question is reused.

Only the Speaker can reduce a scope. Run
`senate appointment remove SENATOR COMMITTEE` for one committee or
`senate appointment remove SENATOR --all` for the entire appointment.
Review reuses an open card with the same secretary, target and state.
The next review or sweep closes stale removal cards.
The command prepares the removal, shows the question and sends approval
for that exact card through the ordinary confirmation path. Removing all
also cancels outstanding changes named in the question. Removing one
committee must wait if another committee has a pending write, since
replacing the scope would discard that outstanding work.

## Mac and iPhone contract

The private list sits beside the ordinary docket in both inboxes.
The Swift calls use the existing authenticated link.

- `appointmentOverview()` returns the control plane `machine`, `enabled`,
  `pending`, `canEnable`, `presenceRequired` and `scopes`. Each scope names
  its `senator`, active `committees` and `pending` writes. The app stores
  one notice flag in UserDefaults when the notice appears in an active
  window. Its `key` identifies this Senate, log epoch and person. CLI
  status shows the outstanding review on every read and stores nothing.
- `appointmentReview()` returns the same list as the CLI. It includes
  each committee’s chair, authority and active secretaries, active Joints,
  the rollout flags and an opaque `snapshot`. Keep this snapshot unchanged
  while the person reviews it. During a pending rollout, both the CLI
  and app show the saved nominees from `ChairReview.plan`. A changed
  term is marked skipped with the current chair and a reminder to make
  a separate appointment.
- `enableAppointments(snapshot:)` accepts the snapshot on the local path
  only. Submit it when the person confirms. The control plane daemon
  compares the terms, sources, secretaries and Joints under the rollout
  lock and checks committee membership again on the second `Me` read.
  Reload a changed list for fresh confirmation. A
  pending plan continues from the saved decision. A node or paired device
  shows where to confirm. Neither can enable the rules.
- `appointmentDesk(choice:userVerified:)` reads and decides individual
  cards. Local Mac confirmation runs in the daemon. Paired apps perform
  the requested check on their own device.

```rust
AppCore::appointment_desk(choice: AppointmentChoice, user_verified: bool)
    -> Result<Vec<AppointmentView>, CoreError>
```

Send `List`, `Show { id }` or `ReviewRemoval { senator, committee }`
with `user_verified = false`. All IDs and names are strings. Use
`Some(name)` for one committee or `None` for all. Review creates an open
card without granting or removing anything. For `Approve { id }`,
`Refuse { id }` and `AllowRetry { id }`, show the question and pass true
only after successful human verification. With human checks disabled,
the Speaker must still choose an action and the record shows no check.
A paired device needs the Speaker scope even to list. `List` returns
open and approved-but-unapplied cards from the journal. The recovery
sweep checks liveness independently of polling. Call `List` on foreground,
on reconnect and periodically while the desk is visible. Refresh after
a mutation. The daemon publishes `WatchEvent::Roles`, but these private
cards live outside `AppState`. Identical snapshots can suppress
`CoreListener::on_state`, so that callback alone can miss a new card.

`Show { id }` and each
mutation return a one-element list with the authoritative `AppointmentView`.
If a visible card leaves the list, dismiss the prompt and use Show to
display the recorded outcome. Never infer a win from the button tapped.
If the connection breaks after sending a decision, the result may already
be recorded. Run `senate appointment show ID` with the same request ID or
call `Show` when reconnected. An unavailable list leaves the inbox incomplete.

Only `CoreError.AppointmentUnknown` triggers automatic lookup after a
decision. Show definite errors directly. Clear the uncertainty message
when the result arrives. Discard outstanding responses when the Senate,
Speaker or selected item changes, or the desk disappears.

On each `AppointmentView`, keep `id` for retries. Show `senator`,
`session_id`, `machine` and `expires_at` (SystemTime). Speaker-initiated
removals have no requesting session. `chair` selects the chair layout.
`committees` names the single chair target, the secretary additions, or
the committees being taken away when `removal` is true. `retained` lists
unchanged committees. Display the separate `completed` and `pending`
lists as write progress, and `reason` when present. For `state = Approved`
offer “Continue” with the same `Approve { id }` to resume pending writes.
For a refused session request with no `retry_allowed_by`, offer
`AllowRetry`. This only permits a fresh request.

Render `question` verbatim in plain text. A chair question shows the
incumbent or vacancy as originally shown. If the chair changes before
approval or before writing, show `chair_now` beside the unchanged question
on the `Superseded` card. Only the second case has a recorded decision.
Display `quoted_alias` and `quoted_note` separately as plain text
without interpreting Markdown, escapes or links. Both include localized
labels identifying the session as the author. Show
`recent_refusal` as a warning. Only `Open` has approve and refuse buttons.
Show the recorded `decided_by` and `decided_at` (optional SystemTime).
For a person, show
`decided_by.machine` beside `presence_checked` and use the same fields for
`retry_allowed_by`. The daemon records its local name, the authenticated
node name or the paired app's device name. Older decisions can omit this
field. Leave it unknown in that case. The card's top-level `machine`
identifies the requester. The two `AppointmentBy` variants are
`Person { speaker, machine, presence_checked }` and
`Session { speaker, session_id, machine, incarnation }`. The latter’s
`incarnation` is the session generation (u64).

| State | English | 中文 |
| --- | --- | --- |
| Open | Awaiting the Speaker | 等待 Speaker 答复 |
| Approved | Approved, appointment pending | 已同意，等待任命 |
| Applied | Appointment recorded | 已记录任命 |
| Refused | Refused | 已拒绝 |
| Expired | Request expired | 申请已过期 |
| SessionEnded | Session ended | 会话已结束 |
| Superseded | Circumstances changed. Review progress before requesting again. | 情况已变，请核对进度后重新申请 |
| GrantRefused | Appointment declined by the writer | 任命未获系统接受 |

After saving a new session request, the control plane posts one best-effort
desktop alert with the role and committees. It omits the session identity
and note. Setting `[notify] desktop = false` disables it. Repeated requests,
recovery and Speaker-initiated removals post nothing. The Mac app does
not post a second notification. Both apps refresh the open count with
the docket, even when the inbox is closed. An approved card can still
show pending work without counting toward `needsMe`.

The iPhone client reconnects in the foreground. A suspended or terminated
app has no wake path here. Timely delivery would require a separately
approved notification mechanism, including device registration and a sender.
There is no push service in this change.

## Writing and recovery

Node probes run before locking the journal or the chair. Each sweep
probes different machines in parallel, serializes queries to each machine
and skips an unresponsive connection after one timeout. The writer checks
the connection generation and rereads the card before using a probe.
The list reads the journal independently.

The daemon saves the full `ChairInfo::state()` or `SecretaryScope::state()`
when composing the question. A secretary without a prior scope starts
with `ScopeState::default()`. The control plane serializes decisions and
recovery, saving the first answer before calling SINS. The request ID is
the SINS operation ID. Each write uses the original expected state.
A stale state (`state_changed`) closes the card as `Superseded` and
requires a fresh request. The deciding Speaker must still hold office.
A person’s stored presence flag determines `unverified` by inversion.
An AI Speaker uses its own session identity and `unverified = false`.

Under the committee’s `chair_change` guard, `Shared::appoint_confirmed`
receives the ID, committee, senator, saved state and `ChairDecision`.
The local server desk sends `SetSecretaryScope` with the sorted union
of retained committees and additions, or just the retained committees
for removal. SINS writes each committee separately. Its pending list
determines which writes still need to finish.

After an error and on recovery, look for the ID in chair appointment
history (even ended appointments) or the latest secretary scope change.
A complete match finishes the card. A partial match resumes under the
same ID. If a later secretary change replaced the ID, a changed expected
state prevents restoring the old scope. A transient error with an unknown
outcome leaves the original decision pending for the next sweep.

Before writing, the daemon saves a sent marker and an unknown result.
It must check the ID before closing that card. The local desk runs
inside this process. An owned task keeps the writer and chair locks
until the write, lookup and save finish, even if a sweep times out or
the client leaves. SINS has its own 30-second writer timeout, so a
stalled write can still commit after the lookup if that timeout fires.
A missing ID with unchanged state after the deadline means Expired,
even for a sent card.
An active appointment for the requesting chair needs no new card. A
coordinating chair without an appointment may still ask. Chair history
is available during a vacancy, while a scope lookup waits for a Speaker.
Once SINS records the change, the card follows SINS progress even if
either session ends.
Pending cards show the command for stopping the operation and removing
the entire scope. They also report retained appointments that have ended
since approval. Recovery preserves those removals, including after a restart.
