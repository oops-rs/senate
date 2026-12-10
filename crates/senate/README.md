# senate

The `senate` command of [Senate](https://github.com/oops-rs/senate): reach
your coding agents, see what waits for you, and run the hooks and MCP server
that Claude Code, Codex and the Antigravity CLI (agy) use.

```
cargo install senate
```

This package builds the `senate` binary; the command is implemented in the
[`senate-bridge`](https://crates.io/crates/senate-bridge) library. The daemon
is a separate package, [`senated`](https://crates.io/crates/senated).
