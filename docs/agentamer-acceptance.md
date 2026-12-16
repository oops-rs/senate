# Agentamer 0.2.0 final integration and pre-release acceptance

Local verification on 2026-12-16. The intermittent restart failure is reproducible. In the original application test every instrumented failure hit the WAL identity check first. The primary stayed in place. The same test passed all 100 runs on the final candidate.

## A. Candidate identity

| Reference | Git commit |
| --- | --- |
| Migration baseline | `c9c403fd01e155145502f450389bdf5cbf9f4076` |
| Preserved integration | `10a55a1cd5ccff62cd06f9951feaa4589b053703` |
| Fetched and rechecked origin/main | `081194a9eb814bbfc7f0ec1a02d500389ff2a499` |
| Two-parent synchronization | `303a9b545d668179ac6554baf7217edcc99c807f` |
| Last production change | `ecc5feddf4ee0599ea5afe29aa8c69b97b642efb` |
| Exact acceptance tree | `78ea20a21ef93a38b5257da1f0c8ec2edbd6ce36` |

The dedicated branch is `wendell/agentamer-020-final-hardening`. The checkout is `.worktree/agentamer-020-final-hardening` under the Senate repository. The previous branch is preserved at `10a55a1c` for rollback and comparison. The local primary checkout stayed on `3f4867694738c580a0ffab9561d5f4d644155e98`. The acceptance tree differs from the production tip only in test fixtures, a development dependency on the existing bundled rusqlite in unpublished senate-e2e and its matching lock edge. All final gate results below refer to the acceptance tree unless another SHA is shown. That tree has 57 commits beyond origin/main and a 101-file diff (+13,672 / −3,874) before this documentation.

## B. Reconciliation

I fetched origin, compared both history ranges, checked the merge base and used `git merge-tree --write-tree`. The actual merge tree matched `bdcc73b8e66528bbec24404d7583783bdf0d4300`. The upstream range included the embedding example, contributor and agent guidance, CLI test ordering, PR #5 and workspace naming. Both sides touched `CONTRIBUTING.md`, `crates/senate-bridge/src/cli_commons.rs`, `crates/senate/tests/suite/cli.rs` and `docs/architecture.md`. Git reported no textual conflicts.

The lightweight workspace profile reader supersedes the extra connection fields in `467a9dc4`. The hosted Join test again starts with only the companion executable. The integrated tests also caught semantic differences between preview and assignment, between cached labels and live aliases, and between test transcript paths and the native authorization rules.

## C. SQLite lifecycle

The supplied Linux PR #5 and macOS main failures both point to `Machine::start_fixture` at `senate-e2e/tests/support/common.rs:1271`. The relevant log implementation in `32e9300d`, upstream, the previous integration and the synchronized baseline was identical. An uninstrumented single run failed on `10a55a1c`. The corresponding one-off upstream and synchronized runs passed.

A separate diagnostic copy of `303a9b54` captured device and inode on error in the real two-Codex-thread test. Of 32 runs with eight concurrent processes, 13 failed. All 13 failed on WAL, all 13 also had different SHM inodes and all 13 preserved the primary. One example on device 16777234 had primary 15362037, WAL 15362061 → 15362135 and SHM 15362063 → 15362136. Diagnostics stayed outside the candidate.

```text
Old machine                  New opener                   SQLite files
shutdown returns                                          primary + WAL + SHM
                             reserve and take snapshot    record all identities
                             open read/write              no first read yet
last connection closes                                    checkpoint, unlink pair
                             first read / user_version    new WAL and SHM
                             old tighten check            WAL mismatch, abort
```

Before the fix, machine shutdown joined components, server root and HTTP. Linked actor termination did not join every descendant. A probe recorded the committee writer already dropped, hub count 158 and store count 2 after shutdown, then both sidecars present after Desk stop. A local router can retain AppState, ServerHub and the worker Book through a departing worker's transport. Removal during stream reconciliation can precede task completion. Counts alone cannot identify the last dropping task in that run. Separately, cancelling an async request does not cancel an executing blocking job. A queued job can also retain the connection slot. Both cases and a retained reader were isolated with explicit gates.

**Correction.** `6258a6fe` and `493287ba` close machine-owned log stores after the uplink, watches, components and servers stop. Close takes the connection from an Option under the same mutex as blocking operations. Active SQL completes, later operations see a closed store and retained handles cease to own a connection. This does not require every outstanding task to exit. Close errors are logged by the existing shutdown API. Injected stores remain the embedding caller's responsibility.

The store fix starts at `87617f20` with subsequent hardening in `a72d2b3d`, `c2885d2c` and `ecc5fedd`. A Unix primary must remain the reserved regular single-link owner file throughout. SQLite has no CREATE permission on this open. Preflight and a second check reject links, visible substitutions and unsafe new sidecars. A newly appeared nonempty WAL visible at the pre-read check must pass identity, privacy, format, page-size and checksum checks before SQLite reads it. The post-read snapshot is rechecked through schema recognition. A transition requires a WAL database and both sidecars. Changed files never receive chmod. When a regenerated sidecar inherits a broad legacy primary mode, recognition tightens only the verified primary and closes before a single checked operational open. If unsafe permissions persist the open fails. Unchanged recognized legacy files can still be repaired. Extra descriptors are avoided on the primary and SHM to preserve POSIX process locks.

WAL, synchronous NORMAL, schema, foreign-database rejection and migration ordering remain in place. Valid metadata cannot establish provenance against a same-account writer in an untrusted directory or inode reuse. Use a private directory. A visible replacement of an existing sidecar can fail closed even if another client was responsible. Authorized clients can share a store subject to SQLite locking. A busy writer can still report DatabaseBusy.

A process restart that fully exits releases its own handles. In-process reuse, overlapping restart or recovery and a separate legitimate client can all cross the vulnerable interval. An upgrade or restoration that reopens a log has the same exposure. Hibernation alone does not reopen the log. There is no evidence of an observed production incident. Context uses a different history index and reads provider-owned transcripts separately. It does not own or close the machine log.

### Controlled evidence

Test-only barriers varied one boundary per run. Figures are failures per 100 on `303a9b54` → store-only `87617f20`. No sleep, timeout increase or retry was used for synchronization.

| Last close or overlap | Before | After |
| --- | ---: | ---: |
| Before snapshot | 0 | 0 |
| Snapshot to connection open | 100 | 0 |
| Open to first read | 100 | 0 |
| After recognition | 0 | 0 |
| Independent rusqlite client before first read | 100 | 0 |
| Separate process with pipe handshake | 100 | 0 |
| Two simultaneous legitimate opens at barrier | 0 | 0 |

A controlled case kept primary 13291057, observed WAL/SHM 13291059/60 disappear, then 13291061/62 appear. An independent public-open barrier on `ecc5fedd` passed 400/400 cycles, 100 each for 0600 last close, 0644 last close, peer-created pairs and peers committing a real WAL write. The machine test started three times immediately with event continuity. Before the drain change the cancelled queued read and retained hub both left WAL alive. Both passed after it. A separate test gates an already executing cancelled operation. Crash recovery, busy clients, replacement and lock probes are covered below.

### Application stress

Each row ran the exact `alone::two_codex_threads_in_one_worktree_choose_separate_seats` test in fresh temporary homes. Each invocation selected one test. Worker process concurrency and libtest thread limits both varied. Other builds overlapped some runs. These rates illustrate scheduling sensitivity and are separate from the barrier trials. Each cell counts failures.

| Revision | Serial, 10 | 4-way, 10 | 8-way, 80 | Failures / 100 |
| --- | ---: | ---: | ---: | ---: |
| Upstream 081194a9 | 3 | 3 | 21 | 27 |
| Previous 10a55a1c | 0 | 4 | 54 | 58 |
| Synchronized 303a9b54 | 1 | 10 | 46 | 57 |
| Drain only 493287ba | 0 | 0 | 0 | 0 |
| Store only 87617f20 | 0 | 0 | 0 | 0 |
| First combined fix 87de35d0 | 0 | 0 | 0 | 0 |
| Production ecc5fedd | 0 | 0 | 0 | 0 |
| Final 78ea20a2 | 0 | 0 | 0 | 0 |

The drain alone cannot control other processes. The store change alone leaves obsolete owners able to keep working. Removing identity checks, changing journal mode and retrying failures would each lose a required guarantee.

## D. Runtime and observation integrity

`agentamer 0.2.0` is locked to crates.io with SHA-256 `2953a10c6bd7dbe50018829ae2f9ba8b68ca58f313a18ad63e2703658cb702cd`. The generic `senate-acp` implementation is retired. The production graph enables `acp,agy,claude,codex,process,pty,runtime,terminal,transcript-agy,transcript-claude,transcript-codex` with defaults off. Remaining references explain history and migration. No development path, reverse Senate dependency or second native SQLite appears. Machine selects native readers and runtime support, Bridge selects ACP and the Windows IPC probe has no Agentamer runtime features. Test support stays in dev or unpublished fixture targets. The public crate removal and new IPC variant require downstream source review.

Managed, interactive and hosted ACP use the published transport. Senate retains process ownership, MCP injection, startup publication, authorization, explicit filesystem and terminal grants, permission routing, cancellation and shutdown. Negative cases include denied writes, stale answers, mismatched bindings and strict restoration failure. The tests exercise backpressure, termination, delivery recovery, historical records, prompt origin, replay gating and cleanup. Read-only restrictions and the separation of tool consent from host-operation authorization remain. ACP hibernation remains disabled.

Observation defaults to `enabled = true` and `fingerprints = false`. Registration, native identity, incarnation and authorized source roots govern reads. Cursor and aggregate commit together, replacement rebuilds stage separately and unchanged replay preserves counts. Disabled operation skips observation polling and recording. Existing search and statistics can still run. Reading has no wake, model request, compaction, session replacement, task acceptance or delivery side effect. Occupancy can be unknown even with request usage. Provider totals, observed requests, dated application statistics and billing have separate meanings. Claude coverage can remain partial.

The [privacy guide](privacy.md) and example configuration cover local storage and access. In `history/session-search.sqlite`, ChaCha20-Poly1305 protects context blobs with session binding. `history/context.key` belongs to the local account. Session IDs, flags, sizes and slot presence remain visible. Search and timeline content can remain readable. Forgetting or retention removes the projection. It leaves provider files and backups alone. Fingerprints are opt-in. Alias and chair checks may contact the configured server without sending observation data.

## E. Workspace naming and identity

The preview requests the target committee's effective policy and authenticated Senate identity. It distinguishes existing aliases from hints and proposals and reports missing information. It has no separate preview template and does not open a committee, reserve a name, publish duty or change workspace bindings. Handle and registered display name have independent placeholders. Address validation, display case, missing components, optional generation, explicit aliases, collision suffixes, child projection and policy overrides retain their respective roles.

One loopback test starts with a fresh committee, previews, joins, waits on actual join events for three hosted seats, reads qualified context and checks it after restoration. It exercises `李明·watched`, `李明·watched-2` and explicit `reviewer`. The presentation-only label returns NO_SESSION. Other fixtures cover no alias, handle and display templates, existing alias stability, branchless and detached worktrees, local, remote and child policies, missing/minimal/companion-only/complete configurations, malformed profiles and owner checks. The scenarios use complementary fixtures. Coverage does not extend to every possible combination.

A standalone consumer used the normalized registry packages and both templates set to `{display_name}·{dir}·{branch}`. Seven checks covered Unicode, casing, suffixes, fallback, display-only changes, missing branch and handle substitution. CLI tests cover implicit self, bare and scoped chair, `project::reviewer`, history, windows and JSON. Machine tests cover primary and historical IDs, renamed, reused and ambiguous aliases, former chair, unauthorized callers and sleeping sessions. Live alias resolution rechecks the same session after contention and before release. Authority comes from the current role or proven caller, never a display value. Exact ID reads remain available without claiming a cached chair role.

## F. Validation on 78ea20a2

All rows in this table use `78ea20a21ef93a38b5257da1f0c8ec2edbd6ce36`. Counts for commands and package checks describe successful checks. Rust test counts use the last result per top-level target to avoid counting fixture subprocesses twice.

| Gate | Passed | Failed | Ignored | Scope |
| --- | ---: | ---: | ---: | --- |
| Formatting | 1 | 0 | 0 | All crates |
| Version consistency | 1 | 0 | 0 | 0.38.0 in 37 places |
| Clippy | 1 | 0 | 0 | All targets, deny warnings |
| Build and embedding | 2 | 0 | 0 | Both binaries and example |
| Rustdoc | 1 | 0 | 0 | Deny warnings |
| Standard workspace | 3,693 | 0 | 20 | 104 top-level results |
| SQLite | 71 | 0 | 0 | senate-log within the suite |
| ACP lifecycle | 4 | 0 | 0 | Separate process and historical cases |
| Context | 38 | 0 | 4 | Machine context filter |
| MSRV | 1 | 0 | 0 | Native 1.95.0, all targets |
| Package identity | 17 | 0 | 0 | All publishable members |
| Installation | 2 | 0 | 0 | Local registry |
| External consumers | 3 | 0 | 0 | Seeded, fresh, naming |

```sh
git fetch origin
git status --short --branch
git worktree list
git rev-parse HEAD origin/main
git merge-base HEAD origin/main
git log --oneline HEAD..origin/main
git log --oneline origin/main..HEAD
git merge-tree --write-tree 10a55a1c 081194a9
cargo fmt --all --check
scripts/deploy/bump-version.sh --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked -p senate -p senated --bin senate --bin senated
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
cargo run --locked -p senated --example embedded
cargo test --locked --workspace --no-fail-fast -- --test-threads=4
cargo +1.95.0 check --locked --workspace --all-targets
cargo +1.95.0 check --locked --target x86_64-unknown-linux-gnu -p senate -p senated
cargo +1.95.0 check --locked --target x86_64-pc-windows-gnu -p senate -p senated
```

The example printed `Committees with events: 0` and exited. The workspace command was uninterrupted, with no excluded packages. Ignored targets include helper children, performance probes, real-agent checks, local discovery and live or infrastructure-dependent cases. Opt-in runs below supply additional evidence. Some ordinary tests skip internally when tools are absent. The strict runs required the installed tools.

A clean environment gave each invocation temporary HOME, SENATE_HOME and TMPDIR, removed agent and credential variables, and used cached dependencies offline. Codex ancestry causes person-only terminal actions to be refused by design. An early run also encountered a fixture path matching the word senate. The standard run used a short temporary path and a one-shot local non-agent parent reparented to launchd, returning Cargo's exit status through a pipe. No service was installed. All caller checks remained active, including explicit negative tests. One preliminary `bcb56641` update fixture compared a copied binary with a concurrently rebuilt target and failed the byte comparison. That run is excluded. The final run used a fixed binary directory throughout. The update fixture passed in that run. Debug linking emitted compact-unwind warnings and isolated installs warned about the optional rust-objcopy strip step.

### Independent targeted commands

The following commands overlap each other and the workspace. The comments give passed / failed / ignored. Keep these counts separate from the standard total.

```sh
cargo test --locked -p senate-core -p senate-log -p senate-server -p senate-speaker -p senate-ipc -- --test-threads=4  # 1265/0/0
cargo test --locked -p senated -p senate-machine -p senate-bridge --lib -- --test-threads=4  # 1434/0/5
cargo test --locked -p senate --test suite -- join_default:: join_preview joining_a_new_committee a_taken_alias_is_refused fixture_terminal_launch_detach_restart_and_restore hibernat timeline:: stats:: delivery:: --test-threads=4  # 35/0/2
cargo test --locked -p senate-machine --lib context  # 38/0/4
cargo test --locked -p senate-e2e --test suite -- acp alone:: --test-threads=4  # 16/0/3
cargo test --locked -p senate-e2e --test acp_lifecycle  # 4/0/0
cargo test --locked -p senate --test context_cli  # 1/0/0
cargo test --locked -p senate --test multi_instance_and_upgrades --test upgrade --test agy_zero_global --test agy_review_regressions  # 18/0/0
cargo test --locked -p senate-machine --lib _costs -- --ignored --nocapture --test-threads=1  # 4/0/0
cargo test --locked -p senate-e2e --test suite acp::large_context_during_hosted_work -- --exact --ignored --nocapture  # 1/0/0
cargo test --locked -p senate-e2e --test suite alone::two_codex_threads_in_one_worktree_choose_separate_seats -- --exact --test-threads=1  # 1/0/0
```

SQLite coverage includes `rejects_redirected_database_and_sidecars`, `a_replaced_inode_is_rejected_before_chmod`, `reader_lock_probe`, `tightening_a_legacy_wal_keeps_the_process_reader_locks`, `tightens_only_recognized_logs_and_their_sidecars`, new and reopened databases, missing primary, malformed pairs, epoch, event and cursor preservation, contention and cancellation. The original application test and all three machine-shutdown cases passed.

### Registry isolation

A disposable Cargo home replaced crates.io with a local registry initially containing 418 lockfile-verified external archives and zero Senate packages. Each normalized archive supplied the next index entry. Verification checked Git SHA, features, dependency versions, absence of path or git dependencies, resolved checksums and extracted file bytes. The local version remained 0.38.0. No published Senate archive could satisfy these requests.

In order, the packages were senate-core, senate-observe-protocol, senate-remote-admin, senate-scene, senate-log, senate-markdown, senate-work, senate-observe, senate-observe-client, senate-speaker, senate-server, senate-a2a, senate-ipc, senate-machine, senate-bridge, senated and senate. The unpublished E2E, app-core and UniFFI generation members remained workspace-only.

```sh
cargo package --locked --offline --no-verify -p "$name"
cargo install --offline --locked --debug --root "$install" --version =0.38.0 --bin "$name" "$name"
cargo generate-lockfile --offline
cargo run --offline --locked
```

Both installed binaries passed help and version checks. The isolated memory daemon answered loopback healthz with 200 and shut down on SIGINT. The packaged embedding example ran with both a seeded lock and fresh resolution. The initial locked-only registry lacked a non-yanked serde option. Adding checksum-verified serde, serde_core and serde_derive 1.0.230 only to the disposable registry allowed fresh resolution without changing production pins. The fresh build also printed `Committees with events: 0`.

| SHA-256 | Archive or input |
| --- | --- |
| `9f1d6a34cab3643e226349ce5e1ff22be6202f9724f33bd56fe0fdbbb20a0101` | senate |
| `9876aceae6e24bb6fdce38535550ea1e880a50ceb3a429f3ac84a9dfdce88426` | senated |
| `4bfb4a3b35cb3e3ac0569081f8423bf847c9507baa4e36341e4bc416c0bb7b0c` | Sorted SHA256SUMS for all 17 |

## G. Installed harnesses on 78ea20a2

All strict runs used `SENATE_REQUIRE_REAL_HARNESSES=1`, disposable profiles, local fixtures and synthetic loopback providers. The native binaries were run under macOS sandbox profiles. The PTY profile allowed fixture Unix sockets, temporary writes and loopback. A preliminary profile denied the test socket bind. A minimal bind probe confirmed the corrected filter before the strict run. No real provider credentials, paid requests or global hook changes were used.

```sh
cargo test --locked -p senate --test real_harnesses --no-run --message-format=json
cargo test --locked -p senate --test agy_zero_global --test agy_review_regressions --test multi_instance_and_upgrades --no-run --message-format=json
/usr/bin/sandbox-exec -p "$profile" "$executable" --nocapture
cargo test --locked -p senate-machine --test context_real native_context -- --exact --nocapture
cargo test --locked -p senate-e2e --test suite acp::real::isolated_agy_round_trip -- --ignored --exact --nocapture
```

The emitted binaries ran separately. The last three binaries from the second build also used `--test-threads=2`. Results were 3/3 real CLI cases, 1/1 agy zero-global, 7/7 agy regression, 9/9 multi-instance and upgrade, 1/1 native context and 1/1 hosted ACP. These checks overlap ordinary tests.

| Runtime | Observations |
| --- | --- |
| Codex CLI 0.178.0 | Native startup, scoped hooks and MCP, steering and resume. Five transcript requests, 185 input, 15 output, 35 cached input and two compactions. |
| Claude Code 2.1.347 | Scoped configuration, MCP directory call, resume and reconciled streaming updates. Three observed requests, 111/9 tokens, 21 cached and 30 cache creation input, two compactions. Partial coverage remains. |
| agy 1.5.32 | Native PTY, first-turn, interruption, late delivery, custom hook and restore scenarios. Profile snapshots preserved. Partial initial registration remains possible. No downgrade to 1.5.30. |
| Hosted agy ACP | All 20 stages including tool discovery, permission, fresh MCP nonces, Senate post, strict same-session load and reinjection, pending approval cancellation, process exit and cleanup. |

Native agy progressed from two requests and one tool (202/28) to four requests and two tools (404/56) after restore. One cursor reset rebuilt the same result as full reconciliation. Repeated reads preserved usage, native occupancy remained unknown and process cleanup checks passed. The loopback tests cannot establish account-backed provider behavior.

## H. Resources and ablation

macOS 27.2 arm64, Rust 1.100.1 (20ddd0171), Cargo 1.100.1, default features and profiles, no custom optimization flags. Native MSRV was Rust 1.95.0 (59807616e) under a separate rustup home. Cross checks used the GNU targets with Zig C/archiver wrappers. Measurements used independent checkout builds for controls and the dedicated candidate for the final gate. The standard binary command with `--release` produced the sizes. The runs used the default feature selections, ten Cargo build jobs and the native aarch64-apple-darwin target. Package counts deduplicate name and version from `cargo tree --locked -p senate -p senated -e normal --prefix none --format '{p}'`. All rows have 314 normal packages and one libsqlite3-sys 0.37.0 via rusqlite 0.39.0.

| Revision | Members | senate bytes | senated bytes |
| --- | ---: | ---: | ---: |
| Upstream 081194a9 | 21 | 30,947,392 | 48,819,088 |
| Previous 10a55a1c | 20 | 31,368,560 | 49,627,184 |
| Synchronized 303a9b54 | 20 | 31,405,232 | 49,646,912 |
| Initial combined SQLite fix 87de35d0 | 20 | 31,405,232 | 49,666,160 |
| Final 78ea20a2 | 20 | 31,405,664 | 49,683,792 |

The final deltas against upstream are +458,272 and +864,704 bytes. Most growth preceded synchronization. Relative to synchronization the increases are 432 and 36,880 bytes. The intermediate includes alias changes too. The two single-fix stress controls in section C isolate the lifecycle effects more precisely.

Cargo.lock SHA-256 values are `9ae2f91b3b19dba268f2a01daffe981386641d9b5722163a1e60441d123837e3` for upstream, `c329bcf65fccc6c2dfea6159421c4939ce933ee0301646c368d1b7ef64c79a15` for the previous, synchronized, intermediate and production revisions, and `bd9bee1c1ada9f67a0065207d931c2ffd7bb42baf0e38454d3507ffc21e4bfd3` for final test coverage.

Debug daemon samples used `scripts/perf/acp.py` with the synchronized fake for every row, a ten-second idle interval, eleven synthetic sessions and eleven sequential immediate launches with socket readiness sampled at 5 ms. Restart and exit columns are medians in ms. Every row used 18 descriptors. In a separate isolated Machine measurement, eleven one-second Tokio samples per mode were all 18 live tasks and every shutdown returned to zero. The daemon-specific test counted 13 supervised tasks with observation off and on.

| Revision | Context | RSS MiB | CPU % | Threads | Restart | Exit | ACP init |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 081194a9 | unavailable | 56.94 | 0.1 | 32 | 17.588 | 5.510 | 15.250 |
| 10a55a1c | off | 58.25 | 0.0 | 32 | 19.754 | 6.460 | 15.857 |
| 10a55a1c | on | 57.97 | 0.1 | 32 | 18.664 | 4.295 | 14.641 |
| 303a9b54 | off | 57.70 | 0.1 | 32 | 18.783 | 4.036 | 14.559 |
| 303a9b54 | on | 57.44 | 0.0 | 33 | 21.547 | 6.303 | 16.958 |
| 87de35d0 | off | 57.84 | 0.1 | 32 | 17.999 | 3.740 | 13.458 |
| 87de35d0 | on | 57.70 | 0.0 | 32 | 18.306 | 3.248 | 13.599 |
| 78ea20a2 | off | 57.88 | 0.0 | 32 | 19.098 | 3.954 | 16.556 |
| 78ea20a2 | on | 57.92 | 0.1 | 33 | 18.067 | 3.401 | 12.892 |

Concurrent build and test load limits interpretation. First starts reached 955 ms upstream and 1,354 ms final off. A preliminary `bcb56641` series timed out waiting for an ACP response under load. The failing stage was not captured. The final series completed without timeout changes. These samples do not establish a speedup or a precise cold-start regression.

Final 100 MiB synthetic observation took 531.23 ms in seven persisted slices, unchanged polling 105.71 µs and one append 447.21 µs. Disabled calls took 20 ns unchanged and created no projection. Fingerprints increased the initial scan to 2.565 s and append to 510.75 µs. Four concurrent 100 MiB histories took eight queries over 2.134 s while hosted spawn (561 ms), delivery (207 ms), approval (2.52 ms), terminal (105 ms) and stop (359 ms) completed. This workload checked 1,600 results per history and denied the same source before a verified fixture registration.

## I. Independent review

The primary review compared `87de35d0` with both parents of the synchronization. Reviewers rechecked fixes and the production delta to `ecc5fedd`. A separate review covered the latest fixture changes. The final gate reran the affected suites.

| Reviewer and severity | Trigger, consequence and cause | Correction and confirmation |
| --- | --- | --- |
| A, high, senate-log/src/sqlite.rs | Private replacement of an existing sidecar could be accepted and modified. Checking only mode and pair presence after recognition was too late. | Refuse a visible substitution before reading. The reviewer verified unchanged bytes and modes for both 0600 cases at a72d2b3d. |
| A, high, same file | Legacy WAL-only recovery and last close with a 0644 primary failed because a regenerated sidecar inherited that mode. | Recognize, tighten primary and perform the checked operational open. Six order/mode combinations, two WAL-only copies and four abrupt child exits with committed event and cursor survived, including a rolled-back DELETE. Busy reader and writer/rollback controls passed. |
| A, high, same file | Two newly appeared unrelated private files could survive pair checks. Minimum length alone accepted a 32/32768-byte pair. | c2885d2c and ecc5fedd check structure and WAL checksum. Reviewer confirmed four malformed size combinations and a corrupt checksum refused without modification, positive concurrent opens, 71 log tests and reader locks. Closed within the trusted-directory model. |
| B, high, senate-machine/src/acp/mod.rs and daemon/acp_approvals.rs | After daemon replacement an idle adapter rejected the first push until keyboard input because it pinned the old PID. | 37fd5660 and a3f8ecdc authenticate each private connection via the current local bridge, live binding and matching peer PID before consuming data. Real loopback replacement at a3f8ecdc delivered without input. Outsider, stale PID and non-person approval were denied. Positive decisions passed separately. |
| B and D, medium compatibility, acp-migration.md | Old adapters can pin a dead PID. Old daemons can return a PID yet lack acp_verify. Both mixed-version probes lost private delivery to hook fallback. | Document coordinated upgrade, restart or restore. The same-PID legacy refusal in acp_lifecycle.rs also tests rejection before a valid response. Mixed operation remains unsupported. |
| C, low, daemon/session_context.rs | Stale cached role after transfer could show an obsolete chair badge on exact ID lookup. No authority changed. | ef75093c limits the badge to verified role queries. The reviewer passed nine focused tests, including a stale-cache transfer. |
| D, low, cli_workspace.rs and hub/naming.rs | Preview omitted reserved primary prefixes' conversion. Assignment differed without any collision. | a21cee87 shares numbered_alias. Reviewer compared ten previews across codex, claude, agy, acp and worker and passed 21 focused tests. |
| D, low, local packaging fixture | Lock-only external archives prevented fresh resolution of yanked serde. | Non-yanked checksum-verified alternatives in the disposable registry. Both consumers passed. Release dependency review remains. |
| Fixture review, medium, tests/context_cli.rs and suite/acp.rs | An inherited child flag could select an unrelated Codex profile and overwrite a file or write large histories. | 78ea20a2 verifies the parent path against confinement, HOME, TMPDIR and CODEX_HOME and uses unique directories. Independent review confirmed four rejected flags, untouched sentinel bytes and positive runs. |

Two other fixtures required correction. The real verifier now inherits the provider's temporary root and clears profile overrides. The historical workload uses an isolated child, validates missing provenance first and then supplies the same synthetic verified process identity as other fixtures. Production authorization stayed intact. Live alias selection also gained a regression for reassignment during a contended history read.

## J. Remaining release gates

* **C#3, documented compatibility limitation.** Losing an Accepted receipt after handoff can still lead to duplicate hook delivery. Replay gating protects observation counts. Exactly-once delivery across paths would require durable shared delivery IDs and reconciliation. Synchronization leaves this risk unchanged.
* **D#2, documented compatibility limitation.** Older peers may ignore or discard require_resume and choose a fresh session. Coordinate CLI, daemon and nodes. Restart or restore surviving adapters, require acp_verify for private traffic and avoid strict restoration on rollback builds. Capability negotiation remains deferred.
* **D#10, completed locally.** The final compiler check and both locked and fresh registry-backed consumers passed. Public publication, coordinated breaking-release version selection and review of yanked lock pins remain release work.
* **Platform and release gates.** Native macOS development checks passed. Linux and Windows target checks were cross-compilation checks only. Native tests including Windows job-object cleanup, hosted CI, signing, XPC and release packaging remain outstanding. No paid provider, production, live discovery or Docker/model gateway rehearsal was attempted.
* **Human decision.** Preserve the previous integration and all local commits for review. Acceptance, merge and release each require separate decisions. Built-in Session decoupling, automated context actions, ACP hibernation and wider transcript projection remain outside this change.

## K. Recommendation

**READY FOR INDEPENDENT ACCEPTANCE WITH DOCUMENTED LIMITATIONS**

The application race and the external-client case are explained and covered. Local gates, registry consumers, installed tools and independent fix reviews passed. Platform execution and mixed-version risks remain explicit. No merge into main, push, publication, version bump, tag, deployment, production database or service change occurred.
