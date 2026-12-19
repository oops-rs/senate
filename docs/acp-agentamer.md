# Agentamer 0.5 and the ACP terminal

## Dependency boundary

Senate uses Agentamer's ACP events, transport and capability negotiation.
The terminal still owns drafts, the prompt queue and the visible permission
selection. Senate authorizes the action at dispatch. The ACP log writer
(`acp/transcript.rs`) records accepted prompts and their provenance. Timeline
projects them in `timeline/acp.rs`. A strict resume must verify that the target
loaded the requested session. Replayed messages cannot become fresh prompts.

For native sessions, Senate resolves the authorized source and Agentamer
reads it. Senate projects the resulting records into Timeline. Keep the
existing reader features. The Senate feature `transcript-content` also
selects Agentamer's reasoning summary support. The Agentamer feature of the
same name is already used for delivery checks independently of this setting.

The published 0.5.0 adds an opt-in `portable-transcript` planner. Leave it
disabled for the terminal. Native resume, local history display and sending
history to a different harness are three separate operations. A dependency
upgrade alone should never cause a transfer.

## Checking the dependency in isolation

Use a disposable source export, HOME and Cargo target with a populated
crates.io cache. When comparing 0.4.1 and 0.5.0, change only the Agentamer
requirement in the export and update both the workspace and assembly
consumer lockfiles. Inspect both diffs. The kernel example has no Agentamer
dependency. For each version run

```sh
cargo tree --offline --locked -p senate-machine -e features -i agentamer
cargo test --offline --locked -p senate-machine --lib acp::
cargo test --offline --locked -p senate-machine --lib timeline::
cargo test --offline --locked -p senate-machine --lib context::
```

With Python 3.12+ and explicit `CARGO_HOME`, run
`python3 -I scripts/check-agentamer-upgrade.py --acp-rc`. The external
consumer from the checksum-verified 0.5.0 archive creates synthetic Codex,
Claude and agy sources on 0.4.1 with content enabled. It checks the same
metadata checkpoints on 0.5.0 with content disabled and enabled. This
isolates reader compatibility. It does not exercise content transfer or a
live harness.

## Before offering cross-harness handoff

Authorize each source, branch and destination explicitly. Account for inline
retention and auxiliary model requests. Keep consent, durable receipts,
dispatch and reconciliation with the host. Pause on unknown delivery.
Do not present Codex request continuity as proof of imported native history
bubbles. See the [Agentamer 0.5.0 capability matrix](https://docs.rs/crate/agentamer/0.5.0/source/docs/portable/README.md).
