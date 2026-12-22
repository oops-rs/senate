# Session appointment requests

This path is disabled. The product grant adapter returns “Appointment requests
are not available in this version.” No command, tool, card or background probe
is enabled. The examples below describe the interface for integration tests
and future clients. Keep the switch off until both appointment writers,
compatible readers and the Speaker's permission model are in place.

## Request

A session would run `senate appointment request senate sins agentamer` or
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
Repeating the same role, committees and note returns the original card. A second scope must wait. A secretary sees only additions.
The control plane rechecks the current roster, office, committee coverage
and private flags. A request expires after 24 hours. The session ID,
senator and device identify the requester across process restarts, including
for refusal blocks. A live call also requires the current process generation.
The Speaker can approve and apply while the requester sleeps, pauses or
restarts. A reported end, explicit stop, deleted session or lost seat closes
the request. Disconnection alone leaves it pending until the node answers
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

## Device contract

The private list sits beside the ordinary docket. Use
`AppCore::appointment_desk(AppointmentChoice, user_verified)` on the existing
link. A paired device needs the Speaker scope even to list. `List` returns
open and approved-but-unapplied cards from the journal. The recovery
sweep checks liveness independently of polling. Refresh on desk changes
(`WatchEvent::Roles`), reconnect and foreground. `Show { id }` and each
mutation return a one-element list with the authoritative `AppointmentView`.
If a visible card leaves the list, dismiss the prompt and use Show to
display the recorded outcome. Never infer a win from the button tapped.
If the connection breaks after sending a decision, the result may already
be recorded. Run `senate appointment show ID` with the same request ID or
call `Show` when reconnected. An unavailable list leaves the inbox incomplete.

Render `question` verbatim in plain text. A chair question shows the
incumbent or vacancy as originally shown. If the chair changes before
approval or before writing, show `chair_now` beside the unchanged question
on the `Superseded` card. Only the second case has a recorded decision. Display `quoted_alias` and `quoted_note` separately as plain text
without interpreting Markdown, escapes or links. Both include localized
labels identifying the session as the author. Show
`recent_refusal` as a warning. Only `Open` has approve and refuse buttons.
Show the recorded actor and decision time. For a person, show
`decided_by.machine` beside `presence_checked` and use the same fields for
`retry_allowed_by`. The daemon records its local name, the authenticated
node name or the paired app's device name. Older decisions can omit this
field. Leave it unknown in that case. The card's top-level `machine`
identifies the requester. A session decision always names the agent, session,
generation and machine.

| State | English | 中文 |
| --- | --- | --- |
| Open | Awaiting the Speaker | 等待 Speaker 答复 |
| Approved | Approved, appointment pending | 已同意，等待任命 |
| Applied | Appointment recorded | 已记录任命 |
| Refused | Refused | 已拒绝 |
| Expired | Request expired | 申请已过期 |
| SessionEnded | Session ended | 会话已结束 |
| Superseded | Circumstances changed. No new appointment. | 情况已变，未作新任命 |
| GrantRefused | Appointment declined by the writer | 任命未获系统接受 |

The iPhone client reconnects in the foreground. A suspended or terminated
app has no wake path here. Timely delivery would require a separately
approved notification mechanism, including device registration and a sender.
There is no push service in this change.

## Connecting the writers

Implement `AppointmentGrant` in `senate-machine/src/daemon/appointments.rs`.
Supply the live scope and continuous Speaker tenure in `scope`. The daemon
uses `verified_me` for identity, public committees and office. `snapshot`
reads the last appointment ID, its ended flag, current coordinating chair
and the secretary's existing sorted scope as applicable. A chair request
saves the displayed state at creation and checks it again before approval.
A secretary request saves the expected scope with the winning answer.
Both are durable before application.

`apply(shared, record)` runs inside the adapter. In `begin`, acquire the
same committee writer used for direct chair changes, wait for any uncertain
write to finish and read all changes since `record.before`. Keep the guard
in the returned `Attempt`. A matching appointment by the deciding Speaker
counts even if subsequently ended. Other intervening changes supersede the
request. Only an unchanged snapshot permits a new append. Recovery checks
the requester and any AI Speaker again. The final writer must enforce the
expected state and current authority atomically.

For a chair, `Attempt::append` must call `appoint_chair` once with the sole
`record.card.committees[0]`, `record.requester.senator`, the Speaker and
evidence in `record.card.decided_by`, operation ID `record.card.id` and
expected state `record.before`. For a secretary, commit the full sorted
`record.approved_committees()` in one operation with the same key and
precondition. The pinned SINS 0.5 API does not provide these calls. Confirm
the concrete parameter types against the integrated candidate. Never fall
back to an ordinary chair change or synthesize a grant.
