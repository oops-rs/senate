# senate-keystore

Where a Senate developer machine keeps its remote TLS private keys: the macOS
login Keychain (service `dev.senate.remote`) or `key-<id>.json` in a private
directory (Unix `0600`/`0700`, an owner-only DACL on Windows). It also moves
one key between the two without changing it. Plain synchronous functions,
with no network, no logging and no telemetry.

The `fake-keychain` feature replaces the Keychain with an in-memory one for
tests. Enable it only from dev-dependencies.
