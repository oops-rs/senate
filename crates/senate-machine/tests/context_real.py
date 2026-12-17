"""Drive Agentamer 0.3.2's published sandboxed providers with Senate as verifier."""
import http.server
import json
import os
from pathlib import Path
import runpy
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading


def main(binary):
    if sys.platform != "darwin":
        raise SystemExit("requires macOS sandbox-exec")
    registry = Path(os.getenv("CARGO_HOME", Path.home() / ".cargo")) / "registry/src"
    scripts, = registry.glob("index.crates.io-*/agentamer-0.3.2/scripts")
    compact = runpy.run_path(str(scripts / "compaction.py"))
    acp = runpy.run_path(str(scripts / "real-acp.py"))
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder).resolve()
        verifier = root / "verify"
        verifier.write_text(f"""#!/bin/sh
set -eu
export CONTEXT_RUNTIME="$1" CONTEXT_SOURCE="$2" CONTEXT_NATIVE_ID="$3"
export CONTEXT_FIXTURE="$(dirname "$4")" CONTEXT_STAGE="$5"
# The verifier must use the same disposable native profile as the provider.
unset CODEX_HOME CLAUDE_CONFIG_DIR
export HOME="$CONTEXT_FIXTURE"
touch "$CONTEXT_FIXTURE/isolated-fixture"
exec {shlex.quote(binary)} --ignored --exact verify_fixture --nocapture
""")
        verifier.chmod(0o700)
        signal.signal(signal.SIGALRM, compact["timeout"])
        with http.server.HTTPServer(("127.0.0.1", 0), compact["Peer"]) as peer:
            threading.Thread(target=peer.serve_forever, daemon=True).start()
            for name in ("codex", "claude"):
                signal.alarm(90)
                subprocess.run(["/usr/bin/sandbox-exec", "-p",
                                '(version 1)(allow default)(deny network*)(deny file-write*)',
                                shutil.which(name), "--version"], cwd=root, check=True,
                               env={"HOME": folder, "PATH": "/usr/bin:/bin"}, timeout=10)
                compact["probe"](name, root / name, peer, verifier)
                signal.alarm(0)
            peer.shutdown()

        # Retain the published strict resume, nonce, cancellation, unexpected
        # exit and process-group checks. Inspect the same DB before AND after
        # RequireResume without copying it or manufacturing a cursor reset.
        probe = root / "probe"
        probe.mkdir()
        src = (scripts / "real-acp.rs").read_text()
        hook = "    let reader = Transcript::open(Source::agy_home(root, id)?)?;"
        assert src.count(hook) == 1
        src = src.replace(hook, """
    if !missing {
        let path = root.join(".gemini/antigravity-cli/conversations").join(format!("{id}.db"));
        assert!(std::process::Command::new(VERIFIER).arg("agy").arg(path).arg(id)
            .arg(root.join("cursor")).arg(turns.to_string()).status()?.success());
    }
""" .replace("VERIFIER", json.dumps(str(verifier))) + hook)
        (probe / "src").mkdir()
        (probe / "src/main.rs").write_text(src)
        (probe / "Cargo.toml").write_text("""[package]
name="context-probe"
version="0.0.0"
edition="2024"
[workspace]
[dependencies]
agentamer={version="=0.3.2",default-features=false,features=["acp","transcript-agy"]}
serde_json="1"
anyhow="1"
tokio={version="1",features=["process","rt","macros"]}
""")
        subprocess.run(["cargo", "build", "--offline", "--quiet", "--target-dir", "target"],
                       cwd=probe, check=True)
        home = root / "agy"
        home.mkdir()
        with http.server.HTTPServer(("127.0.0.1", 0), acp["Gateway"]) as peer:
            acp["run"](home, peer, [probe / "target/debug/context-probe"], shutil.which("agy"))


if __name__ == "__main__":
    main(sys.argv[1])
