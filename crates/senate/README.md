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

## Commons integration

Build this checkout with `cargo build --locked -p senate`. The native commands
do not load Commons source files or a Python environment. Install a compatible
`senated` next to the CLI or on PATH for local session operations.

Run `senate setup --server <url> --team QA --preview` to inspect the plan.
Remove `--preview` to verify the existing profile or sign in through the
browser, then install the client integrations and service. The server must
support device login for first use. The deprecated `--commons` flag
requires a configured `server_url` or an explicit `--server`. Plain setup
stays local. For an existing profile, use
`senate setup --config-only --team QA` to change only the local defaults.
`senate setup --local` keeps the standalone setup path.

In the target workspace, run these commands from a coding session:

```sh
senate join demo --preview
senate join demo
senate committee response-stats --limit 100
senate committee bots
senate senator list --offline
senate senator cleanup --offline --older-than 24h
```

To enable duty inference on named joins, opt in under `[agent]`. An explicit
`--duty` takes precedence. With analysis enabled, the CLI checks an exact
directory rule, then the profile duty, then repository capabilities.

```toml
[agent]
workspace_analysis = true

[agent.workspace_duties]
demo = "Review contract tests"
```

With analysis enabled, use `--refresh-duty` to skip the default duty or `--no-duty` to skip
publication. A terminal without a coding session can bind the workspace
but needs `--session <id>` to publish a duty. Manual aliases take precedence.
Display labels include a branch only when Git reports an attached branch.

`senate join demo --preview` checks the effective policy through the
daemon, including for a new committee. It distinguishes the workspace
display from the proposed routing alias. A requested alias, existing
session alias or workspace hint takes precedence over a generated name.
The server resolves collisions at admission. An unavailable policy or
unverified identity is reported explicitly. See the
[template and display settings](https://github.com/oops-rs/senate/blob/main/docs/architecture.md#workspace-labels-and-routing-aliases).

The stats and bot commands accept an optional committee ID and `--json`.
Stats support `--kind question`, `--kind request` and `--through-seq`.
Offline cleanup previews up to 30 absent or disconnected coding sessions,
excluding paused sessions. Only `--apply` followed by interactive confirmation
can remove seats. Presence is checked again before each authorized request.
