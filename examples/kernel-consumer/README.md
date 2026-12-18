# Kernel consumer

An independent consumer of SINS with SQLite. The default build uses only the embedded engine, without a network listener. The optional `http` feature exercises the paired Senate adapter over loopback. This is a separate Cargo workspace.

[`tests/scenarios.rs`](tests/scenarios.rs) is what a host does:

- **Organization.** Committees open with their first event. People come
  from the roster, and an agent is seated at its first contact. A person
  writes as themselves or their own agents and nobody else.
- **Delegation and tracking.** Alice hands Bob's agent `codex` a request.
  A service may not hand out work. A retried request is the same request.
  `codex` follows the committee as itself. Its status and answer move the
  thread on the task board (`threads`) until Alice archives it.
- **Approvals.** A person acting as themselves authorizes the request with
  `ThreadOperation::Authorize` through `append`. An agent or a service may
  not. A retried decision is the same decision, and the opposite one is
  refused. An agent's proposal is approved by a person (`resolve_proposal`).
  A service may not resolve it, and a stale or second resolution is refused.
- **Memory.** The Speaker's desk, an agent Alice runs, keeps a point. Bob
  corrects it. An agent writes none. `memory` finds the corrected text.
- **Revocation and restart.** The host revokes Bob's bearer. After a
  shutdown, the old client is refused. A restart on the same log reads the
  same events, board and memory. The original request id is still the same
  request.

```sh
cargo test --locked --offline
```

## Current boundary

The SDK supports typed seat, task, memory, proposal and delegation operations.
Use `Client::invoke` for a procedure and keep the owning Senate alive.
The application controls credential verification. The writer rechecks
authority when committing a change. HTTP handlers can add product guidance
to a structured error. The parity suite is in
[senate-server](../../crates/senate-server/tests/sins_parity.rs).

## Historical cost

These measurements predate extraction into SINS. Run the comparison
again on the desired version before drawing performance conclusions.

Measured on local macOS (Darwin 27.2, Apple silicon) at the commit that
adds this consumer, with the Senate workspace's release profile (`lto =
"thin"`, `codegen-units = 1`, `opt-level = "s"`, `strip`). Each column changes
one factor from the one before it. `minimal` is this crate as it is.
`linked` adds the `http` feature, which links `senate-server`'s HTTP
transport (its default) and starts the same way. `listen` is that binary
starting the HTTP server on loopback.

| | minimal | linked | listen |
| --- | --- | --- | --- |
| Packages, normal and build edges | 113 | 208 | 208 |
| Release binary | 6.8 MB | 14.0 MB | 14.0 MB |
| Start to ready, in process | 2.3 ms | 2.3 ms | 2.9 ms |
| Spawn to ready line | 9.8 ms | 9.1 ms | 13.4 ms |
| RSS after 10 s idle | 13.2 MB | 14.4 MB | 15.0 MB |
| CPU over 10 s idle | < 10 ms | < 10 ms | ≤ 10 ms |

Startup, RSS and CPU are the medians of 12 runs, interleaved round-robin with
the order rotated each round. Each run gets a fresh log in its own temp
directory, with HOME and SENATE_HOME isolated there. The ranges are in
`measure.py`'s output. One `minimal` run took 54 ms to start and is left in.
For startup, ready means the start has returned. A first authenticated `me`
call adds about 0.1 ms. `ps` reports CPU time in 10 ms steps, so idle CPU
was below what it resolves. An embedded start writes only the log and its
engine lock (`senate.db`, `senate.db.senate-engine.lock`).

The 95 extra packages are the HTTP stack (`axum`, `hyper`, `hyper-util`,
`h2`, `tower`, `tower-http`, `reqwest` with `rustls` and `webpki-roots`,
`flate2`, `url` with the ICU crates) and `senate-observe`. None of them is
in the minimal closure, and neither closure has `senate-machine`, `basis`
or `agentamer`.

```sh
cargo build --locked --offline --release --target-dir target/minimal
cargo build --locked --offline --release --features http --target-dir target/http
python3 -I measure.py target/minimal/release/kernel-consumer \
    target/http/release/kernel-consumer 12 10
cargo tree --locked --offline -e normal,build --prefix none -f '{p}' [--features http] \
    | sed 's/ (.*//' | sort -u | wc -l
```
