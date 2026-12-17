"""Replay published 0.2.0, 0.3.0 and 0.3.1 metadata checkpoints on registry 0.3.2.

Run with Python 3.12+ in a disposable home with an offline Cargo cache.
The 0.3.2 archive includes the external Rust consumer and its agy schema.
Never load a local checkout or copy files from a user's native profile.
"""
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
}
NEW = "0.3.2"


def consumer(root):
    cache = Path(os.environ["CARGO_HOME"]) / "registry/cache"
    archive = next(path for path in cache.glob(f"index.crates.io-*/agentamer-{NEW}.crate")
                   if hashlib.sha256(path.read_bytes()).hexdigest() == SUMS[NEW])
    src = root / "src"
    src.mkdir()
    with tarfile.open(archive) as files:
        for source, dest in [("scripts/check-030-compat.rs", "main.rs"),
                             ("tests/agy_schema.sql", "agy_schema.sql")]:
            with files.extractfile(f"agentamer-{NEW}/{source}") as data:
                (src / dest).write_bytes(data.read())


def run(root, version, content):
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
    mode = "upgrade" if version == NEW else "baseline"
    return subprocess.check_output(
        ["cargo", "run", "--offline", "--locked", "--quiet", "--", mode], cwd=root)


def main():
    for old in ["0.2.0", "0.3.0", "0.3.1"]:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            consumer(root)
            baseline = run(root, old, False)
            for enabled in [False, True]:
                if run(root, NEW, enabled) != baseline:
                    raise SystemExit(f"Metadata consumer output changed after {old}")
                print(f"{old} -> {NEW} metadata replay passed (content={enabled})")


if __name__ == "__main__":
    main()
