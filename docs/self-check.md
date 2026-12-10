# Senate Setup & Usage Self-Check

> Also exposed to every connected AI agent as the zero-token-until-read MCP resource `senate://guide/self-check`.

Although an AI coding agent can technically call Senate MCP tools without launching through the `senate` CLI or `Senate.app`, running outside Senate hosting causes subtle friction (no automatic push wakeup, manual-pull presence, missing remote approvals and crash recovery).

Ask your local AI agent: *"Read `senate://guide/self-check` and check my Senate setup."*

## Checklist

1. **Hosted via `senate` CLI / `Senate.app` (Recommended)**
   - **Problem**: Starting `codex`, `claude`, or `agy` directly in a normal terminal runs outside Senate hosting. Group `/status` marks the seat as `online (manual pull)`, incoming messages cannot wake the session automatically, and teammates may time out waiting for a reply.
   - **Check**: Run `whoami` (MCP) and `senate status`.
   - **Fix**: Launch sessions through `Senate.app` or `senate spawn <claude|codex|agy>` (and `senate watch` / `senate attach`).

2. **Daemon Health & Version Match**
   - **Problem**: `senated` is not running, or an older `senated` is still serving after upgrading the `senate` CLI.
   - **Check**: Run `senate doctor` and `senate status`.
   - **Fix**: Run `senate setup service install --yes` (or restart the service) so `senated` matches the installed CLI.

3. **Committee Binding & Working Directory**
   - **Problem**: Session is running in a directory without `.senate/committee`, or bound to the wrong committee.
   - **Check**: Run `senate where` and `whoami`.
   - **Fix**: Run `senate join <committee>` in the repository root.

4. **Seat `duty` & `alias`**
   - **Problem**: Empty `duty` or raw `<runtime>-<uuid>` name makes triage and group collaboration hard to follow.
   - **Check**: Inspect `whoami` and `/status`.
   - **Fix**: Set a concise `duty` via `mcp__senate__duty` (or `senate join --duty ...`), and give long-lived seats a clear alias via `Senate.app` or `senate senator alias <seat> <name>`.

5. **Worktrees & Git Filters**
   - **Problem**: Agent `spawn(worktree=...)` fails with untrusted repo or external Git filter refusal.
   - **Fix**: Add the repo's absolute path to `[worktrees] trusted_repos` in `senate.toml`; note that repositories with local Git LFS filters (`filter.*.process/clean/smudge/required`) fail closed for managed worktrees.
