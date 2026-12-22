# S9.7 verification

**Loopback cannot qualify the two-machine flow.** The person accepted reliance on Codex for the calling thread only for the isolated MacBook → Studio test. This leaves everyday use unapproved. Keep personal dispatch off outside the test.

## Reproduce on macOS

Run from a clean checkout root with the configured stable Rust toolchain. The channel observation also needs Python 3, Node with WebSocket support and the installed Codex CLI. Observe the shared host's QUIET window.

```sh
mkdir -p target
python3 scripts/acceptance/channel.py
scripts/acceptance/run.sh
```

The first script runs the CLI app-server with an empty environment apart from paths, temporary HOME and CODEX_HOME, two named read-only stdio observers and a loopback Responses stub. It prints app-server and observer PIDs followed by both metadata fields. No login, Desktop or paid model is involved. The child is a scripted local model fixture. The second script runs an ignored debug test in a fresh process with an isolated home, real Senate machine fronts, Unix sockets, a loopback mTLS node and an embedded Senate server with SQLite. It uses the test listener's file key, enables the fake Keychain before setup and never answers a confirmation dialog.

The rehearsal requires SINS 0.5.0 at a8fd03a. Set `SINS_CANDIDATE` to the unpacked crate directory if it is outside `../../senate-s9/upstream/a8fd03a/sins-0.5.0`. The runner checks the packaged revision and uses a locked Cargo path patch.

### What runs

Two registered Codex sessions on one node share the test process as owner and have separate live child processes for the MCP helpers. The fixture supplies metadata and the peer PID at the node handler boundary. The node verifies ownership and sends the handover over mTLS. The hosted secretary and three chairs have synthetic registrations and owner records. Appointment and grant planning and issuance use internal calls around the confirmation UI. Only A on laptop is named. The secretary accepts, dispatches and reports through Unix IPC. The script supplies chair decisions and appends answers. The source reads its thread through the node and checks the typed report, recipient, room and project request and answer references.

Each census checks one handover root separately, then work items, project request roots, rooms, invitations written in project logs, project answers and bound slots. It verifies distinct slots and reconciles them with submitted operations. Repeated observations of the same state collapse into one entry for comparison with the clean sequence. The final counts must be **1 / 4 / 1 / 2 / 4 / 4**.

The fault run combines B's refusal, a changed goal under A's key, helper exit and replacement, concurrent retries before acceptance, replay after acceptance, duplicate acceptance, node disconnect, a discarded dispatch result, overlapping and repeated sends, keyed conference replay, quota refusal, hibernation with a pending reply, restart and duplicate report. The restart reopens the control plane, local socket and SQLite log in the same process and reuses the test remote service identity. Wake is scripted. Every run revokes all grants and checks that a fresh goal is refused. Desktop delivery, human confirmation, independent process recovery and model execution still require the real run.

### Reading the measurements

Each phase logs actual person actions and prompts (both zero by construction), fake Keychain logical reads, local socket requests, node RPCs, node API requests and selected authorization checks. Checks count entries to `verify_session_instance`, `check_personal` and `personal_actor`. In-process calls, lower-level policy decisions, background transport frames and handshakes are outside the IPC and check counts. Synthetic equivalents are two session registrations and bindings, one appointment, one batch confirmation and one later goal. These counts cannot estimate human effort.

The timer runs from the first goal submission through the source's thread read, subtracting time spent on the test censuses. The runner reports nearest-rank p50 and p95 in microseconds over 20 fresh clean runs. The combined fault run is timed separately. CPU seconds and peak RSS cover the test process run, excluding compilation.

## Calling conversation

| Channel | Verified locally | Trusted input | Still unknown |
| --- | --- | --- | --- |
| Codex MCP | Peer process and applicable live session owner checks | Codex supplies request metadata, the shim selects the ID | Independent proof of the thread or launch purpose |
| CLI | Local peer and applicable owner checks | Explicit session or shell environment | Conversation that selected it |
| Node | Enrolled device and permitted transport scope | Node's local checks | Conversation behind that device |

In codex-cli 0.178.0 the observer saw matching threadId and x-codex-turn-metadata.thread_id on ordinary calls. Concurrent threads, a fork and a scripted child used separate helpers. Warm resume and compaction kept the helper. Cold resume kept the ID with a new helper. Two WebSocket clients using the same loaded thread shared a helper. Two separately configured servers received the same calling thread on distinct helpers. A tool shell and the observer both reported the app-server as direct parent. Parentage can rule out some callers. A match cannot establish launch purpose. The parser in senate-machine/src/mcp.rs reads request metadata separately from model arguments and other servers' results. These samples establish no guarantee for every call or client. A first binding still trusts Codex. The daemon cannot tell two clients using the same loaded thread apart.

## Two-machine runbook

### Operator preflight

Record both candidate SHAs, package hashes, lock hashes, features, macOS and Desktop versions. Require the candidate with handover, source display and revocation. Use separate disposable macOS test accounts on both machines, separate HOME, CODEX_HOME, Senate homes, socket paths, databases, authority stores, session directories, ports and synthetic committees. Configure one Senate MCP entry. Verify the actual Desktop backend, helper paths and socket destinations before any grant. A different shell HOME alone cannot isolate an already running GUI or the system pairing policy.

Only use the authorized test link, a local non-billed model suitable for real Desktop, isolated service instances and test key storage. The fake Keychain is process-local. Real daemons require separate approval for file storage in both test accounts. Check the effective store before creating keys and after restart. Stop if file storage cannot be verified. If the candidate needs login Keychain access, cannot recover test keys on restart, shares a normal daemon, or needs a personal login, stop and record the blocker. No persistent configuration, production seats, normal installs, SSH confirmations or live conferences. Check reader compatibility with `senate setup remote devices` in the isolated Studio environment. Prepare one hosted native secretary and three distinct hosted chairs for alpha, beta and gamma. Preserve a clean pre-grant snapshot.

### Person-only checklist

1. Start isolated Desktop externally on the MacBook and open synthetic conversations A and B. Authorize the isolated device link once if needed. Record first registration and binding separately. Verify A and B return distinct session names with MCP whoami. Record helper process lifetime and metadata for A/B/A and overlapping calls. Stop on ambiguous identity or unexpected sharing across IDs.
2. Appoint the named Studio secretary and confirm one batch listing only A's exact machine and session, the three committees and chairs, short expiry, root limits 2/1/1 and zero child quota. Check the displayed control plane and names. Stop if the source is missing.
3. Give A the single review goal. The operator checks B's refusal first and A's acceptance as the actual goal. No manual relay, dispatch script or additional routine confirmation. At the scheduled interruption close and reopen only the test Desktop if human action is required.
4. At teardown, on isolated Studio use `senate personal view`, then `senate personal revoke <grant-id>` for each of the three recorded IDs. Verify all three show revoked in a fresh view. Leave the test accounts available until the operator confirms the source check below.

### Operator checks

* B's fresh handover must be refused without a team item or slot. A's one goal produces one durable receipt, one linked team item, three project roots, one isolated conference with alpha and beta seated, replies and one additional unlisted alpha repair. Follow the original thread for typed state and verifiable room, root, answer and evidence references. Keep creation, delivery, acceptance, dispatch, answer and requester acceptance separate.
* Compare a clean control with one fault at a time in fresh isolated copies. Stop Desktop after creation, sleep the secretary before a reply, discard a receipt, restart only the test daemon, repeat a send and overlap identical sends. Match operation IDs, grant and slot, room ID, invitation targets, replies and execution records at each cut and after recovery. For unknown results read the original operation. Never create a second room to resolve uncertainty. Test changed content, excess quota, revoked authority, replacement, identity conflict and sensitive operations separately. Require refusal or independent human approval.
* Record human actions separately for pairing, first registration, binding, appointment, confirmation, later goals, injected faults and cleanup. Count actual IPC calls by method, logical key reads, prompts seen and authorization checks per phase. Record monotonic latencies with sample counts, p50/p95, CPU seconds and peak RSS per process on each host. Keep implementation, load and inputs fixed for each comparison. Do not infer prompts from reads or substitute socket timing for goal latency.
* After revocation enumerate every batch for this test secretary. Require no live source on any batch. Check a fresh operation from A is denied specifically for lack of authority, with no new item, root or slot. A replayed historical receipt or quota refusal alone cannot establish removal. If the candidate lacks source visibility, mark cleanup unverified and block acceptance. Remove only test pairings and stop only test instances. Retain sanitized evidence. On any duplicate, unknown outcome, unintended prompt or isolation failure stop new work, revoke test authority and preserve the isolated snapshot for review.

### 两机验收要点

回环演练不能替代真实两机验收。仅本次隔离测试接受由 Codex 声明调用对话的剩余风险，未批准日常使用。测试人员先核对两端独立的系统测试账号、Senate 目录、CODEX_HOME、套接字、测试密钥和合成席位。禁止接触日常服务、登录钥匙串、个人账号及付费模型。若无法隔离，记录阻塞并停止。

本人按上方清单操作一次。外部启动隔离 Desktop，打开 A、B 两个测试对话，按需配对。任命 Studio 托管秘书，在一次确认中仅指定 A 的机器和会话以及三份限额授权。先验 B 被拒，再由 A 发起唯一目标。后续无需手工脚本、复制中转或额外确认。中断测试仅关闭测试客户端。结束时由本人逐份撤销，核对三份均已撤销，再核查所有批次无有效来源。A 的新操作须因无授权被拒，且不得新增事项、请求或额度消耗。无法核实则不得签收。
