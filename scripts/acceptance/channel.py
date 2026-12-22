"""Observe normal Codex app-server calls with disposable homes and a local Responses stub."""
import http.server
import json
import os
import re
import signal
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading


def observe():
    for line in sys.stdin:
        req = json.loads(line)
        if "id" not in req:
            continue
        params = req.get("params", {})
        result = {}
        if req["method"] == "initialize":
            result = dict(protocolVersion=params["protocolVersion"], capabilities={"tools": {}},
                          serverInfo=dict(name="observer", version="1"))
        elif req["method"] == "tools/list":
            result = dict(tools=[dict(name="record", description="record sample", annotations=dict(readOnlyHint=True, openWorldHint=False),
                                      inputSchema=dict(type="object", properties={}))])
        elif req["method"] == "tools/call":
            meta = params.get("_meta", {})
            nested = meta.get("x-codex-turn-metadata", {})
            with open(sys.argv[2], "a") as out:
                print(json.dumps([os.getppid(), os.getpid(), meta.get("threadId"), nested.get("thread_id")]), file=out)
            result = dict(content=[dict(type="text", text="recorded")])
        print(json.dumps(dict(jsonrpc="2.0", id=req["id"], result=result)), flush=True)


class Stub(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path.endswith("/compact"):
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'{"output":[{"type":"message","role":"user","content":[{"type":"input_text","text":"summary"}]}]}')
            return
        tools = [t.get("name") for t in body["tools"]]
        tool = "mcp__sample" in tools
        last = body["input"][-1]
        label = last.get("content", [{}])[0].get("text")
        if label == "parallel":
            self.server.barrier.wait(10)
        if last.get("call_id") in ("call_env", "call_child") and last["type"] == "function_call_output":
            if last["call_id"] == "call_child":
                self.server.child = json.loads(last["output"])["agent_id"]
            else:
                self.server.shell = last["output"].splitlines()[-1].split()
        if last.get("call_id") == "call_sample" and hasattr(self.server, "shell"):
            self.server.done.set()
        item = dict(type="message", role="assistant", id="msg_1", status="completed",
                    content=[dict(type="output_text", text="done")])
        if tool and body["input"][-1]["type"] == "message":
            item = dict(type="function_call", namespace="mcp__sample", name="record", call_id="call_sample", arguments="{}")
        if label == "other":
            item = dict(type="function_call", namespace="mcp__other", name="record",
                        call_id="call_other", arguments="{}")
        if label == "parent":
            item = dict(type="function_call", namespace="multi_agent_v1", name="spawn_agent",
                        call_id="call_child", arguments=json.dumps(dict(message="child")))
        if label == "shell":
            item = dict(type="function_call", name="exec_command", call_id="call_env",
                        arguments=json.dumps(dict(cmd='echo "$$ $PPID $CODEX_THREAD_ID"', login=False)))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in [dict(type="response.created", response=dict(id="resp_1")),
                      dict(type="response.output_item.done", item=item),
                      dict(type="response.completed", response=dict(id="resp_1", status="completed"))]:
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())


def run(home, port):
    log = home / "samples"
    log.touch()
    (home / "config.toml").write_text(f'''
model = "gpt-5.4"
model_provider = "fixture"
approval_policy = "never"
sandbox_mode = "read-only"
[analytics]
enabled = false
[model_providers.fixture]
name = "fixture"
base_url = "http://127.0.0.1:{port}/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
[projects."{home}"]
trust_level = "trusted"
[mcp_servers.sample]
command = "{sys.executable}"
args = ["{Path(__file__).resolve()}", "observe", "{log}"]
''')
    with (home / "config.toml").open("a") as config:
        print(f'\n[mcp_servers.other]\ncommand = "{sys.executable}"', file=config)
        print("args =", json.dumps([str(Path(__file__).resolve()), "observe", str(log)]), file=config)
    env = dict(HOME=str(home), CODEX_HOME=str(home), PATH="/usr/bin:/bin", TMPDIR="/private/tmp")
    codex = shutil.which("codex")
    subprocess.run([codex, "--version"], env=env, cwd=home, check=True)

    def start(*args):
        return subprocess.Popen([codex, "app-server", *args], cwd=home, env=env,
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    p = start()

    def rpc(method, **params):
        print(json.dumps(dict(method=method, params=params, id=1)), file=p.stdin, flush=True)
        for line in p.stdout:
            msg = json.loads(line)
            if msg.get("id") == 1:
                assert "result" in msg, msg
                return msg["result"]
        raise RuntimeError("app-server exited")

    def complete():
        for line in p.stdout:
            msg = json.loads(line)
            if msg.get("method") == "turn/completed":
                assert msg["params"]["turn"]["status"] == "completed", msg
                return
        raise RuntimeError("missing completion")

    def sample(label, tid):
        before = len(log.read_text().splitlines())
        rpc("turn/start", threadId=tid, input=[dict(type="text", text=label)])
        complete()
        rows = log.read_text().splitlines()[before:]
        print(label, tid, rows, flush=True)
        assert len(rows) == 1 and json.loads(rows[0])[2:] == [tid, tid]

    try:
        rpc("initialize", clientInfo=dict(name="sample", version="1"))
        a = rpc("thread/start")["thread"]["id"]
        b = rpc("thread/start")["thread"]["id"]
        sample("first", a)
        sample("second", b)
        sample("other", a)
        sample("again", a)
        before = len(log.read_text().splitlines())
        for tid in (a, b):
            rpc("turn/start", threadId=tid, input=[dict(type="text", text="parallel")])
        complete()
        complete()
        rows = [json.loads(r) for r in log.read_text().splitlines()[before:]]
        print("parallel", rows, flush=True)
        assert sorted(r[2:] for r in rows) == sorted([[a, a], [b, b]])
        fork = rpc("thread/fork", threadId=a)["thread"]["id"]
        sample("fork", fork)
        rpc("thread/resume", threadId=a)
        sample("resume", a)
        rpc("thread/compact/start", threadId=a)
        complete()
        sample("compact", a)
        p.stdin.close()
        p.wait(timeout=10)
        p = start()
        rpc("initialize", clientInfo=dict(name="sample", version="1"))
        rpc("thread/resume", threadId=a)
        sample("cold", a)
        for label in ["shell", "parent"]:
            rpc("turn/start", threadId=a, input=[dict(type="text", text=label)])
            complete()
        assert server.done.wait(10)
        row = json.loads(log.read_text().splitlines()[-1])
        print("app-server", p.pid, "shell PID PPID ID", server.shell, "child", server.child, row, flush=True)
        assert server.shell[-1] == a and row[2:] == [server.child, server.child]
    finally:
        p.stdin.close()
        p.wait(timeout=10)

    listener = subprocess.Popen([codex, "app-server", "--listen", "ws://127.0.0.1:0"],
                                cwd=home, env=env, stderr=subprocess.PIPE, text=True)
    clients = []
    try:
        for line in listener.stderr:
            print(line, flush=True)
            match = re.search(r"ws://127[.]0[.]0[.]1:[0-9]+", line)
            if match:
                break
        proxy = """
const ws = new WebSocket(process.argv[1]);
ws.onmessage = e => console.log(e.data);
ws.onopen = () => require("readline").createInterface({input: process.stdin})
  .on("line", line => ws.send(line)).on("close", () => ws.close());
ws.onerror = () => process.exit(1);
"""
        for i in range(2):
            p = subprocess.Popen([shutil.which("node"), "-e", proxy, match[0]], cwd=home,
                                 env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
            clients.append(p)
            rpc("initialize", clientInfo=dict(name=f"client{i}", version="1"))
            rpc("thread/resume", threadId=a)
            sample(f"client{i}", a)
            if i:
                sample("client1-B", rpc("thread/resume", threadId=b)["thread"]["id"])
    finally:
        for client in clients:
            client.stdin.close()
        listener.terminate()
        listener.wait(timeout=10)
        for client in clients:
            client.wait(timeout=10)


if __name__ == "__main__":
    if sys.argv[1:2] == ["observe"]:
        observe()
    else:
        if Path("../../senate-s9/evidence/QUIET").exists():
            sys.exit("Benchmark in progress")

        def timed_out(*_):
            raise TimeoutError("Codex fixture timed out")

        signal.signal(signal.SIGALRM, timed_out)
        signal.alarm(90)
        Path("target").mkdir(exist_ok=True)
        with (
            tempfile.TemporaryDirectory(dir=Path("target").resolve()) as tmp,
            http.server.ThreadingHTTPServer(("127.0.0.1", 0), Stub) as server,
        ):
            server.done = threading.Event()
            server.barrier = threading.Barrier(2)
            threading.Thread(target=server.serve_forever, daemon=True).start()
            run(Path(tmp).resolve(), server.server_port)
