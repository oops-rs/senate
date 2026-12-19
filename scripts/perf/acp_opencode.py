#!/usr/bin/env python3
"""Run a disposable Senate + OpenCode ACP round trip with an offline chat fixture."""

import argparse
import errno
import json
import os
import pty
import re
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import select
import subprocess
import tempfile
import termios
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
        # OpenCode also asks for a title without offering any tools.
        messages = body["messages"]
        if (body.get("tools") and "fixture tool" in str(messages[-1]["content"])
                and not any(m["role"] == "tool" for m in messages)):
            tool = {"index": 0, "id": "call_fixture", "type": "function",
                    "function": {"name": "bash", "arguments": json.dumps(
                        {"command": "printf senate-fixture", "description": "Test fixture"})}}
            for delta, stop in [({"role": "assistant", "tool_calls": [tool]}, None), ({}, "tool_calls")]:
                self.chunk(delta, stop)
            self.wfile.write(b"data: [DONE]\n\n")
            return
        for part in self.server.parts + [""]:
            self.chunk({"content": part}, None if part else "stop")
        self.wfile.write(b"data: [DONE]\n\n")

    def chunk(self, delta, stop):
        event = {"id": "chatcmpl-fixture", "model": "demo", "created": 1,
                 "object": "chat.completion.chunk",
                 "choices": [{"index": 0, "delta": delta, "finish_reason": stop}]}
        if stop:
            event["usage"] = {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
        self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())


def idle_client(pid, reader, seconds):
    """Sample only Senate's client, excluding the harness and daemon."""
    def switches():
        tasks = Path(f"/proc/{pid}/task")
        if tasks.exists():
            return sum(bench.context_switches(int(t.name)) or 0 for t in tasks.iterdir())
        return bench.context_switches(pid) or 0

    before, cpu = switches(), bench.cpu_seconds(pid)
    volume = 0
    end = time.monotonic() + seconds
    while time.monotonic() < end and select.select([reader], [], [], max(0, end - time.monotonic()))[0]:
        data = os.read(reader, 65536)
        if not data:
            raise RuntimeError("client closed during idle measurement")
        volume += len(data)
    used = bench.cpu_seconds(pid) - cpu
    print(f"idle={seconds}s cpu={used:.3f}s switches={switches() - before} "
          f"rss={bench.rss_mb(pid):.2f}MiB bytes={volume}")


def run(fx, binary, server, terminal, refuse_tool, idle):
    fx.home.mkdir()
    fx.work.mkdir()
    fx.senate_home.mkdir(mode=0o700)
    (fx.senate_home / "senate.toml").write_text(
        f'person="bench"\nlocale="en"\n[local]\nlisten="127.0.0.1:{bench.free_port()}"\n'
        '[notify]\ndesktop=false\n')
    config = {"enabled_providers": ["loop"], "model": "loop/demo", "small_model": "loop/demo",
              "provider": {"loop": {"name": "Loop", "npm": "@ai-sdk/openai-compatible",
                                    "options": {"baseURL": f"http://127.0.0.1:{server.server_port}/v1", "apiKey": "fixture"},
                                    "models": {"demo": {"name": "Demo"}}}}}
    if refuse_tool:
        config["permission"] = {"bash": "ask"}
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
                original_mode = termios.tcgetattr(slave)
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

            def until(marker, start=0):
                nonlocal output
                deadline = time.monotonic() + 30
                while output.find(marker.encode(), start) < 0:
                    if not select.select([reader], [], [], max(0, deadline - time.monotonic()))[0]:
                        raise RuntimeError(f"timeout waiting for {marker!r}")
                    data = os.read(reader, 65536)
                    if not data:
                        raise RuntimeError(f"client ended waiting for {marker!r}")
                    print(repr(data) if terminal else data.decode(errors="replace"), flush=True)
                    output += data

            try:
                until("senate acp")
                if terminal:
                    assert output.count(b"\x1b[>1u") == 1
                if resume:
                    assert b"resumed" in output
                output = b""
                send("/config")
                until("model = loop/demo")
                send("/config mode plan")
                output = b""
                start = time.monotonic()
                send("second prompt" if resume else "first prompt")
                until("Fixture response 你好")
                first = time.monotonic() - start
                until("Done in")
                if terminal:
                    # A PTY can split the final status and cursor placement
                    # after the Done line. Account for that frame before idle.
                    until("\x1b[2C", output.index(b"Done in"))
                elapsed = time.monotonic() - start
                print(f"resume={resume} first={first:.4f}s end={elapsed:.4f}s bytes={len(output)}")
                if idle > 0:
                    idle_client(child.pid, reader, idle)
                if resume and refuse_tool:
                    output = b""
                    send("request the fixture tool")
                    until("Esc deny" if terminal else "Answer with a number.")
                    assert b"printf senate-fixture" in output
                    deny = re.search(rb"([1-9])\. reject once", output)
                    assert deny, output
                    os.write(writer, deny.group(1) + (b"" if terminal else b"\n"))
                    until("Done in")
                    assert "✗ Reject".encode() in output
                send("/quit")
                if terminal:
                    until("\x1b[?2004l")
                assert child.wait(timeout=10) == 0
                if terminal:
                    # The supervisor may write after the UI task exits.
                    while select.select([reader], [], [], 0)[0]:
                        try:
                            data = os.read(reader, 65536)
                        except OSError as exc:
                            if exc.errno != errno.EIO:
                                raise
                            break
                        if not data:
                            break
                        output += data
                    assert output.count(b"\x1b[<u") == 1
                    assert output.count(b"\x1b[?2004l") == 1
                    assert termios.tcgetattr(reader) == original_mode
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()
                if terminal:
                    os.close(reader)
        records = [json.loads(line) for line in (fx.senate_home / "acp/fixture.jsonl").read_text().splitlines()]
        assert [r["text"] for r in records if r["type"] == "assistant"] == ["".join(server.parts)] * 2
        prompts = [r for r in records if r["type"] == "user"]
        assert len(prompts) == 2 + int(refuse_tool)
        assert prompts[0]["text"].endswith("first prompt") and prompts[1]["text"].endswith("second prompt")
        if refuse_tool:
            assert [r["call"]["status"] for r in records if r["type"] == "tool_result"] == ["failed"]
    finally:
        daemon.terminate()
        daemon.wait(timeout=15)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("opencode", type=Path)
    parser.add_argument("--terminal", action="store_true", help="exercise the interactive PTY frontend")
    parser.add_argument("--refuse-tool", action="store_true", help="also refuse one synthetic shell tool")
    parser.add_argument("--stream-code", action="store_true", help="stream 96 different lines of Rust")
    parser.add_argument("--idle", type=float, default=0, help="measure idle client for this many seconds per turn")
    parser.add_argument("--bin", type=Path, default=Path("target/debug"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir="/tmp") as root, ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        server.parts = ["Fixture ", "response 你好"]
        if args.stream_code:
            server.parts += ["\n\n```rust\n"] + [f"let value_{i} = {i}; // 测试\n" for i in range(96)] + ["```"]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(bench.Fixture(Path(root), args.bin.resolve()), args.opencode.resolve(), server,
                args.terminal, args.refuse_tool, args.idle)
        finally:
            server.shutdown()
