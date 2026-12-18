# Assembly consumer

An independent embedder of `senated`. It builds a daemon with
`senated::Assembly` and only Senate's public extension points, each filled
with a toy. This is a separate Cargo workspace with its own lockfile, and
CI runs its test. If an extension point an embedder relies on changes or
stops working, this check fails.

[`src/lib.rs`](src/lib.rs) is the embedder:

| Extension point | Toy |
| --- | --- |
| `Assembly::config_file`, `SenatedConfig::load` | a `senated.toml` written to a temp dir, loopback on port 0 |
| `Assembly::store` | a SQLite log opened with `sins::storage::connect` |
| `Assembly::auth` (`senated::Authenticate`) | `Directory`: one bearer token for Alice, no `[[tokens]]` |
| `Assembly::external_tools` (`senate_speaker::ExternalToolProvider`) | `EchoTools`: one tool, `echo` |
| `Assembly::chat_gateway` (`ChatGateway`, `with_join_messages`, `senate_core::ChatSurface`) | `LoopChat`: a platform in memory |
| `Assembly::remote_join_messages` | the same renderer, `join_notice` |
| `Assembly::component` (`Component`, `ComponentContext { admin, shutdown }`) | `Watcher`: reads the roster and follows the log through its `Admin` |
| `senate_a2a::A2aRequestCustomizer` | `StampHeader`, used by the `AgentCard` component |

[`tests/contract.rs`](tests/contract.rs) starts the daemon and checks the
following:

- `/v1/me` answers for Alice's token and refuses any other token.
- A note written over HTTP is read back from the committee's SSE stream.
- The component sees that note through its `Admin`.
- The A2A component fetches a stub agent card with the customizer's header.
- The host binds a group through `Senated.admin`. A message the platform
  delivers there with `ChatGateway::deliver` becomes a `chat` event.
- After an agent's heartbeat over HTTP, the gateway posts the join notice
  to the bound group.

```sh
cargo test --locked
```

## Limits

Some extension points are only checked at compile time:

- **`external_tools`** is attached, but only a built-in session with a
  configured model calls its tools. This daemon has no model, so the test
  checks only that the tool name is not reserved (`is_reserved_tool_name`).
- **`remote_join_messages`** applies only to the IPC gateway that
  `[chat_gateway]` configures. A daemon mounts at most one chat surface, so
  this example mounts the in-process `ChatGateway` and calls
  `with_join_messages` on it.
- **`A2aRequestCustomizer`** has no `Assembly` method. An embedder holds
  an `A2aClient` in a component, as this example does. The test covers
  only the Agent Card request, where `attribution` is `None`. A request
  attributed to a Senate message needs an `A2aSenator` and an A2A agent
  that answers JSON-RPC.
