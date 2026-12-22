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

The host fixtures register the secretary and three chairs with test process ownership or owner locks. The script supplies the models' decisions. It invokes grant planning and issuance at the internal boundary around the human UI. The appointment, grants, dispatch checks, conference, reply acknowledgments, hibernation state and log replay use Senate code. The outside handover is pending. Replace direct team creation with one typed handover and acceptance, then send the evidence back on its source thread. Do not treat a note as this handover. The node client closes its socket, and a separate cut disconnects the node. A paired offline node blocks new writes. The receipt cut discards a completed result. The restart reopens daemon state and the log in the same test process. The wake is scripted.

Read each census in order as work items, personal roots, rooms, invited seats, project answers and bound slots. Compare root events with submitted slots and operations. Count room seats separately from invitation delivery. The expected end state is 1 / 4 / 1 / 2 / 4 / 4. Compare room ID and root references across the restart. A pending answer is delivered once after wake. The real run must additionally check invitation delivery and actual execution once per root.

The socket comparison changes connection reuse only. It measures 40 Ping calls per arm, including connect on a fresh socket, using nearest-rank microsecond p50 and p95. The process totals cover the whole test binary, excluding compilation. Authorization counts cover personal_actor invocations. Fake reads count both logical read paths. Fake prompts are zero by construction. All actual human action counts are zero in the fixture. Registration and binding of an outside conversation are absent, one appointment and one three-line batch are scripted, and no person intervenes for later sends. These are fixture observations only.

## Calling conversation

| Channel | Verified locally | Trusted input | Still unknown |
| --- | --- | --- | --- |
| Codex MCP | Peer process and applicable live session owner checks | Codex supplies request metadata, the shim selects the ID | Independent proof of the thread or launch purpose |
| CLI | Local peer and applicable owner checks | Explicit session or shell environment | Conversation that selected it |
| Node | Enrolled device and permitted transport scope | Node's local checks | Conversation behind that device |

In codex-cli 0.178.0 the observer saw matching threadId and x-codex-turn-metadata.thread_id on ordinary calls. Concurrent threads, a fork and a scripted child used separate helpers. Warm resume and compaction kept the helper. Cold resume kept the ID with a new helper. Two WebSocket clients using the same loaded thread shared a helper. Two separately configured servers received the same calling thread on distinct helpers. A tool shell and the observer both reported the app-server as direct parent. Parentage can rule out some callers. A match cannot establish launch purpose. The parser in senate-machine/src/mcp.rs reads request metadata separately from model arguments and other servers' results. These samples establish no guarantee for every call or client. A first binding still trusts Codex. The daemon cannot tell two clients using the same loaded thread apart.

## Two-machine runbook

### Operator preflight

Record both candidate SHAs, package hashes, lock hashes, features, macOS and Desktop versions. Require the candidate with handover, source display and revocation. Use separate disposable OS test accounts or isolated VMs on both machines, separate HOME, CODEX_HOME, Senate homes, socket paths, databases, authority stores, session directories, ports and synthetic committees. Configure one Senate MCP entry. Verify the actual Desktop backend, helper paths and socket destinations before any grant. A different shell HOME alone cannot isolate an already running GUI or the system pairing policy.

Only use the authorized test link, a local non-billed model suitable for real Desktop, isolated service instances and test key storage. Verify every key-using test process initializes its fake Keychain. The fake is process-local. If the candidate needs login Keychain access, cannot recover test keys on restart, shares a normal daemon, or needs a personal login, stop and record the blocker. No persistent configuration, production seats, normal installs, SSH confirmations or live conferences. Check reader compatibility with `senate setup remote devices` in the isolated Studio environment. Prepare one hosted native secretary and three distinct hosted chairs for alpha, beta and gamma. Preserve a clean pre-grant snapshot.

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
