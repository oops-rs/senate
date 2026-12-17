# Transcript contract between Senate and Agentamer

This is the plan for retiring Senate's native Codex, Claude and agy
transcript readers in favour of Agentamer's content reader (Plan C, adopted
in senate#6559). It holds:
- the audit of today's read paths;
- what Senate needs from Agentamer;
- where each piece of harness format knowledge belongs;
- the migration order;
- the measurement baseline and parity fixtures.

[scripts/perf/transcript](../scripts/perf/transcript/README.md) reproduces
the measurements and fixtures.

The audit is based on Senate edd09bf6 with Agentamer 0.3.2, and Agentamer
main a9ad7a5. The contract builds on Agentamer's own audit, agentamer#290
(senate#6542). Each item is marked **agree**, **refine** or **disagree**
against that audit. The Agentamer development request is senate#6557.

No production reader is removed until the acceptance conditions in
[Migration](#4-migration-order-and-checkpoint-carry-over) hold.

Ownership rule, set by Wendell: Agentamer owns physical parsing, source identity, cursor validity and format-specific semantics. Senate owns authorization, presentation, reducer state and business checkpoints.

## 0. Audit of today's read paths

| Path | Today (edd09bf6) | Class | Fate |
| --- | --- | --- | --- |
| Codex/Claude Timeline page | Native `Transcript` decodes every line (timeline.rs:256-268, 399-406). `content::Jsonl` reads the same bytes again (timeline.rs:141, content.rs:50-241). A row is taken from Agentamer only if it equals native (content.rs:129-241). | duplicate read | C1 |
| Codex/Claude Watch | The same double read on every append (daemon/session_timeline.rs:141, 269-302). | duplicate read | C1 |
| Codex/Claude search | Native documents, plus usage (`Usage::jsonl`, timeline.rs:283), plus the content compare (search.rs:630-662). | duplicate read; usage needs a second pass | C1, C8, C10 |
| Codex thread scope | Native filters foreign `thread_id`s after a header only (codex.rs:16-21). | gap | C3 |
| Codex exit code and output body | Native parses `Process exited with code` and `Output:` (codex.rs:139-155). | duplicate parsing | exists (`Event.exit_code`), see §7 |
| Reducer: seq ordinals, pending tools, current cwd (timeline.rs:564) | Senate's own state over the events. | Senate semantics | stays |
| `SearchCheckpoint` (timeline.rs:87-94, 164-203) | The business checkpoint, with a byte offset and a 64-byte anchor. | Senate semantics; offset and anchor are a gap | C2 |
| Delivery confirmation (delivery_check.rs:459) | `watch_from_end` on Claude. | gap | C2 |
| Titles (titles.rs:163-190) | The first user prompt per harness, from native events. | duplicate parsing | C1, C6 |
| agy page (agy.rs:335-405) | Native `Step::read` plus `proto::decode`; `content::Agy` only confirms. | duplicate read | C9 |
| agy Watch and search (agy.rs:469-800, search.rs:572-580) | Native change tracking, plus `AgyFollow`, which also catches step revision and deletion. | duplicate read; follow cost is a gap | C9, C11 |
| agy usage (agy.rs:904-942) | A native decode of generations. | duplicate parsing | C10 |
| ACP transcripts (acp/transcript.rs:284) | The byte reader over Senate's own format. | Senate semantics | stays |

## 1. Answers to Agentamer's four questions

**(a) Raw usage counters beyond `Event.usage`/`cumulative`? Not needed.**
- Today Senate charges Codex usage from each `token_count` line's `info.total_token_usage` input/output. It keys the point by the line's *end* offset, takes the delta against the previous cumulative value, and ignores a backwards snapshot without rebasing (stats/scan.rs:174-210, Scan::usage :212-245, offset passed at timeline.rs:283).
- Claude usage is `message.usage` input + cache_creation + cache_read, plus output, keyed by `message.id`. It is upserted with max per field and the earliest time (scan.rs:184-201, point :77-89).
- `Event.cumulative`/`usage` with `TokenUsage` Options (transcript.rs:60-69) carry everything Senate reads. Deltas telescope, so suppressing an identical duplicate snapshot changes nothing. Senate's upsert by message ID already absorbs Claude re-emission on UUID replay.
- Senate accepts two accounting changes, applied with a stats rebuild:
  - Codex usage becomes thread-scoped. Today Senate counts it before the thread filter, which is a known bug (Agentamer docs/senate-migration.md).
  - After a direct `token_usage_record`, totals come from `thread_token_usage`. A later `token_count` then carries no cumulative values (codex.rs:138-142).
- Remaining ask: a documentation guarantee that `cumulative` is the recorded value and is never rebased.

**(b) Root proof for a Codex session without a header? Not needed. One behaviour change requested (refine).**
- Senate authorizes by registration: registered session, verified runtime claim, canonical profile and file identity (context/source.rs:282 resolve_authorized_source; docs/context.md:117-123). File contents never grant access.
- Today the native reader filters foreign `thread_id`s only after a `session_meta` (timeline/codex.rs:16-21). Without a header it shows every row.
- Fixture `codex-headerless`: the native reader shows rows from thread-a and thread-b. Agentamer 0.3.2 adopts the first-seen thread-a as the session, so Senate's check reports SessionMismatch and the view stays empty.
- Request: when the caller passes `expect_session`, and also for Codex, use it as the scope when no header exists. Keep rows with that thread ID or with no thread ID, skip explicit foreign IDs, and never adopt the first-seen thread. No ancestry or root proof is needed.

**(c) Per-line end offsets? Not needed. A complete-line boundary accessor suffices (agree with your conditional proposal; Senate does need it).**
Senate uses external byte offsets in three places:
1. `SearchCheckpoint.offset` and its 64-byte anchor (timeline.rs:87-94, 164-203). Old checkpoints must load: migrate with `at_line(old.offset)`, which exists. New checkpoints store the opaque cursor. For one release Senate should also write `offset` next to it so a downgraded Senate can resume. That needs `ContentCursor::line_boundary() -> Option<u64>` (the next unread complete line).
2. Codex stats keys `x{line end}` (scan.rs:191). Senate will rekey by `Event.position` (the line start) and rebuild stats once. No per-line end offset is needed.
3. Delivery confirmation starts a Claude watch at the current end (delivery_check.rs:459 → timeline.rs:153-160). That needs a content edge at the last complete line without projecting content. Proposed: `ContentReader::at_end(limits) -> Result<ContentCursor>`, which validates the source like `at_line` and reads back only to the previous newline.

**(d) Exact middle-edit detection? Not needed. Reset-then-rebuild on bounded detection is acceptable (agree).**
- Senate's native detection is weaker today: identity, length ≥ offset, and a 64-byte anchor before the offset (timeline.rs:164-185, 210-234).
- In the parity fixtures, Senate misses every same-length in-place edit (codex/claude-lifecycle steps 06, 08, 09). Agentamer 0.3.2 resets on all three: on the first 512 bytes, on the last 512 bytes, and on equal-size mtime.
- Both readers miss a mid-file rewrite combined with growth (step 10), as you documented.
- Search already clears and rebuilds on a reset (search.rs:632-635). The agy follow is already stricter than native: it catches in-place revision of the last step and step deletion, which native misses (agy-lifecycle steps 04 and 06).

## 2. Contract items (signature, owner, privacy, difficulty, Senate code removed)

Line counts are for the code that Plan C, once complete, lets Senate delete. Approximate ranges are marked ~.

| # | Item | vs #290 | Owner | Difficulty | Unblocks deletion of |
| --- | --- | --- | --- | --- | --- |
| C1 | Use `ContentCursor` + `poll` as the durable Timeline/Watch/search cursor; Senate stores it next to its reducer | agree (exists) | Agentamer cursor, Senate checkpoint | easy (Senate side) | JSONL byte cursor use for Codex/Claude: `decode`/`native_events` timeline.rs:256-268, 399-406; `content::Jsonl` row matching and comparison content.rs:50-241 (~190 lines). The byte reader itself stays for ACP (Senate's own format, acp/transcript.rs:284). |
| C2 | `ContentCursor::line_boundary() -> Option<u64>` and `ContentReader::at_end(limits)` | refine (answer c) | Agentamer | easy | SearchCheckpoint anchor/offset after one release (timeline.rs:164-203, ~40); `watch_from_end` for Claude delivery (timeline.rs:153-160) |
| C3 | Codex `expect_session` scope without a header | refine (answer b) | Agentamer | easy | `codex::Context.thread_id` filter (timeline/codex.rs:8-36, ~28) |
| C4 | Opt-in `reasoning_summaries()` | refine | Agentamer | easy; the policy is set (below) | Senate's reasoning text extraction: codex.rs:56-61, claude.rs:24-26, agy/proto.rs:209-218. This is the last item that keeps any native decoder alive. |
| C5 | Codex exit code | withdrawn: exists | Agentamer | none | Agentamer's `shell_exit` takes the code only from the `Chunk ID:` header block, which is stricter and more correct than Senate's native rule (any of the first 8 lines). Retires `codex::exit_code` (codex.rs:139-144). Senate keeps `shell_output` (codex.rs:146-155), the presentation of the body. See §7. |
| C6 | Runtime-injected user text classification | refine (new) | Agentamer | medium | `plain_user_text` harness prefixes and `strip_reminders` (parse.rs:96-141, ~45); `unwrap_user_request` for agy SYSTEM_SDK (parse.rs:50-68, ~19) |
| C7 | Typed tool categories | refine (new, optional) | Agentamer for the category, Senate for display | medium | name and argument-key tables in `tool_kind`/`todo` (parse.rs:297-368, ~70); `codex::arguments` apply_patch path parsing (codex.rs:118-137, ~20); `agy_tool` (content.rs:594-643, ~50) |
| C8 | `poll_both` single pass for search (JSONL); agy in one transaction | agree | Agentamer | medium-hard | the second physical pass in search: usage plus documents (search.rs:640-662). Needed to meet the native byte baseline; Timeline page and Watch need content only. |
| C9 | agy follow as the only agy change detector | agree (exists) | Agentamer | none for Agentamer; Senate side medium | native Watch tracking anchor/high/pending (agy.rs:462-760, ~300), `Step::read` + `proto::decode` (agy.rs:250-330, proto.rs:121-389, ~350), `verify` (agy.rs:181-248) if Agentamer's source checks are confirmed equivalent |
| C10 | agy and Codex usage through metadata usage events | agree (exists) | Agentamer events, Senate accounting | easy-medium (Senate side; stats rebuild) | `Usage::jsonl` (scan.rs:174-210, ~37), `agy::stats_usage` (agy.rs:904-942, ~39), `proto::usage` (proto.rs:390-449, ~60) |
| C11 | agy follow cost bounded by change, not by trajectory | refine (new, measured) | Agentamer | medium | Nothing directly. This blocks moving agy Watch to follow only: every `follow` re-scans the shape of every consumed step (agy/follow.rs:225-236, `shapes` :105-130). Measured at 2000 turns (16 MB db): an idle poll reads 8.28 MB, versus 0 B native; one append reads 8.27 MB, versus 41 kB native; initial catch-up reads 113 MB Agentamer-only and 429 MB combined, versus 27 MB native. Ask: either an incremental settled check (e.g. verify the tail window plus a cheap whole-table witness such as max(rowid)/count/page change counter, and detect deletion and revision through it) or a documented O(steps) cost so Senate can rate-limit. |
| — | agy unsupported step notice | not a gap; fixed in Senate | Senate | done | Agentamer emits a step `Diagnostic` (agy/decode.rs:272-273). `agy_step` now maps it to native's "Unsupported Antigravity record" notice at slot 0 (agy.rs:284-291). |
| — | Oversized records (> `record_bytes`, max 32 MiB) | refine (ask) | Agentamer | medium | Senate decodes lines of any length today. Request a positioned `Diagnostic(Oversized)` that carries `call_id`/`tool_name` when a bounded prefix scan finds them, so Senate can close the pending call instead of leaving it Running. |

### C4 reasoning: signature and privacy

```rust
impl ContentReader<'_> {
    /// Requires feature `transcript-reasoning-summaries` (off by default).
    /// Implies reasoning_placeholders(); the same records gain one
    /// Block::ReasoningSummary(String). Cursors bind to the setting.
    pub fn reasoning_summaries(self) -> Self;
}
```

Agree with #290's shape, extended to Claude `thinking`, which the provider documents as a summary (see the table). The shape: content-only, the same ordinals as placeholders, a distinct block, cursor-bound, and no summary text in metadata, Debug, diagnostics or persisted cursors.

The policy is fixed in senate#6559:
- Only provider summaries are exposed, and only on explicit opt-in.
- Positions stay stable through placeholders.
- Summaries never reach search or metadata-only reads.
- Raw, encrypted, redacted or unverified reasoning is never exposed.

Today Senate shows reasoning on the person-only Timeline and never in search (`text()` excludes it, search.rs:673-712).

| Source | Senate today | Privacy class | Policy |
| --- | --- | --- | --- |
| Codex `reasoning.summary[]` `summary_text` | shown (codex.rs:56-61) | provider-exposed summary | opt-in summary |
| Codex `reasoning.content[]` `reasoning_text` (fallback when there is no summary) | shown | raw reasoning | excluded. Senate stops showing it. |
| Codex `encrypted_content` | never | hidden | never |
| Claude `thinking` plaintext | shown (claude.rs:24-26) | provider-exposed summary: Anthropic documents `thinking` as summarized thinking (display "summarized"; empty with "omitted"); the full reasoning exists only as encrypted `signature` (platform.claude.com/docs/en/build-with-claude/thinking, /thinking-troubleshooting) | opt-in summary |
| Claude `redacted_thinking`, `signature` | never | hidden | never |
| agy planner `thinking` when `thinking_redacted = 0` | shown (proto.rs:209-218) | unverified | excluded until Agentamer confirms the field holds provider summaries |
| agy thinking when redacted | never | hidden | never |

Privacy canaries in every parity fixture (`CANARY-HIDDEN-*` in encrypted_content, signature, redacted_thinking and redacted agy thinking) never reached any reader's output. Visible reasoning never reached search documents. The export asserts both.

If Agentamer declines C4, the native reader cannot be fully retired. The smallest fallback keeps a reasoning-only native read: re-read only the lines and steps that carry a placeholder. It reads only reasoning bytes, not the whole file.

## 3. Ownership of every piece of harness format knowledge still in Senate

| Senate file:line | Knowledge | Owner under Wendell's rule | Replaced by |
| --- | --- | --- | --- |
| timeline/codex.rs:8-36 | session_meta id/cwd, turn_context cwd, thread filter | Agentamer | C3; cwd already in `Block::WorkingDirectory` (Senate keeps the current cwd as reducer state, as content.rs:150-154 does) |
| timeline/codex.rs:38-55 | message roles and block types | Agentamer | exists (`Kind::Message`) |
| timeline/codex.rs:56-61 | reasoning summary and raw text | Agentamer | C4 (summaries); raw text excluded |
| timeline/codex.rs:62-72, 118-137 | function_call / custom_tool_call / local_shell_call, apply_patch path parsing | Agentamer | exists, plus C7 for patch paths |
| timeline/codex.rs:73-97, 139-155 | output text, exit-code header, Chunk ID body | Agentamer for the exit code, Senate for body presentation | exists (`Event.exit_code`); `shell_output` stays |
| timeline/codex.rs:98-114 | web_search_call | Agentamer | to verify (not in the fixtures) |
| timeline/codex.rs:157-208 | turn_aborted, context_compacted, error, task_complete error class | Agentamer | exists (TurnInterrupted, Compaction, RuntimeError + ErrorClass) |
| timeline/codex.rs:209-271 | CommandExecution, FileChange, web.search items | Agentamer | exists (CodexNotification records) |
| content.rs:439 | hide notification mirrors | Senate (presentation) | stays |
| timeline/claude.rs:6-15 | sidechain skip, compact summary | Agentamer flags, Senate policy | exists (`sidechain`, ClaudeCompactSummary) |
| timeline/claude.rs:16-41 | assistant text/thinking/tool_use | Agentamer | exists; thinking under C4 |
| timeline/claude.rs:42-61 | system subtypes | Agentamer | exists |
| timeline/claude.rs:62-89 | queued_command / hook_additional_context attachments | Agentamer | exists (ClaudeAttachment) |
| timeline/claude.rs:91-126 | isMeta / isVisibleInTranscriptOnly / isCompactSummary injection | Agentamer | exists (Role::Injected) |
| timeline/claude.rs:128-154 | tool_result output and toolUseResult stdout/stderr/exit/interrupted | Agentamer | exists (the parity fixture matches) |
| titles.rs:163-190 | first user prompt per harness | Agentamer events, Senate title policy | C1 (content Role::User) |
| agy.rs:181-248 | schema fingerprint, WAL mode, single-root trajectory | Agentamer | exists per #290 §4; confirm equivalence (step_format ≠ 0, idx < 0 rejection) |
| agy.rs:250-330, agy/proto.rs:121-389 | step decoding, sources 4/6, cleared status 5, system 101, tool details | Agentamer | exists (content agy) plus C4 |
| agy.rs:462-860 | Watch native change tracking | Agentamer | C9 (AgyFollow) |
| agy.rs:904-942, proto.rs:390-449 | generation usage | Agentamer | C10 |
| agy SLOTS (agy.rs:27, content.rs:360-405) | 65,536 slots per step, slot roles | Senate (ordinals) | stays: Senate maps (position, index) to seq |
| parse.rs:50-68 | agy `<USER_REQUEST>` wrapper | Agentamer | C6 |
| parse.rs:96-141 | harness-injected prompt prefixes, system-reminder, interrupted marker | Agentamer | C6 |
| parse.rs:70-94, 142-287 | Senate delivery envelope and sender parsing | Senate (delivery) | stays: Senate's own format |
| parse.rs:297-368 | tool name and argument-key tables, todo tools | Agentamer category, Senate display | C7 |
| parse.rs:379-410 | field caps | Senate (presentation) | stays |
| stats/scan.rs:174-210 | Claude/Codex usage fields | Agentamer | C10 |
| timeline.rs:146-254 | JSONL byte cursor and anchors | Agentamer for Codex/Claude | C1/C2; stays for ACP (Senate's own format) |

## 4. Migration order and checkpoint carry-over

Senate migrates a harness only once the matching Agentamer items exist.

1. **Claude Timeline page.** It is stateless, has no scope issue, and the parity fixture already matches except for reasoning. Gated on C4.
2. **Claude Watch** (cursor in memory), then **Claude search.** Old `SearchCheckpoint {identity, offset, anchor, reduced, codex_context}` loads, the 64-byte anchor is validated as today, and `at_line(offset)` follows. The new checkpoint adds `#[serde(default)] cursor` and keeps writing `offset` for one release (C2). Agentamer gives every stored reasoning block a placeholder slot, including Claude `redacted_thinking` and Codex reasoning with only `encrypted_content`. Native Senate gives those no item. Senate adopts Agentamer's slots, hides placeholders without a summary, and bumps `PARSER_REVISION` once for that harness, so search reindexes with the new seqs (§7).
3. **Codex:** the same three steps after C3. Stats rekey by line start, with a stats-scan version bump and rebuild (C10).
4. **agy:** Watch and search already persist `AgyFollow`; legacy checkpoints join at `high` (agy.rs:534-549). Switch the page to content plus follow, then retire `Step::read`. Usage moves with C10.
5. Search adopts `poll_both` (C8) once released. Until then Agentamer-only search would need two passes.

Status with Agentamer 0.4.0: Claude has moved (steps 1, 2 and 5 for Claude). Its native parser and `timeline-claude` are gone. Old Claude checkpoints still load, but the revision bump rebuilds them, so `at_line` is not reached for Claude. Search uses `poll_both`. Claude reads the hook's file without `expect_session`, as native did: with it, Agentamer rejects a file whose first content record has no `sessionId`, such as a leading stored `summary`. Codex has moved too: `codex.rs`, the row comparison and `timeline-codex` are gone. Its seqs shift (encrypted-only reasoning now has a slot), so it takes the same revision bump; its checkpoint carries the inherited working directory instead of the native scope. The Timeline, Watch and search pin the registered thread (C3). Freeform `apply_patch` still needs Senate to read the path from the patch header: Agentamer's `Diff` block for it has no path. agy has moved last: `agy.rs` keeps only path selection, a file stamp and Senate's Watch state; `proto.rs`, `Step::read`, the native schema check, the native usage decode, the content-error fallback and `timeline-agy` are gone. Pages, Watch, search, titles, delivery checks and usage read Agentamer (C9, C10). Every agy reader pins the conversation the file name names. Positions are unchanged, so agy keeps revision 2 and its checkpoints: one from the native reader joins at its high step with `agy_follow`. Watch drains `poll_agy` with no bound except while a split frame drains, and releases the live cache after five quiet minutes or when the stream closes. Against the native export, documents and positions are identical; planner thinking (C4, excluded by Agentamer's policy) and its agent point are gone, and the follow catches the in-place revision and the deletion native missed (agy-lifecycle steps 04 and 06).

After agy, one `senate-machine` feature, `transcript-content`, gates only the person's Timeline and search; Agentamer's content reader is unconditional. Claude API-drop recovery (`daemon/claude_recovery.rs`) and live tool previews (`timeline/observe_tools.rs`) moved onto Agentamer 0.4.0 content records; the contract lacked no field for either. Recovery uses `latest`, `RuntimeError` with `ErrorClass`/`Error`, `Stop`, `sidechain`, `native_id`, `timestamp` and `ContentOrigin::ClaudeSystem`. Previews use `at_end`, `ToolCall`/`ToolResult`, `call_id`, `tool_name` and `session_id`, with `expect_session`; a foreign Claude record is `SessionMismatch` rather than a skipped line, so the preview reopens at the end.

Rollback at each step: keep the native path behind the existing features until the harness's parity fixtures pass on the Agentamer-only path. After that, no native parser stays as a runtime fallback. A build that disables transcript content has no Timeline content for that harness, which Wendell accepted.

Before any production reader is removed, all of these must hold:
- no unexplained digest difference;
- checkpoint compatibility preserved;
- authorization unchanged;
- privacy unchanged;
- delivery evidence preserved;
- recovery behaviour preserved.

## 5. Measurement baseline

Senate 410af9a1, release build, synthetic data, isolated HOME, warm cache, Apple silicon, macOS 27.2. Reproduce it with `scripts/perf/transcript/bench.py`.

Method:
- The ignored test `timeline::comparison::measure_paths`, plus a DYLD interposer, counts `read`/`pread` bytes and calls on the source file only, `malloc` calls and bytes, peak live heap, CPU (rusage), disk bytes and maxrss per phase.
- Wall time: 10 fresh processes per cell, p50/p95, warm. Cold is **unknown**: a page-cache purge needs root.
- Logical bytes are the source size. Disk bytes were 0 in every run (warm cache).
- Fresh-process RSS is `/usr/bin/time -l` on uncounted runs.

Readers:
- **native**: `--no-default-features` build.
- **combined**: edd09bf6 behaviour, i.e. native read plus Agentamer content compare.
- **follow**: agy only. Native page and Watch with Agentamer `AgyFollow` change detection and no content projection.
- **agentamer**: Agentamer 0.3.2 content only, through the test `Shadow`.

Caveats for **agentamer**:
- The tables below come from 410af9a1, whose Shadow did not yet request reasoning placeholders. Bytes, calls and time are unaffected; for digests see §7.
- Its search is document extraction only, without the SQLite FTS write that native search includes, so search wall and CPU are **not comparable**; bytes are.
- Its page drains the whole history into the Shadow's item map before taking the tail. So its peak live heap and RSS are a harness cost, not an Agentamer cost.

### 2000 turns (codex 16.0 MB, claude 17.0 MB, agy 16.0 MB)

| harness | path | reader | items | wall p50/p95 ms | CPU ms | read MB (calls) | allocs k (MB) | RSS MiB | append read/turn | idle read |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| codex | page | native | 300 | 34.9/36.7 | 39.4 | 15.97 (1951) | 241 (71) | 13.9 | | |
| codex | page | combined | 300 | 50.3/53.5 | 61.4 | 32.74 (2695) | 496 (172) | 15.0 | | |
| codex | page | agentamer | 300 | 37.7/39.0 | 44.2 | 16.76 (744) | 285 (125) | 29.7 | | |
| codex | watch | native | 8040 | 40.9/42.0 | 45.8 | 15.98 (1979) | 261 (118) | 45.7 | 8.1 kB | 64 B |
| codex | watch | combined | 8040 | 55.6/57.6 | 67.1 | 32.74 (2723) | 515 (219) | 46.8 | 19.2 kB | 64 B |
| codex | watch | agentamer | 6030 | 32.6/34.1 | 37.3 | 16.76 (744) | 272 (117) | 55.3 | 11.1 kB | 3 kB |
| codex | search | native | 6000 | 1449/1562 | 1475 | 15.98 (1958) | 270 (122) | 42.6 | | |
| codex | search | combined | 6000 | 1468/1516 | 1517 | 33.79 (2755) | 538 (228) | 43.8 | | |
| codex | search | agentamer* | 6000 | 79/81 | 86 | 16.76 (744) | 282 (163) | 51.1 | | |
| claude | page | native | 300 | 35.2/39.1 | 46.2 | 17.05 (2082) | 219 (72) | 13.7 | | |
| claude | page | combined | 300 | 49.9/57.7 | 63.4 | 34.55 (2802) | 490 (162) | 15.2 | | |
| claude | page | agentamer | 300 | 36.6/40.8 | 49.0 | 17.50 (720) | 297 (104) | 29.2 | | |
| claude | watch | native | 8040 | 40.1/46.8 | 53.0 | 17.05 (2110) | 239 (119) | 44.8 | 8.7 kB | 64 B |
| claude | watch | combined | 8040 | 55.0/61.1 | 64.4 | 34.55 (2830) | 509 (208) | 46.1 | 20.3 kB | 64 B |
| claude | watch | agentamer | 6030 | 31.4/38.5 | 37.3 | 17.50 (720) | 283 (96) | 54.0 | 11.6 kB | 3 kB |
| claude | search | native | 6000 | 948/999 | 874 | 17.05 (2091) | 248 (124) | 42.7 | | |
| claude | search | combined | 6000 | 933/1006 | 908 | 35.26 (2850) | 528 (216) | 44.0 | | |
| claude | search | agentamer* | 6000 | 76/79 | 80 | 17.50 (720) | 293 (143) | 50.3 | | |
| agy | page | native | 300 | 27.6/30.4 | 32.8 | 24.08 (6092) | 98 (51) | 19.6 | | |
| agy | page | combined | 300 | 28.4/30.3 | 33.9 | 24.96 (6313) | 104 (54) | 21.4 | | |
| agy | page | follow | 300 | 27.5/29.9 | 33.0 | 24.08 (6092) | 98 (51) | 19.6 | | |
| agy | page | agentamer | 300 | 32.6/33.2 | 37.8 | 16.71 (4316) | 158 (94) | 34.0 | | |
| agy | watch | native | 8040 | 42.8/43.3 | 48.7 | 26.99 (6895) | 131 (113) | 51.5 | 41 kB | 0 |
| agy | watch | combined | 8040 | 181.9/192.0 | 243.5 | 428.59 (105251) | 284 (201) | 52.5 | 8.31 MB | 0 |
| agy | watch | follow | 8040 | 170.4/178.9 | 232.2 | 428.59 (105251) | 234 (167) | 52.5 | 8.31 MB | 0 |
| agy | watch | agentamer | 6030 | 57.8/62.9 | 75.8 | 113.06 (27838) | 144 (88) | 60.7 | 8.27 MB | 8.28 MB |
| agy | search | native | 6000 | 624/639 | 623 | 29.31 (7553) | 169 (170) | 45.9 | | |
| agy | search | combined | 6000 | 777/794 | 835 | 430.91 (105909) | 325 (258) | 46.8 | | |
| agy | search | follow | 6000 | 764/799 | 817 | 430.91 (105909) | 275 (225) | 46.9 | | |
| agy | search | agentamer* | 6000 | 72/73 | 78 | 16.71 (4316) | 154 (132) | 55.2 | | |

\* document extraction only; no index write.

Correctness:
- Native, combined and follow produce identical digests in every cell (the output is selected to equal native).
- Agentamer-only digests are reconciled in §7.

### After the move: Agentamer 0.4.0 only, 2000 turns

Same method and machine, 5 rounds, every reader on Agentamer (c5c009d8 plus the agy search pass budget). Search includes the SQLite index write, so it compares with **native**.

| harness | path | items | wall p50/p95 ms | CPU ms | read MB (calls) | allocs k (MB) | RSS MiB | append read | idle read |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| codex | page | 300 | 37.9/38.3 | 44.6 | 16.76 (744) | 326 (162) | 14.8 | | |
| codex | watch | 8040 | 42.0/43.6 | 48.4 | 16.77 (778) | 345 (207) | 58.4 | 14.3 kB | 3 kB |
| codex | search | 6000 | 1244/1260 | 1281 | 16.76 (751) | 381 (256) | 54.5 | | |
| claude | page | 300 | 36.9/38.3 | 42.7 | 17.50 (720) | 312 (141) | 15.1 | | |
| claude | watch | 6030 | 37.5/38.1 | 43.1 | 17.51 (747) | 325 (180) | 55.2 | 14.8 kB | 3 kB |
| claude | search | 6000 | 915/963 | 933 | 17.50 (727) | 401 (237) | 54.5 | | |
| agy | page | 300 | 33.7/34.4 | 38.7 | 16.71 (4316) | 154 (85) | 20.0 | | |
| agy | watch | 6030 | 49.5/50.1 | 55.5 | 24.05 (6279) | 200 (151) | 62.1 | 3.39 MB | 0 |
| agy | search | 6000 | 673/703 | 716 | 62.36 (15899) | 312 (284) | 60.9 | | |

Against native at 410af9a1: JSONL pages and Watch are within 3 ms; Codex search is faster, Claude search within 4%. agy page is 6 ms slower but reads less. agy Watch idles at 0 B. The 3.39 MB append is a mean of ten appends that caught one WAL restart. The fixture keeps one writer connection open. Over 200 appends, a steady append reads 114 kB (native 41 kB). When the writer's automatic checkpoint (SQLite's default, 1000 pages, here about every 73 turns) restarts the WAL, the next two polls each take Agentamer's documented full shape scan, about 16.5 to 17.7 MB each. The 200-append mean is 536 kB. With `SENATE_BENCH_AGY_AUTOCHECKPOINT=0` there are no spikes, and every append reads 114 kB. The first append after `release_cache()` reads 18.1 MB, so a Watch releases only after five quiet minutes. agy search resumes its follow from the checkpoint each pass, which rebuilds the step cache; at one 64-step batch a pass it read 431 MB, so search takes 16 batches a pass. Release binaries without `transcript-content` are 43 kB (senated, 51.5 MB) and 17 kB (senate, 32.0 MB) smaller.

`bench.py table` prints the 240-turn table in the same shape. Combined costs ≈2.0× native read bytes and ≈2× allocations on JSONL. agy Watch and search cost 11 to 16× because of AgyFollow (C11).

## 6. Parity fixtures (shareable, synthetic)

`timeline::comparison::parity::export` writes `<scenario>/step-NN.{jsonl|db}` plus `expected.json`. The export is deterministic, so the fixtures are generated, not committed. Commands are in the [README](../scripts/perf/transcript/README.md#parity-fixtures). For each step, `expected.json` records:
- op description;
- native, combined and Agentamer-only states (items, documents, reset/updates);
- `compare` (matches_native, matches_except_reasoning, missing, extra, changed).

Scenarios:
- codex_lifecycle (split lines, filtered records, duplicate usage, in-place rewrites, truncate/regrow, replace, restart);
- codex_scope (sparse child headers, foreign thread);
- codex_headerless;
- claude_lifecycle;
- agy_lifecycle (pending tool, redacted thinking canary, delivery source 6, checkpoint/error/cleared/unknown steps, completion, restart, revision of last step, deletion).

## 7. Agentamer-only digest reconciliation

Checked with a Shadow that requests `reasoning_placeholders()`, as production does. `measure_paths` prints two digests: `digest` over full items, and `visible` over items other than reasoning. Search rows never contain reasoning, so for search the two are the same.

At 60 turns:
- Search: the Agentamer-only `digest` equals native for Codex, Claude and agy.
- Page and Watch: `visible` equals native for every harness; the full `digest` differs only in reasoning text.

In the parity fixtures, every remaining difference is one of these:

| Difference | Where | Explanation | Resolution |
| --- | --- | --- | --- |
| Search seqs shifted (earlier report) | Codex, Claude | The Shadow did not request placeholders, so later items moved up a slot. Confirmed: with placeholders, search digests match. | Senate test harness fixed. |
| Reasoning text empty | Codex, Claude | 0.3.2 supplies placeholders only. | C4 (opt-in summaries) under the fixed policy. |
| agy planner reasoning missing | agy | 0.3.2 has no agy reasoning; the slot stays reserved, so seqs are unchanged. | Excluded until Agentamer confirms the field holds provider summaries. |
| An extra reasoning slot, with later seqs one higher | Claude `redacted_thinking` (also Codex reasoning with only `encrypted_content`) | Agentamer gives every stored reasoning block a placeholder; native Senate gives hidden ones no item. | Senate adopts Agentamer's slots, hides placeholders without a summary, and bumps `PARSER_REVISION` once per harness at migration. No Agentamer change. |
| `exit_code` null | Codex | The fixture used `Process exited with code 0` without the `Chunk ID:` header. Native accepts any of the first 8 lines; Agentamer requires the header block, which is right for Codex unified exec output. | The fixtures now use the real format, and the outputs agree. C5 withdrawn. |
| "Unsupported Antigravity record" missing | agy | Senate's projection dropped the step `Diagnostic`. | Fixed in `agy_step`, with a regression test. |
| Everything empty, SessionMismatch | Codex without a header | 0.3.2 adopts the first-seen thread. Native shows all 5 rows, including foreign threads. | C3. The expected result is two rows: the session's own thread and the row without a thread ID. Foreign rows are dropped, an intended change from native. An empty view fails. |
| Different stale text after a rewrite combined with growth | Codex, Claude | Neither reader can detect it. Agentamer caught the preceding same-size rewrite; native did not. | Accepted (answer d). |
