# Embedding Senate: moving from v0.38.0

This note is for a Rust host that builds its own daemon from `senated`,
`senate-server` or `senate-core`. It lists what changed between v0.38.0
and main. The [extension points](architecture.md#seams-a-private-layer-uses)
are otherwise unchanged. Two examples are compiled and tested in CI:

- [assembly consumer](../examples/assembly-consumer/README.md):
  `senated::Assembly` with every extension point a layer fills in;
- [kernel consumer](../examples/kernel-consumer/README.md): the SINS
  kernel alone, with no listener.

## The kernel is SINS

Senate's log, server engine and core types now come from the published
`sins` crate. `senate-core` re-exports `sins::*`, `senate-log` re-exports
`sins::storage::*`, and `senate-server` is the HTTP/SSE transport over
`sins::engine`.

Depend on the exact version Senate uses, so your `sins` types and Senate's
are the same types:

```toml
sins = "=0.6.2"
```

With another version, Cargo builds two copies of `sins`, and a `LogStore`,
`Event` or `Name` from one does not type-check against the other.

Turn on the features you use. For example, the assembly consumer turns on
`log` for `sins::storage::connect`.

## Upgrading from SINS 0.2

Upgrade connected readers and registered members before enabling chair appointments.
Upgrade offline members too. The Senate package version alone cannot identify the linked kernel.

Keep a consistent backup when upgrading older stores. A 0.2 server
can reopen SQLite after grant issuance, but it cannot enforce personal
grants. After the first personal dispatch it can even append a new triage
and suspend the request during startup. Old clients discard the authority
when interpreting raw events and reject thread pages carrying the new mode.
Keep the upgraded reader for recovery. Turning writes off or revoking a
grant leaves the historical events in place.

Review intelligent task workers separately. Team membership no longer
confers task authority. Downgrading can restore that implicit access even
before any personal grants exist. See [worker grants](agents.md#secretary-work--delegated-intelligent-tasks).

## Renames

| v0.38.0 | main |
| --- | --- |
| `senate_server::ServerHub`, `LiveStream` (public) | Not public. Use the handles below. |
| `senate_core::Hub` (trait) | `senate_core::Admin` (`sins::Admin`), a concrete handle |
| `Senated.hub: Arc<ServerHub>`, `Senated::hub()` | `Senated.admin: Arc<Admin>`, `Senated::admin()` |
| `ComponentContext.hub: Arc<dyn Hub>` | `ComponentContext.admin: Arc<Admin>` |
| `Running.hub` | `Running::admin()`, which is `Some` only when `ServerBuilder::with_administration` asked for it |
| `senate_server::{Authenticate, StaticTokens}` defined there | Re-exported from `sins::engine`. The paths `senated::{Authenticate, StaticTokens}` and `senate_server::{Authenticate, StaticTokens}` still work. |
| `senate_log::*` | `sins::storage::*`, re-exported by `senate-log` |
| `senate_server::{Watchdog, WatchdogReport, ActionSweep}` | Not public |

## Handles

Each handle grants a fixed set of operations:

- **`Admin`** belongs to the trusted program that started the engine. It
  can append to, read and subscribe to the log, and read the roster. A
  component gets one restricted to `Administration::Services`. Governance,
  such as `set_principals`, needs `Governance`. The daemon's own handle,
  `Senated.admin`, has both.
- **`Observer`** (`sins::Observer`) is a read-only view that the owner
  issues with `Kernel::observer`.
- **`Client`** (`EmbeddedClient`) calls an in-process server with a bearer
  token. Each call is authenticated as it would be over HTTP.
- **`Subscription`** is a committee stream that `Client::subscribe`
  opens. It ends when the server stops.

There is no conversion from a `Client` or `Observer` to an `Admin`.

## Feature-gated exports

`senated`'s default feature `builtin-speaker` gates
`senated::{ForgeSection, WorkSection, check_model, secretary_show}` and the
`Assembly` methods for the built-in session, including
`brain`, `external_tools`, `work`, `speaker`, `secretary` and
`model_check`. A host that builds with `default-features = false` gets
none of them.

## New since v0.38.0

`Assembly::remote_join_messages` enables join notices on the IPC chat
gateway that `[chat_gateway]` configures. For an in-process
`ChatGateway`, use `ChatGateway::with_join_messages`.

`ChatSurface::adopt_known_group` is what `ChatGateway` calls to join a bound
group. It gets the group's id as well as the message that names the group.
By default it calls `adopt_group` with the message, so a surface needs no
change. Implement it if your platform forgets old messages: when it no
longer knows the message, the id may confirm access the bot still has to
the group. It must never give new access.

## No `Assembly`

An `Assembly` always starts the HTTP listener. A host that wants Senate's
daemon parts with no listener needs a public entry point that does not
exist yet. Today, such a host can use only the kernel, as the kernel
consumer does. It would need these parts:

- a component supervisor;
- the chat gateway;
- a store that it passes in itself.
