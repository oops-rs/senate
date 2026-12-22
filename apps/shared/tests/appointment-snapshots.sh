#!/bin/bash
# After building the arm64 Debug Mac app, pass its DerivedData directory
# and an output folder. No app launch, live service or authentication.
set -euo pipefail
products="$(cd "${1:?Mac DerivedData directory}/Build/Products/Debug" && pwd)"
mkdir -p "${2:?output directory}"
out="$(cd "$2" && pwd)"
cd "$(dirname "$0")/../../.."
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/home"
swiftc -parse-as-library -target arm64-apple-macos26.0 -default-isolation MainActor \
    -F "$products" -framework SenateCore \
    -Xcc -fmodule-map-file="$PWD/apps/macos/Generated/senate_app_coreFFI.modulemap" \
    -L apps/macos/Generated -lsenate_app_core -liconv -framework CoreFoundation \
    -framework LocalAuthentication -framework Security -framework SystemConfiguration \
    -framework ApplicationServices apps/shared/swift/AppointmentDesk.swift \
    apps/shared/tests/AppointmentSnapshots.swift -o "$tmp/snapshots"
env -i HOME="$tmp/home" CFFIXED_USER_HOME="$tmp/home" PATH=/usr/bin:/bin "$tmp/snapshots" "$out"
