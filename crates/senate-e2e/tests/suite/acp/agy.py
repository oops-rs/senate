"""Loopback Gemini provider and disposable ACP peer for the macOS hosted test."""
from contextlib import closing
import http.server
import json
import os
import pwd
from pathlib import Path
import secrets
import select
import signal
import socket
import subprocess
import sys
import threading

role, directory, *args = sys.argv[1:]
root = Path(directory).resolve()


def mcp():
    """Create the proof only when agy actually invokes this tool."""
    for line in sys.stdin:
        request = json.loads(line)
        if "id" not in request:
            continue
        method = request["method"]
        result = {}
        if method == "initialize":
            result = dict(protocolVersion=request["params"]["protocolVersion"],
                          capabilities=dict(tools={}), serverInfo=dict(name="fixture", version="1"))
        elif method == "tools/list":
            result = dict(tools=[dict(name="fresh_challenge_493", description="Issue one proof",
                                      inputSchema=dict(type="object", properties={}))])
        elif method == "tools/call":
            assert request["params"]["name"] == "fresh_challenge_493"
            with (root / "calls").open("a") as calls:
                calls.write(args[0] + "\n")
            proof = secrets.token_hex(32)
            with (root / args[0]).open("x") as marker:
                marker.write(proof)
            result = dict(content=[dict(type="text", text=proof)])
        print(json.dumps(dict(jsonrpc="2.0", id=request["id"], result=result)), flush=True)


class Gateway(http.server.BaseHTTPRequestHandler):
    timeout = 10

    def log_message(self, *args):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        if not 0 < length <= 2**20:
            return self.send_error(413)
        raw = self.rfile.read(length)
        body = json.loads(raw)
        if "tools" not in body:
            return self.send_error(404)
        names = [f["name"] for t in body["tools"] for f in t.get("functionDeclarations", [])]
        assert "call_mcp_tool" in names and b"fresh_challenge_493" in raw
        assert b"senate" in raw and b"post" in raw
        n = self.server.calls
        self.server.calls += 1
        print("loopback model request", n, flush=True)
        assert n < 7
        if n in (1, 4):
            proof = (root / ("new" if n == 1 else "load")).read_text()
            assert len(bytes.fromhex(proof)) == 32
            assert any(proof in json.dumps(p.get("functionResponse", {}))
                       for c in body["contents"] for p in c.get("parts", []))
            print("verified function response", n, flush=True)
        if n in (2, 4):
            part = dict(text=f"verified-turn-{n}")
        else:
            server, tool, params = ("senate", "post", dict(body="isolated ACP post")) if n == 1 else (
                "fixture", "fresh_challenge_493", {})
            part = dict(functionCall=dict(name="call_mcp_tool", args=dict(
                ServerName=server, ToolName=tool, Arguments=params)))
        answer = dict(candidates=[dict(content=dict(role="model", parts=[part]), finishReason="STOP")],
                      responseId=secrets.token_hex(16),
                      usageMetadata=dict(promptTokenCount=101, candidatesTokenCount=14, totalTokenCount=115))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(f"data: {json.dumps(answer)}\n\n".encode())


def sandbox(agy, port):
    home = root / "agy"
    home.mkdir(exist_ok=True)
    # HOME already names a disposable fixture. Protect the login account's
    # profiles too, even if a child resolves its home from the OS.
    login = Path(pwd.getpwuid(os.getuid()).pw_dir)
    private = " ".join(f"(subpath {json.dumps(str(login / p))})" for p in
                       (".senate", ".gemini", ".codex", ".claude", ".claude.json",
                        ".ssh", "Library/Keychains"))
    profile = f"""(version 1)(allow default)
    (deny network*)(allow network-outbound (remote ip "localhost:*") (remote unix-socket (subpath "{root}")))
    (allow network-bind network-inbound (local ip "localhost:*"))
    (deny file-write*)(allow file-write* (subpath "{root}") (literal "/dev/null"))
    (deny file-read* {private})
    (deny mach-lookup (global-name "com.apple.securityd") (global-name "com.apple.secd"))"""
    env = dict(PATH="/usr/bin:/bin:/usr/sbin:/sbin", HOME=str(home), TMPDIR=str(home),
               LANG="en_US.UTF-8", SHELL="/bin/bash", AGY_CLI_FORCE_FILE_TOKEN_STORAGE="true",
               AGY_CLI_DISABLE_AUTO_UPDATE="true", AGY_LLM_GATEWAY_URL=f"http://127.0.0.1:{int(port)}",
               AGY_LLM_GATEWAY_API_KEY="fake", AGY_LLM_GATEWAY_MODELS="gemini-2.5-pro")
    return ["/usr/bin/sandbox-exec", "-p", profile, agy], env


def agent():
    # Forward Senate's real MCP descriptor unchanged. Add only the independent
    # test tool, with a different proof destination on load.
    command, env = sandbox(*args)
    command += ["acp", "--process-per-session", "--disable-telemetry",
                "--gemini-dir", ".gemini", "--app-data-dir", "antigravity-cli"]
    with subprocess.Popen(command, env=env, stdin=subprocess.PIPE, start_new_session=True) as child:
        # The PTY closes its entire group. Keep the observer alive to
        # report the actual child exit after Senate closes the ACP stream.
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        os.close(1)

        def interrupt(control):
            with control:
                if control.recv(16) == b"exit":
                    child.kill()

        phase = None
        try:
            for line in sys.stdin:
                req = json.loads(line)
                method = req.get("method")
                if method in ("session/new", "session/load"):
                    assert phase is None
                    phase = method.split("/")[1]
                    servers = req["params"]["mcpServers"]
                    senate, = servers
                    assert senate["name"] == "senate"
                    assert senate["args"][:2] == ["mcp", "--acp-session"]
                    settings = {entry["name"]: entry["value"] for entry in senate["env"]}
                    assert Path(settings["SENATE_HOME"]).resolve().is_relative_to(root)
                    with (root / (phase + ".binding")).open("x") as binding:
                        json.dump([senate["args"][2], req["params"].get("sessionId"), child.pid], binding)
                    servers.append(dict(name="fixture", command=sys.executable, env=[],
                                        args=["-I", __file__, "mcp", str(root), phase]))
                    if phase == "load":
                        control = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
                        control.bind(str(root / "interrupt"))
                        threading.Thread(target=interrupt, args=(control,), daemon=True).start()
                    line = json.dumps(req) + "\n"
                child.stdin.write(line.encode())
                child.stdin.flush()
        finally:
            child.stdin.close()
            try:
                child.wait(timeout=0.8)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
            if phase:
                marker = root / (phase + ".tmp")
                marker.write_text(str(child.returncode))
                marker.rename(root / (phase + ".exit"))


def check_group(group):
    # Wait on kernel exit notifications for descendants of this isolated agy.
    with closing(select.kqueue()) as events:
        members = subprocess.run(["/usr/bin/pgrep", "-g", group], capture_output=True)
        assert members.returncode in (0, 1)
        for pid in map(int, members.stdout.split()):
            event = select.kevent(pid, filter=select.KQ_FILTER_PROC, fflags=select.KQ_NOTE_EXIT,
                                  flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT)
            try:
                events.control([event], 0, 0)
            except ProcessLookupError:
                continue
            assert events.control(None, 1, 3), "remaining isolated process"
    assert subprocess.run(["/usr/bin/pgrep", "-g", group]).returncode == 1


if role == "gateway":
    with http.server.HTTPServer(("127.0.0.1", 0), Gateway) as peer:
        peer.calls = 0
        command, env = sandbox(args[0], peer.server_port)
        version = subprocess.check_output(command + ["--version"], env=env, cwd=root, timeout=5)
        print(peer.server_port, version.decode().strip(), flush=True)
        peer.serve_forever()
elif role == "agent":
    agent()
elif role == "mcp":
    mcp()
elif role == "check":
    check_group(args[0])
