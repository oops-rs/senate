# senate-ipc

The foundation every client of a Senate developer machine shares: where the
machine's files live (`paths`), the local transport to its daemon (`local`:
a Unix domain socket on Unix, a named pipe on Windows), and the HTTP and SSE
client of a Senate server (`client`).

It names no daemon, terminal, MCP or command-line type. The daemon side is
[`senate-machine`](https://crates.io/crates/senate-machine); the command is
[`senate`](https://crates.io/crates/senate). See the
[Senate repository](https://github.com/oops-rs/senate).
