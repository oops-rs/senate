# Remote Machines (Experimental)

Use a private LAN or mesh for machines you trust. Remote access starts off.
The control plane hosts your Senate. A compute node runs sessions for it.
An app or CLI client can use sessions without running a node.

## Enable the control plane

Run `senate setup remote enable` in your own terminal. Save the generated
Senate password in your password app. Senate shows it once. With redirected
output or in a hosted session, enable leaves the password unset or unchanged.
Run `senate setup remote password --new` in your own terminal to get one.
A password change refused in a hosted session or with redirected output
leaves the previous password valid.

Enable sets `[remote] experimental = true` in `senate.toml`. Run
`senate setup service restart` only if Senate prints that command.
If the daemon already listens on the chosen address, you can join immediately.

The listener reuses the current policy, then the configured `[remote] listen`.
Otherwise Senate looks for a private IPv4 interface that is up and uses port
7443. If there are several, select one or use
`senate setup remote enable --listen <IP:PORT>`. Specify an exact interface
address on Windows. Reserve the address with DHCP or use a stable mesh address.
Running enable again keeps the password. Use
`senate setup remote password --new` to replace it. Devices stay connected.

## Join

Use the address printed by enable. A bare host or IP uses port 7443.
Enter the password at the hidden prompt, or pipe one line on standard input.
Spaces, dashes and case do not matter. Keep passwords out of command arguments.

```sh
senate setup node join <host:port> --name <name> --address <fallback:port>
senate setup service restart
senate setup node status
```

The node needs the same `person` as the control plane. The optional
`--name` names the control plane locally. Repeat `--address` for alternate
routes. Use `--replace-local` to replace an existing `[local]` configuration.
For a CLI client, use `senate setup remote connect <name> --at <host:port>`.

A successful join replaces all earlier keys with the same device name and
kind. Node, app and CLI pairings are independent. Each new device can use
sessions, interactive terminals and app operations, including Speaker actions
subject to the usual presence checks. Only nodes get the node tunnel.
New grants have no expiry.

## Manage devices

- `senate setup remote devices` shows names, kinds, short IDs and the last known connection in local time. `never` means no connection was found in the local audit.
- `senate setup remote revoke <name-or-ID>` removes the device and ends its connections. Use the ID when a name is shared.
- `senate setup remote disable` shuts down remote access and removes all grants.
- If someone else knows the password, rotate it before revoking their device.

The running daemon’s `[security] user_presence_auth` setting controls operator
checks for enable, password changes and key store changes. Without a daemon,
Senate uses the configuration file and requires the check if it cannot read
the file. Read-only commands, revoke and disable work over SSH. See
[Person guard](person-guard.md).

## Compatibility and trust

On first use Senate copies a readable legacy profile only when its listener
pin matches the existing host certificate. It preserves the old policy,
devices, restrictions, expiry times, revocations, history and key store
choice. An existing 0.43.0 pairing continues to use its device key in either
direction. Upgrade both ends for a new password join.

If the old profile cannot be read, remote access stays off.
`senate setup remote status` names the file. Restore read access to retry
the import. Running `senate setup remote enable` while the file is still
unreadable starts with an empty device list and ends automatic import.

The private profile lives under `$SENATE_HOME/remote-authority`. A sibling
receipt prevents a deleted profile from restoring old grants. Run enable
to start again with an empty device list. Keep the home private. Processes
running as your user can change this profile.

Join uses TLS 1.3. Both sides prove possession of a password-derived key
with role-specific HMACs bound to the TLS exporter, host pin, device public
key, name and kind. Senate stores the derived key in the profile. The client
saves the host certificate and device key after verifying the host proof.
Device changes go to `remote/audit-important.jsonl` and the daemon notification
path. Routine connection records are sampled in `remote/audit.jsonl`.

## Personal request compatibility

Use upgraded readers for historical personal requests. Before enabling
appointed chairs, check every pairing with **senate setup remote devices**.
Connect compatible nodes and apps or revoke unused pairings. See
[chair authority](chair-authority.md) for the reader check.

## Working over SSH

After SSH login to a Mac, Senate serves reads and `senate watch`. `senate
attach` is refused there unless the host sets `user_presence_auth = false`. See
[the person guard](person-guard.md). You can leave the experimental listener
disabled for this workflow. SSH and the paired-device listener are separate. The local bridge starts first
and can stop even if the remote host key is unavailable.

Installing or restarting the service does not read the listener's TLS
private key. The daemon checks the public host pin against the local
policy before binding. It requests the key only after a remote TLS client
sends a recognized server name and there is a live device grant or a configured
join password for that connection type. This happens before the client has
proved its identity. The normal TLS and enrollment checks still apply.

Concurrent connections share the first lookup. The listener keeps the
validated signer in memory for both pairing and normal traffic. On macOS,
Keychain reads request no UI. A handshake waits up to three seconds for
the host key. A timeout ends that handshake, while the next connection
can use a late result from the same lookup. If the lookup returns an error,
a connection after 30 seconds can try again. There is no background polling.
Until the key is available, remote TLS fails closed and local IPC keeps
running. A paired client or compute node that initiates an outbound
connection needs its own device key separately.

On a macOS compute node, the first outbound connection starts a single
Keychain lookup for the paired device. A slow lookup can finish after a
connection timeout. The node keeps its local service running and reuses the
result on reconnect. If macOS denies access, remote calls stay offline for
the lifetime of that client. Restore access and restart the service to try
again. The pairing is preserved.

Keys kept in private files need no Keychain lookup; see
[Where Remote Keys Are Kept](#where-remote-keys-are-kept).

## Where Remote Keys Are Kept

macOS uses the login Keychain by default. To move existing keys and change
the default, run `senate setup remote key-store file` in the local login session,
then restart the service. This preserves keys and pins.

The preference is stored first. Senate checks all old keys before moving any.
If one cannot be read, the command identifies it. Run it again
at the Mac, or replace that identity: pair it again under a new name.  An interrupted run finishes when you run it again. One run at a
time changes the identity references: a second one, a pairing, `forget` or
the daemon making a host key is refused while it runs. Each key it moves,
and each old copy it removes, gets a `key_store` entry in
`remote/audit-important.jsonl` as it happens. An old copy it cannot remove
is reported. Restart the daemon (on a compute node too): until it restarts,
it keeps the key references it read at startup.

`senate setup remote key-store` with no argument, `senate setup remote
status`, `senate status` and `senate setup doctor` (`remote.keys`) show
where new keys go and where the existing ones are.

**Trade-off.** The key files hold unencrypted private keys. Any process
running as your user can read them, your coding agents included, and use
them to act as this machine or device toward the machines it is paired with
until you revoke the grant. Keep the files out of shared backups. The
Keychain, by contrast, releases a key only to the code it trusts.

To go back, run the same steps with `keychain`. The keys move back
unchanged. An existing Keychain item for a key is never overwritten: one
with other data stops the move. The `senate` command then owns the Keychain
items, and the daemon reads the Keychain without prompting: if remote TLS
stays offline after the restart, move them back to files. On other
platforms remote keys are always private files, and `key-store keychain` is
refused.

## Using remote sessions

Use the paired machine:

```sh
senate session list --machine <name>
senate session list --all-machines
senate watch --machine <name>
senate attach --machine <name> main
```

`senate attach <senator>` (a name, an alias, `<committee>::chair`, `secretary`, `speaker`, or `--session <id>`) needs no `--machine`: when the session is not on this machine, Senate finds the machine that hosts it and connects there, saying `Connecting to <name>…` first. It asks you to choose with `--machine` only when two or more other machines host a session by that name, and `--local` never leaves this machine.

A client that mostly drives one machine can make it the default for `senate watch`, `senate attach <senator>` and `senate session list`; `--machine` still picks another, and `--local` this one. With a default set, a named senator is looked up there rather than found automatically:

```toml
[remote]
default_machine = "<name>"
```

## Compute nodes

Agents can request work on any joined compute node. The former
`[remote] allow_agent_spawn_from` setting is ignored.

`senated --machine` with `[node]` (or `senated --node`) then runs in node mode. It refuses `[local]` and `server_url`/`token` beside `[node]`, so there is never a second Senate. The MacBook's daemon reaches the Mac Studio's Senate API through the node's mutually authenticated connection (`node_api`, `/v1/…` only). The Mac Studio sends each request to its own loopback server with its own credential, which never leaves it; committee event streams pass through as they come. A node has at most 64 of these streams open, one for each agent on each of its committees. Senate.app shows every committee's threads from one more stream, which the Mac Studio puts together. After a lost connection it goes on from where it was. A Mac Studio that is not updated yet does not send that stream. The app then takes one for each committee, from the places that the agents leave. The node keeps one tunnel open (10 s keepalive, 25 s silence limit) and reconnects with backoff. While the Mac Studio is unreachable, local hosted sessions keep running.

On a compute node, `senate`, the TUI and Senate.app keep using the local socket:

- `senate machines`, `senate session list` and `senate setup node status` show every machine. Each session carries its machine, and `session list` adds a MACHINE column. When the control plane cannot be reached, you get this machine's own sessions and the control plane shows as offline.
- `senate spawn claude --machine studio` (or MCP `spawn(machine=…)`) starts a session on another machine through the control plane. An absolute `--dir` is sent as typed, so write it the way that machine does (`D:\work` for Windows). A relative one is resolved on this machine first. For an agent, list the repository in the destination’s `[worktrees] trusted_repos`. The origin resolves the live agent and the destination checks its current desk or committee chair role. Remote agents cannot appoint chairs or secretaries. Upgrade every hop to carry the agent’s identity.
- `senate attach <senator>` opens a session on another machine without `--machine`: through that machine's own pairing when this machine has one, else through the control plane, which relays a terminal to any of its nodes (`Connecting to mini via studio…`).
- A request about a session this machine has (timeline, stop, approve, find) is served here with no network hop. A session it does not have goes to the control plane, which sends it on to its machine. A request the control plane sent to the node is always served there and never sent back.
- A stop with a checkpoint (`senate session stop` without `--force`), `resume`, `restore`, `replace` and `restart` are served only on the session's own machine: asked elsewhere, they name that machine. `senate session stop --force` is relayed.
- While the command chain is on, what only you decide (approving a proposal, authorizing a request) goes to the control plane, whose server asks for more than your token. See [what the server hears about the person](person-guard.md#what-the-server-hears-about-the-person).
- Each machine still decides for itself: its trusted repositories, session limit, review modes, and a writable attach's confirmation.
