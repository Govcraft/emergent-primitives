"""Exercise real Emergent IPC with three local MCP peers and no external services."""

import base64
import hmac
import http.client
import json
import os
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path

MODES = ["poll", "push", "webhook"]
CALLBACK = "https://hooks.example.org/issues"


def post(port, key, delivery_id, payload):
    """Simulate the request forwarded by the operator's TLS proxy."""
    body = json.dumps(payload).encode()
    timestamp = str(int(time.time()))
    signed = f"{delivery_id}.{timestamp}.".encode() + body
    signature = base64.b64encode(hmac.digest(key, signed, "sha256")).decode()
    headers = {
        "content-type": "application/json",
        "webhook-id": delivery_id,
        "webhook-timestamp": timestamp,
        "webhook-signature": "v1," + signature,
        "x-mcp-subscription-id": "sub_1",
    }
    with closing(http.client.HTTPConnection("127.0.0.1", port, timeout=5)) as client:
        client.request("POST", "/issues", body, headers)
        response = client.getresponse()
        return response.status, response.read()


def send(**message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def answer(request_id, **fields):
    send(id=request_id, result={"resultType": "complete", **fields})


def notify(request_id, kind, **fields):
    fields["_meta"] = {"io.modelcontextprotocol/subscriptionId": request_id}
    send(method="notifications/events/" + kind, params=fields)


def peer(mode, root, port):
    """Serve one stdio client. Echo the stream id and sign the exact POST bytes."""
    event = {
        "name": "issue.opened",
        "eventId": "evt_" + mode,
        "timestamp": "2026-12-16T00:00:00Z",
        "data": {"number": 42, "topic": "untrusted.routing"},
    }
    for line in sys.stdin:
        request = json.loads(line)
        method = request["method"]
        params = request.get("params", {})
        request_id = request.get("id")

        if method == "server/discover":
            answer(
                request_id,
                supportedVersions=["2026-07-28"],
                ttlMs=0,
                cacheScope="private",
                capabilities={"extensions": {"io.modelcontextprotocol/events": {}}},
            )
        elif method == "events/list":
            answer(
                request_id,
                events=[
                    {
                        "name": event["name"],
                        "delivery": MODES,
                        "inputSchema": {"type": "object"},
                        "payloadSchema": {"type": "object"},
                    }
                ],
            )
        elif method == "events/poll":
            answer(
                request_id,
                events=[event, event],
                cursor="last",
                truncated=True,
                hasMore=False,
                nextPollMs=60000,
            )
        elif method == "events/stream":
            notify(
                request_id, "active", heartbeatMs=30000, cursor="first", truncated=True
            )
            notify(request_id, "event", **event, cursor="last")
            notify(
                request_id, "error", error={"code": -32603, "message": "private text"}
            )
        elif method == "events/subscribe":
            delivery = params["delivery"]
            assert delivery["url"] == CALLBACK
            key = base64.b64decode(delivery["secret"].removeprefix("whsec_"))
            verification = {"type": "verification", "challenge": "nonce"}
            code, raw = post(port, key, "msg_verify_1", verification)
            assert code == 200 and json.loads(raw) == {"challenge": "nonce"}
            expiry = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 300))
            answer(request_id, id="sub_1", refreshBefore=expiry, cursor="first")
            # The subscriber may still be reading the registration response.
            for _ in range(50):
                code, _ = post(port, key, "msg_gap_1", {"type": "gap", "cursor": "gap"})
                if code != 503:
                    break
                time.sleep(0.02)
            assert code == 204
            for _ in range(2):
                code, _ = post(port, key, "msg_1", {**event, "cursor": "last"})
                assert code == 204
            (root / "acknowledged").touch()
        elif method == "events/unsubscribe":
            assert params["delivery"] == {"url": CALLBACK}
            (root / "unsubscribed").touch()
            answer(request_id)
            return
        elif method == "notifications/cancelled":
            return
        else:
            raise ValueError(method)


def topology(root, port):
    executable = Path(os.environ.get("MCP_SOURCE", "target/debug/mcp-source")).resolve()
    config = f"""
[engine]
name = "mcpcheck"
socket_path = "{root}/test.sock"
api_port = 0
[event_store]
json_log_dir = "{root}/events"
sqlite_path = "{root}/test.db"
retention_days = 1
"""
    for mode in MODES:
        args = [
            "--event",
            "issue.opened",
            "--mode",
            mode,
            "--command",
            sys.executable,
            "--arg=" + str(Path(__file__).resolve()),
            "--arg=" + mode,
            "--arg=" + str(root),
            "--arg=" + str(port),
            "--cursor-file",
            str(root / mode),
        ]
        if mode == "webhook":
            args += ["--webhook-url", CALLBACK, "--webhook-listen", f"127.0.0.1:{port}"]
        config += f"""
[[sources]]
name = "issues_{mode}"
path = "{executable}"
args = {json.dumps(args)}
publishes = ["{mode}.event", "{mode}.gap", "{mode}.error"]
"""
    path = root / "emergent.toml"
    path.write_text(config)
    return path


def discover(root):
    """Check the operator's catalog command before the engine exists."""
    executable = Path(os.environ.get("MCP_SOURCE", "target/debug/mcp-source")).resolve()
    output = subprocess.check_output(
        [
            executable,
            "--list-events",
            "--command",
            sys.executable,
            "--arg=" + str(Path(__file__).resolve()),
            "--arg=catalog",
            "--arg=" + str(root),
            "--arg=0",
        ],
        cwd=root,
        timeout=10,
    )
    (entry,) = json.loads(output)["events"]
    assert entry["name"] == "issue.opened" and entry["delivery"] == MODES
    assert entry["inputSchema"]["type"] == entry["payloadSchema"]["type"] == "object"
    print("discovery passed")


def exercise(root):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        config = topology(root, listener.getsockname()[1])
    discover(root)
    env = dict(os.environ, HOME=str(root))
    for name in ("STATE_HOME", "DATA_HOME", "RUNTIME_DIR", "CONFIG_HOME"):
        env["XDG_" + name] = str(root)
    command = [env.get("EMERGENT_BIN", "emergent"), "--config", config]
    log = root / "engine.log"
    with log.open("w") as output:
        engine = subprocess.Popen(
            command + ["--log-stdout"],
            cwd=root,
            env=env,
            stdout=output,
            stderr=subprocess.STDOUT,
        )
        try:
            deadline = time.monotonic() + 15
            while engine.poll() is None and time.monotonic() < deadline:
                if (root / "acknowledged").exists() and all(
                    (root / mode).exists()
                    and json.loads((root / mode).read_text())["cursor"] == "last"
                    for mode in MODES
                ):
                    with sqlite3.connect(root / "test.db") as db:
                        if db.execute(
                            "SELECT 1 FROM events WHERE message_type='push.error'"
                        ).fetchone():
                            break
                time.sleep(0.05)
            else:
                raise RuntimeError(log.read_text())
        finally:
            engine.terminate()
            try:
                engine.wait(timeout=15)
            except subprocess.TimeoutExpired:
                engine.kill()
                engine.wait()
                raise

    assert (root / "unsubscribed").exists(), log.read_text()
    with sqlite3.connect(root / "test.db") as db:
        for mode in MODES:
            rows = db.execute(
                "SELECT message_type, payload_json FROM events WHERE source=? ORDER BY rowid",
                ("issues_" + mode,),
            ).fetchall()
            topics = [mode + ".gap", mode + ".event"]
            if mode == "push":
                topics.append("push.error")
            assert [topic for topic, _ in rows] == topics, rows
            assert json.loads(rows[1][1])["event_id"] == "evt_" + mode
            assert all("private text" not in body for _, body in rows)
            print(mode, "passed")


if __name__ == "__main__":
    if len(sys.argv) == 4:
        peer(sys.argv[1], Path(sys.argv[2]), int(sys.argv[3]))
    else:
        with tempfile.TemporaryDirectory(prefix="mcp-check-") as directory:
            exercise(Path(directory))
