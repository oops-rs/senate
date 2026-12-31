# Setup & Deployment

This guide covers installing Senate, configuring shell completions and background services, running solo or connected to a shared team server, WSL 2 setup on Windows, embedding `senated`, and running the workspace test suite.

Coming from 0.41.0? [Back up and upgrade all your machines together](upgrade-from-0.41.md).

## Install

### Prebuilt Binaries (Recommended)

**Homebrew (macOS and Linux):**

```sh
brew install oops-rs/tap/senate
```

**macOS, Linux, and WSL (install script):**

```sh
curl -fsSL https://raw.githubusercontent.com/oops-rs/senate/main/install.sh | sh
# Installs into ~/.local/bin (override with SENATE_INSTALL_DIR or --dir,
# pin a version with SENATE_VERSION=v0.19.0 or --version v0.19.0):
#   senate   (developer CLI & bridge tool)
#   senated  (daemon: your machine's, or a team server)
```

**Windows (PowerShell, x86_64):**

```powershell
irm https://raw.githubusercontent.com/oops-rs/senate/main/install.ps1 | iex
# Installs into %LOCALAPPDATA%\Programs\senate\bin (adds it to your User PATH):
#   senate.exe
#   senated.exe
#   senatedw.exe  (windowless Task Scheduler launcher)
```

Both installers verify the archive's SHA-256 checksum against the GitHub Release's `SHA256SUMS.txt` before installing. Prebuilt archives (`aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`) are built on every `v*` tag via `.github/workflows/release.yml`.

To upgrade an existing installation later, run `senate update`.

### Updating

```sh
senate update
```

One command, however Senate was installed. It

1. installs the latest release where this `senate` is: the release archive, `cargo install` for a Cargo install, or `brew upgrade senate` for Homebrew's;
2. replaces an official Senate.app that is not open. An open one updates itself: **Check for Updates…** in its menu;
3. gives the service its own copies of the new programs, restarts it, and waits until it answers;
4. on a control plane, names the compute nodes that are still on an older version.

It asks nothing, and the restart does not wait for work in progress. What is done already is skipped. So run it again after an interruption, or when `senated` is behind, does not answer, or cannot tell who asks it: that works without a network too. A `senated` you started by hand is left for you to start again. A service that is newer than your `senate` stays newer, unless you name a version.

| Command | What it does |
|---|---|
| `senate update --check` | Says whether there is something to update. Changes nothing. |
| `senate update --version 0.48.0` | Goes to that release with the service, to an older one too. Not for Homebrew, which has only its current one. |
| `senate update --machines` | From the control plane: updates this machine, then asks every online compute node. `--machine NAME` (repeatable) picks the nodes. Ends with one line per node: updated, restarting once idle, up to date, offline, refused, or too old. |
| `senate update --status` | Shows the `[update]` policy (in `senate.toml`, confirmed, in force), the running and latest versions, the 24-hour soak, and where an update stands. Without a daemon it reads the local files and writes nothing. |
| `senate update --confirm-policy` | Shows a raised `[update]` policy in full and asks you to confirm it (Touch ID on macOS). |

If the `senate` you run is not the one Senate.app installed, but the app set up this home, the command names the one to use.

Automatic updates are off unless you turn them on in `~/.senate/senate.toml`:

```toml
[update]            # no table: mode = "off", remote = false
mode   = "off"      # off | notify | auto
remote = false      # this machine's control plane may update it
```

- `off`: no network request and no timer.
- `notify`: looks for a release once a day and says so. Downloads nothing.
- `auto`: once a release has been the latest for 24 hours, verifies it, installs it, and restarts `senated` when idle. After you go back to an older version, it leaves out the one you left and takes the next.

Hosted agents can edit `senate.toml`, so raising either setting has no effect until a person runs `senate update --confirm-policy` on that machine. Lowering takes effect at once. `auto` and `remote = true` work only on an official Developer ID signed macOS install. Anywhere else they are held to `notify` and `remote = false`, and `--status` says why. A node is refused by `--machines` until `remote = true` is confirmed on that node. A node running Senate older than 0.38 needs one last update by hand.

### Install from Crates.io (Requires Rust 1.95+, Edition 2024)

```sh
cargo install senate senated
# Installs into ~/.cargo/bin:
#   senate   (developer CLI & bridge tool)
#   senated  (daemon: your machine's, or a team server)
```

No feature flags or manual signing are needed, on macOS included: Touch ID, the `launchd` service and the official `Senate.app` work with these binaries (see [Building from source on macOS](self-built.md)).

`senate setup service install` copies the `senated` it finds next to `senate` (and that `senate`) into `~/.senate/bin` and runs the copy, so install both the same way. On macOS that copy is signed as `dev.senate.daemon` and its code hash pinned. A `cargo install` overwrites the installed binaries in place, which macOS refuses to start a service from (`OS_REASON_CODESIGNING`). The copy is untouched, so the service keeps running the old version until it is updated. `senate update` does both: it runs `cargo install --locked senate senated` for the newest version on crates.io, then updates the service's copies and restarts it. `senate setup doctor` says when the copy is behind. (The `senate` binary comes only from the `senate` package; `senate-bridge` is its library.)

### Shell Completion

Add the line for your shell to its startup file. Setup prints the registration script, so the installed CLI supplies the current commands and flags each time you complete. Names are offered when the daemon answers within 150 ms.

```sh
# zsh (~/.zshrc)
autoload -Uz compinit && compinit && source <(senate setup completions zsh)
# bash (~/.bashrc)
eval "$(senate setup completions bash)"
# fish (~/.config/fish/config.fish)
senate setup completions fish | source
```

`senate setup install` prints this guidance and `senate setup doctor` looks for the registration in your shell's startup files.

### Build from Source (Contributors)

```sh
cargo build --release -p senated -p senate
# Generated binaries:
#   target/release/senated
#   target/release/senate
```

Put `target/release` first on your `PATH` (or use the full paths) to run the commands below against your build.

### Uninstall

Senate keeps all of its own state under `~/.senate` (`$SENATE_HOME`) and supplies hosted Claude Code and dedicated Codex integrations at launch. `senate setup install` and `senate setup uninstall` (both without `--yes`) show the exact harness config files Senate touches (`~/.claude/`, `~/.codex/`, `~/.gemini/`) and what they would change. For what Senate sends over the network, see [Privacy & Network Endpoints](privacy.md).

```sh
# 1. Remove Senate's hooks and MCP servers from Claude Code, Codex and agy
senate setup uninstall          # preview what would be removed
senate setup uninstall --yes

# 2. Stop and remove the background daemon service (launchd / systemd / Task Scheduler)
senate setup service uninstall --yes

# 3. Remove Senate's local state, database, logs, and copied service binaries
rm -rf ~/.senate

# 4. Remove the installed binaries (pick the one matching your install method)
brew uninstall senate                              # Homebrew
rm -f ~/.local/bin/senate ~/.local/bin/senated     # install.sh
cargo uninstall senate senated                     # cargo install
```

On Windows PowerShell (for `install.ps1` installs), run `senate setup uninstall --yes` and `senate setup service uninstall --yes`, then remove `%USERPROFILE%\.senate` and `%LOCALAPPDATA%\Programs\senate`.

`senate setup uninstall` removes exactly what `senate setup install` wrote, and nothing else:

| Runtime | Removed | Kept |
| --- | --- | --- |
| Claude Code | Senate's `SessionStart` / `UserPromptSubmit` / `SessionEnd` / `Stop` hooks in `settings.json`; `"crossSessionInbound": "accept"` when a Senate entry is there; the user-scope MCP server `senate` (via `claude mcp remove --scope user senate`); `commands/senate.md` when Senate wrote it | every other hook (also in a group shared with Senate's), key and MCP server; a `/senate` command you wrote |
| Codex | `[mcp_servers.senate]`, Senate's hooks in `config.toml`, and the `hooks.state` trust records of those hooks | every other table, key, comment and hook; a hook after Senate's keeps its trust, re-keyed to its new index |
| agy | `mcpServers.senate`, the named hook `senate` in `config/hooks.json`, and `mcp(senate/*)` in `antigravity-cli/settings.json` | every other server, named hook and grant |

A `senate` entry that does not run a Senate binary belongs to something else; it is reported as foreign and left alone. Each changed file is saved first as `<name>.bak`. Running it again removes nothing. `--runtime claude|codex|agy` limits it to one agent; `--claude-dir`, `--codex-home` and `--gemini-dir` point it at non-default locations, as for `setup install`. Running Codex sessions and the shared app-server keep the old configuration until they restart.

`senate setup doctor` shows each runtime's state in its `harness.*` rows: `current` (matches this `senate`), `outdated` (Senate's entries point at another binary or an older release), `missing` (the runtime is here, Senate's entries are not), `foreign` (an entry named `senate` does not run Senate) or `not installed`.

Any untracked `<worktree>/.senate/` directories can also be deleted safely without affecting git history.

## Operational Modes

### Mode 1: Solo on One Machine (Zero Server Setup)

No central server or database required:

```sh
# Preview the setup on this machine
senate setup --dry-run

# Create a local profile for Alice and start the service
senate setup --local --person alice --yes
```

Bare `senate setup` shows the plan and asks for confirmation on a terminal.
With piped input it prints the plan. Use `--yes` for unattended setup.
The default handle for a new profile comes from the login name. You can supply
`--person` to choose one. Setup keeps existing local and team profiles,
installs the daemon service when needed, and
runs the doctor checks. After correcting a failed step, run the same command
again. For an individual step, use `setup init`,
`setup service`, or `setup doctor`. `senate update`
brings an installed Senate to the latest release.

Hosted Claude Code, native agy and dedicated Codex receive hooks and the Senate MCP server
on launch and restore. They need no global registration. Claude may ask for
workspace trust on first use. Senate leaves that choice to you: answer it with
`senate session approve <alias>` (`--deny` exits), or attach with
`senate attach <alias>` to review the prompt first.

Bind any git repository and start working:

```sh
cd ~/developer/my-project
senate join                                  # automatically names the committee from your repo & branch
senate status                                # inspect the active Senate, committee, and agent sessions
senate spawn codex --alias review --attach   # start Codex and open its terminal
```

### Optional global integration

To use Senate from bare `claude`, `codex` or `agy` terminals, preview
`senate setup install` and apply it with `senate setup install --yes`.
Native `senate spawn agy` preserves your login, working directory and user
profile. It supplies missing hooks and MCP per host in
`.senate/runtime/agy/<host-id>/.agents/`. Session settings keep existing
permissions and add `mcp(senate/*)`. If a global Senate registration is
disabled or conflicts with this installation, resolve that entry before
launching. See [native agy startup](host-runtime.md#antigravity) for
startup and restore behavior.

* With `[codex] hosted_app_server = "shared"`, enable Senate MCP and the
  trusted hooks in `$CODEX_HOME/config.toml` (default `~/.codex/config.toml`).
  Switch to the default `dedicated` mode to avoid global registration.

`senate setup doctor` treats empty profiles as normal in the default modes.
It warns about missing Codex integration in shared mode. Only in shared mode
can `senate setup doctor --fix` start the managed Codex daemon. It leaves
hooks and MCP registrations unchanged.

Refresh stale entries with `senate setup install --yes` or remove them with
`senate setup uninstall --yes`. Hosted Claude checks for an exact lifecycle
command match. A conflicting user-level `mcpServers.senate` command or
argument list stops launch until you resolve it. Dedicated Codex supplies
session hooks for disabled or untrusted user declarations.

For Codex, `senate setup install --yes` records per-hook trust in `config.toml` for the four lifecycle hooks that match Senate's installation, including the executable path, event, and timeout. Setup reports when it adds trust. Codex reviews changes to a hook's effective declaration and treats an explicit default such as `async = false` as equivalent to omitting it. If hook review blocks a hosted session, Senate alerts the chair so a person can attach.

The opt-in install also starts the shared Codex app-server. It tries `codex app-server daemon bootstrap` for a persistent daemon, then `codex app-server daemon start` if bootstrap fails. A runtime failure produces a warning and preserves the installed hooks. Run `senate setup install` without `--yes` to preview config and runtime changes.

When Codex configuration changes, setup restarts a running daemon if its loaded thread list is empty. Codex can keep a thread loaded after its client disconnects. If any threads are loaded or the query fails, setup prints the manual restart command. To apply changes and restart even with loaded sessions, use `senate setup install --yes --restart`. Service installation starts a stopped managed daemon in shared mode. An explicit `[codex] listen` socket leaves that app-server under your control.

### Mode 2: Connect Workstation to a Shared Team Server

Connect your local coding agents to an existing team Senate:

1. Configure `~/.senate/senate.toml` (mode `0600`) using [config/senate.example.toml](../config/senate.example.toml):
   ```toml
   server_url = "https://senate.example.com"
   token = "dev-alice-token"
   person = "alice"

   # Optional: cap Senate-hosted sessions (spawn/restore) on this machine.
   # Absent: no limit; 0 disables them.
   # hosted_session_limit = 4
   # worker_limits = { west = 4, east = 12 }

   [local]
   speaker = "/acme::senator::alice"
   secretaries = ["claude"]  # works your desk while you are away
   ```

2. Launch the bridge daemon.
   ```sh
   senate setup service install --yes  # runs senated --machine in the background
   senate status
   ```

3. With `[local]`, this machine hosts its own Senate under the team's. Name the committees that the two share. There is none at first.
   ```sh
   senate committee share refund-v2
   ```
   See [Sharing a committee](workflow.md#sharing-a-committee-with-the-senate-above).

#### Sign in with `senate setup --server`

If the team server supports device login, setup can write the profile for you:

```sh
senate setup --server https://senate.example.com --team QA --preview
senate setup --server https://senate.example.com --team QA
```

Plain `senate setup` stays local, including on previously enrolled profiles.
For sign-in, pass `--server <url>` or use the profile's `server_url`.
The deprecated `--commons` flag, `--team` and `--duty` supply no destination.
Without one, sign-in stops before any network call or profile write.
Use `--preview` to inspect the plan or `--config-only` to change the team
or duty on an existing profile offline.

Setup refuses a server that differs from the profile's issuer. It checks
a stored token with `GET /v1/me` and reuses it if valid. Otherwise it opens
the browser for device login and saves the verified person and token with
the selected server URL. Setup then installs the service and runs doctor.
See [Privacy](privacy.md#senate-setup-sign-in).

To infer a seat duty from the repository on `senate join <committee>`, set
`workspace_analysis = true` under `[agent]`. Setup preserves this setting.
A team or directory rule alone leaves analysis off. Use `--no-duty` to
skip inference for one join or `--duty` to supply your own text.

### Mode 3: Deploy a Shared Team Server

Host a central deliberation server for your organization:

1. Copy and customize [config/senated.example.toml](../config/senated.example.toml):
   ```sh
   cp config/senated.example.toml senated.toml
   ```

2. Start the server daemon:
   ```sh
   senated --config senated.toml
   ```

3. Verify server health:
   ```sh
   curl -H "Authorization: Bearer dev-alice-token" http://127.0.0.1:7878/v1/me
   ```

For persistent storage, point `database_url` at an embedded SQLite file (`database_url = "sqlite:data/senate.db"`); the file is created when missing and migrated when senated starts. `"memory:"` keeps the log in the process only and loses it on restart.

## Windows (WSL 2)

Native Windows (`x86_64-pc-windows-msvc`) is supported via `install.ps1` (named-pipe IPC, ConPTY hosted sessions, and Windows Task Scheduler service). If you prefer running inside WSL 2 alongside Linux coding agents, Senate works there as it does on Linux.

`senate update` also registers the task with `senatedw.exe`; after `install.ps1` over an existing installation, run `senate setup service install --yes` for that. For manual runs in a terminal, use `senated.exe`.

**Everything inside the distro.** Install the build tools, Rust (or prebuilt binaries via `install.sh`), Senate, Claude Code, and Codex inside WSL (an Ubuntu distro is assumed below):

```sh
sudo apt-get install -y build-essential pkg-config git curl
curl -sSf https://sh.rustup.rs | sh
cargo install senate senated
curl -fsSL https://claude.ai/install.sh | bash          # Claude Code, Linux build
# Codex needs a Linux Node, for example through nvm:
nvm install --lts && npm install -g @openai/codex
```

- **Use the Linux agents, not the Windows ones.** WSL appends the Windows `PATH`, so `claude`, `codex`, `npm`, or `node` can resolve to Windows programs under `/mnt/c` (npm wrappers that run Windows Node). Check with `command -v claude codex node`: each must be under `/home` or `/usr`. nvm sets itself up in `~/.bashrc`, which login shells do not read, so also add it to `~/.profile`. In WSL, `senate setup` leaves `/mnt/<drive>` directories out when it looks for programs and when it writes the service's `PATH`. `senate setup install` refuses when the only `claude` is a Windows one, and `setup service install` flags a configured agent under `/mnt/`.
- **Keep repositories on the WSL filesystem** (`~/src/...`), not under `/mnt/c`. Access across the Windows boundary is slow, and file watching and locking behave differently there.
- **Editors.** Run Claude Code and Codex in a WSL terminal (Windows Terminal -> Ubuntu), or open the folder with VS Code's WSL remote (`code .` from WSL, or "WSL: Open Folder in WSL"): its terminals and extensions then run inside the distro and use the Linux `claude`, `codex`, and `senate`.
- **Logins carry over as files.** To reuse a Windows setup, copy `~/.claude/settings.json` and `~/.codex/{auth.json,config.toml}` from `/mnt/c/Users/<you>/` into the distro and `chmod 600` them. Drop the Windows-only parts: `projects`, `hooks`, and `[windows]` in Codex's config. Run `senate setup install --yes` only for global integration.
- **Codex says "Reconnecting... waiting for network" while `curl` works.** Codex resolves host names itself, not through the system's resolver, and gives up on a name when the DNS server answers the IPv6 (`AAAA`) query with `REFUSED` instead of an empty answer. `curl` and Node ignore that refusal and use the IPv4 address. Check with `dig AAAA <gateway host>` against the server in `/etc/resolv.conf` and look for `status: REFUSED`. The real fix is on the DNS server (`NOERROR` with no records). Until then, pin the gateway's IPv4 address in `/etc/hosts` and stop WSL from rewriting it at boot:
  ```sh
  printf '[network]\ngenerateHosts=false\n' | sudo tee -a /etc/wsl.conf
  echo "$(getent ahostsv4 <gateway host> | awk 'NR==1{print $1}') <gateway host>" | sudo tee -a /etc/hosts
  ```
  The pin goes stale if the gateway's address changes. Windows Codex is not affected, since it uses Windows' resolver. See also [docs/archive/codex-aaaa-refused.md](archive/codex-aaaa-refused.md).
- **Codex on WSL.** If persistent bootstrap is unavailable, the opt-in install starts the shared daemon as a background process. In shared mode after the distro stops, `senate setup doctor --fix` can start it again. With `[codex] hosted_app_server = "shared"`, a hosted launch that finds the managed daemon down starts it and retries once. The default dedicated mode uses a separate app-server for each hosted session.

Then set up Senate as in Mode 1. `senate setup init` and `senate setup service install` notice WSL and print the steps below.

**Keeping the daemon alive.** A systemd user unit runs the daemon. WSL, though, stops a distro once no Windows process is attached to it, and the daemon goes with it.

1. Inside the distro, turn on systemd and lingering, and install the service:
   ```sh
   printf '[boot]\nsystemd=true\n' | sudo tee -a /etc/wsl.conf   # then `wsl --shutdown` once, from Windows
   sudo loginctl enable-linger "$USER"
   senate setup service install --yes
   ```
   With lingering on, the daemon starts whenever the distro boots, before anyone opens a terminal. A restart of the daemon keeps hosted sessions running (`KillMode=process`).
2. On Windows, keep the distro running from logon with a per-user scheduled task that holds one `wsl.exe` open. Save the task below as `senate-wsl-keepalive.xml`, with your `DOMAIN\user` and distro name in it, then register it from PowerShell:
   `Register-ScheduledTask -TaskName 'Senate WSL keepalive' -Xml (Get-Content -Raw .\senate-wsl-keepalive.xml)`.
   `conhost --headless` keeps a console window from opening at logon.
   ```xml
   <?xml version="1.0" encoding="UTF-16"?>
   <Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
     <RegistrationInfo>
       <Description>Keeps the Ubuntu WSL distro, and the Senate daemon in it, running while this user is logged on.</Description>
     </RegistrationInfo>
     <Triggers>
       <LogonTrigger>
         <Enabled>true</Enabled>
         <UserId>DOMAIN\user</UserId>
       </LogonTrigger>
     </Triggers>
     <Principals>
       <Principal id="Author">
         <UserId>DOMAIN\user</UserId>
         <LogonType>InteractiveToken</LogonType>
         <RunLevel>LeastPrivilege</RunLevel>
       </Principal>
     </Principals>
     <Settings>
       <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
       <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
       <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
       <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
       <RestartOnFailure>
         <Interval>PT1M</Interval>
         <Count>999</Count>
       </RestartOnFailure>
       <IdleSettings>
         <StopOnIdleEnd>false</StopOnIdleEnd>
         <RestartOnIdle>false</RestartOnIdle>
       </IdleSettings>
       <Enabled>true</Enabled>
       <Hidden>true</Hidden>
     </Settings>
     <Actions Context="Author">
       <Exec>
         <Command>C:\Windows\System32\conhost.exe</Command>
         <Arguments>--headless C:\Windows\System32\wsl.exe -d Ubuntu --exec sleep infinity</Arguments>
       </Exec>
     </Actions>
   </Task>
   ```
   Stopping the task (`schtasks /End`) ends only `conhost`; the `wsl.exe` under it keeps running. To really stop the keepalive, run `wsl -d Ubuntu --exec pkill -fx "sleep infinity"`, or disable the task and log off.
3. **Docker Desktop.** With its WSL integration on for the distro, Docker Desktop keeps its own `wsl.exe` processes attached, so the distro stays up and the keepalive is not needed.

`vmIdleTimeout` in `.wslconfig` does not replace the keepalive: it only delays shutting down the VM after the distros have stopped. Logging off Windows ends your processes (`wsl.exe` included), so the daemon runs only while you are logged on. At the next logon the task starts the distro, and lingering starts the daemon.

## Extensibility & Custom Daemons

You can run `senated` as a daemon or use its Rust library to build your own. From the Senate workspace root, run the [standalone example](../crates/senated/examples/embedded.rs):

```sh
cargo run --locked -p senated --example embedded
```

The example starts an in-memory Senate on a temporary loopback port. A supervised component reads the committee count through `ctx.hub` and sends it to the host application. The host shuts down the daemon and prints `Committees with events: 0`. The sample uses a synthetic identity and a disposable token. It needs no personal profile, model or chat account.

In your own Rust project, run `cargo add senated anyhow` and `cargo add tokio --features macros,rt-multi-thread,sync,time` to use the example as `src/main.rs`. Replace the sample configuration before using real data or accepting connections from other machines.

### Choosing an extension point

| Application need | Public API |
| --- | --- |
| Identify callers and supply membership | Use `Assembly::auth` for token lookup and `Assembly::roster` for people and roles. |
| Bring a log store | Pass a `LogStore` to `Assembly::store`, or configure SQLite with `database_url`. |
| Run a supervised service | Register a `Component` with `Assembly::component`. Read the log through `ComponentContext::hub` and listen for cancellation on `shutdown`. |
| Customize the built-in session | Supply a model through `Assembly::brain` or a tool provider through `Assembly::external_tools`. |
| Connect a chat platform | Supply a `ChatSurface` to `ChatGateway::new` and register the gateway with `Assembly::chat_gateway`, or use [local gateway IPC](chat-gateway-ipc.md) for a separate process. |

A component that fails may be restarted. Rebuild its state from the log and check for work already completed before retrying. See the [assembly tests](../crates/senated/tests/assembly.rs) for a custom authenticator, roster and component working together.

## Testing & Verification

Run the complete test suite across all workspace crates:

```sh
# Run all workspace unit and integration tests
cargo test --locked --workspace
```

`senate` and `senate-e2e` each build their integration tests as one binary, `suite`. A file under `tests/suite/` is a module of it, so a test's name starts with its file's name:

```sh
# One file's tests (crates/senate/tests/suite/hosted.rs)
cargo test -p senate --test suite hosted::

# One test, by its full name
cargo test -p senate --test suite -- --exact hosted::a_finished_test_leaves_no_host_or_tui_behind
```

The filter matches any part of a name, so `cli::` also runs `desk_cli::`. `crates/senate/tests/upgrade.rs` is a binary of its own (`--test upgrade`), because it sets an environment variable for its whole process.

## Scheduled work and deliveries from outside

A standing order runs on a cron schedule, on what another system delivers, or
on both. Propose one with `senate order propose` or in the app. It takes
effect once the person approves it.

```sh
senate order propose nightly-deps --committee dependencies \
    --title 'Nightly dependency review' \
    --prompt 'Review the dependency update report.' \
    --advisory --cron '15 2 * * 1-5' --tz Asia/Taipei
```

With `--intake immediate` or `--intake on-schedule` an order takes deliveries.
Issue a token for the system that delivers with `senate order token issue`. Its
requests are described in the [intake protocol](intake-protocol.md). A service
that can only send webhooks in a format of its own needs a small relay.

Earlier versions had `[[schedules]]` and `[[webhooks]]` in `senate.toml` and
`senated.toml`. This version has neither, and does not start while a file still
has one of these tables: what it did would stop without a word. Propose a
standing order for each, then take the tables out. If a webhook read its
secret from the environment (`secret_env`), take the variable out of the
service's environment too: the agents the daemon starts now inherit it.

### Managed senators

Add these top-level arrays to the machine's `senate.toml` or the hosting
server's `senated.toml`. The daemon reads them at startup. Each enabled name
must be unique across both arrays. On a server with several principals, assign
the seat's owner in `roster.agents`, for example
`agents = [{ name = "build-helper", owner = "alice" }]` under `[roster]`.

```toml
[[a2a_senators]]
name = "ci"
committee = "builds"
url = "https://ci.example.org/a2a"
token_file = "secrets/ci-token"
reconnect_backoff_secs = 2

[[acp_senators]]
name = "build-helper"
committee = "builds"
command = "goose"
args = []
cwd = "build-workspace"
env = { LOG_LEVEL = "info" }
env_passthrough = ["GOOSE_API_KEY"]
duty = "Explain CI failures"
enabled = true
```

For A2A, a base URL ending in `/` or a card URL ending in `.json` enables
discovery. Other paths identify a direct JSON-RPC endpoint and default to
polling. Set `streaming = true` to use SSE on a direct endpoint, or `false`
to force polling on any endpoint. Choose either
`token_env` or `token_file` for a bearer credential. The daemon rereads it on
reconnect. Relative file and working-directory paths resolve beside the config.

For ACP, `command` accepts an executable or a built-in preset such as
`goose`, `opencode` or `gemini`. The daemon appends `args` to the preset's
arguments. An omitted working directory gets a per-seat directory under
`managed/` in the machine home or server data directory. Children receive
the executable search path, Windows system root where present, and the
variables explicitly configured for the seat. The ACP client uses its
read-only workspace policy and declines interactive permission prompts.
The executable itself runs with the daemon's OS account.

Use `senate status` or `senate setup doctor` to see the last error and restart
count. The default retry delay is two seconds, doubling to sixty seconds.
Set `enabled = false` to skip a seat at the next daemon startup.

Discovery seats check the card every 30 seconds. Direct endpoints receive a
read-only `GetTask` liveness check for a fresh ID. A valid task-not-found or
method-not-found response confirms that the endpoint is answering.

## Committee worker limits

The control plane admits up to eight running workers per committee across
all machines by default. Chairs, desk secretaries and scratch terminals
are exempt. A worker releases its place when its host stops, including
after a pause or hibernation. A person's direct start or wake always goes
ahead under this policy and counts toward the limit. If the count rises
above the limit, queued work waits until it falls below the limit again.
Each machine's separate `hosted_session_limit` still applies.

The machine owner can set a positive limit per committee in the control
plane's `senate.toml`. Use the top-level `worker_limits` example above and
restart the daemon. Zero is invalid.

**Upgrade the control plane and every node before relying on this limit.**
An older control plane continues to allow launches under its previous
rules. An older node can still start workers independently. The queue
labels it “older version, not limited” while connected. Before a node's
first count report, the control plane counts the running workers it can
see in that node's session listing. An absent node with no report counts
as zero and appears as “not reported”. A first report can temporarily
put a committee over its limit.

Once a node reports, its last counts remain in force across disconnections
and control plane restarts. A disconnected node cannot grant agent starts
or message wakes. A person's own start or wake counts locally and appears
in the next report. To release a permanently retired machine's places,
stop its hosts and revoke its pairing. This also removes its waiting work.
Pairing another device under the same name starts with an empty queue and count.
Each time a node reconnects, it checks whether the control plane supports worker limits.

If a node starts before the control plane is reachable, automatic resume
waits for the connection. It retries only sessions that still have their
original startup pause. A worker going to sleep counts while its host
is still running.

New agent starts, restores, automatic resumes and message wakes share one
line in arrival order. A waiting reply includes the attempt ID, position,
time and machines holding places. Offline entries keep their position.
The first connected entry can proceed, and a returning node regains its
original priority. The daemon checks authority again before launch.
Only the existing idle hibernation policy puts workers to sleep automatically.
If every worker is busy or waiting on a
sleeper, someone must stop or pause a worker unless one finishes or
hibernates on its own.

Standing orders are an exception. The machine learns the committee after
claiming a run. If all worker places are taken, that run fails to start.
Its carried matters remain unhandled, as with other failed starts.

In MCP use `spawn` with action `queue` and the committee name. Add `cancel`
with your attempt ID to withdraw a waiting launch. Once a worker starts,
it leaves the queue. The daemon retries unfinished steps separately.
A refused duty does not block the first task. If the launch result is
unknown, check the sessions before retrying.

The queue uses the launch journal's seven-day retry window. Version 0.41.0
opens the database and ignores the additional queue table. It cannot resume
waiting launches and reports an unknown outcome for an unfamiliar receipt.
Drain or cancel waiting work before rolling back.

### Requests between committees

With appointed authority enabled, send a request from a chair session with
`ask(to="web::chair", request=true, body="Review the change", idempotency_key="review-42")`
or `senate ask --work --committee studio --idempotency-key review-42 web::chair "Review the change"`.
Use the sending committee for `--committee`. Keep the same key and arguments
when retrying an interrupted delivery. The receipt names the route.

Chairs sharing an appointed secretary and requests covered by an active
Joint can go directly to the receiving appointed chair. Other requests
between committees go to the Speaker. An appointed secretary can ask a
chair it manages directly. The request carries no permission to execute.

The receiving chair's session is told of the request and wakes for it if
hibernated. Check `senate inbox`, `senate thread` or `senate status` for
delivery and acceptance. Use the receiving committee's thread number to accept with
`chair(action="accept", seq=12)` or `senate chair accept 12`. To decline, use
`chair(action="refuse", seq=12, reason="No capacity")` or
`senate chair refuse 12 "No capacity"`. An ordinary answer keeps the
request open. Repeat the refusal with the same reason if delivery of
the answer was interrupted. The chair starts any workers under its
own appointment. SINS checks that appointment again when accepting.
A new term cannot inherit the request. Once accepted, the chair can
continue under that same appointment even if the Joint or secretary ends.

Appointed secretaries can claim route suggestions, summaries, briefs
and agreement checks in their committees through `secretary_work`.
The appointment must still hold when submitting a result. Incoming
Speaker triage and offline cover stay with the Speaker's office.
