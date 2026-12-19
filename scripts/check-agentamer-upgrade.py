"""Replay published metadata checkpoints on 0.3.2 or check 0.4.1 → 0.5.0.

Run with Python 3.12+ in a disposable home with an offline Cargo cache.
The destination archive includes the external Rust consumer and its agy schema.
Never load a local checkout or copy files from a user's native profile.
"""
import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import tomllib


SUMS = {
    "0.2.0": "2953a10c6bd7dbe50018829ae2f9ba8b68ca58f313a18ad63e2703658cb702cd",
    "0.3.0": "d826a2befa08dba737e096ee9a3c841d410a9a9dd7b9957fd4bc7f1a8e77fe00",
    "0.3.1": "fe706784166a572fa73726bda9e358c8fd5fe0b4a4179e0494241960d665d020",
    "0.3.2": "72fa7d02e611ac8aba48c066966a83226f4f202a743039484b1d541953aa6514",
    "0.4.1": "6e88ca20f3347f9237371047bbe1aa0e86f96aa5e2b1d2e805f339a22f805e37",
    "0.5.0": "2d833fce0c9e6e8a20656aff5aac392266e934e461ddb43859393aa753a19a74",
}


def consumer(root, new):
    cache = Path(os.environ["CARGO_HOME"]) / "registry/cache"
    archive = next(path for path in cache.glob(f"index.crates.io-*/agentamer-{new}.crate")
                   if hashlib.sha256(path.read_bytes()).hexdigest() == SUMS[new])
    src = root / "src"
    src.mkdir()
    with tarfile.open(archive) as files:
        for source, dest in [("scripts/check-030-compat.rs", "main.rs"),
                             ("tests/agy_schema.sql", "agy_schema.sql")]:
            with files.extractfile(f"agentamer-{new}/{source}") as data:
                (src / dest).write_bytes(data.read())


def run(root, version, content, mode):
    # Match Senate's production reader union. Keep the same native files
    # across the three processes so inode-bound checkpoints are meaningful.
    extra = ',"transcript-content"' if content else ""
    (root / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "upgrade-check"
edition = "2024"
version = "0.0.0"
[features]
addon = []
[dependencies]
agentamer = {{ version = "={version}", default-features = false, features = [
  "runtime", "acp", "transcript-codex", "transcript-claude", "transcript-agy"{extra}
] }}
rusqlite = {{ version = "0.39", features = ["bundled"] }}
serde_json = "1"
""")
    subprocess.run(["cargo", "tree", "--offline"], cwd=root,
                   stdout=subprocess.DEVNULL, check=True)
    packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
    agent, = [p for p in packages if p["name"] == "agentamer"]
    sqlite, = [p for p in packages if p["name"] == "libsqlite3-sys"]
    if agent["checksum"] != SUMS[version] or sqlite["version"] != "0.37.0":
        raise SystemExit("Unexpected registry dependency")
    return subprocess.check_output(
        ["cargo", "run", "--offline", "--locked", "--quiet", "--", mode], cwd=root)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--acp-rc", action="store_true", help="check 0.4.1 to 0.5.0")
    rc = parser.parse_args().acp_rc
    new = "0.5.0" if rc else "0.3.2"
    for old in (["0.4.1"] if rc else ["0.2.0", "0.3.0", "0.3.1"]):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            consumer(root, new)
            baseline = run(root, old, rc, "baseline")
            for enabled in [False, True]:
                if run(root, new, enabled, "upgrade") != baseline:
                    raise SystemExit(f"Metadata consumer output changed after {old}")
                print(f"{old} -> {new} metadata replay passed (content={enabled})")


if __name__ == "__main__":
    main()
