#!/bin/sh
# Only tests may turn on senate-keystore's `fake-keychain`, its in-memory
# Keychain. A build that unifies it into `senate` or `senated` (`cargo test
# --workspace` does) is safe only because every Keychain call then fails
# until a test calls `keychain::use_fake()`; keep the feature out of every
# other build. Run from the workspace root; extra arguments go to cargo
# (for example --offline).
set -eu

fail() {
    echo "error: $*" >&2
    exit 1
}

# 1. Declared only as a dev-dependency, and forwarded by no feature.
cargo metadata --locked --format-version 1 --no-deps "$@" | python3 -I -c '
import json, sys
bad = []
for package in json.load(sys.stdin)["packages"]:
    name = package["name"]
    for dep in package["dependencies"]:
        kind = dep["kind"] or "normal"
        if dep["name"] == "senate-keystore" and "fake-keychain" in dep["features"] \
                and kind != "dev":
            bad.append(name + ": a " + kind + " dependency enables it")
    for feature, enables in package["features"].items():
        if name == "senate-keystore" and feature == "fake-keychain":
            continue
        if any(item.split("/")[-1] == "fake-keychain" for item in enables):
            bad.append(name + ": feature " + feature + " enables it")
if bad:
    print("\n".join(bad))
    sys.exit(1)
' || fail "something other than a dev-dependency enables senate-keystore/fake-keychain"

tree() {
    cargo tree --locked "$@" --target all -i senate-keystore
}

# 2. No non-test build of the workspace has it ...
if tree --workspace -e normal,build,features "$@" | grep -q 'fake-keychain'; then
    tree --workspace -e normal,build,features "$@" >&2
    fail "a non-test build enables senate-keystore/fake-keychain"
fi
# ... nor any package's build with all of its features.
packages=$(cargo metadata --locked --format-version 1 --no-deps "$@" |
    python3 -I -c 'import json, sys; print(" ".join(p["name"] for p in json.load(sys.stdin)["packages"] if p["name"] != "senate-keystore"))')
for package in $packages; do
    if tree -p "$package" --all-features -e normal,build,features "$@" 2>/dev/null |
        grep -q 'fake-keychain'; then
        fail "$package with --all-features enables senate-keystore/fake-keychain"
    fi
done

# 3. The checks above would pass on nothing if tests did not have it.
tree --workspace -e all,features "$@" | grep -q 'senate-keystore feature "fake-keychain"' ||
    fail "tests no longer enable senate-keystore/fake-keychain"
echo "ok: only tests enable senate-keystore/fake-keychain"
