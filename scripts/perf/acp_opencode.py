#!/usr/bin/env python3
"""Run a disposable Senate + OpenCode ACP round trip with an offline chat fixture."""

import argparse
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import select
import subprocess
import tempfile
import threading
import time

import bench


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert body["model"] == "demo"
        text = "Fixture response 你好"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream" if body.get("stream") else "application/json")
        self.end_headers()
        if not body.get("stream"):
            self.wfile.write(json.dumps({"choices": [{"index": 0, "message": {"role": "assistant", "content": text},
                                                       "finish_reason": "stop"}]}).encode())
            return
        for part in ["Fixture ", "response 你好", ""]:
            event = {"id": "chatcmpl-fixture", "model": "demo", "created": 1,
                     "object": "chat.completion.chunk",
                     "choices": [{"index": 0, "delta": {"content": part},
                                  "finish_reason": None if part else "stop"}]}
            if not part:
                event["usage"] = {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
            self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")


def run(fx, binary, port):
    fx.home.mkdir()
    fx.work.mkdir()
    fx.senate_home.mkdir(mode=0o700)
    (fx.senate_home / "senate.toml").write_text(
        f'person="bench"\nlocale="en"\n[local]\nlisten="127.0.0.1:{bench.free_port()}"\n'
        '[notify]\ndesktop=false\n')
    config = {"enabled_providers": ["loop"], "model": "loop/demo", "small_model": "loop/demo",
              "provider": {"loop": {"name": "Loop", "npm": "@ai-sdk/openai-compatible",
                                    "options": {"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "fixture"},
                                    "models": {"demo": {"name": "Demo"}}}}}
    env = dict(PATH=os.environ["PATH"], HOME=str(fx.home), SENATE_HOME=str(fx.senate_home),
               SENATE_CONFINE_TO=str(fx.root), SENATE_TEST_OWNER=str(os.getpid()),
               OPENCODE_DISABLE_MODELS_FETCH="true", OPENCODE_DISABLE_AUTOUPDATE="true",
               OPENCODE_DISABLE_DEFAULT_PLUGINS="true", OPENCODE_DISABLE_LSP_DOWNLOAD="true",
               OPENCODE_CONFIG_CONTENT=json.dumps(config))
    daemon = subprocess.Popen([fx.senated, "--machine"], cwd=fx.root, env=env,
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + 20
        while not bench.listening(fx.senate_home / "bridge.sock"):
            if daemon.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("daemon failed to start")
            time.sleep(0.01)
        for resume in [False, True]:
            args = [fx.senate, "session", "acp", "--session", "acp:fixture", "--permission-mode", "ask"]
            if resume:
                args += ["--require-resume"]
            args += ["--", binary, "acp", "--pure"]
            child = subprocess.Popen(args, env=env, cwd=fx.work, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE)
            output = b""

            def until(marker):
                nonlocal output
                deadline = time.monotonic() + 30
                while marker.encode() not in output:
                    if not select.select([child.stdout], [], [], max(0, deadline - time.monotonic()))[0]:
                        raise RuntimeError(f"timeout waiting for {marker!r}")
                    data = os.read(child.stdout.fileno(), 65536)
                    if not data:
                        raise RuntimeError(f"client ended waiting for {marker!r}")
                    print(data.decode(errors="replace"), end="", flush=True)
                    output += data

            try:
                until("senate acp")
                if resume:
                    assert "resumed" in output.decode()
                child.stdin.write(b"/config\n/config mode plan\n")
                child.stdin.flush()
                until("loop/demo")
                output = b""
                child.stdin.write(b"second prompt\n" if resume else b"first prompt\n")
                child.stdin.flush()
                until("Done in")
                assert "Fixture response 你好" in output.decode()
                child.stdin.write(b"/quit\n")
                child.stdin.flush()
                assert child.wait(timeout=10) == 0
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()
        records = [json.loads(line) for line in (fx.senate_home / "acp/fixture.jsonl").read_text().splitlines()]
        assert [r["text"] for r in records if r["type"] == "assistant"] == ["Fixture response 你好"] * 2
        assert sum(r["type"] == "user" for r in records) == 2
    finally:
        daemon.terminate()
        daemon.wait(timeout=15)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("opencode", type=Path)
    parser.add_argument("--bin", type=Path, default=Path("target/debug"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir="/tmp") as root, ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(bench.Fixture(Path(root), args.bin.resolve()), args.opencode.resolve(), server.server_port)
        finally:
            server.shutdown()
