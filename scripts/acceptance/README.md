# S9.7 verification

Loopback exercises the protocol in isolation. A two-machine run and
human confirmation remain separate acceptance steps.

## Reproduce on macOS

Run from a clean checkout with the configured Rust toolchain, the published
SINS 0.5.0 in Cargo.lock, Python 3 and isolated test homes. Observe the
shared host's QUIET window. The script uses four build jobs by default.

```sh
scripts/acceptance/run.sh
```

### What runs

An unregistered client on a paired node submits a self-reported name and a
key through the node handler. The existing authenticated connection supplies
the machine. The control plane records the goal without a committee post.
The fixture substitutes a synthetic appointment and confirmed batch for human
input. The hosted secretary accepts through local IPC, dispatches three
project requests, convenes a keyed conference and sends a repair. The node
reads the receipt and typed reports by name and key. The separate
`handover_clients` suite runs the compiled CLI and flagless stdio MCP with
no vendor metadata against an isolated scripted socket.

Each census checks that intake has no public events, then counts work items, project request roots, rooms, invitations written in project logs, project answers and bound slots. It verifies distinct slots and reconciles them with submitted operations. Repeated observations of the same state collapse into one entry for comparison with the clean sequence. The final counts must be **1 / 4 / 1 / 2 / 4 / 4**.

The fault run combines a lookup with a different name, a changed goal under the original key, concurrent retries before acceptance, replay after acceptance, duplicate acceptance, node disconnect, a discarded dispatch result, overlapping and repeated sends, keyed conference replay, quota refusal, hibernation with a pending reply, restart and duplicate report. The restart reopens the control plane, local socket and SQLite log in the same process and reuses the test remote service identity. Wake is scripted. Every run revokes all grants and checks that a fresh goal is refused while the original result remains readable. Desktop delivery, human confirmation, independent process recovery and model execution still require the real run.

### Reading the measurements

Each phase logs actual person actions and prompts (both zero by construction), fake Keychain logical reads, local socket requests, node RPCs, node API requests and selected authorization checks. Checks count entries to `verify_session_instance`, `check_personal` and `personal_actor`. In-process calls, lower-level policy decisions, background transport frames and handshakes are outside the IPC and check counts. Synthetic equivalents are one paired node connection, one appointment, one batch confirmation and one later goal. These counts cannot estimate human effort.

The timer runs from the first goal submission through the source's result lookup, subtracting time spent on the test censuses. The runner reports nearest-rank p50 and p95 in microseconds over 20 fresh clean runs. The combined fault run is timed separately. CPU seconds and peak RSS cover the test process run, excluding compilation.

## Two-machine runbook

### Operator preflight

Record both build SHAs, package and lock hashes, features, OS and client versions.
Use disposable accounts, separate home directories, sockets, databases, test
key storage and synthetic seats on both machines. Never use production services,
personal profiles, the login Keychain or paid models. The fake Keychain is
process-local. Stop if isolation cannot be verified. Prepare a hosted native
secretary and distinct hosted chairs for alpha, beta and gamma on the control
plane. Save a clean pre-grant snapshot.

### Person-only checklist

1. Pair the isolated node if necessary. Start any outside client with
   `senate mcp` or use the CLI. No session registration or committee is needed.
2. Appoint the secretary. Confirm three grant lines in one batch, checking the
   secretary, chairs, short expiry, root limits 2/1/1, zero children and
   `--outside` with the node name. Verify the warning covers every program
   under your account on that machine.
3. Submit one review goal. Record the claimed name and a fresh key. Check
   `senate personal view` before acceptance. Verify the reminder, one work item
   and the report without manually relaying any goals or replies.
4. Revoke all three grants from the control plane using `senate personal revoke`.
   Check every batch for this secretary with `senate personal view`.

### Operator checks

* Before confirmation, a new goal must fail. After confirmation the same name
  and key on that machine return the same receipt to another program. A changed
  goal conflicts. An unlisted machine cannot read it. No public question appears.
* Confirm the three roots, alpha and beta conference seats and one alpha repair.
  Look up the result with `senate handover-result --name NAME --key KEY`.
  Verify report text, no ordinary team notes and no authority in the receipt.
* Compare a clean run to isolated faults. Discard a reply, restart the test
  daemon, repeat a send, sleep the secretary and disconnect the node separately.
  Record actual human actions, IPC calls and timing independently.
* After revocation, a new goal and new dispatch must fail. Verify the old
  result remains available. Leave production services untouched.

### 两机验收要点

仅使用隔离测试账户、临时目录、测试密钥和合成数据。回环演练不能替代两机验收。
配对节点，在控制面任命托管秘书并一次确认三份授权。核对允许的机器、主席、
到期时间和额度。任一客户端均可用自称和键提交或查询，不要求注册或加入委员会。
在同一账户下用同一自称和键重试应返回相同回执，改变目标应冲突。
检查一个团队事项、四条派单、会议和结果，普通团队笔记不得出现在查询结果中。
撤销全部授权后，新目标和新派单均应被拒绝，已有结果仍可查询。
