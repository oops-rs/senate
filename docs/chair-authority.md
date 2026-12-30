# Chair appointments

The switch starts off, including after an upgrade. Use `senate desk chairs`
to review chairs and active Joint agreements. The desk is where the Speaker
makes decisions that affect a running Senate. Setup does not change roles.

Even with the switch off, chairs queue at the worker limit. A person can
start a worker immediately and that worker counts toward the limit. Once
a worker starts, it leaves the queue. Unfinished steps resume separately.
A refused duty no longer blocks the first task.

1. Upgrade and reconnect paired apps and compute nodes. Close older clients.
   The daemon checks the same readers and external access as a personal
   write. Offline paired apps and unverifiable readers block the change.
   This includes pairings you no longer use, so revoke those. A connected
   compute node with app access does not need its app open. A parent
   Senate does not block it because it cannot read this log.
2. As the human Speaker, run `senate desk chairs --enable` on the control
   plane. Check every entry marked **will appoint**. Type `yes` only if you
   approve all of them. If one of your agents is Speaker, you enable it all
   the same. That appoints nobody. Ask the agent to appoint the chairs
   with `speaker(action="chair")`.
   The operator check applies even if the machine owner disabled OS presence
   checks. A changed committee list or Joint list needs a fresh review.
3. Check any skipped committees. A first arrival or creator still coordinates.
   Use `senate senator chair NAME --committee COMMITTEE` to appoint a chair
   individually, including from a paired compute node. The human Speaker
   can also confirm an appointment when starting or replacing a chair.
   The AI Speaker uses its own session to appoint a chair. A secretary
   appoints or replaces the chair of a committee it manages with
   `appointment(action="chair", committee=…, senator=…)` or
   `senate appointment chair COMMITTEE SENATOR`, also from a paired node. The
   person is not asked. It cannot appoint itself. Any other agent that
   starts a chair gives it coordination only.

The switch is persistent. An interrupted migration resumes with the reviewed
states and original operation IDs. If the list still shows as unfinished,
run `senate desk chairs --enable` again to resume the confirmed list.
A retry cannot resurrect a removed chair.
Keep all readers upgraded once enabled. An older reader cannot interpret
appointment records and the daemon will refuse it.

The status, brief and agent `whoami` identify the chair and its appointment.
If the person confirmed with presence checks disabled, these views say
**appointed without a human check** (未验证本人在场). A resumed list keeps
the original verification result. A paired app still needs its own device
verification. An AI Speaker decision records the acting session.
The number after **#** is the committee log sequence where the term began.
An appointed chair starts a worker with a first task in `prompt`, then sends
ordinary requests to that person's agents on this committee. No delegation
parent or separate approval is needed. Workers check a live permit before
starting. The chair can use `chair(action="allow_once", seq=…)` or `deny`
for a pending prompt from a worker started by any appointed chair of
this committee, including workers on a paired node. A screen-only
choice, including folder trust, stays with the person, who finds it in their
inbox. While the command chain is on, its notice on the committee goes to the
chair, or to the Speaker when the chair itself waits or nobody chairs. The
person is still told of it.

Removing or replacing the chair ends the term. The committee may then have
no chair who can approve work. A returning chair starts a new term.
Old assignments lose their permits. The current chair decides new tasks.
To retry a follow-up, use the same `idempotency_key` on the first call and
each retry. For a missing first task, repeat the original spawn attempt
with the same `attempt_id` shown in the error. Once the worker is registered,
the daemon resumes unfinished steps on that session. A refused duty appears
in `warnings` and does not prevent sending the task. If the launch outcome
is unknown, check `senate session list` before starting another worker.

With authority enabled, a Joint request waits for the receiving appointed
chair to accept it. The agreement itself grants no execution rights.

## 主席任命

新装和升级后默认关闭。议长可用 `senate desk chairs` 查看各委员会主席和有效的
Joint 协议。请先升级并重新连接配对应用和计算节点，关闭旧客户端。无法核实的
读取方或离线的配对应用会阻止启用，不再使用的配对也一样，请先撤销。
已连接的计算节点即使有应用权限，也不必打开应用。
上级 Senate 读不到本机日志，不影响启用。

开关关闭时主席也要在执行者名额满时排队。本人可直接启动，启动后计入名额。
执行者一旦启动就离开队列，其余步骤单独恢复。职责被拒绝不影响首项任务。

在控制面运行 `senate desk chairs --enable`，核对所有标为「待确认」的主席。
仅在同意全部任命时输入 `yes`。关闭系统现场验证也会检查操作者身份。
议长是你的 agent 时，同样由你本人启用。这一步不任命任何人，之后让它用
`speaker(action="chair")` 任命主席。
启用后旧版读取方不能再连接。中断后，守护进程会按原清单和操作编号继续，
跳过已变更的主席。若清单仍未完成，可再次运行带 `--enable` 的命令继续。
需要单独任命时，也可从配对的计算节点使用
`senate senator chair NAME --committee COMMITTEE`。先到的主席只能协调。
本人启动或替换主席时也可确认任命。AI 议长只能用自己的会话决定任命。
秘书可用 `appointment(action="chair", committee=…, senator=…)` 或
`senate appointment chair COMMITTEE SENATOR` 任命或更换所管委员会的主席，
无需本人确认，在配对节点上也可以，但不能任命自己。
其他代理启动的新主席仅负责协调。

状态、简报和 `whoami` 会显示任命人和任期开始的日志序号。主席通过
`prompt` 交代首项任务，后续直接向本委员会同一人名下的执行者发送请求。
执行者开始前核实权限。现任主席可回应本委员会历任获任命主席启动的执行者发出的权限提示，
包括配对节点上的执行者。请
使用 `chair(action="allow_once", seq=…)` 或 `deny`。仅在屏幕上出现的选择仍由本人处理，本人可在收件箱看到。
命令链打开时，委员会里的相应通知发给主席，主席自己在等待或没有主席时发给议长。本人仍会收到提醒。
撤任或换任即终止权限，原主席回任会开启新任期。旧派工失效，新任务由现任主席决定。
后续派工从首次调用到每次重试都要使用相同的 `idempotency_key`。首项任务未送达时，
用错误中显示的原 `attempt_id` 重试。执行者登记后，守护进程会在原会话上继续未完成的步骤。
职责被拒绝会写入 `warnings`，首项任务仍会发送。启动结果未知时，先用
`senate session list` 核对会话。启用后，Joint 请求须由接收方
获任命主席接受，协议本身不授权执行。

## Execution authorization audit

Locations refer to the 0.41.0 base, ceba09c6, under each crate's src directory.
The SINS candidate filters unknown modes in `ExecutionAuthPayload::of`,
`of_new` and `grant_of`. An accepted stamp describes the assignment.
The separate live permit determines whether an appointed worker may start.

| Crate and source | Use and decision |
| --- | --- |
| machine/inbox_section.rs 106 | Ask `ThreadSummary::is_authorized()`. An unknown stamp still leaves a request eligible for authorization. |
| app-core/execution.rs 181, 184, 190, 286, 307 | Derive state from accepted request and grant payloads. Raw metadata alone cannot authorize execution. |
| app-core/reads.rs 567–571, 590–591 | Preserve raw carried and event stamps for the badge and mode, including unknown. |
| machine/format.rs 679, 880, 887, 896, 1162, 1165 | Use accepted payloads for instructions and provenance. Display unknown modes without a positive execution instruction. Appointed work cannot be delegated further. |
| machine/daemon/batch.rs 164, 194, 227, 250–257, 336, 338, 404 | Classify through accepted stamps. Validate delegated and appointed permits before delivery. Keep optional expiry and use a parent only for a delegated task. |
| machine/daemon/delivery.rs 181, 208, 209, 251, 602 | Route accepted grants and requests. Resolve revocation by grant ID. |
| machine/daemon/desk_decision.rs 312, 538, 548 | Check delivered authorization and compare the stored stamp to the intended one. |
| machine/daemon/execution_auth.rs 544, 553, 558, 586, 587, 599 | Detect existing authorization using accepted payloads, preserve deterministic grant ID, write and replay checks. |
| machine/daemon/personal_replies.rs 177 and roles.rs 1378, 1434, 1481 | Keep personal-mode checks, forwarding and the uplink refusal. |
| machine/daemon.rs 190 and daemon/approval_guard.rs 116, 1421, 1427, 1585, 1678, 1816 | Module, warning, plan and confirmation dispatch. No stamp presence test. |
| a2a/seat.rs 1248, 1253, 1302, 1340, 1753 | Keep accepted payload checks, grant lookup and live permit validation. |
| server/http.rs 483 and personal.rs 256, 415 | Keep validated decoding and personal provenance checks. |
| app-core/model.rs 1171, 1674, execution.rs 507, 527, 615, 643, reads.rs 1050, 1101 | Model and event fixtures. Test unknown display separately from pending execution. |
| machine/person.rs 1212, inbox_section/tests.rs 299, 307, 362, 371 and speaker/render.rs 4276 | Summary fixtures and legacy wire omissions. Round-trip unknown modes. |
| machine/format.rs 3574, 3591, 3592, 3619, 3650, 3654, 3692, 3713, 3724, 3730, 4121 | Rendering tests, forward-only control and explicit local bypass warning. |
| Legacy delivery tests | Verify old child and proxy decisions and recheck permits before delivery. |
