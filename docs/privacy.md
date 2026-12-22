# Privacy & Network Endpoints

Senate keeps everything on your machine by default. It has **no telemetry, product analytics or crash reporting**. Local session statistics and context reports stay on the machine. The daemon (`senated --machine`) talks to your coding agents over a local socket and, in the solo profile (`senate setup init --local`), serves its own Senate on loopback only.

This page lists every network endpoint Senate itself can contact. Each one happens only because of something you ran or configured. Your coding agents (Claude Code, Codex, agy) contact their own providers as they always do; Senate does not change that.

## Appointment requests (disabled)

The [appointment request interface](appointment-requests.md) is off in this
version. When enabled, paired compute nodes would send the verified session
reference, requested role, committees and optional note over their existing
authenticated connection. The control plane checks the session identity,
committee and status on that node and stores the request, alias, decision
and result in its local database. A person using a compute node can read
the desk and send a decision with its presence-check result over that link. The Speaker and paired apps with Speaker access can read
the card. The requesting session can read its result. No new endpoint,
notification provider or telemetry is involved.

With `[security] user_presence_auth = false`, a person still has to decide.
Senate records that it performed no presence check. It blocks known agent
processes, but programs running as the same account outside the recorded
session boundaries may be able to act as the person. An AI Speaker acts
under its own verified session identity.

## Outside handover

The local socket accepts a claimed name, operation key, secretary and goal.
A paired node uses its existing authenticated connection to the control
plane, which supplies the machine identity. No additional endpoint is opened.
The desk keeps the goal, receipt and results. The appointed secretary receives
the goal and writes accepted work and reports to team history. Programs under
the same account on the originating machine can look up results by claimed
name and key even after grants end. Keep sensitive information out of reports.
Command lines, shell history and an agent's transcript may retain inputs.

## Conference creation and invitation delivery

The CLI and MCP send the room request to the configured Senate through the daemon. The server receives `PUT /v1/conferences/by-key/{key}` and retains the key and request with the room. Use random keys without personal or confidential data. The key can appear in command history, stderr, tool results and HTTP access logs. It grants no access. The legacy `POST /v1/conferences` remains available to older clients and creates a separate room on every call.

When an agent connects or takes office, its committee stream can trigger an in-process check for missing invitations. The server rechecks the stream identity before acting. The stream retains its authorization in memory only while connected. No additional network endpoint or external service is involved.

## Direct input from Watch

The Direct bar opens a separate writable terminal connection for the
selected hosted session ID. On a paired machine this uses the existing
authenticated attach stream and its permissions. The read-only watch
stream carries no keystrokes. No committee event is created. The harness
can store the prompt in its own transcript and send it to its configured
provider. Normal session hooks and separately delivered committee messages
still apply. In the ACP client, personal prompt text excludes pending
Senate context. That context is reserved for the next host delivery. After
a restore without the agent's own conversation, a summary of the recent
history goes once with the next prompt, personal or delivered.

## Bearer authorization during delivery

When serving bearer-authenticated committee appends, Senate checks the
credential again at the writer before handing the event to storage. It
also checks before releasing each event-stream frame, including replay and
idle pings. The credential stays in memory for the request, queued append
or subscription. It is never copied into the event. A changed principal,
principal kind or committee scope invalidates the check. An open stream
ends on refusal. The default verifier runs locally. An embedding host that
supplies a network-backed verifier must budget for these extra lookups
and avoid calling back into the same writer.

Revocation takes effect at the next check. It cannot recall a frame already
released or cancel an admitted storage operation. A client that loses the
reply should retry the same operation with its original ID and current
credentials. Local bridges use their own process identity checks.

A direct approval for the owner's current chair can include a
[delegation budget](architecture.md#delegating-a-request-to-local-workers).
Committee readers can see the limit, expiry, linked child requests, seats
and usage on the parent thread. Each child prompt is logged in its own
request in that committee. A local or paired app with read access can ask
its daemon for a preview. The daemon uses the configured Senate server's
authenticated `GET /v1/committees/{committee}/delegation/preview?seq={seq}`
to read the root ID and proposed limit and expiry. This read issues no grant.
Before waking a worker or handing off a request, the
bridge or A2A seat checks `GET /v1/committees/{committee}/delegation?seq={seq}`
on the configured Senate server. The check sends the committee and event
number with normal authentication. It returns only the current owner's
event and grant IDs, seat, owner and expiry, or no permit. Before a chair
files a delegated request or launches a worker for one, its daemon checks
the parent the same way. It reads the parent thread and the committee's
chair, and asks for the permit of the parent's grant. For a root with no
grant, it also reads the preview. A retry of a lapsed delegation reads the
committee log after the grant. All of these go to the configured Senate
server. It contacts no additional service.

For a personal secretary request and its delegated children, only the
control plane’s in-process link for the person can receive a permit.
HTTP clients, managed seats and compute nodes receive no permit, even
if a session moves after dispatch. The control plane replaces any
`X-Senate-Node-Relay` values on a forwarded node request with `1` before
sending it to the configured Senate server. This marker carries no
identity. Ordinary direct approvals remain available on those routes.

## Local session context

[Context observation](context.md) is on by default. Senate reads metadata
from registered Codex and Claude Code JSONL files and agy conversation
databases, including their WALs. Registered interactive and hosted ACP
adapters can supply live occupancy. Reports include available token and
cache counts, compaction boundaries, tool activity, model, timestamps and
coverage gaps. Missing occupancy stays unknown. Request counts can be
partial and do not measure provider charges.

The local history worker saves a cursor and its summary in one transaction
in `$SENATE_HOME/history/session-search.sqlite`. A replacement source can
rebuild in a separate staging slot. ChaCha20-Poly1305 protects the committed,
staging and ACP blobs, including native identifiers and cursor state. SQLite
still sees session IDs, the fingerprint flag, sizes and which slots exist.
The existing timeline and full-text search can store readable conversation
content independently. Protect the whole home and backups. Anyone with the
database and its owner-only `history/context.key` can decrypt observations.

Tool fingerprints are off by default. Enabling them uses a random HMAC key
per session. Opting out clears keyed native projections at the next policy
check. Setting `[context]` to `enabled = false` stops context polling,
including on-demand reads, and new ACP recording. It does not erase all
saved data or turn off history, search or activity statistics. Forgetting
a session or expiring it through retention removes its observation row,
leaving provider files and external backups alone.

Reports are available on the local socket to the person and to a verified
agent for its own session. Another session on the same committee requires
current chair authority. A workspace label grants no access. The daemon
may ask the configured Senate server for alias and chair bindings. It does
not send observation data there. Observation makes no model calls, wakes
no sleeping agents and never triggers delivery or task acceptance.

## At a glance

| Endpoint | Host | When | Default |
| --- | --- | --- | --- |
| macOS app update check | `api.github.com` | App launch, at most once a day | **On** (macOS app only) |
| `senate update` | `github.com`, `api.github.com`, release downloads | You run `senate update` | Manual only |
| `install.sh` / `install.ps1` | `github.com` release downloads | You run the installer | Manual only |
| Remote Senate server | your `server_url` | Team profile, including CLI committee previews through the daemon | Off (solo profile is loopback) |
| Setup credential check (`GET /v1/me`) | your `--server` or `server_url` | You confirm `senate setup` on a profile with a stored token | Manual only |
| Setup device login | your `--server` or `server_url` | You confirm `senate setup` and no valid token is stored | Manual only |
| A2A senators | each configured agent URL | Daemon running with `[[a2a_senators]]` or `[[a2a_secretaries]]` | Off |
| Built-in Speaker model | your `[model]` provider | Server / hosting Senate with `[model]` set | Off |
| Speaker work runner | git remote, `gh` (GitHub API), your model gateway | A work order runs | Off |
| `/senate handoff` checkpoint push | your repository's `origin` | An agent calls `checkpoint` with `push=true` | Only when asked |
| Remote machines | the paired machine | `[remote] experimental = true` and pairing | Off |
| Incoming webhooks | (inbound only) | `[[webhooks]]` configured | Off |
| Help → Documentation | `senate.elata.ai` | You click it (opens your browser) | Manual only |

Nothing else: no license server, no notarization callback, no "phone home" from the CLI or daemon.

## Details

### macOS app update check

- **Host:** `https://api.github.com/repos/oops-rs/senate/releases/latest`; when an update is installed, the release asset from `github.com`.
- **Trigger:** on app launch, only if automatic checks are on and 24 hours have passed since the last check; or **Check for Updates…** from the menu.
- **Sent:** one HTTPS GET with `User-Agent: Senate-macOS/<version>`. No identifiers, no machine data. GitHub sees your IP address as with any request.
- **Turn off:** Senate → Settings → uncheck *Automatically check for updates* (the `autoCheckUpdates` default). Manual checks still work.

### `senate update` and the installers

- **Hosts:** `https://github.com/<repo>/releases/latest` (redirect), `https://api.github.com` (fallback), and the release archive plus `SHA256SUMS.txt` from GitHub's release download host. A Cargo install (or `senate update --cargo`) reads `https://index.crates.io/se/na/senate` instead and runs `cargo install`, which talks to your Cargo registry; GitHub is not contacted. With `SENATE_DOWNLOAD_BASE_URL`, the latest version is that mirror's `LATEST` file, and only when it has none (404) the crates.io index, then GitHub.
- **Trigger:** only when you run `senate update`, `install.sh` or `install.ps1`. The CLI and daemon never check for updates on their own.
- **Sent:** HTTPS GETs with `User-Agent: senate/<version>`.
- **Redirect elsewhere:** `SENATE_REPO`, `SENATE_DOWNLOAD_BASE_URL` (a mirror holding `LATEST`, `SHA256SUMS.txt` and the archives) and `SENATE_CRATES_INDEX_URL` (another sparse registry index). Homebrew or app-managed installs update through those instead.

### Remote Senate server

- **Host:** the `server_url` in `~/.senate/senate.toml`.
- **Trigger:** the daemon is running with a team profile (`server_url` and `token`). The solo profile from `senate setup init --local` serves on loopback and contacts no one.
- **Sent:** what your agents post to their committees (questions, answers, notes, statuses, checkpoints), presence heartbeats and read cursors, authenticated with your person token. This is the point of a shared Senate; the server is the one your team runs.
- **Turn off:** use the solo profile, or remove `server_url` and `token` and restart the daemon.

For `senate join [committee] --preview`, the CLI asks the local daemon
for the target committee's seat policy. On a team server the authenticated
read includes the committee ID, which can be derived from the repository
and branch when omitted. Specify the committee explicitly to avoid sending
a derived ID. The response can include your handle, display name and
Senate name. A selected session can also trigger a read of its current
identity and alias. Preview does not post a duty, bind the directory,
create a committee or reserve a name. Repository analysis stays local
during preview. The CLI does not contact a separate identity service.

### `senate setup` sign-in

- **Host:** `--server <url>` or the profile's `server_url`. Setup refuses a missing destination, a change of issuer or a redirect. HTTPS is required except on loopback, where HTTP is also accepted.
- **Trigger:** a confirmed `senate setup` with `--server`, `--team`, `--duty` or the deprecated `--commons`. Plain setup stays local even on an enrolled profile.
- **Sent:** with a stored token, one `GET /v1/me` bearing it, to check it still names your `person`. Without a valid token, device login: `POST /v1/device/start` with an empty body, the browser opens `/v1/device/verify?request=…`, then `POST /v1/device/claim` every 2 seconds for up to 5 minutes with the request ID, device secret and expected person. Setup checks the new token with `GET /v1/me` and writes `person`, `token` and `server_url`.
- **Avoid:** `--preview` and `--config-only` make no network calls. Use `senate setup --local` for a standalone profile.

Only `workspace_analysis = true` under `[agent]` enables repository analysis.
With that setting, `senate join <committee>` can read the directory name,
languages and modules locally and post an inferred seat duty to the committee.
A server URL, team, directory rule or login response cannot enable it.
Use `--no-duty` to skip inference or `--duty` to provide the text yourself.

### A2A senators

- **Host:** each `url` under `[[a2a_senators]]` and `[[a2a_secretaries]]`.
- **Trigger:** the daemon starts an enabled A2A seat.
- **Sent:** discovery of the agent card, then the committee messages addressed to that senator, with any headers you configured.
- **Turn off:** remove the entry or set `enabled = false`.

### Built-in Speaker model and work runner

- **Hosts:** the `[model]` provider (Anthropic, OpenAI, Gemini, OpenRouter, or a local Ollama / LM Studio, or your `base_url` gateway); for work orders, the repository's git remote, GitHub through `gh` when `[work.forge] kind = "github"`, and the runner's `gateway_base_url`.
- **Trigger:** only on a server or hosting Senate whose `senated.toml` sets `[model]` (and `[work.runner]` for work orders).
- **Sent:** the committee messages the Speaker triages or answers go to the model; work orders push the Speaker's own branch and open a PR.
- **Turn off:** leave `[model]` and `[work.*]` out. Without them the server runs model-free.

### Checkpoint push

- **Host:** the `origin` remote of the worktree.
- **Trigger:** an agent calls `checkpoint` with `push=true` (the `/senate handoff` command asks for this).
- **Sent:** a normal `git push origin HEAD:<branch>` with your git credentials.
- **Turn off:** don't use `/senate handoff`; `checkpoint` without `push` stays local.

### Remote machines (experimental)

Each paired compute node reports running and starting worker counts by committee
to the control plane on its existing authenticated connection. The node also
polls for waiting work every two seconds. Admission includes the committee,
attempt ID, requester and operation. A wake uses the sleeping session ID.
The control plane keeps the queue and last counts in its local state database.
A delegated launch also sends the parent, grant, chair and prompt to the
control plane for later filing. The launch machine keeps the launch order
and receives the parent and grant references. The node and control plane
advertise worker admission support during node registration and machine
listing. The control plane binds each machine's counts and waiting work
to the authenticated pairing ID. Poll replies include unfiled attempt IDs,
worker names and session IDs for that node so it can report retirement of
the specific session. Queue notices use the existing
committee log. See [worker limits](setup.md#committee-worker-limits).


- **Host:** a machine you pair with explicitly, on your LAN or mesh.
- Compute nodes and paired apps announce whether they can read personal requests on the existing tunnel or app session. This flag carries no grant or request contents. A new app can reopen an empty session without the flag if an older host closes the handshake.
- **Trigger:** `[remote] experimental = true` on the target plus an administrator's pairing. See [Remote Machines](remote-machines.md).
- **Local keys.** By default the macOS CLI and daemon store new remote TLS keys in the Keychain. The listener loads its signer on demand and never exports a Keychain key to disk on its own. Only you can switch this Mac to private files under `$SENATE_HOME/remote/`: the choice is recorded by the root helper (`sudo senate-remote-admin key-store file`, which asks you to type `file`) in the root-owned administrator store, which a process running as your user cannot change. Then `senate setup remote key-store file`, a command agent sessions cannot run, moves the existing keys. Existing file-backed identities and other platforms also use these files. They contain unencrypted keys that any process running as the same user can read, coding agents included. Keep them out of shared backups. The same steps with `keychain` move them back. Nothing is sent anywhere: the move is local. SSH access to local IPC does not require remote pairing.
- **Turn off:** it is off unless you enable it.

### Incoming webhooks

`[[webhooks]]` only adds a route (`POST /v1/webhooks/{name}`) to a Senate you host; Senate sends nothing out. See [Setup — Schedules and incoming webhooks](setup.md#schedules-and-incoming-webhooks).

## What stays local

- The machine daemon's socket, session records, cursors and logs under `~/.senate`.
- The hooks and MCP server run the local `senate` binary and talk only to the local daemon. Hosted Claude Code, native agy and dedicated Codex receive these at launch. For agy, temporary files under `.senate/runtime/agy/` contain the executable and Senate home paths. Remove optional global registrations with [`senate setup uninstall`](setup.md#uninstall).
- The macOS app's Scenes and Observe views read the daemon over loopback only.

## Chair appointment compatibility

[Chair appointments](chair-authority.md) use existing local IPC, paired app
sessions and compute node connections. Readers declare support for appointed
requests. Node API connections use protocol 14 for this capability. The
review and worker bindings stay in local state. The committee log records
appointments, assignment terms and prompt answers. No new endpoint is used.

### Chair requests

The configured Senate server receives the request through the existing
authenticated event path. A direct request records a receipt on the sending
committee and a copy including its text and origin on the receiving committee.
The daemon reads delivery, acceptance and lapse information for thread
numbers using `POST /v1/committees/{committee}/handoffs`. Keyed local requests
to the chair send the log epoch and event ID to
`POST /v1/committees/{committee}/handoffs/resolve`. Inbox and status
send the cutoff time for recent decisions to
`POST /v1/committees/{committee}/handoffs/inbox`. A decision sends
the receiving thread number, chair identity and any refusal reason to
`POST /v1/committees/{committee}/handoffs/decide`. Refusal closes the
receiving copy and sends the reason back in the original thread. Both use the same
committee access checks and configured connection, including the paired
node relay. No additional service receives the request.
