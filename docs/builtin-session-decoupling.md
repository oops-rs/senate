# Built-in Session Decoupling

This document records the architecture, capability ownership matrices, crate dependency boundaries, state machines, security invariants, recovery rules, and stage-by-stage ablation evidence for decoupling Senate's core coordination from its optional in-process model engine (`senate-speaker` / `Basis`).

---

## 1. Motivation & Problem Statement

Senate is a long-lived deliberation and governance system for people and autonomous coding agents. Its organizational guarantees — committee logs, roster authority, deterministic request gating, secretary ordering, hibernation failover, thread maintenance, chat transport, and committee memory — must hold even when:

- the in-process Built-in Session (`senate-speaker`) is disabled in configuration or compiled out of `senated` (`--no-default-features`),
- a model provider is unreachable, rate-limited, or unconfigured (zero model API keys on the server),
- an external Secretary handles work while native, ACP and A2A participants retain their existing permissions,
- an appointed secretary hibernates, fails to wake, or has its appointment revoked mid-flight, or
- `senated` restarts after a crash.

### Coupling Observed Prior to Refactoring

Before this refactoring, `senate-speaker` bundled deterministic Senate coordination inside the same actor as `BasisBrain`:

1. **Authorization & root triage coupling:** `RULE_OWN_AGENT`, `BatchPlan` scope checks (`authorize_dispatch`), `SeatGrant` checks (`authorize_seat_grant_event`), and `RULE_REQUEST` owner-parking lived inside `senate-speaker/src/engine/tasks.rs` behind `Engine::judges()`. When Built-in was off, `/v1/me` reported `triaged = false`: local bridges cancelled every root `BatchDispatch` (`"no scope check"`) and ceased server-side `RULE_REQUEST` parking. Conversely, disabling `Duty::Triage` in `<committee>.secretary.toml` while Built-in was on left `Me.triaged = true`, stalling ordinary questions on `triage_wait`.
2. **Thread maintenance coupling:** Closing open questions addressed to unseated agents or departed child seats (`gone.rs`) and posting deterministic hold notices on messages to offline child Senates (`offline.rs`) ran only inside `senate-speaker` when `DeskTurn::Acting` held.
3. **Secretary selection & hibernation divergence:** Server away-cover (`ServerHub::present_secretary`), machine desk pushing (`Shared::desk_pusher`), and `senate-speaker` desk turns (`Engine::desk_turn`) used separate availability checks that did not distinguish demand-wakeable hibernation (`Hibernated { wakeable: true }`) from `Failed`, `ExplicitlyStopped`, or non-wakeable sleeping sessions.
4. **Chat surface startup gate:** `senated::Assembly` rejected any mounted `ChatSurface` or `ChatGateway` with `AssemblyError::SurfaceWithoutSpeaker` whenever `session.is_none()`, even when a human principal or external agent presided as Speaker.
5. **Memory & digest starvation without Built-in:** Digest scheduling, human-edit validation, and `BriefTop` refreshes ran exclusively inside `senate-speaker/src/engine/memory.rs`. In a real historical deployment presided over by a human Speaker with an external Codex desk secretary and Built-in disabled (43 committees, 12,103 events, 1,684 answers, 1,625 checkpoints), the logs accumulated **0 digests** and **1 memory point**. In addition, `discussion_after` drained early events when more than `DIGEST_WINDOW` (200) events queued up while advancing `through` to the log tail.
6. **Compile-time SDK coupling:** `senated` unconditionally compiled `senate-speaker`, `senate-work`, and the `basis` / `mentra` LLM SDKs into every daemon binary.

---

## 2. Conceptual Distinction: Person, Role, and Session

Senate strictly separates **who holds authority** (principals and agents on the roster), **which organizational office acts** (roles), and **how an execution runtime runs** (sessions).

```text
Applications & Surfaces
  ├── senate (CLI), Senate.app / iOS, ChatGateway + ChatCoordinator, Embedded Assembly
Senate Coordination (Model-Free: senate-core, senate-log, senate-server, senated)
  ├── Roster, Principals & Seats       ├── Unified Secretary Dispatch
  ├── Append-Only Event Log            ├── Gone-Seat & Child-Offline Lifecycle
  ├── Deterministic Triage & Authz     ├── MemoryFold, Forward Digest Batching & Brief
  └── Intelligent Task Delegation      └── Deterministic Chat Coordinator
Intelligent Workers (Replaceable Runtimes)
  ├── External Native Sessions (Hosted Claude Code, Codex, Antigravity agy)
  ├── Managed / External Protocol Sessions (ACP, A2A v1.0)
  └── Optional Built-in Model Session (senate-speaker on Basis, feature = "builtin-speaker")
```

### Principals vs Agents

| Roster Entity | Kind | Authority Boundary |
| :--- | :--- | :--- |
| **Person** | `PrincipalKind::Person` | Human decision-maker. May confirm formal `Decision`s and v1 `Proposal`s, issue `BatchPlan`s, `SeatGrant`s, `ExecutionProxyGrant`s, and `IntelligentTaskGrant`s, edit/delete memory (`/correct`, `/forget`), and invoke `RULE_OWN_AGENT` on agents they own. |
| **Team / Service** | `PrincipalKind::Team`, `PrincipalKind::Service` | Non-human principals that may authenticate tokens and own automated seats, but **never** satisfy `PrincipalKind::Person` checks (`Roster::human_people()`, `human_request_caller()`, `RULE_OWN_AGENT`, or `SetIntelligentGrant`). |
| **Agent** | Seated `SenatorName` | Operated by an owning principal. Cannot self-authorize cross-principal `Kind::Request`s, approve human permission prompts, or override human memory corrections. |
| **Guest** | `Address::Guest` | Unauthenticated or external platform user. May ask questions where admitted; never mutates governance state, bindings, or memory. |
| **Child Senate** | `ChildSenate` | Nested Senate registered under a parent principal as its Speaker (`<child>::<committee>::speaker`). |

### Organizational Roles vs Execution Sessions

| Concept | Definition | Examples |
| :--- | :--- | :--- |
| **Speaker** (`Office::speaker`) | The single presiding senator of a Senate. | A human `Person` (e.g. `senator::alice`), a designated `Agent`, an upward parent principal, or (on an unattended root) the Built-in Session. |
| **Chair** (`Address::Chair`) | The presiding senator of one committee, folded deterministically from the committee log (`ChairFold`). | Explicit `meta.chair` assignee, first seated agent, or committee creator. |
| **Secretary** | A senator appointed to act on behalf of a principal or on the Speaker's desk (`Office::desk`, `Roster::secretaries_of`, or a person's private `secretary_work` team). | Desk secretary, personal away-cover secretary, companion fork, execution proxy holder, or scoped intelligent-task worker. |
| **Session** | A concrete runtime instance acting for an agent senator. Replaceable without changing the Senate's governance rules. | Hosted native session (`claude-<uuid>`, `codex-<id>`, `agy-<id>`), ACP session, A2A v1.0 endpoint, or the optional in-process Built-in Model Session (`senate-speaker`). |

Crucially, **`Built-in Session enabled` is never synonymous with `Speaker exists`, `Triage active`, `Memory active`, or `Chat Gateway active`**.

---

## 3. Previous Capability Ownership Matrix (Phase 0 Baseline)

Categories used during the Phase 0 audit of all 44 production modules across `crates/senate-speaker` and `crates/senate-work`:
- **`A`**: Already independent of Built-in / LLM (reusable library, test double, or already running outside Built-in).
- **`B`**: Deterministic without LLM, previously trapped inside `senate-speaker`.
- **`C`**: Hybrid — Senate deterministically schedules, tracks, validates, and enforces; an intelligent worker only drafts or judges.
- **`D`**: Pure model implementation, prompt engineering, or model workspace runtime.
- **`E`**: Application / enterprise embedder policy & configuration seam.

| # | Capability / Module | Cat | (1) Previous Location | (2) Previous Entry Point | (3) Data Ownership | (4) Sched. by Built-in? | (5) Truly Req. LLM? | (6) Req. Speaker ID? | (7) Req. Secretary ID? | (8) Human Authz? | (9) Previous Behavior (Built-in Off) | (10) Previous Behavior (Model Down) | (11) Target Bucket | (12) Planned Migration | (13) Compatibility Contract | (14) Baseline Tests |
| :--- | :--- | :---: | :--- | :--- | :--- | :---: | :---: | :---: | :---: | :---: | :--- | :--- | :--- | :--- | :--- | :--- |
| 1 | Crate surface & re-exports (`lib.rs`) | A | `senate-speaker/src/lib.rs:1-152` | Crate facade | None | No | No | No | No | No | Types compiled into `senated` | Unaffected | `senate-speaker` (optional) + `senate-core` | Re-export moved primitives from `senate-core` | Public `senate-speaker` API intact when enabled | Workspace check |
| 2 | Actor mailbox, pumps & `Settle` (`actor.rs`) | B | `senate-speaker/src/actor.rs:41-424` | `Speaker::spawn` | Actor mailbox & `AbortOnDrop` timers | Yes | No | No | No | No | Not spawned; `settle_speaker` no-op | Alive; retries Hub/Surface stalls (`2s`) | `senated` (`ChatCoordinator`) + optional `senate-speaker` | Supervise model-free `ChatCoordinator` when `session.is_none()` | Preserve `idle_probe` for update restarts | `senated` assembly & settle tests |
| 3 | Timezone & daily clock (`clock.rs`) | A | `senate-speaker/src/clock.rs:1-141` | `cards.rs`, `memory.rs`, `render.rs`, `prompt.rs` | Pure value (`Zone`) | No | No | No | No | No | Unused when Speaker off | Unaffected | `senate-speaker` (pure utility) | Keep DST-safe wall-clock helper | IANA timezone validation unchanged | `clock.rs` DST unit tests |
| 4 | Deterministic event & operation IDs (`ids.rs`) | A | `senate-speaker/src/ids.rs:1-218` | Every `Hub::append` & `ChatSurface` post; `chat::sim` | Derived ULID `EventId` & 64B `operation_id` | No | No | No (`"senate-speaker\0"` hash prefix) | No | No | Only `sim.rs` called `operation_id` | Unaffected | `senate-core` (`derived_ids.rs`) | Move verbatim to `senate-core`; re-export in `senate-speaker` | **Preserve `"senate-speaker\0"` SHA-256 prefix & `"senate:<epoch>:..."`** | `derived_ids.rs` golden tests |
| 5 | Speaker & subsystem config (`config.rs`) | E | `senate-speaker/src/config.rs:1-553` | `SenatedConfig` / `SecretaryConfigs` | Config DTOs | No | No | No | No | No | Loaded but unused | Deadlines still govern timeouts | `senated` (`#[cfg(feature = "builtin-speaker")]`) + `senate-server` | Gate Built-in config behind `builtin-speaker` feature | Keep TOML `[model]`, `[speaker]`, `secretary.toml` | Config deserialization tests |
| 6 | Layered `secretary.toml` & `Duty` (`secretary.rs`) | C | `senate-speaker/src/secretary.rs:1-1652` | Actor refresh & `senated secretary show` | `secretary.toml` & `<committee>.secretary.toml` | Actor msg + CLI | No | No | Yes (`self.me`, `Duty`) | Local file operator | CLI worked; hot-reload notices off | Keeps last valid config | `senate-speaker` + dynamic `ServerHub::set_built_in_triage` | Propagate live `Duty::Triage` to `ServerHub` | Preserve `secretary.toml` schema & `explain()` | `tests/secretary.rs` |
| 7 | Fixed slash-command & confirmation syntax (`syntax.rs`) | A | `senate-speaker/src/syntax.rs:1-991` | `respond_to_mention`, `on_unbound`, `on_chat` | Stateless parser | No | No | No | No | No | Unreachable in bound groups (except IPC `/bind`) | 100% functional before `Brain` | `senated` (`ChatCoordinator` slash parser) + `senate-speaker` | Provide deterministic slash parsing in `ChatCoordinator` | Zh/En command aliases & `/decide --supersedes` | `syntax.rs` & `chat_without_builtin.rs` |
| 8 | External tool embedder seam (`external.rs`) | E | `senate-speaker/src/external.rs:1-241`, `basis_brain/external_tool.rs` | `Assembly::external_tools` | Embedder external systems | Built-in turn | Yes | Embedder-defined | Yes | Simulated chat forced to guest | Not mounted when Built-in off | Not invoked on model error | `senate-speaker` (optional embedder seam) | Keep in `senate-speaker` under `builtin-speaker` | Simulated-chat guest downgrade invariant | `tests/agent.rs`, `tests/basis_brain.rs` |
| 9 | `Brain` trait & fallback rules (`brain.rs`) | C | `senate-speaker/src/brain.rs:1-1007` | 12 `Engine` judgment/drafting points | Trait DTOs | No | Trait abstracts LLM; `rule_*` deterministic | No | No | Outputs never authorize | Unused when Built-in off | Default rules run without LLM | `senate-core` (deterministic triage) + `senate-speaker` (`Brain`) | Extract hard authorization rules to `senate-core::triage` | `p_needs_human >= 0.5` threshold unchanged | `brain.rs` & `triage.rs` unit tests |
| 10 | `ScriptedBrain` test double (`scripted.rs`) | A | `senate-speaker/src/scripted.rs:1-477` | Test harnesses | In-memory scripted queues | No | No | No | No | No | Test-only | Simulates `BrainError` / hang | `senate-speaker` (`testing`) | Retain for Built-in integration suites | Unchanged `ScriptedBrain` API | `senate-speaker` test suites |
| 11 | `BasisBrain` runtime, prompts & probe (`basis_brain/*`) | D | `senate-speaker/src/basis_brain.rs` + 5 submodules | `Engine` `Brain` calls + `check-model` | `<data_dir>/speaker/<committee>/` | Yes + CLI | **Yes** (100% LLM runtime) | No | Yes | Read-only tools only | `check-model` CLI ran; runtime off | `primary -> retry -> fallback -> BrainError` | `senate-speaker` (compiled out without `builtin-speaker`) | Gate behind `senated` `builtin-speaker` feature | `ModelReport` & untrusted prompt framing | `tests/basis_brain.rs`, `tests/model_check.rs` |
| 12 | Bilingual formatting (`render.rs`, `render/*`) | A | `senate-speaker/src/render.rs:1-5332` + 3 submodules | `Engine` & submodules | Stateless formatting | No | No | Role labels | `[senator::<acted_by>]` | No | Not called when Built-in off | 100% deterministic | Shared notices in `senate-core::{triage,lifecycle}` + `ChatCoordinator` + `senate-speaker` | Move triage/gone/child-offline strings to `senate-core` | `[senator::x]` bracket format & Zh/En copy | `render.rs`, `triage.rs`, `lifecycle.rs` tests |
| 13 | `"speaker"` log cursor & replay (`engine.rs`) | B | `senate-speaker/src/engine.rs:1446-1856` | `SpeakerMsg::Event` / `Resync` | `Hub::cursor("speaker")` | Yes | No | No | No | Respects `CommitteeVisibility` | `"speaker"` cursor never advanced | Advances deterministically | `senated` (`ChatCoordinator` `"speaker"` cursor) + `senate-speaker` | Share `"speaker"` cursor when `ChatCoordinator` runs | Zero duplicate re-mirroring across transitions | `chat_without_builtin.rs`, `continuity.rs` |
| 14 | Log-to-chat mirroring (`engine.rs`) | B | `senate-speaker/src/engine.rs:2302-2708` | `Engine::act` | `MirrorRef` table | Yes | No | Posts via `ChatSurface` | Stamps `acted_by` | Respects private visibility | **Broken**: answers/decisions never mirrored to chat | 100% functional | `senated` (`ChatCoordinator::mirror_committee_event`) | Implement durable `MirrorRef` + `operation_id` relay in `ChatCoordinator` | Identical `MirrorRef` & `operation_id` deduplication | `chat_without_builtin.rs`, `flows.rs` |
| 15 | Group `/bind`, `/unbind` & unbound mentions (`engine.rs`) | B | `senate-speaker/src/engine.rs:3192-3241`, `3622-3757` + `gateway_ipc/bind.rs` | `UnboundMention` or bound `Kind::Chat` | `Kind::Binding` | Yes (except IPC first `/bind`) | No for `/bind` & `/unbind` | `from: Speaker`, `on_behalf_of: person` | No | Roster person required | In-process chat failed startup; bound `/unbind` dead | Slash `/bind` & `/unbind` worked | `senated` (`ChatCoordinator` + `gateway_ipc`) | Handle `/bind`, `/unbind` & unbound guidance in `ChatCoordinator` | `BindingPayload` & `#bind-origin`/`#bind-confirmation` | `chat_without_builtin.rs`, `gateway_ipc` tests |
| 16 | Read-only chat commands: `/status`, `/brief`, `/memory` (`engine.rs`) | B | `senate-speaker/src/engine.rs:3418-3620` | Slash commands in bound groups | Reads `Hub::{brief,presence,tasks,memory_search}` | Yes | No | Replies via `ChatSurface` | Filters `self.me` | Roster / group access | **Dead when Built-in off** | 100% functional | `senated` (`ChatCoordinator::execute_slash`) | Serve `/status`, `/brief`, `/memory` (`/记忆`) deterministically | Zh/En output & `MirrorRef` idempotency | `chat_without_builtin.rs`, `model_down.rs` |
| 17 | Human `/decide`, `/forget`, `/correct` (`engine.rs`) | B | `senate-speaker/src/engine.rs:3759-3899`, `4050-4218` | Slash commands in chat | Appends `Kind::Decision` or `MemoryPayload` `Kind::Note` | Yes | No | `/decide` as person; memory ops `on_behalf_of: person` | No | Roster person only; simulated blocked | **Dead when Built-in off** | 100% functional | `senated` (`ChatCoordinator::execute_slash`) + `senate-core::MemoryFold` | Execute `/decide`, `/forget`, `/correct` directly in `ChatCoordinator` | `MemoryPayload` wire format & simulated guard | `chat_without_builtin.rs`, `memory_decoupling.rs` |
| 18 | In-chat confirmation restatement (`Pending`, `engine.rs`) | B | `senate-speaker/src/engine.rs:396-460`, `4249-4572` | Mutating Built-in chat intents | In-memory `Pending` (TTL 600s) | Yes | No | Posts restatement | No | Same person & thread within TTL | Inactive when Built-in off | Worked for slash commands | `senate-speaker` (for conversational/plan restatements) | Keep in `senate-speaker`; direct slash commands in `ChatCoordinator` validate authority inline | Re-verify human authority at execution | `tests/confirm.rs` |
| 19 | Thread reply relay & `/tell <target> <msg>` (`engine.rs`) | C | `senate-speaker/src/engine.rs:2548-2672`, `3243-3416` | Mirrored thread reply or `/tell` | Appends addressed event + `MirrorRef` | Yes | No for explicit `/tell`; NL `@Bot` needs worker | `from: Speaker`, `on_behalf_of: sender` | Desk worker handles `@Bot` | Guests cannot emit `Request` | **Broken**: `/tell` and `@Bot` mentions unanswered | `/tell` worked; NL `@Bot` returned unavailable | `senated` (`ChatCoordinator`: `/tell` + `@Bot` -> `Address::Speaker` desk question) | Route `/tell` deterministically; delegate free-text `@Bot` to Speaker's desk (`coord-desk`) | `MirrorRef` threading back to user message | `chat_without_builtin.rs` |
| 20 | Directed-question fallback timer & cover (`engine.rs`) | C | `senate-speaker/src/engine.rs:2783-3024` | `Kind::Question` to agent (`60s` / `0s`) | Open timers; `meta.provisional` / `DocketPage::covered` | Built-in timer; server docket for agents | Timer deterministic; checkpoint draft uses worker | `Address::Speaker` or `Address::Senator(sec)` | `Duty::Cover` / `secretary_cover` | Never covers `Kind::Request` | External agent secretaries already covered via `DocketPage::covered` | Wrote deterministic `provisional` holding answer | `senate-server` (`DocketPage::covered` + `OfflineCover` task) + `senate-machine` + optional `senate-speaker` | Unify away-cover availability (`select_away_cover_secretary`) & support `OfflineCover` task | Preserve `meta.provisional = true` & `meta.takeover` | `intelligent_tasks.rs`, `secretary.rs` |
| 21 | `brief_top` narrative summary (`engine.rs`) | C | `senate-speaker/src/engine.rs:3031-3146` | `Kind::Decision` -> `TopDue` (30s debounce) | `Kind::Note` (`meta.brief_top = true`) | Yes | **Yes** (drafting), guarded by retired-line check | `from: Address::Speaker` | `meta.acted_by` | Never resurrects human-retired lines | Never written when Built-in off | Skipped; base `Brief` stayed valid | `senate-server` (`IntelligentTaskKind::BriefTop` + `MemoryFold` guards) + `senate-core::BriefTop` | Discover stale/missing `BriefTop` on `ServerHub`, validate against `retired_lines` & `input_revision`, track `through` & `stale` | Additive `BriefTop.{through, stale}` fields | `memory_decoupling.rs`, `intelligent_tasks.rs` |
| 22 | Multi-turn Agent Mode (`engine/agent.rs`) | D | `senate-speaker/src/engine/agent.rs:1-710` | `@Bot <free text>` in `SpeakerMode::Agent` | In-memory multi-turn session + `Pending::Plan` | Yes | **Yes** (`Brain::converse` tool loop) | Bot surface | Built-in conversational session | Numbered restatement for mutations | Off when Built-in disabled | Replied `brain_unavailable` | `senate-speaker` (optional `builtin-speaker` feature) | Keep in `senate-speaker`; free-text `@Bot` without Built-in delegates to Speaker desk | Simulated chat guest downgrade | `tests/agent.rs` |
| 23 | Companion `[Agents]` chat group (`engine/agents.rs`) | B | `senate-speaker/src/engine/agents.rs:1-397` | Bind/Unbind, `/invite`, `/output` | `GroupRole::Agents` bindings & `meta.output_level` | Yes | No | `from: Address::Speaker` | No | Roster person required | Inactive when Built-in off | Functional when Built-in actor ran | `senate-speaker` (optional extended surface feature) | Keep in `senate-speaker`; core People-group `/bind` & `/unbind` in `ChatCoordinator` | `BindingPayload` wire compatibility | `tests/agents.rs` |
| 24 | Ambient group-chat agreement spotting (`engine/agreement.rs`) | C | `senate-speaker/src/engine/agreement.rs:1-509` | Multi-person chat burst -> `120s` quiet | Appends candidate proposal `Kind::Note` | Yes | **Yes** (consensus detection) | `from: Address::Speaker` | `meta.acted_by` | **Zero decision force without human confirmation** | Off when Built-in disabled | Silently skipped | `senate-server` (`IntelligentTaskKind::AgreementCheck` -> candidate v1 `ProposalPayload` note) + optional `senate-speaker` | Validate `AgreementCheck` submissions on `ServerHub` as candidate proposals only | Never writes formal `Kind::Decision` | `intelligent_tasks.rs`, `tests/agreement.rs` |
| 25 | People-group announcement projection (`engine/announcement.rs`) | B | `senate-speaker/src/engine/announcement.rs:1-408` | Committee/decision/memory change | `ChatSurface::set_announcement` | Yes | No | `ChatSurface` | Filters `self.me` | Clears private committees | Inactive when Built-in off | Functional when Built-in actor ran | `senate-speaker` (optional extended surface feature) | Keep in `senate-speaker`; `ChatCoordinator` serves `/brief` & `/status` on demand | Private-committee guard preserved | `tests/announcement.rs` |
| 26 | Per-task & pinned chat cards (`engine/cards.rs`) | B | `senate-speaker/src/engine/cards.rs:1-540` | Task/status events & midnight timer | `MirrorRef` (`#card`, `#pinned-*`) | Yes | No | `ChatSurface` | No | Private & `OutputLevel` guards | Inactive when Built-in off | Functional when Built-in actor ran | `senate-speaker` (optional extended surface feature) | Keep in `senate-speaker`; `ChatCoordinator` mirrors primary committee events | `#card` mirror targets unchanged | `tests/surface.rs` |
| 27 | Desk authority, crossings & secretary cover (`engine/desk.rs`) | C | `senate-speaker/src/engine/desk.rs:1-682` | `on_crossing`, `cover_by`, `desk_turn` | `Address::Speaker` (`acted_by`) & `Senator(me)` | Built-in worker; MCP `speaker` for agents | `desk_turn` deterministic; crossing/cover judgment by worker | Crossings as `Speaker` | `office.desk` priority | Never forwards unauthorized `Request` | External agent Speakers/secretaries handled desk, **but** `desk_turn` ignored wakeable hibernation & `judges()` ignored `desk_turn()` | Fell back to `Crossing::Leave` / `up_the_chain` | `senate-core::secretary_dispatch` + `senate-server` (`is_triaged`) + `senate-machine` (`desk_pusher`, `reconcile_desk_items`) + optional `senate-speaker` | Unify `select_desk_turn` across `senate-speaker`, `senate-server`, and `senate-machine` | `meta.acted_by`, `meta.origin`, `"desk-revoked"` | `tests/desk.rs`, `secretary_dispatch.rs` |
| 28 | 1:1 Direct-Message human approvals (`engine/direct.rs`) | B | `senate-speaker/src/engine/direct.rs:1-954` | Single-person escalation / action confirm | `Hub::registry("speaker:direct-approval:v1:*")` | Yes | No | `ChatSurface::post_direct` | No | Strict sender, TTL & thread-state check | DMs dropped when Built-in off | Functional when Built-in actor ran | `senate-speaker` (DM cards) + `ChatCoordinator::on_direct` (deterministic DM guidance) | `ChatCoordinator` answers DMs deterministically instead of dropping silently | `speaker:direct-approval:v1:` schema preserved | `tests/direct.rs`, `chat_without_builtin.rs` |
| 29 | External bot admission & `ExternalBotSeat` calls (`engine/external_bots.rs`) | C | `senate-speaker/src/engine/external_bots.rs:1-692` | Bot `Kind::Chat` & outbound `@bot` calls | `Hub::external_bot_seats`, `meta.bot_call_id` | Yes | No for policy/taint & call correlation | `from: Address::Speaker` | No | Query-only taint ceiling (`Kind::Question` only) | Bot chat ignored when Built-in off | Policy & correlation worked | `senate-server` (`ExternalBotSeatFold` storage) + `ChatCoordinator` (ignores bot loops) + `senate-speaker` | Server retains bot-seat registry; `ChatCoordinator` filters bot traffic safely | Query-only taint ceiling preserved | `tests/external_bots.rs`, `bot_seats.rs` |
| 30 | Closing open questions to gone seats (`engine/gone.rs`) | B | `senate-speaker/src/engine/gone.rs:1-160` | `Engine::act` on `Flow::Done` | Appends `Kind::Note` (`meta.seat_removed`) | Yes (only when `DeskTurn::Acting`) | **No** (0 LLM calls) | `from: Address::Speaker` | Gated on `DeskTurn::Acting` | Never marks human people gone | **Broken**: questions to unseated agents stayed open forever in `Brief`! | Worked when Built-in ran | `senate-core::lifecycle` + `senate-server` (`ServerHub::close_gone_seat_questions`) | Run automatically in `ServerHub` on unseat, child seat report, and startup catch-up | Preserve `["seat-removed", committee, seq]` ULID | `deterministic_lifecycle.rs`, `lifecycle.rs` |
| 31 | Structured v1 Governance chat cards (`engine/governance.rs`) | B | `senate-speaker/src/engine/governance.rs:1-1869` | `ProposalPayload` events & `/proposal`, `/agenda`, `/order` | `ServerHub` owns proposals/agendas/orders; `governance.rs` renders cards | Chat cards by Built-in; domain in `senate-server` | No | `ChatSurface` cards | No | Revision-pinned human votes; verbatim `ActionSpec` | Server HTTP/CLI governance worked; chat cards inactive | Worked when Built-in ran | `senate-server` (authoritative governance engine) + `senate-speaker` (rich chat cards) | Keep governance domain & standing-order engine 100% model-free in `senate-server` | Revision-pinned `expected_revision` invariant | `tests/governance.rs` |
| 32 | Committee digesting & durable memory extraction (`engine/memory.rs`) | C | `senate-speaker/src/engine/memory.rs:1-628` | `DigestDue` (Daily & Quiet timers) | Appends `meta.digest` & `meta.memory` notes | Yes | **Yes** (drafting), wrapped in 7 deterministic validation rules | `from: Address::Speaker` | `meta.acted_by` | Subordinate to human `/correct` & `/forget` | **0 digests / 0 automatic memory points**; also `>200` window truncated early events! | Skipped without advancing `through` | `senate-core::memory` (`MemoryFold` guards + `is_digest_activity`) + `senate-server` (`scan_due_memory_tasks`, forward batching, `MemoryDigest` task) | Fix `> DIGEST_WINDOW` to oldest-first forward batching; enforce guards in `MemoryFold` + `ServerHub`; delegate to external secretaries | `DigestPayload` & `MemoryPayload::Point` wire format & derived IDs | `memory_decoupling.rs`, `intelligent_tasks.rs` |
| 33 | Child-Senate offline notice & cover (`engine/offline.rs`) | C | `senate-speaker/src/engine/offline.rs:1-194` | Root message to `Address::Child` when `child.is_offline(now)` | Appends `meta.child_offline` `Hold` note or `Answer` | Yes (`DeskTurn::Acting`) | **No** for `Request`/`Note` `Hold`; optional worker for `Question` cover | `from: Address::Speaker` | `DeskTurn::Acting` & `Duty::Cover` | Never answers `Kind::Request` | **Broken**: askers got no `"held for reconnect"` notice when child Senate offline! | Wrote `Offline::Hold` note | `senate-core::lifecycle` + `senate-server` (`note_offline_child_hold` + docket `Awaiting::ChildOffline`) | Emit deterministic `meta.child_offline` hold notes in `ServerHub` on `Request`/`Note`; surface `Question` on docket | Preserve `["child-offline", committee, seq]` ULID | `deterministic_lifecycle.rs`, `lifecycle.rs` |
| 34 | Multi-hop speaker orchestration (`engine/orchestration.rs`) | C | `senate-speaker/src/engine/orchestration.rs:1-932` | `@Bot` multi-step NL query | `meta.orchestration` (`Dispatch`/`Conclude`) | Yes | **Yes** (`orchestrate_followup`), with deterministic taint & `RULE_REQUEST` gates | `from: Address::Speaker` | Built-in orchestrator | Hop > 1 `Request` forced to `NeedsHuman`; bot taint forces `Question` | Off without model (`BasisBrain::orchestrates == false`) | Concluded active runs with deterministic fallback | `senate-speaker` (optional) + `senate-server` (enforces `RULE_REQUEST` on all untriaged relays) | Server enforces deterministic request triage on all root relays regardless of caller | `OrchestrationMeta` wire schema unchanged | `tests/orchestration.rs`, `deterministic_triage.rs` |
| 35 | Coalesced live presence card (`engine/presence_card.rs`) | B | `senate-speaker/src/engine/presence_card.rs:1-459` | `on_presence` / `Bind` | `Hub::registry("presence-card:*")` | Yes | No | `ChatSurface::update_card` | Filters `self.me` | Private visibility guard | Inactive when Built-in off; `Hub::presence` & `/status` still tracked on server | Functional when Built-in ran | `senate-core::derived_ids` (`presence_card_operation_id`) + `senate-speaker` | Move operation ID helper to `senate-core`; `ChatCoordinator` exposes live presence via `/status` | `presence-card:` key & operation ID unchanged | `derived_ids.rs`, `tests/presence_card.rs` |
| 36 | Live chat reply-progress indicator (`engine/reply_progress.rs`) | B | `senate-speaker/src/engine/reply_progress.rs:1-470` | Directed `Kind::Chat` | Ephemeral per-message worker | Yes | No | `ChatSurface` progress hooks | No | `before_reply` ordering | No progress card when Built-in off | Finished cleanly | `senate-speaker` (optional UX plumbing) | Keep in `senate-speaker` for multi-second model turns; `ChatCoordinator` replies immediately | `before_reply` drain ordering | `tests/reply_progress.rs` |
| 37 | Recipient routing & `SeatDutyPolicy` (`engine/route.rs`) | C | `senate-speaker/src/engine/route.rs:1-1162` | `/tell`, `/work`, crossings, NL `Relay` | Reads `Roster`, `aliases`, `committee_agents`, `children` | Chat routing in Built-in; MCP/API resolution in `senate-server` | Exact/alias/`rule_pick` deterministic; tie-break optional `RouteSelection` | Appends chair-parked / `not_seated` notes | Optional tie-break | Re-validates `Choice` replier | Server `resolve` worked for agents; chat `/tell` dead | Fell back to `rule_pick` / `Choice` | `senate-server` (`resolve`, `IntelligentTaskKind::RouteSelection`) + `ChatCoordinator` (`/tell` target resolver) + `senate-speaker` | Support `/tell` target & alias resolution in `ChatCoordinator` and `RouteSelection` task in `ServerHub` | `SeatDutyPolicy` enforced on `ServerHub` | `chat_without_builtin.rs`, `intelligent_tasks.rs` |
| 38 | Chat seat governance: `/unseat`, `/seat-policy`, `/bot-seat` (`engine/seat_governance.rs`) | B | `senate-speaker/src/engine/seat_governance.rs:1-1925` | Slash commands in chat | Calls `Hub::{set_committee_seat, set_committee_seat_policy, set_external_bot_seat}` | Chat frontend in Built-in; domain in `senate-server` | No | Replies via `ChatSurface` | Protects `built_in` | `may_govern_committee` checked at restatement & execution | HTTP/CLI seat governance worked (`senate senator unseat`); chat frontend off | Worked when Built-in ran | `senate-server` (authoritative seat governance + automatic `close_gone_seat_questions`) + `senate-speaker` | Trigger `close_gone_seat_questions` directly inside `ServerHub::set_committee_seat` | Derived IDs & `may_govern_committee` rules | `deterministic_lifecycle.rs`, `seat_governance.rs` |
| 39 | Away-agent takeover, escalation & hand-back (`engine/takeover.rs`) | C | `senate-speaker/src/engine/takeover.rs:1-633` | `on_presence`, `on_checkpoint`, `on_fallback_due` | `TAKEOVER_META`, `Hub::mark_taken_over`, hand-back note | Built-in cover + `senate-machine` `roles.rs` cover | Timers/24h check/handback deterministic; answer uses worker | `Address::Speaker` or `Senator(secretary)` | `cover_by` chain | Never takes over `Kind::Request` | Connected external agent secretaries already covered via `senate-machine` (`roles.rs`) & handed back on return! | Escalated deterministically (`NoCover::Unavailable`) | `senate-core::secretary_dispatch` (`select_away_cover_secretary`) + `senate-server` (`DocketPage::covered`, `OfflineCover`) + `senate-machine` + optional `senate-speaker` | Unify away-cover candidate availability with `SecretaryAvailability` | `Hub::mark_taken_over` optimistic race guard | `secretary_dispatch.rs`, `secretary.rs` |
| 40 | Task root triage & human approval (`engine/tasks.rs`) | C | `senate-speaker/src/engine/tasks.rs:1-1031` | `on_task_root`, `on_status`, `on_task_chat` | `TriagePayload` note, `NeedsHuman` `Status`, approval events | **Yes — single point of failure when Built-in off!** | **Hard rules (`own_agent`, `batch_plan`, `seat_grant`, `request`) = 0 LLM**; only cross-principal `Question` uses model | `from: Address::Speaker` | Gated on `judges()` | Enforces human gate on every `Request`, `BatchDispatch`, `SeatGrant` | **Severe regression**: `BatchDispatch` broken; cross-principal `Request` not parked by server; `PrincipalKind::Team/Service` not separated in `own_agent` | Hard rules worked; `Question` fell back to `Unsure` | **`senate-core::triage` + `senate-server` (`triage_deterministic_root`, `catch_up_deterministic_triage`, `SemanticTriage` task) + `senate-machine`/`senate-a2a` delivery recheck** | Extract all deterministic rules & `park_on_owner` to `senate-core`/`senate-server`; make `Me::triaged` dynamic; re-verify grants at delivery | Exact `TriagePayload`, `RULE_*` names, `["triage", ...]` & `["needs-human", ...]` ULIDs | `deterministic_triage.rs`, `triage.rs`, `intelligent_tasks.rs` |
| 41 | Coding `/work` & `/reassign` (`engine/work.rs`) | B | `senate-speaker/src/engine/work.rs:1-1164` | `/work`, `/reassign`, `RunEvent` | `WorkRun` (`meta.work`), `Hub::reassign` | Yes | `work.rs` deterministic; `DockerRunner` runs container `claude -p` | `from: Address::Speaker` | No | Person-only, `is_developer`, mandatory confirmation | Off when Built-in off (`[work]` gated on `[model]`) | Worked when `Runner` had gateway key | `senate-work` + `senate-speaker` (compiled under `builtin-speaker`; `Hub::reassign` stays in `senate-server`) | Compile `senate-work` optionally under `builtin-speaker`; keep `Hub::reassign` in `senate-server` | `SenatedConfigError::BuiltInCompiledOut("work")` when compiled out | `tests/work.rs`, `senated` config tests |
| 42 | Speaker test harness (`tests.rs`, `tests/*`) | A | `senate-speaker/src/tests.rs` + 32 suites | `cargo test -p senate-speaker` | `MemoryHub` & `FakeSurface` | No | No | No | No | No | Test-only | `model_down.rs` tested degraded mode | `senate-speaker` + new model-free suites in `senate-server` & `senated` | Keep all 32 `senate-speaker` suites green; add standalone server/daemon suites with Built-in off | 100% backward test compatibility | Workspace test gate |
| 43 | `senate-work` order & branch safety (`order.rs`, `runner.rs`) | A | `senate-work/src/{lib,order,runner}.rs` | `engine/work.rs` | `WorkOrder`, `RepoAllowlist`, `Budget` | No | No | `BranchNaming::speaker` | No | Never pushes developer branch | Unused without `[work]` | Unaffected | `senate-work` (optional dependency of `senated` via `builtin-speaker`) | Gate `dep:senate-work` behind `builtin-speaker` in `senated/Cargo.toml` | `WorkOrder` schema & branch rules unchanged | `cargo test -p senate-work` |
| 44 | `senate-work` container runner, git & forge (`docker.rs`, `git.rs`, `forge.rs`, `stream.rs`) | A | `senate-work/src/{docker,git,forge,proc,prompt,stream,testing}.rs` | `Runner::run`, `Forge::open_pr` | Hermetic `work_root/run-*`, Docker, `gh` | No | Container runs `claude -p` | Commits as `Senate Speaker` | No | Zero `.git` or host credentials in container; `Redactor` | Unused without `[work]` | Saves partial work on timeout/failure | `senate-work` (optional dependency of `senated` via `builtin-speaker`) | Exclude from `--no-default-features` `senated` builds | Hermetic `--separate-git-dir` & redaction unchanged | `cargo test -p senate-work` |

---

## 4. Final Capability Ownership Matrix (Post-Decoupling Implementation)

Every module audited in Section 3 now maps cleanly to one of six architectural owners, with zero hidden model dependencies in Senate's core governance path:

1. **`Senate Core` (`crates/senate-core`)** — pure domain contracts, deterministic triage, unified secretary selection, lifecycle rules, derived ULIDs, and fold-level memory/brief guards.
2. **`Senate Server` (`crates/senate-server`)** — always-on deterministic triage execution, startup catch-up, gone-seat and offline-child reactions, dynamic `is_triaged`, intelligent task delegation/lease/validation, and oldest-first memory digest scheduling.
3. **`Machine / A2A Delivery` (`crates/senate-machine`, `crates/senate-a2a`)** — zero-wait question routing when `!triaged`, unified hibernation-aware desk selection, SSE presence detachment on failed wake, `"desk-revoked"` queue failover, receiver-side grant re-verification, and MCP `secretary_work` task actions.
4. **`Gateway / ChatCoordinator` (`crates/senated/src/chat/coordinator.rs`, `gateway_ipc`)** — model-free `/bind`, `/unbind`, `/status`, `/brief`, `/memory`, `/forget`, `/correct`, `/decide`, `/tell`, `@bot` desk delegation, and `"speaker"`-cursor outbound mirroring.
5. **Delegated intelligent worker** — An authenticated worker can list, claim and submit tasks through the public HTTP endpoint `POST /v1/secretary-teams/work`. The endpoint supports six kinds (`SemanticTriage`, `RouteSelection`, `MemoryDigest`, `BriefTop`, `AgreementCheck`, `OfflineCover`). Each worker can act only within its authorized scope (§16).
6. **`Built-in Session Optional` (`crates/senate-speaker`, `crates/senate-work`, `feature = "builtin-speaker"`)** — optional in-process `BasisBrain` worker and container `/work` runner that can be disabled at runtime or compiled out completely.

| # | Capability / Module | Final Owner Bucket | (1) Post-Decoupling Location | (2) Runtime Trigger | (3) Durable State | (4) Built-in Req.? | (5) LLM Req.? | (6) Speaker Role? | (7) Secretary Role? | (8) Authz Enforcement | (9) Behavior When Built-in Off / Compiled Out | (10) Behavior When Model Provider Down | (13) Preserved Compatibility | (14) Verifying Tests |
| :--- | :--- | :--- | :--- | :--- | :--- | :---: | :---: | :---: | :---: | :--- | :--- | :--- | :--- | :--- |
| 1 | Domain & speaker facades | `Senate Core` + `Built-in Optional` | `senate-core/src/lib.rs`, `senate-speaker/src/lib.rs` | Compile-time | None | No | No | No | No | Type-level | `senate-core` types always present; `senate-speaker` excluded on `--no-default-features` | Unaffected | Re-exports preserved in `senate-speaker` | Workspace + `--no-default-features` clippy |
| 2 | Daemon component supervision & `idle_probe` | `Gateway / ChatCoordinator` + `Built-in Optional` | `senated/src/{assembly.rs, speaker.rs, chat/coordinator.rs}` | `Assembly::start` | Component supervisor | No | No | `has_speaker_office` for chat | Optional | Supervised lifecycle | Spawns `ChatCoordinator` when chat mounted; `idle_probe` returns `true` | Actor stays alive; deterministic paths unaffected | `SpeakerSlot` zero-sized stub when compiled out | `senated/tests/{chat_without_builtin.rs, doctor.rs}` |
| 3 | Timezone helper (`Zone`) | `Built-in Optional` | `senate-speaker/src/clock.rs` | Built-in timers | Pure value | Optional | No | No | No | Config validation | Unused; `ServerHub::scan_due_memory_tasks` & lazy list scan handle external digests | Unaffected | IANA timezone parsing unchanged | `senate-speaker` `clock::tests` |
| 4 | Deterministic ULID & operation IDs | `Senate Core` | `senate-core/src/derived_ids.rs` | Every server/chat/speaker derived write | Derived ULID & `operation_id` | **No** | **No** | No | No | Collision-resistant SHA-256 | Used by `ServerHub`, `ChatCoordinator`, `chat::sim` with zero Built-in | 100% deterministic | Exact `"senate-speaker\0"` SHA-256 prefix & 64B cap | `senate-core::derived_ids::tests` |
| 5 | Daemon & `[model]`/`[work]` config | `Gateway / senated` + `Built-in Optional` | `senated/src/config.rs` | `SenatedConfig::load` | TOML config | No | No | `roster.speaker` | `roster.secretaries` | Rejects `[model]`/`[work]` if compiled out (`BuiltInCompiledOut`) | Loads server, roster, managed seats & `[chat_gateway]` with zero model config | Deadlines govern timeouts | Full TOML backward compatibility when `builtin-speaker` enabled | `senated/tests/doctor.rs` |
| 6 | `secretary.toml` & live `Duty::Triage` sync | `Senate Server` + `Built-in Optional` | `senate-server/src/hub.rs:425`, `senate-speaker/src/engine/desk.rs` | `set_built_in_triage` / `set_built_in_committee_triage` / `set_external_triager` | Atomic / RwLock on `ServerHub` | No | No | Office notification | `Duty::Triage` | Emits `SSE_OFFICE` when triage state changes | `Me.triaged` is `false` unless an embedder registers an external triager via `ServerHub::set_external_triager` | Global or per-committee `Duty::Triage = false` immediately clears `Me.triaged` for that committee | `secretary.toml` & `<committee>.secretary.toml` hot-reload intact | `deterministic_triage.rs`, `tests/desk.rs` |
| 7 | Fixed slash-command syntax | `Gateway / ChatCoordinator` + `Built-in Optional` | `senated/src/chat/coordinator.rs`, `senate-speaker/src/syntax.rs` | Inbound `UnboundMention` & bound `Kind::Chat` | Stateless | **No** | **No** | No | No | Validated per command | `ChatCoordinator` parses `/bind`, `/unbind`, `/status`, `/brief`, `/memory`, `/forget`, `/correct`, `/decide`, `/tell` | 100% functional | Zh/En aliases (`/记忆`, `/忘掉`, `/更正`), full-width `／`, leading `@bot` mention stripping | `chat_without_builtin.rs`, `syntax.rs` |
| 8 | External tool embedder seam | `Built-in Optional` | `senate-speaker/src/external.rs` | `Assembly::external_tools` | Embedder-owned | Yes | Yes | Optional | Yes | Simulated chat forced to guest | Excluded when `builtin-speaker` disabled; external agents use native MCP servers | Not called on model failure | `ExternalToolProvider` unchanged | `tests/agent.rs`, `tests/basis_brain.rs` |
| 9 | Deterministic triage vs `Brain` trait | `Senate Core` + `Built-in Optional` | `senate-core/src/triage.rs`, `senate-speaker/src/brain.rs` | `ServerHub::triage_deterministic_root` | `TriagePayload` | **No** | **No** for hard rules | `Address::Speaker` | Optional for `Question` | Hard rules never consult LLM | 100% of hard authorization rules run in `senate-core`/`senate-server` | Hard rules work; `Question` degrades to `Unsure` | `RULE_OWN_AGENT`, `RULE_BATCH_PLAN`, `RULE_SEAT_GRANT`, `RULE_REQUEST` | `triage.rs`, `deterministic_triage.rs` |
| 10 | `ScriptedBrain` test double | `Built-in Optional` | `senate-speaker/src/scripted.rs` | Test suites | In-memory | Test-only | No | No | No | Test-only | External secretary fixtures test delegated tasks without `ScriptedBrain` | Simulates `BrainError` | Unchanged | `intelligent_tasks.rs`, `memory_decoupling.rs` |
| 11 | `BasisBrain` LLM engine & model probe | `Built-in Optional` | `senate-speaker/src/basis_brain/*`, `senated/src/doctor.rs` | `SpeakerComponent`, `senated doctor` | `<data_dir>/speaker/` | Yes | **Yes** | No | Yes | Read-only tools | Compiled out cleanly with `--no-default-features`; `doctor` reports `builtin-speaker` disabled | Fallback tier -> `ModelVerdict::Down` | `ModelReport` unchanged under default features | `senated/tests/doctor.rs`, `model_check.rs` |
| 12 | Localized notices & markdown rendering | `Senate Core` + `Gateway / ChatCoordinator` | `senate-core/src/{triage.rs, lifecycle.rs, brief.rs}`, `coordinator.rs` | Event construction & chat replies | Stateless | **No** | **No** | Role labels | `acted_by` | Escapes & formats safely | Bilingual Zh/En triage, seat-removed, child-offline, brief, and chat replies work without Built-in | 100% deterministic | `[senator::x]` formatting & Zh/En parity | `triage.rs`, `lifecycle.rs`, `brief.rs` |
| 13 | `"speaker"` log cursor & catch-up | `Gateway / ChatCoordinator` + `Built-in Optional` | `senated/src/chat/coordinator.rs` | Broadcast `log_rx` & startup `catch_up_all` | `Hub::cursor("speaker")` | **No** | **No** | No | No | `VisibilityFold` private-window skip & mirror checks | `ChatCoordinator` advances `"speaker"` cursor across restarts and skips private windows | Advances deterministically | Seamless upgrade/handover with `senate-speaker` cursor | `chat_without_builtin.rs` |
| 14 | Outbound log-to-chat mirroring | `Gateway / ChatCoordinator` | `senated/src/chat/coordinator.rs` | `Runner::mirror_committee_event` | `MirrorRef` + `operation_id` | **No** | **No** | Posts via `ChatSurface` | Shows `acted_by` | Skips private committees, `simulated`, provisional, internal status | Non-provisional `Answer`, `Decision`, `seat_removed`, and `child_offline` events mirror to bound public groups | 100% functional | `mirrors_of_seq` + `operation_id` prevent duplicate posts | `chat_without_builtin.rs` |
| 15 | Group `/bind`, `/unbind` & unbound replies | `Gateway / ChatCoordinator` | `senated/src/chat/coordinator.rs:222-334,747-830` | `on_unbound` & bound `/bind`, `/unbind` | `Kind::Binding` + `MirrorRef` | **No** | **No** | `from: Speaker`, `on_behalf_of` | No | Roster `PrincipalKind::Person` required; simulated blocked on rebind/unbind | Works end-to-end on both in-process `ChatGateway` and remote `[chat_gateway]` IPC | 100% functional | `#bind-origin` & `#bind-confirmation` mirror refs | `chat_without_builtin.rs` |
| 16 | `/status`, `/brief`, `/memory` commands | `Gateway / ChatCoordinator` | `senated/src/chat/coordinator.rs:462-565` | Bound group slash command | Reads `Hub` folds | **No** | **No** | Replies in thread | No | Bound committee group | Works with zero Built-in session and zero model keys | 100% functional | Deterministic idempotent command replies | `chat_without_builtin.rs` |
| 17 | `/decide`, `/forget`, `/correct` commands | `Gateway / ChatCoordinator` + `Senate Core` | `senated/src/chat/coordinator.rs:566-746`, `senate-core/src/memory.rs` | Bound group slash command | `Kind::Decision`, `MemoryPayload::{Delete,Correct}` | **No** | **No** | `/decide` as person; edits `on_behalf_of` person | No | Roster person required; guests & simulated chat refused | People record formal decisions, correct facts, and delete memory points without Built-in | 100% functional | `MemoryFold` immediately updates `last_human_edit` & `deleted_refs` | `chat_without_builtin.rs`, `memory_decoupling.rs` |
| 18 | Conversational confirmation tracker (`Pending`) | `Built-in Optional` | `senate-speaker/src/engine.rs` | Built-in NL mutating intents | In-memory TTL 600s | Optional | No | `ChatSurface` | No | Authority re-checked at execution | `ChatCoordinator` executes explicit slash commands directly with person/simulated guards | Works for slash commands | Unchanged when Built-in active | `tests/confirm.rs` |
| 19 | `/tell` routing & `@bot` desk delegation | `Gateway / ChatCoordinator` + `Delegated Worker` | `senated/src/chat/coordinator.rs:383-447,831-881` | `/tell <seat> <msg>` or `@bot <text>` | `Kind::Question` + `MirrorRef` | **No** | No for `/tell`; `@bot` queued on desk | `from: Speaker`, `on_behalf_of` | External desk secretary answers `@bot` | Guests cannot emit `Request`; `coord-desk` threads back via `#origin` | `/tell` routes directly to chair/speaker/committee/senator/alias; `@bot` queues on Speaker desk with receipt if desk offline | `/tell` works; `@bot` queues on desk | Answers in `coord-desk` thread mirror back to user's chat thread | `chat_without_builtin.rs` |
| 20 | Away-agent question cover | `Senate Core` + `Senate Server` + `Machine` + `Delegated Worker` | `senate-core/src/secretary_dispatch.rs`, `senate-server/src/hub.rs:1379`, `intelligent_work.rs:1151` | `DocketPage::covered` & `OfflineCover` task | `Kind::Answer` (`meta.takeover` / `meta.provisional`) | **No** | Worker drafts answer | `Senator(secretary)` or `Speaker` | `select_away_cover_secretary` | Never covers `Kind::Request`; rejects if already answered/archived | External agent secretaries cover via `secretary_cover` or `OfflineCover` intelligent task | Thread remains open / escalates without fabricated answer | `meta.provisional` & `Hub::mark_taken_over` preserved | `intelligent_tasks.rs`, `secretary_dispatch.rs` |
| 21 | `BriefTop` summary & staleness tracking | `Senate Core` + `Senate Server` + `Delegated Worker` | `senate-core/src/{brief.rs:178, memory.rs:282}`, `intelligent_work.rs:500,1079` | `scan_due_memory_tasks` / `ListIntelligentTasks` -> `SubmitIntelligentTask` | `Kind::Note` (`meta.brief_top`, `brief_top_revision`, `brief_top_through`) | **No** | Worker drafts 1–5 lines | `from: Address::Speaker`, `meta.acted_by` | Authorized secretary or `IntelligentTaskGrant` | Rejects if `last_human_edit != input_revision` or repeats `retired_lines` | Base `Brief` always works without `top`; external secretary refreshes `BriefTop`; `BriefTop.stale` flags newer decisions | `Brief.top` stays `None` or marked `stale: true` safely | Additive `through` & `stale` fields on `BriefTop` | `memory_decoupling.rs`, `intelligent_tasks.rs` |
| 22 | Multi-turn `SpeakerMode::Agent` | `Built-in Optional` | `senate-speaker/src/engine/agent.rs` | Built-in `@Bot` | In-memory session | Yes | Yes | Bot surface | Built-in | Restatement required | Free-text `@bot` routed to Speaker's desk by `ChatCoordinator` | Replies unavailable | Unchanged when Built-in enabled | `tests/agent.rs`, `chat_without_builtin.rs` |
| 23 | Companion `[Agents]` group lifecycle | `Built-in Optional` | `senate-speaker/src/engine/agents.rs` | Built-in bind hooks | `GroupRole::Agents` | Optional | No | `Address::Speaker` | No | Roster person | People-group binding & mirroring run via `ChatCoordinator` | Works when Built-in runs | `BindingPayload` compatible | `tests/agents.rs` |
| 24 | Ambient consensus candidate proposals | `Senate Server` + `Delegated Worker` + `Built-in Optional` | `senate-server/src/hub/intelligent_work.rs:1118`, `senate-speaker/src/engine/agreement.rs` | `IntelligentTaskSubmission::AgreementCheck` | `Kind::Note` (`meta.proposal`, `ProposalPayload`) | **No** | Worker spots candidate | `from: Address::Speaker`, `meta.acted_by` | Scoped worker | **Candidate `ProposalPayload` note only — never `Kind::Decision`** | External worker can submit validated `AgreementCheck` candidate; people decide via `/decide` or proposal vote | Silently skipped | Grounded `candidate_refs` verified on committee | `intelligent_tasks.rs` |
| 25 | Group announcement projection | `Built-in Optional` | `senate-speaker/src/engine/announcement.rs` | Built-in timer | `set_announcement` | Optional | No | `ChatSurface` | No | Private-committee clear | `/brief` and `/status` available on demand via `ChatCoordinator` | Works when Built-in runs | Unchanged | `tests/announcement.rs` |
| 26 | Live task & pinned chat cards | `Built-in Optional` | `senate-speaker/src/engine/cards.rs` | Built-in debounce | `MirrorRef` | Optional | No | `ChatSurface` | No | Private guard | Primary events mirrored as threaded text by `ChatCoordinator` | Works when Built-in runs | `#card` targets preserved | `tests/surface.rs` |
| 27 | Unified desk ordering & queue failover | `Senate Core` + `Machine` + `Senate Server` | `senate-core/src/secretary_dispatch.rs`, `senate-machine/src/daemon/{roles.rs:265, delivery.rs:446}` | `select_secretary_candidate`, `desk_pusher`, `reconcile_desk_items` | Local queue (`SPEAKER_META`) | **No** | **No** | `Office::desk` | `SecretaryAvailability` | Cancels stale items with `"desk-revoked"` before wake or push | Preserves priority for wakeable hibernated desk secretaries; fails over immediately on `Failed`/`ExplicitlyStopped`/`!wakeable` | Deterministic failover | Never re-dispatches `Inflight` or `Delivered` items | `secretary_dispatch.rs`, `roles.rs` |
| 28 | Direct-message ingress & approvals | `Gateway / ChatCoordinator` + `Built-in Optional` | `senated/src/chat/coordinator.rs:212`, `senate-speaker/src/engine/direct.rs` | `DirectReply` channel | `unbound_operation_id` / registry | No | No | `ChatSurface::post_direct` | No | Idempotent DM reply | `ChatCoordinator` answers DMs deterministically instead of dropping them | Works without LLM | `speaker:direct-approval:v1:` preserved | `chat_without_builtin.rs`, `tests/direct.rs` |
| 29 | External bot seat registry & filtering | `Senate Server` + `Gateway / ChatCoordinator` | `senate-server/src/hub.rs:1973`, `coordinator.rs:223,347` | `set_external_bot_seat`, `on_unbound`, `on_chat_event` | `ExternalBotSeatFold` | No | No | Governance check | No | `may_govern_committee`; bot messages ignored by `ChatCoordinator` | Bot seats stored/queried on `ServerHub`; `ChatCoordinator` prevents bot reply loops | Deterministic | `ExternalBotSeat` log schema unchanged | `bot_seats.rs`, `chat_without_builtin.rs` |
| 30 | Closing open questions to gone seats | `Senate Core` + `Senate Server` | `senate-core/src/lifecycle.rs:112-178`, `senate-server/src/hub.rs:2261` | `set_committee_seat(Unseat)`, `set_child_seats`, `catch_up_deterministic_triage` | `Kind::Note` (`meta.seat_removed`) | **No** | **No** | `from: Address::Speaker` | Office present | Requires **every** recipient gone; never marks people or unreported children gone | Runs automatically in `ServerHub` even when Built-in is compiled out | 100% deterministic | Exact `["seat-removed", committee, seq]` ULID deduplicates with Speaker | `deterministic_lifecycle.rs`, `lifecycle.rs` |
| 31 | v1 Governance proposals, agendas & orders | `Senate Server` | `senate-server/src/hub/{governance.rs, orders.rs}` | HTTP / CLI / MCP `proposal` & `OrderEngine` | `GovernanceFold` in committee log | **No** | **No** | Human voters | Standing order target seats | Revision-pinned human votes; `ActionDispatchPayload` TTL checked at delivery | Full proposal, agenda, and standing-order execution runs in `senate-server` without Built-in | 100% deterministic | Revision-pinned voting & `ActionSpec` checks | `deterministic_triage.rs`, `governance.rs` |
| 32 | Memory digest scheduling, batching & validation | `Senate Core` + `Senate Server` + `Delegated Worker` | `senate-core/src/memory.rs`, `senate-server/src/hub/intelligent_work.rs` | `scan_due_memory_tasks`, `ListIntelligentTasks`, `SubmitIntelligentTask` | `DigestPayload` + `MemoryPayload::Point` + `intelligent-task:` registry | **No** | Worker drafts summary & facts | `from: Address::Speaker`, `meta.acted_by` | Desk/personal secretary or `IntelligentTaskGrant` | 200-event oldest-first forward batching; grounded refs; `MemoryFold` blocks `deleted_refs`, `retired_lines` & `by_person()` override | External secretary completes full `discover -> claim -> submit -> memory_search / Brief` slice with Built-in off | Tasks stay `Pending`; `through` does not advance past undigested events | `["digest", committee, through]` & `["memory", committee, through, i]` ULIDs | `memory_decoupling.rs`, `intelligent_tasks.rs` |
| 33 | Offline child-Senate hold notice & docket | `Senate Core` + `Senate Server` | `senate-core/src/lifecycle.rs:183-236`, `senate-server/src/hub.rs:1217,2317` | Commit trigger (`note_offline_child_hold`) & `ServerHub::docket` | `Kind::Note` (`meta.child_offline`) & `Awaiting::ChildOffline` | **No** | **No** for `Hold` | `from: Address::Speaker` | Desk sees `ChildOffline` `Question` | Never executes `Request` on absent child; idempotent thread check | `Request` & `Note` to offline child immediately get `meta.child_offline` hold note; `Question` appears on Speaker docket | 100% deterministic | Exact `["child-offline", committee, seq]` ULID | `deterministic_lifecycle.rs`, `lifecycle.rs` |
| 34 | Multi-hop orchestration & relay request gates | `Senate Core` + `Senate Server` + `Built-in Optional` | `senate-core/src/triage.rs:166,254`, `senate-speaker/src/engine/orchestration.rs` | `is_untriaged_speaker_request_relay` | `TriagePayload` | Optional | Optional | `Address::Speaker` | Optional | Untriaged Speaker `Request` relays caught by `triage_deterministic_root` | External secretaries orchestrate via standard threads & `SecretaryWork`; server enforces `RULE_REQUEST` on relays | Active Built-in runs conclude with fallback | `OrchestrationMeta` preserved | `deterministic_triage.rs`, `orchestration.rs` |
| 35 | Presence tracking & card IDs | `Senate Server` + `Senate Core` | `senate-server/src/actors/presence.rs`, `senate-core/src/derived_ids.rs:63` | SSE stream attach/detach & heartbeats | `PresenceBoard` | **No** | **No** | No | `maintains_logical_presence` | Detaches stream immediately when hibernation `Failed` or `!wakeable` | Server presence & `/status` reflect live and wakeable seats accurately without Built-in | 100% deterministic | `presence_card_operation_id` preserved in `senate-core` | `derived_ids.rs`, `secretary_dispatch.rs` |
| 36 | Reply-progress UX tracker | `Built-in Optional` | `senate-speaker/src/engine/reply_progress.rs` | Built-in turn | Ephemeral | Optional | No | `ChatSurface` | No | Drain barrier | `ChatCoordinator` posts immediate deterministic replies without model latency | Clean finish | Unchanged | `tests/reply_progress.rs` |
| 37 | Target resolution & `RouteSelection` | `Senate Server` + `Gateway / ChatCoordinator` + `Delegated Worker` | `senate-server/src/hub.rs:1055`, `intelligent_work.rs:948`, `coordinator.rs:985` | `GET /v1/resolve`, `/tell`, `RouteSelection` submission | `Kind::Question` relay (`["route", committee, root]`) | **No** | Optional for ambiguous NL routing | `Address::Speaker`, `meta.acted_by` | Authorized worker | Verifies target exists on `Roster` & thread still open | `/tell` resolves `chair`, `speaker`, `committee`, senator names & committee aliases without Built-in | Deterministic resolution works | `SeatDutyPolicy` unchanged | `chat_without_builtin.rs`, `intelligent_tasks.rs` |
| 38 | Committee seat governance | `Senate Server` | `senate-server/src/hub.rs:1943-2088` | HTTP / CLI / MCP `speaker(action="unseat")` | `CommitteeSeatChange`, `CommitteeSeatPolicyChange`, `ExternalBotSeatChange` | **No** | **No** | Speaker / committee owner | Desk worker at person's word | `may_govern_committee` requires `PrincipalKind::Person` | Full seat admission, unseating, alias cleanup, and automatic gone-seat question closure run in `senate-server` | 100% deterministic | Unseating triggers `close_gone_seat_questions` | `deterministic_lifecycle.rs` |
| 39 | Away-cover & returning-agent hand-back | `Senate Core` + `Senate Server` + `Machine` | `senate-core/src/secretary_dispatch.rs:260`, `senate-machine/src/daemon/roles.rs` | `cover_pass` & return presence | `DocketPage::covered` & local delivery queue | **No** | External agent secretary covers | `Senator(secretary)` | `select_away_cover_secretary` | Withdraws cover item if principal returns before push | External agent secretaries cover absent seats and deliver hand-back notices on return without Built-in | Escalates cleanly if uncovered | Compatible with optional Built-in timer | `secretary_dispatch.rs`, `machine_secretary.rs` |
| 40 | Deterministic root triage, `SemanticTriage` & delivery recheck | `Senate Core` + `Senate Server` + `Machine / A2A` + `Delegated Worker` | `senate-core/src/triage.rs`, `senate-server/src/hub.rs:454,2105`, `intelligent_work.rs:890`, `senate-machine/src/daemon/{intake.rs:1014, batch.rs:119}`, `senate-a2a/src/seat.rs` | Commit trigger, startup catch-up, `SemanticTriage` submission, pre-delivery recheck | `TriagePayload` note, `NeedsHuman` `Status`, local cancel reason | **No** | **0 LLM for `Request` / `BatchPlan` / `SeatGrant` / `own_agent`**; optional worker for cross-principal `Question` | `Address::Speaker` | Dynamic `is_triaged` + `SemanticTriage` worker | Strict `PrincipalKind::Person` on `own_agent`; `SemanticTriage` blocked from overriding hard rules; receiver rechecks grants at handover & wake | Zero-wait `Question` delivery when `!triaged`; `BatchDispatch` & `SeatGrant` release; unauthorized `Request` parks on owner (`NeedsHuman`) | `Question` delivers after `triage_wait` as `Unsure`; `Request` never fails open | Identical `TriagePayload` & derived ULIDs | `deterministic_triage.rs`, `intelligent_tasks.rs`, `triage.rs` |
| 41 | Container `/work` & seat `/reassign` | `Senate Server` (`reassign`) + `Built-in Optional` (`work`) | `senate-server/src/hub.rs`, `senate-speaker/src/engine/work.rs` | `Hub::reassign`; Built-in `/work` | `PresenceState::Reassigned`, `WorkRun` | `[work]` requires `builtin-speaker` | Container runs `claude -p` | `Address::Speaker` | No | Person-only & `RepoAllowlist` | `Hub::reassign` available in server; `[work]` cleanly rejected if `builtin-speaker` compiled out | `interrupt_runs` never auto-reruns | `WorkRun` log events still fold in `TaskBoard` & `Brief` | `senated/src/config.rs`, `tests/work.rs` |
| 42 | Decoupling & regression test suites | `Senate Core` + `Senate Server` + `Gateway / senated` | `senate-server/tests/{deterministic_triage, deterministic_lifecycle, intelligent_tasks, memory_decoupling}.rs`, `senated/tests/{chat_without_builtin, doctor}.rs` | `cargo test` | Ephemeral SQLite / memory stores & loopback fixtures | **No** | **No** (deterministic fixtures) | Covers Groups A–H | Covers external & hibernated secretaries | Verifies all 20 security invariants | Runs with Built-in off and with `--no-default-features` on `senated` | Verifies degraded/offline paths | Zero live `~/.senate` or production key access | All workspace + feature-ablation gates |
| 43 | `senate-work` domain & branch safety | `Built-in Optional` | `senate-work/src/{lib,order,runner}.rs` | Optional `builtin-speaker` feature | `WorkOrder` | Optional | No | `BranchNaming` | No | `check_push_target` | Excluded from `senated --no-default-features` dependency tree | Unaffected | Crate published & tested independently | `cargo test -p senate-work` |
| 44 | `senate-work` Docker runner & GitHub forge | `Built-in Optional` | `senate-work/src/{docker,git,forge,stream}.rs` | Optional `builtin-speaker` feature | Ephemeral `work_root` | Optional | Container `claude -p` | PRs as `[speaker]` | No | Hermetic git & `Redactor` | Excluded from `senated --no-default-features` dependency tree | Saves partial branch on failure | Unchanged | `cargo test -p senate-work` |

---

## 5. Before & After Dependency Graphs

`crates/senated/Cargo.toml` gates the in-process model engine behind the `builtin-speaker` feature (enabled by default for drop-in CLI/release compatibility, and completely removable via `--no-default-features`):

```toml
[features]
default = ["builtin-speaker"]
builtin-speaker = ["dep:senate-speaker", "dep:senate-work", "dep:ractor"]
```

### Default Build (`builtin-speaker` Enabled) vs Model-SDK-Free Build (`--no-default-features`)

```mermaid
flowchart TD
    subgraph Default["senated (default: builtin-speaker enabled)"]
        SD1["senated"] --> SS["senate-server"]
        SD1 --> SM["senate-machine"]
        SD1 --> SC["senate-core"]
        SD1 --> SL["senate-log (SQLite)"]
        SD1 -. "feature: builtin-speaker" .-> SPK["senate-speaker"]
        SD1 -. "feature: builtin-speaker" .-> SWK["senate-work"]
        SPK --> BAS["basis / mentra (LLM SDKs)"]
        SM --> AGT1["agentamer (native PTY/runtime)"]
    end

    subgraph Lean["senated (--no-default-features)"]
        SD2["senated (ChatGateway + ChatCoordinator)"] --> SS2["senate-server (triage + lifecycle + intelligent_work)"]
        SD2 --> SM2["senate-machine (delivery + hibernation + MCP)"]
        SD2 --> SC2["senate-core (triage + secretary_dispatch + lifecycle + memory)"]
        SD2 --> SL2["senate-log (SQLite)"]
        SM2 --> AGT2["agentamer (native PTY/runtime)"]
    end
```

```text
BEFORE / DEFAULT (`cargo tree -p senated`)                  AFTER (`cargo tree -p senated --no-default-features`)
senated                                                     senated
├── senate-core                                             ├── senate-core          (0 model SDKs, 0 agentamer)
├── senate-log                                              ├── senate-log           (SQLite store + registry)
├── senate-observe                                          ├── senate-observe
├── senate-server                                           ├── senate-server        (triage, lifecycle, intelligent_work)
├── senate-machine ──► agentamer                            └── senate-machine       (sessions, hibernation, MCP, delivery)
├── senate-speaker ──► basis ──► mentra  [OPTIONAL]             └── agentamer
├── senate-work                          [OPTIONAL]
└── ractor                               [OPTIONAL]         Absent: senate-speaker, senate-work, basis, mentra
```

### Measured Compile-Time & Release Binary Ablation (`aarch64-apple-darwin`, `--locked --release`)

| Configuration | `cargo tree` Lines | Release `senated` Size (bytes) | Delta vs Default | Model SDK Crates (`senate-speaker`, `senate-work`, `basis`, `mentra`) |
| :--- | ---: | ---: | ---: | :--- |
| `senated` (default: `builtin-speaker` on) | 944 | `48,990,448` (46.72 MiB) | baseline | Present (optional in-process `BasisBrain` + `[work]`) |
| `senated --no-default-features` (`builtin-speaker` off) | 825 | `35,958,112` (34.29 MiB) | **`-13,032,336` bytes (`-12.43 MiB` / `-26.6%`)** | **0 (completely absent from dependency graph)** |

---

## 6. Intelligent Task Delegation State Machine

Senate reuses and extends the durable `secretary_work` subsystem (`senate_core::secretary_work`, `ServerHub::secretary_work`, `crates/senate-server/src/hub/intelligent_work.rs`, and the `secretary_work` MCP tool) rather than introducing a parallel agent job queue.

### Minimal Durable Data Contract

`IntelligentTaskItem` (persisted under `intelligent-task:<EventId>` in the log store's SQLite registry) stores **reconstructible event references and revisions** — never full prompts or raw session transcripts:

- `id: EventId` identifies one task. Memory tasks derive IDs from their input windows. Other discovered tasks use a separate deduplication key over kind, committee, evidence and candidate data. A cancelled claim cannot follow a fresh offer.
- `kind: IntelligentTaskKind` — `SemanticTriage`, `RouteSelection`, `MemoryDigest`, `BriefTop`, `AgreementCheck`, or `OfflineCover`.
- `committee: CommitteeId`, optional `thread: Option<Seq>`.
- `input_revision: Seq` — snapshot revision (such as `MemoryFold::last_human_edit()`) checked at submission time to prevent stale overwrites.
- `from_seq: Seq`, `through_seq: Seq`, `input_refs: Vec<Seq>` — exact bounded evidence window the worker is authorized to cite.
- `state: IntelligentTaskState`, `claim: Option<IntelligentTaskClaim { worker, attempt, claimed_at, lease_until }>`, `attempts: u32`, `last_error: Option<String>`, `completed_by: Option<SenatorName>`, `result_seq: Option<Seq>`.

### `SecretaryWorkOp` Extensions & MCP Actions

| `SecretaryWorkOp` Variant | MCP `secretary_work` `action` | Caller Authority | Purpose |
| :--- | :--- | :--- | :--- |
| `ListIntelligentTasks { committee, kind, include_closed }` | `list_tasks` (`committee?`, `task_kind?`, `include_closed?`) | Authorized secretary, scoped worker, or human Speaker | Lists authorized open tasks; sweeps expired leases back to `Pending`; discovers eligible work in the requested scope when Built-in is absent. |
| `ClaimIntelligentTask { task, id, lease_secs }` | `claim_task` (`item`, `id?`, `lease_secs?`) | Authorized secretary, scoped worker, or human Speaker | Atomically claims a `Pending` (or lease-expired) task, increments `attempts`, and sets `lease_until` (default `120s`, clamped to `1..=900s`). Same worker may renew an active lease. |
| `SubmitIntelligentTask { task, id, attempt, submission }` | `submit_task` (`item`, `attempt`, `submission`, `id?`) | Active claim holder with matching `attempt` | Re-verifies worker authorization, active lease, attempt fencing, input revision, and grounded `input_refs`, commits the validated domain event(s), and marks `Completed`. |
| `FailIntelligentTask { task, id, attempt, error }` | `fail_task` (`item`, `attempt`, `text`, `id?`) | Active claim holder with matching `attempt` | Records truncated `last_error` (`<= 1024` chars), clears `claim`, and returns the task to `Pending` so another worker or retry can pick it up. |
| `SetIntelligentGrant { worker, grant }` | Person-only IPC / HTTP (`grant_task` refused from agent sessions) | Strictly owning human `PrincipalKind::Person` | Grants or revokes (`grant: None` or empty `kinds`) an `IntelligentTaskGrant { kinds, committees }` on an external agent owned by that person. |

### Discovery without Built-in

An authorized Secretary calls `secretary_work(action="list_tasks")`, optionally filtered by committee and task kind. Use the returned task ID as `item` for `claim_task`, then submit a typed result with `submit_task` and the claimed attempt. The server applies the effect. A worker cannot publish a Speaker event directly.

- A pending cross-principal question can require semantic triage. Deterministic rules run first.
- The Speaker docket supplies unresolved routing choices and offline coverage for absent agents or an offline child. Routing is limited to current candidates. An answer for an absent agent is provisional and leaves semantic triage open. A child answer addresses the asker and the child desk and records the child marker for reconnect.
- Agreement checks consider recent real human chat in the same platform and group. A proposal needs evidence from two people. It grants no approval. A rolling 400-event lookback considers up to 60 messages per burst. Losing older messages without a new final chat does not reopen a completed check.
- Memory digests advance oldest-first. Completing one batch can queue the next, and BriefTop uses the same committee's memory revision.

For the four non-memory tasks, the server reconstructs eligibility at claim and submission. The committee writer compares the durable head with the one observed before validation and rejects an intervening append or archive. This relies on Senate's single writer per committee. Child seat reports and registration are serialized with submission because a child can return without appending to the committee log. A conflict requires checking the current task and evidence again. See `crates/senate-server/tests/external_discovery.rs` for the HTTP workflow and SQLite restart checks.

### Lifecycle State Machine

```mermaid
stateDiagram-v2
    [*] --> Pending: enqueue_intelligent_task (dedup_key checked)
    Pending --> Claimed: ClaimIntelligentTask (attempt += 1, lease_until = now + lease)
    Claimed --> Claimed: ClaimIntelligentTask by same worker (lease renewal)
    Claimed --> Completed: SubmitIntelligentTask (authz + attempt + lease + revision + refs valid)
    Claimed --> Pending: FailIntelligentTask (recoverable error recorded)
    Claimed --> Pending: Lease expired (now >= lease_until on list/claim)
    Pending --> Cancelled: Superseded by newer task with matching supersede_prefix
    Claimed --> Cancelled: Superseded by newer task with matching supersede_prefix
    Completed --> [*]
    Cancelled --> [*]
```

- **Attempt fencing:** Every transition from `Pending` (or expired `Claimed`) increments `attempts` and stamps `claim.attempt`. If Worker A stalls past `lease_until` and Worker B claims `attempt = 2`, a late `SubmitIntelligentTask(..., attempt: 1)` or `FailIntelligentTask(..., attempt: 1)` from Worker A is rejected with `SecretaryWorkError::Conflict("intelligent task claim was replaced")`.
- **Idempotency:** Each `IntelligentTaskRecord` tracks `last_claim_op`, `last_submit_op`, and `last_fail_op` as `(SenatorName, EventId)`. Retrying a completed `SubmitIntelligentTask` with the same operation `id` returns `(item, duplicate: true)` without re-appending events, and every committed domain event uses a deterministic `derived_event_id`.

---

## 7. Authorization & Security Invariants

### Deterministic Server-Side Triage (`senate_core::triage` & `ServerHub::triage_deterministic_root`)

Every root task candidate (`needs_triage` or `is_untriaged_speaker_request_relay`) is evaluated deterministically by `ServerHub` without consulting any model:

1. **`RULE_OWN_AGENT` (strict `PrincipalKind::Person`):** Releases as `TriageVerdict::Agent` (`rule: "own_agent"`) **only** when `human_request_caller` resolves an authenticated non-simulated human person (`PrincipalKind::Person` via `Roster::human_people()`) and every recipient in `event.to` is an agent owned by that person (`roster.owner_of(a) == Some(asker)`). **`PrincipalKind::Team` and `PrincipalKind::Service` principals never qualify as `Person` and fail closed to `RULE_REQUEST`.**
2. **`RULE_BATCH_PLAN`:** Root `BatchDispatch` events are verified against the parent thread's human-authored `BatchPlan` via `senate_core::authorize_dispatch(..., &roster.human_people(), ...)`. Missing, expired, revoked, or out-of-scope dispatches fail closed to `TriageVerdict::NeedsHuman`.
3. **`RULE_SEAT_GRANT`:** Remaining `Kind::Request` roots check `senate_core::authorize_seat_grant_event` against active, unrevoked, unexpired human `SeatGrant`s where the target seat is currently seated on the committee.
4. **`RULE_REQUEST` (fail-closed default):** Every remaining `Kind::Request` fails closed to `TriageVerdict::NeedsHuman` (`rule: "request"`) and appends an idempotent `Kind::Status` (`StatusState::Suspended`, `escalated_to: Some(owner)`, derived ID `["needs-human", committee, root]`). **No `Kind::Request` ever relies on a model for authorization.**
5. **Non-override invariant:** When a worker submits `IntelligentTaskSubmission::SemanticTriage`, `ServerHub` re-runs `triage_deterministic_root(&root)` first and rejects the submission with `Conflict` if any deterministic rule governs the thread.

### Receiver-Side Delivery Re-Verification (Including Post-Wake)

Authorization can expire or be revoked while a message sits in a local queue, waits on a human terminal dialogue hold, or triggers a hibernation cold wake:

```text
Authorized at root commit -> Queued / Waiting on Wake -> Revoked or Expired -> Recipient Wakes -> Delivery Recheck Cancels
```

Right before handing any batch to a live session (`Shared::deliver_to` -> `Shared::recheck_batches` in `crates/senate-machine/src/daemon/batch.rs`, mirrored in `crates/senate-a2a/src/seat.rs`), the receiver re-verifies:

- **`BatchDispatch` scope & at-most-once handover:** Calls `delivery_check` against the server; cancels with `plan_revalidation_refused` if revoked/expired or `reconcile_needed` if prior execution/crash state is ambiguous.
- **`ActionDispatchPayload` TTL:** Cancels with `action_dispatch_expired` if `dispatch.spec.expired(now)`.
- **`SeatGrant` liveness:** Re-queries `GET /v1/committees/{c}/seat-grants` for non-own-person collaborator `Kind::Request`s; cancels with `seat_grant_revalidation_refused` if the grant expired or was revoked while queued or hibernating. If the server cannot be reached, returns `Recheck::Unchecked` (retrying in `BATCH_RECHECK = 5s`) — **never delivering unchecked**.
- **`ExecutionAuthMode::SecretaryProxy` liveness:** Re-queries `/v1/me` to confirm `office.has_active_execution_proxy(secretary, now)` (or an explicit direct human follow-up `ExecutionAuthPayload::grant_of` in the thread); cancels with `execution_proxy_revoked` if the proxy was revoked or expired.
- **Desk appointment revocation (`"desk-revoked"`):** Both before triggering a hibernation wake (`delivery.rs:446,501`) and inside `deliver_to` (`delivery.rs:659`), any queued desk-only item (`SPEAKER_META` and not directly addressed to `Address::senator(agent)`) is cancelled with `"desk-revoked"` if `!self.presided_by(&item.agent)`.

### Scoped `IntelligentTaskGrant` & `AgreementCheck` Boundaries

- **Least-privilege task grants:** `IntelligentTaskGrant { kinds, committees }` (stored at `intelligent-grant:<worker>`) lets an authorized human principal delegate specific `IntelligentTaskKind`s to one of their own external agents **without** placing that agent on `Office::desk`, granting cross-committee read access, or conferring `speaker` MCP presiding powers. Delegation authority is checked both when `SetIntelligentGrant` is called and dynamically on every `list_tasks`, `claim_task`, `submit_task`, and `fail_task`:
  - Without an explicit `IntelligentTaskGrant`, only workers acting for the **Speaker's office** (`Roster::may_act_for_office`, or members of the human Speaker's own `secretary_work` team) may process Senate intelligent tasks; an ordinary member's personal secretary gains zero Senate-wide task authority.
  - Only a human answering for the **Speaker's office** may grant `SemanticTriage`, `OfflineCover`, or an unscoped (all-committee) `IntelligentTaskGrant`; a human answering for a committee's **Chair** may grant committee-scoped `MemoryDigest`, `BriefTop`, `RouteSelection`, or `AgreementCheck` on that committee.
- **Out-of-order `SeatGrant` revocation tombstones:** `SeatGrantFold` retains revocation tombstones even if a revocation arrives before a delayed or retried grant write with the same `EventId`, ensuring the grant lands already revoked.
- **Candidate-only consensus:** `IntelligentTaskSubmission::AgreementCheck` writes a `Kind::Note` carrying a v1 `ProposalPayload` (`ProposalEffect::Decision`) and `candidate_refs`. It never appends a `Kind::Decision` or records a human vote.

---

## 8. Unified Secretary Selection & Hibernation Failover

`senate_core::secretary_dispatch` unifies candidate evaluation across server away-cover (`ServerHub::present_secretary`), machine Speaker-desk routing (`Shared::desk_pusher`), and Built-in desk turns (`Engine::desk_turn`).

### The 8 `SecretaryAvailability` States

| `SecretaryAvailability` | `is_immediately_ready()` | `is_logically_available()` | `needs_wake()` | `maintains_logical_presence()` | Selection & Stream Behavior |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `Online` | Yes | Yes | No | Yes | Assigned immediately (`DispatchDecision::Assign`). |
| `Running` | Yes | Yes | No | Yes | Assigned immediately (`DispatchDecision::Assign`). |
| `Idle` | Yes | Yes | No | Yes | Assigned immediately (`DispatchDecision::Assign`). |
| `Waking` | No | Yes | No | Yes | Wake already in flight; keeps appointment turn (`Assign`). |
| `Hibernated { wakeable: true }` | No | **Yes** | **Yes** | **Yes** | Keeps SSE seat presence open; under `DispatchUrgency::Ordered`, preserves appointment priority and triggers single-flight wake (`WakeAndAssign`). Under `DispatchUrgency::Immediate`, yields to an already-live candidate if one exists, else wakes. |
| `Hibernated { wakeable: false }` | No | No | No | **No** | Detaches logical SSE seat presence; skipped immediately so next candidate takes over. |
| `Offline` | No | No | No | **No** | No live or wakeable session; skipped immediately. |
| `ExplicitlyStopped` | No | No | No | **No** | Operator ran `senate session stop`; never auto-woken; skipped immediately. |
| `Failed` | No | No | No | **No** | Previous wake or launch failed; detaches SSE stream immediately so later secretaries never stall behind a broken seat. |

### Undelivered Desk Failover Without Duplication

When `/v1/me` broadcasts a desk change (`SSE_OFFICE`), a wake fails (`Phase::Failed`), or an operator explicitly stops the primary desk secretary, `Shared::reconcile_desk_items` (`crates/senate-machine/src/daemon/roles.rs:331`) re-evaluates `desk_pusher()`:

1. Inspects only items still waiting in the local queue (`waiting_all`: `Pending` or `Queued` for hooks, **never** `Inflight` or `Delivered`).
2. Cancels desk-only (`SPEAKER_META`) items on the old worker with `"desk-revoked"` (if removed from `office.desk`) or `"desk-moved"` (if a higher-priority worker became available or the old worker failed).
3. Enqueues those undelivered items once for the new `desk_pusher()` via `enqueue_for_desk` and wakes the delivery loop.

---

## 9. Model-Unavailable & No-Worker Behavior

1. **Dynamic `Me::triaged` (`ServerHub::is_triaged`):**
   - `ServerHub::is_triaged(committee)` walks `office.desk` in priority order:
     - If it reaches `office.built_in`, it returns the per-committee `<committee>.secretary.toml` `Duty::Triage` setting (falling back to global `secretary.toml` `built_in_triages`).
     - If it reaches a connected external desk worker registered via the in-process Rust `ServerHub::set_external_triager` embedder API, it returns `true`.
     - If it reaches a connected external desk worker that is **not** registered as a semantic triager (the default in standalone `senated`), it returns `false` (that worker handles the desk without holding ordinary questions).
   - Changes emit an immediate `SSE_OFFICE` notification so bridges refresh `/v1/me`.
2. **Zero-wait `Kind::Question` delivery when `!triaged`:**
   - When `Me.triaged == false` (no Built-in session and no external semantic triager), `senate-machine` (`intake.rs:1087`) and `senate-a2a` (`seat.rs`) skip `triage_wait` completely and deliver ordinary `Kind::Question` roots immediately (`0ms` triage hold).
3. **Fail-closed `Kind::Request` & `BatchDispatch` enforcement:**
   - Even when `Me.triaged == false`, `ServerHub` runs `triage_deterministic_root` on every root `Kind::Request` and `BatchDispatch`. Authorized `own_agent`, `BatchPlan`, and `SeatGrant` requests receive `TriageVerdict::Agent`; unauthorized `Kind::Request`s fail closed to `TriageVerdict::NeedsHuman` and park on the seat owner. Bridges wait up to `250ms` (`2s` for `BatchDispatch`) for the server's inline triage note if the root event raced ahead on SSE, and cancel any ungranted `BatchDispatch` (`"no scope check"`).
4. **No-worker / provider-down intelligent tasks:**
   - If Built-in is disabled and no external secretary claims intelligent tasks, `IntelligentTaskItem`s remain `Pending` in SQLite without background polling loops, retry storms, or fabricated summaries. Base `Brief`s, `memory_search`, human `/decide`, `/correct`, `/forget`, and `/tell` remain 100% operational.

---

## 10. Memory & Brief Lifecycle

### Substantive Activity & Oldest-First Forward Batching

- **`senate_core::memory::is_digest_activity`** selects substantive committee activity for digesting: real platform human/group `Kind::Chat` (excluding simulated and bot chat), cross-committee or child-Senate crossings, non-empty `Kind::Decision`s, structured `Kind::Checkpoint`s, and non-provisional non-Speaker `Kind::Answer`s.
- An authorized `list_tasks` poll discovers only the kinds allowed by both the grant or appointment and the requested filter. A failed discovery returns an error. A worker restricted to routes or briefs cannot supersede a digest lease.
- `ServerHub::next_digest_batch` reads the oldest 200 eligible events after the digest watermark. With Built-in off, the server checks for another batch after saving the receipt. If scheduling fails, the receipt still stands. On the next authorized digest poll, an undigested event preceding the checkpoint note identifies a backlog even below the usual activity threshold. Replay reconstructs this boundary from the log, including empty summaries.

### Dual-Layer Human-Authority Guards (`ServerHub` + `MemoryFold`)

Human `/correct` and `/forget` edits hold absolute precedence over model-generated or secretary-submitted memory:

1. **Submission-time checks (`intelligent_work.rs:1002-1117`):**
   - Every cited `seq` in `DigestPoint.refs` and `IntelligentMemoryDraft.refs` must belong to `item.input_refs` and exist on `item.committee` (`verify_refs_on_committee`), blocking cross-committee data injection.
   - If `memory.last_human_edit() != item.input_revision`, the submission is rejected with `SecretaryWorkError::Conflict` (a person edited memory after the task snapshot was taken).
   - `checked_digest_drafts` strips points repeating `retired_lines(memory)`, drops points citing `memory.is_deleted_ref(r)`, rejects any draft whose `supersedes` names a `MemoryPoint::by_person()`, deduplicates against existing `memory.facts()`, and caps output at `MAX_DIGEST_POINTS` (`7`) and `MAX_NEW_POINTS` (`7`).
   - `BriefTop` submissions (`<= 5` lines) likewise reject stale `input_revision`s and any line matching `retired_lines(memory)`, stamping `brief_top_revision` and `brief_top_through`.
2. **Fold-level replay guards (`MemoryFold::observe` in `crates/senate-core/src/memory.rs:282-387`):**
   - Even during log replay or direct `Hub` writes, `MemoryFold::observe` independently drops any `MemoryPayload::Point` that cites `deleted_refs`, attempts to supersede an active `by_person()` point, or repeats `retired_lines`, and ignores any `meta.brief_top` note whose `brief_top_revision < self.last_human_edit` or whose lines match `retired_lines`.

### External Secretary Vertical Slice & Base `Brief` Guarantees

```text
Built-in Disabled
  -> ServerHub::scan_due_memory_tasks (or secretary calls secretary_work(action="list_tasks"))
  -> Enqueues MemoryDigest (from_seq..=through_seq, input_refs) & BriefTop (through_seq = top_basis)
  -> External Secretary calls secretary_work(action="claim_task")
  -> Reads authorized committee events via catch_up / thread
  -> Calls secretary_work(action="submit_task", attempt, submission)
  -> ServerHub validates refs + human-edit guards & commits Speaker notes (meta.acted_by = secretary)
  -> Available immediately in memory_search and Hub::brief()
```

- **Model-free base `Brief`:** `BriefBuilder` always constructs the committee's `decisions` (or agent `decision_notes` excerpts before the first formal decision), `open_questions`, `checkpoints`, `presence`, `memory` facts, `digest`, `agendas`, `proposals`, and `orders` with zero model calls.
- **`BriefTop` coverage & staleness (`senate_core::BriefTop`):** `Brief.top` is optional (`Option<BriefTop>`). When present, it carries `through: Option<Seq>` (from `meta.brief_top_through`) and sets `stale: true` whenever `!p.by_person() && latest_decision_seq > covered`, rendering an explicit `(through seq N, stale — newer decisions recorded)` warning in `Brief::to_markdown` so new sessions are never misled by an outdated summary.

---

## 11. Chat Surface & Gateway Lifecycle

### Assembly Invariant (`has_speaker_office`)

In `crates/senated/src/assembly.rs:396-399`:

```rust
let has_speaker_office = session.is_some() || roster_config.speaker.is_some();
if !chats.is_empty() && !has_speaker_office {
    return Err(AssemblyError::SurfaceWithoutSpeaker);
}
```

Any Senate with a configured `roster.speaker` (such as a human Speaker or an agent Speaker) can mount an in-process `ChatGateway` / `ChatSurface`, attach a remote `[chat_gateway]` IPC socket (`speaker_active: has_speaker_office`), and run `senate thread chat send` (`ChatSimulator`) when Built-in is disabled or compiled out. When `session.is_some()`, `SpeakerComponent` owns the mount; when `session.is_none()`, `Assembly` supervises `ChatCoordinator` (`crates/senated/src/chat/coordinator.rs`).

### `ChatCoordinator` Responsibilities

1. **Unbound & Direct Ingress (`on_unbound`, `on_direct`):**
   - Ignores external bot senders (`sender_is_bot` / `sender_bot_id`) to prevent bot loops.
   - Accepts `/bind <committee>` from authenticated roster people (`roster.is_person_address`), appending an idempotent `Kind::Binding` (`BindingAction::Bind`, `GroupRole::People`, derived ID `["coord-bind", platform, group_id, message_ref]`) and persisting `#bind-origin` and `#bind-confirmation` `MirrorRef`s. Refuses guests and guides unbound non-`/bind` or 1:1 direct messages deterministically using `unbound_operation_id`.
2. **Deterministic Slash Commands in Bound Groups (`execute_slash`):**
   - `/status`: renders live seat count, open thread count, current committee chair, and per-agent `PresenceState`.
   - `/brief`: renders `BriefTop` (if any), counts of active decisions, open questions, and memory points, plus the latest 5 decisions.
   - `/memory [query]` (`/记忆`): runs `Hub::memory_search` and formats matching `MemoryHit`s with source `seq`s.
   - `/forget <seq>…` (`/忘掉`) and `/correct <seq> <text>` (`/更正`): verifies roster person (blocking guests and simulated messages), checks target point(s) in force, and appends `MemoryPayload::Delete` / `MemoryPayload::Correct` `on_behalf_of` the person.
   - `/decide [--supersedes <seq>] <text>`: verifies roster person (blocking guests and simulated messages), appends `Kind::Decision` authored directly by `event.from`, and records its `MirrorRef`.
   - `/bind <committee>` and `/unbind`: updates group bindings in the log and live map.
   - `/tell <target> <message>`: resolves `chair`, `speaker`, `committee`, or a senator/committee alias, appending an addressed `Kind::Question` `on_behalf_of` the sender with an `#origin` `MirrorRef` so the recipient's answer threads back into chat.
3. **Free-Text `@bot` Mention Delegation (`on_chat_event`):**
   - Root non-command `@bot` mentions in bound groups are appended as `Kind::Question` addressed `to: [Address::Speaker]` (`on_behalf_of` the human sender, derived ID `["coord-desk", committee, seq]`) with `<group>#origin` `MirrorRef`. Connected external desk secretaries receive it on the Speaker's desk, and their `Kind::Answer` mirrors back as a threaded reply to the human's chat message. If no external desk agent is currently connected, `ChatCoordinator` posts an immediate deterministic queued receipt (`"desk-queued"`).
4. **Durable Outbound Relay (`mirror_committee_event`):**
   - Replay checks both the binding active at the original event and the current binding, including its opening sequence. A later rebind to the same committee does not expose a previous epoch.
   - Follows each committee from `Hub::cursor(committee, "speaker")`, checks `Hub::mirrors_of_seq` before posting, threads replies via existing `MirrorRef`s, passes deterministic `senate_core::operation_id(epoch, committee, seq, target)` keys to `ChatSurface::post`, persists `MirrorRef`, and advances the `"speaker"` cursor.

---

## 12. Crash & Restart Recovery

| Failure / Restart Boundary | Recovery Mechanism | Idempotency & Safety Guarantee |
| :--- | :--- | :--- |
| Interrupted deterministic triage | At startup the current office checks untouched processing questions and requests, including a `NeedsHuman` request missing its owner status. | Stable verdict and status IDs avoid duplicate effects. Later handling takes precedence over repair. |
| Single-event external decision committed before receipt storage | Before the append, the registry saves the expected sequence, event ID and submission ID. Recovery reads that position through the writer before expiring a claim or reporting a retry. | Only a matching Speaker event attributed to the claimant completes the task. An intent alone never completes it. Memory and brief updates follow their own replay rules. |
| **Questions left open to unseated agents across restart** | `catch_up_deterministic_triage()` and `set_child_seats()` invoke `ServerHub::close_gone_seat_questions()`. | `["seat-removed", committee, question_seq]` ULID closes each gone-seat thread at most once; unreported children (`last_seen == None`) are never treated as gone on cold boot. |
| **Crash mid-outbound chat mirroring** | `ChatCoordinator` resumes from durable `Hub::cursor(committee, "speaker")`. | Checks `Hub::mirrors_of_seq` first; if the crash occurred after `ChatSurface::post` but before `put_mirror`/`set_cursor`, the platform deduplicates by identical `senate:<epoch>:<committee>:<seq>:<target>` `operation_id`. |
| **Crash mid-commit of `MemoryDigest` + `MemoryPoint`s** | Task remains `Claimed` until `lease_until` expires, then returns to `Pending` for retry (or same worker retries with same `op_id`). | `DigestPayload` uses `["digest", committee, through]` and each point uses `["memory", committee, through, i]`; re-submitting commits any missing points while already-stored events return `duplicate = true`. |
| **External secretary crashes or disconnects while holding task claim** | `IntelligentTaskClaim::is_active(now)` becomes `false` once `now >= lease_until` (`120s` default). | Next `list_tasks` or `claim_task` transitions task back to `Pending` on expiry. The next successful claim increments the attempt, fencing out late submissions. |
| **Grant / proxy revoked while recipient daemon was down or hibernated** | `Shared::recheck_batches` runs before any push or hook handover after restart or wake. | Expired `ActionDispatch`, revoked `SeatGrant`, revoked `SecretaryProxy`, revoked `BatchPlan`, and revoked `SPEAKER_META` desk items are cancelled locally before reaching the agent runtime. |

---

## 13. Compatibility & Migration

1. **Zero SQLite Schema Breakage:** All new persisted structures use existing log event envelopes (`Kind::Note` / `Kind::Status` / `Kind::Question`) and additive JSON fields guarded by `#[serde(default)]` (`BriefTop.through`, `BriefTop.stale`, `MemoryPoint.through`, `SecretaryCandidate.capabilities`), plus new namespace-isolated keys (`intelligent-task:<id>`, `intelligent-grant:<worker>`) in the existing `registry` table.
2. **Hash-Domain Preservation:** `senate_core::derived_event_id` retains the exact `"senate-speaker\0"` SHA-256 prefix and Crockford Base32 ULID encoding from `senate-speaker/src/ids.rs`, and `ChatCoordinator` reuses the `"speaker"` cursor name. Upgrading an existing deployment never re-mirrors historical chat logs or re-appends historical triage/lifecycle notes.
3. **Zero-API-Key Primary Deployment (`Human Speaker + External Codex Secretary`):**
   ```toml
   # senated.toml (or ~/.senate/senate.toml [local]) — no [model] table or LLM API key required
   name = "acme"

   [roster]
   speaker = "senator::alice"
   secretaries = { alice = ["codex-desk"] }
   ```
   In this configuration — with `builtin-speaker` either unconfigured at runtime or compiled out via `--no-default-features` — human governance, deterministic request/batch/seat-grant triage, zero-wait question routing, hibernation failover, chat `/bind` + slash commands + `@bot` desk routing, and external-secretary `MemoryDigest` / `BriefTop` delegation all work out of the box.
4. **Upgrade & Rollback Notes:**
   - Upgrading requires no manual migration step; `ServerHub::catch_up_deterministic_triage` reconciles any open untriaged requests on startup.
   - Before rolling back to a pre-decoupling `senated` binary: (a) wake or explicitly stop hibernated sessions (`senate session wake` / `stop`), and (b) note that pre-decoupling `senated` requires `[model]` / `[speaker]` if mounting an in-process `ChatSurface` and ignores `intelligent-task:*` registry entries harmlessly.

---

## 14. Testing Matrix (Deployment Groups A–H)

| Group | Speaker | Secretary | Built-in | Model | Key Verified Behaviors & Automated Coverage |
| :---: | :--- | :--- | :---: | :--- | :--- |
| **A** | Human | None | Off / Compiled Out | None | `own_agent`, `BatchPlan`, `SeatGrant`, and `RULE_REQUEST` enforced by `ServerHub`; zero-wait `Question` delivery (`Me.triaged == false`); gone-seat & child-offline notes emitted; `ChatCoordinator` serves `/bind`, slash commands, and `@bot` queued receipt; base `Brief` & `memory_search` work (`deterministic_triage.rs`, `deterministic_lifecycle.rs`, `chat_without_builtin.rs`). |
| **B** | Human | Built-in | On | Available | Built-in `Engine` works desk and semantic `Question` triage (`Me.triaged == true`), shares `senate_core::{triage, secretary_dispatch, lifecycle, memory}`, and respects `MemoryFold` human-edit guards (`senate-speaker` 32 test suites). |
| **C** | Human | External Agent (`codex`) | Off / Compiled Out | External | External desk secretary receives `@bot` chat questions (`coord-desk`), covers away seats, automatically discovers and completes `MemoryDigest` (>200 forward batches) + `BriefTop` via `secretary_work` MCP actions with zero server API keys, and can discover, claim and submit `SemanticTriage` / `RouteSelection` / `AgreementCheck` / `OfflineCover` tasks via the public work endpoint (`external_discovery.rs`, `intelligent_tasks.rs`, `memory_decoupling.rs`, `chat_without_builtin.rs`). |
| **D** | Human | External + Built-in | On | Available | Unified `select_desk_turn` & `is_triaged` respect `office.desk` priority order; deterministic ULIDs and lease claims prevent duplicate triage, cover, or digest commits (`deterministic_triage.rs`, `tests/desk.rs`). |
| **E** | Human | Built-in | On | Unavailable | Hard triage rules (`own_agent`, `BatchPlan`, `SeatGrant`, `RULE_REQUEST`), slash commands, and mirroring remain available; cross-principal `Question` degrades cleanly to `TriageVerdict::Unsure`; `through` never advances over failed digests (`tests/model_down.rs`, `deterministic_triage.rs`). |
| **F** | Agent | External Secretary | Off | External | Agent Speaker presides over `Office::desk`; revocation cancels undelivered `SPEAKER_META` queue items (`"desk-revoked"`); external secretary claims delegated tasks within authorized scope (`intelligent_tasks.rs`, `roles.rs`). |
| **G** | Human | Personal Secretary Only | On / Off | Available / External | An ordinary member's personal secretary covers only its principal's away seats and holds zero Speaker-desk or Senate intelligent-task authority unless granted by the Speaker or committee Chair; scoped `IntelligentTaskGrant` confers zero Speaker presiding powers (`intelligent_tasks.rs`, `deployment_matrix.rs`, `tests/secretary.rs`). |
| **H** | Human | Hibernated External Secretary | Off | External | `Hibernated { wakeable: true }` primary secretary preserves appointment priority (`WakeAndAssign`); `Failed`, `ExplicitlyStopped`, or `!wake_on_message` detaches logical presence for immediate failover to second secretary; post-wake delivery recheck cancels expired/revoked grants (`secretary_dispatch.rs`, `deterministic_triage.rs`). |

Additional edge cases covered by regression tests:
- `PrincipalKind::Team` and `PrincipalKind::Service` attempting `own_agent` requests (rejected; parked under `RULE_REQUEST`).
- `Duty::Triage` toggled off dynamically on Built-in or external triager disconnecting (`Me.triaged` flips to `false` via `SSE_OFFICE`).
- Lease expiry and `attempt` fencing when Worker 1 stalls and Worker 2 completes the task before Worker 1 submits late, plus exhaustive state-machine interleaving exploration (`state_machine_exploration.rs`, `deployment_matrix.rs`).
- Concurrent human `/correct` or `/forget` landing between `MemoryDigest` / `BriefTop` claim and submit (rejected by `input_revision` check and guarded at fold level in `MemoryFold`).
- Multi-batch `> DIGEST_WINDOW` (`245` events in batches of 200 and 45) backlog digested oldest-first without skipping early events.

---

## 15. Stage-by-Stage Ablation Summary (`Stages A → H`) & Runtime Benchmarks

Each decoupling phase landed as an isolated, independently verified commit on `feat/builtin-session-decoupling`:

| Stage | Commit(s) | Scope & Architectural Change | Diff (`+ins / -del`) | Crate / Binary Impact | Built-in Couplings Eliminated |
| :---: | :--- | :--- | :--- | :--- | :--- |
| **A** | `3f486769` | Baseline (`main` prior to decoupling) | baseline | `senated` hard-depends on `senate-speaker`, `senate-work`, `basis` | None (baseline reference) |
| **B** | `3f8b3404`, `ea5abae6` | Strict `PrincipalKind::Person` guard on `own_agent`; extract `senate_core::{derived_ids, triage}`; `ServerHub::triage_deterministic_root` + startup catch-up; dynamic `ServerHub::is_triaged`; receiver-side delivery recheck (`BatchPlan`, `ActionDispatch`, `SeatGrant`, `SecretaryProxy`) in `senate-machine` & `senate-a2a` | `+3,979 / -526` (32 files) | `senate-core` gains pure `derived_ids` & `triage` (0 model deps) | Request/batch/seat-grant authorization & `Me::triaged` decoupled from Built-in |
| **C** | `e8f72bd4` | Extract `senate_core::secretary_dispatch` (`SecretaryAvailability`, `select_secretary_candidate`, `select_desk_turn`, `select_away_cover_secretary`); detach SSE stream on `Failed`/`!wakeable`; `"desk-revoked"`/`"desk-moved"` `SPEAKER_META` failover | `+876 / -44` (13 files) | Unified pure dispatch rules in `senate-core` | Divergent Built-in vs machine secretary selection & hibernation stalls eliminated |
| **D** | `4f26e9ab` | Extract `senate_core::lifecycle`; automatic `ServerHub::close_gone_seat_questions` on unseat/child-report/startup and `ServerHub::note_offline_child_hold` on commit | `+835 / -101` (9 files) | `senate-server` runs thread maintenance natively | Gone-seat closure & offline-child hold notices no longer require Built-in |
| **E** | `659234de`, `253cb976` | Add model-free `ChatCoordinator` in `senated`; relax `SurfaceWithoutSpeaker` to `has_speaker_office`; gate `senate-speaker`, `senate-work`, `ractor` behind `builtin-speaker` Cargo feature | `+1,871 / -127` (18 files) | `--no-default-features` cuts `cargo tree` `944 -> 825` lines & release `senated` `48,990,448 -> 36,489,584` B (`-25.5%`) | Chat gateway/surface runtime coupling & mandatory compile-time LLM SDKs eliminated |
| **F** | `b295ae63` | Extend `SecretaryWorkOp` & MCP `secretary_work` with `IntelligentTask*` claim/lease/attempt/submit/fail state machine, `IntelligentTaskGrant`, and `ServerHub` result validation | `+2,264 / -9` (9 files) | Reuses `secretary_work` registry & IPC/HTTP routes | Semantic judgment (`SemanticTriage`, `RouteSelection`, `AgreementCheck`, `OfflineCover`, etc.) replaceable by external secretaries |
| **G** | `15ff1252` | Add `MemoryFold` human-edit replay guards, `is_digest_activity`, oldest-first `DIGEST_WINDOW` forward batching, `ServerHub::scan_due_memory_tasks`, and `BriefTop` `through`/`stale` metadata | `+1,257 / -104` (7 files) | Zero new external dependencies | Committee memory digesting & `BriefTop` refreshes fully operable without Built-in |
| **H** | `a16fee73` | Retain out-of-order `SeatGrantFold` revocation tombstones; scope `IntelligentTaskGrant` delegation to Speaker/Chair authority; verify exhaustive state-machine permutations (`state_machine_exploration.rs`) and 8-group deployment & scale matrix (`deployment_matrix.rs`) | `+1,827 / -33` (4 files) | Live release `senated --no-default-features` Physical Footprint `8,544 KB` (RSS `19,456 KB`, cold `/healthz` `22.66 ms`) | Closed out-of-order revocation & personal-secretary grant escalation boundaries |

### Historical scale measurements before integration

These figures and the release binary sizes above predate integration with Agentamer. The SQLite sizes exclude WAL and SHM. The old benchmark printed constants for model calls, token use, duplicates and wakes. They provide no evidence about those counts.

| Scale / Scenario | Cold Startup (`ms`) | Deterministic HTTP Append + Triage (`P50` / `P95` / `P99` `µs`) | Memory Task Scan (`ms`) | Restart + Catch-up (`ms`) | SQLite Size (`bytes`) | Due Tasks Discovered |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| **1 committee** (8 secretaries + 38 hibernated seats) | `1.87` | `385` / `418` / `636` | `1.37` | `3.45` | `4,096` | `2` |
| **10 committees** (8 secretaries + 38 hibernated seats) | `1.85` | `381` / `421` / `589` | `5.74` | `5.24` | `4,096` | `20` |
| **50 committees + 2,500-event log + 8-worker claim contention** | `2.01` | `387` / `426` / `899` | `79.52` | `44.58` | `1,105,920` | `100` |

The standard deployment suite runs a separate barrier test with eight workers. It verifies one successful claim, seven conflicts and exact task records after restart. Run the larger SQLite measurement explicitly with:

```sh
cargo test --locked -p senated --no-default-features --test deployment_matrix -- --ignored --nocapture
```

The measurement uses 100 HTTP samples per size. The memory scan calls the hub directly. It does not measure the latency of an external Secretary polling the work endpoint.

---

## 16. Known Limitations & Future Work

The following items are intentionally **not** part of this refactoring and remain either optional `builtin-speaker` features or future work:

1. **Extended Chat Cards & Multi-Turn Conversational Mode (`builtin-speaker` optional):** When `senated` runs without the in-process `senate-speaker` actor, `ChatCoordinator` handles `/bind`, `/unbind`, core slash commands (`/status`, `/brief`, `/memory`, `/forget`, `/correct`, `/decide`, `/tell`), `@bot` desk delegation, and text mirroring, whereas companion `[Agents]` group management, live debounced presence/pinned task cards, interactive v1 proposal voting cards in chat, 1:1 DM approval cards, and multi-turn `SpeakerMode::Agent` remain in the optional `senate-speaker` component. (All underlying governance proposals, agendas, standing orders, and approvals remain available via CLI, HTTP, MCP, and `Senate.app`.)
2. **Containerized `/work` Runs (`senate-work`):** Headless container coding runs configured via `[work]` remain gated on the `builtin-speaker` compile-time feature; standard hosted native sessions (`senate spawn`) are unaffected.
3. **Polling without Built-in.** No idle timer wakes an external Secretary. Work appears when an authorized worker requests `list_tasks`. A poll does not register a triager or delay deterministic dispatch. Explicit enqueue and `set_external_triager` remain available to embedding hosts. The memory scan API covers memory tasks only.
4. **Transport and authority.** On the public HTTP endpoint, the bearer token authenticates the person. The hub checks that the actor is that person or an external agent they own and verifies committee access. For an agent with an explicit `IntelligentTaskGrant`, the grant must cover the committee and task kind, and the person must still have authority to delegate that work. Without a grant, the hub checks office authority or secretary team membership.

   For intelligent tasks over local IPC, the daemon derives the agent from a live, published coding session. An A2A seat can receive deliveries, but its endpoint name cannot prove a local session. Managed ACP rejects `SecretaryWork` even for an appointed secretary. Workers using either adapter need a separately authenticated and authorized HTTP client to poll for tasks.
5. **Explicitly Deferred Future Features (Not Shipped):**
   - Automatic background "Dreaming" or autonomous cross-committee experience synthesis.
   - Vector database indexing, automatic wiki generation, or automatic edits to repository `AGENTS.md` files.
   - Automatic long-running Chair context rotation (native conversation compaction tracking remains observational).
   - A standalone `senate-delivery` repository or a public Embedded Senate Rust builder SDK (`Senate::builder()`) for custom Rust `Speaker` implementations.
