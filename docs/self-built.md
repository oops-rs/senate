# Building Senate from source on macOS (`self-built`)

Official macOS releases are signed with Senate's Developer ID. The daemon
recognizes `Senate.app` and its own helper by that signature and by pinned
code hashes (CDHash). A build without that certificate cannot pass those
checks. Touch ID, app confirmation, `senate setup service install` and
daemon upgrades would refuse it.

The opt-in Cargo feature `self-built` is for people who compile `senate`,
`senated` and `Senate.app` themselves. In such a build:

- Senate code is recognized by its **signing identifier** alone:
  `dev.senate.app` for the app, `dev.senate.daemon` for the daemon. Any valid
  signature qualifies, ad hoc included. No CDHash is pinned or compared, so
  a rebuilt binary is accepted without re-pinning.
- **Apple-anchored code is refused.** A self-built daemon does not trust an
  official (Developer ID) `Senate.app`, and an official daemon or CLI does not
  trust a self-built one. Use **one source for all three** binaries. The
  mismatch is reported by `senate setup doctor` (`daemon.build`) and as a
  notice in the app.
- Everything else is unchanged: Touch ID (device-owner authentication), the
  app confirmation flow, hosted-session isolation (agents in a hosted session
  can never act as the person or the app; the self-built app check also
  refuses any caller inside a hosted session), the SSH refusals and the
  person-only guards.
- `senated` logs `built with the self-built feature` at startup, and
  `senate setup doctor` reports it under `person_presence.app`.

What you give up: without a Developer ID, any program running as your user
can sign itself `dev.senate.app` and act as the app. Agents inside hosted
sessions are still refused. Native (unhosted) sessions and other programs
running as your user are not. Use official releases when that matters.

The feature has no effect on Linux or Windows. It is never enabled by
default or in official releases. `apps/macos/scripts/release.sh` refuses
to run when `SENATE_SELF_BUILT` is set.

## Build

```sh
# CLI and daemon
cargo build --release -p senate-bridge -p senated --features self-built
# The daemon must carry its identifier (re-sign after every build)
codesign --force --sign - --identifier dev.senate.daemon target/release/senated

# Senate.app: Xcode signs it ad hoc ("-") as dev.senate.app
cd apps/macos
xcodegen generate
SENATE_SELF_BUILT=1 xcodebuild -project Senate.xcodeproj -scheme Senate \
  -configuration Release -skipMacroValidation build
# (or set SENATE_SELF_BUILT=1 in the scheme's environment)
cd ../..

# Install the service with the self-built daemon (and app)
target/release/senate setup service install --yes \
  --senated "$PWD/target/release/senated" --app /path/to/Senate.app
```

`SENATE_SELF_BUILT=1` makes `apps/macos/scripts/build-core.sh` build
`senate-app-core` with `--features self-built`, so the app pairs with the
self-built daemon.

To upgrade, rebuild, re-sign `senated`, and run
`senate setup service install --yes` again. No new pin is needed.
