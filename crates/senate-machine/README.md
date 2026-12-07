# senate-machine

The developer machine's side of Senate: a person's coding-agent sessions
joined to committee logs. It is what `senated --machine` runs: the daemon,
its IPC protocol and caller checks, sessions and delivery, hosted terminals,
and the MCP tools and hooks Claude Code, Codex and agy call.

The `senate` command is [`senate`](https://crates.io/crates/senate) (the
library behind it is `senate-bridge`); paths, the local transport and the
server client are [`senate-ipc`](https://crates.io/crates/senate-ipc). See
the [Senate repository](https://github.com/oops-rs/senate).
