#!/bin/sh
# No build of Senate's binaries or libraries may compile senate-keystore's
# in-memory Keychain: only dev-dependencies enable `fake-keychain`, so a
# test can never reach the person's login Keychain and a release can never
# lose it. Run from the workspace root; extra arguments go to cargo (for
# example --offline).
set -eu

tree() {
    cargo tree --locked "$@" --target all --workspace -i senate-keystore
}

if tree -e normal,build,features "$@" | grep -q 'fake-keychain'; then
    echo "error: a non-test build enables senate-keystore/fake-keychain:" >&2
    tree -e normal,build,features "$@" >&2
    exit 1
fi
# The check would be empty if it could not see the feature at all.
if ! tree -e all,features "$@" | grep -q 'senate-keystore feature "fake-keychain"'; then
    echo "error: tests no longer enable senate-keystore/fake-keychain" >&2
    exit 1
fi
echo "ok: only tests enable senate-keystore/fake-keychain"
