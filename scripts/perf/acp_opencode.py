#!/usr/bin/env python3
"""Run a disposable Senate + OpenCode ACP round trip with an offline chat fixture."""

import argparse
import json
import os
import pty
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


def run(fx, binary, port, terminal):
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
               OPENCODE_CONFIG_CONTENT=json.dumps(config), TERM="xterm-256color", NO_COLOR="1")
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
            if terminal:
                reader, slave = pty.openpty()
                bench.window(reader, 24, 100)
                child = subprocess.Popen(args, env=env, cwd=fx.work, stdin=slave, stdout=slave)
                os.close(slave)
                writer = reader
            else:
                child = subprocess.Popen(args, env=env, cwd=fx.work, stdin=subprocess.PIPE,
                                         stdout=subprocess.PIPE)
                reader, writer = child.stdout.fileno(), child.stdin.fileno()

            def send(line):
                os.write(writer, line.encode() + (b"\r" if terminal else b"\n"))

            output = b""

            def until(marker):
                nonlocal output
                deadline = time.monotonic() + 30
                while marker.encode() not in output:
                    if not select.select([reader], [], [], max(0, deadline - time.monotonic()))[0]:
                        raise RuntimeError(f"timeout waiting for {marker!r}")
                    data = os.read(reader, 65536)
                    if not data:
                        raise RuntimeError(f"client ended waiting for {marker!r}")
                    print(repr(data) if terminal else data.decode(errors="replace"), flush=True)
                    output += data

            try:
                until("senate acp")
                if resume:
                    assert "resumed" in output.decode()
                output = b""
                send("/config")
                until("model = loop/demo")
                send("/config mode plan")
                output = b""
                send("second prompt" if resume else "first prompt")
                until("Done in")
                assert "Fixture response 你好" in output.decode()
                send("/quit")
                assert child.wait(timeout=10) == 0
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()
                if terminal:
                    os.close(reader)
        records = [json.loads(line) for line in (fx.senate_home / "acp/fixture.jsonl").read_text().splitlines()]
        assert [r["text"] for r in records if r["type"] == "assistant"] == ["Fixture response 你好"] * 2
        assert sum(r["type"] == "user" for r in records) == 2
    finally:
        daemon.terminate()
        daemon.wait(timeout=15)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("opencode", type=Path)
    parser.add_argument("--terminal", action="store_true", help="exercise the interactive PTY frontend")
    parser.add_argument("--bin", type=Path, default=Path("target/debug"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir="/tmp") as root, ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(bench.Fixture(Path(root), args.bin.resolve()), args.opencode.resolve(), server.server_port, args.terminal)
        finally:
            server.shutdown()
