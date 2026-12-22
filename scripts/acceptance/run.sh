#!/bin/bash
# Run from the repository root on macOS.
set -euo pipefail
check_quiet() {
    while [[ -e ../../senate-s9/evidence/QUIET ]]; do
        sleep 10
    done
}
check_quiet
git rev-parse HEAD
shasum -a 256 Cargo.lock
export CARGO_BUILD_JOBS=4
sins=$(cd "${SINS_CANDIDATE:-../../senate-s9/upstream/a8fd03a/sins-0.5.0}" && pwd)
grep -F 'a8fd03ac9a3f64741156ea47d6bb5151ab067b1b' "$sins/.cargo_vcs_info.json"
binary=$(cargo test --config "patch.crates-io.sins.path=\"$sins\"" --locked -p senate-machine --lib --no-run --message-format=json-render-diagnostics |
    python3 -c 'import json,sys
for line in sys.stdin:
    x=json.loads(line)
    if x.get("executable") and x["target"]["name"]=="senate_machine":
        print(x["executable"])')
test -x "$binary"
check_quiet
python3 - "$binary" <<'PY'
import resource, subprocess, sys, tempfile
with tempfile.TemporaryDirectory(dir="/private/tmp") as home:
    env = dict(HOME=home, TMPDIR=home, PATH="/usr/bin:/bin", RUST_TEST_THREADS="1")
    cmd = [sys.argv[1], "channel_rehearsal", "--ignored", "--nocapture"]
    print(cmd, flush=True)
    result = subprocess.run(cmd, env=env, stdout=subprocess.PIPE, text=True)
    print(result.stdout)
    result.check_returncode()
    assert "1 passed" in result.stdout
    r = resource.getrusage(resource.RUSAGE_CHILDREN)
    print("cpu_seconds", r.ru_utime + r.ru_stime, "peak_rss_bytes", r.ru_maxrss)
PY
