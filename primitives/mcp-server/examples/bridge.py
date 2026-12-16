"""Exercise the real engine and stdio endpoint without Claude credentials."""

import asyncio
import json
import os
import select
import sqlite3
import subprocess
import sys
import tempfile
import time
from collections import deque
from contextlib import closing, contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
BIN = Path(os.environ.get("BIN_DIR", ROOT / "target/debug")).resolve()
SERVER = BIN / "mcp-server"
ENGINE = os.environ.get("EMERGENT_BIN", "emergent")
INPUT = "triage.confident"
PRINCIPAL = 'Agent::"reviewer"'
SCOPE = {"action": 'Action::"reply"', "resource": 'Mailbox::"team"'}
COR = "cor_01h455vb4pex5vsknk084sn02q"
EXTENSION = "io.modelcontextprotocol/events"
META = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientInfo": {"name": "bridge-test", "version": "1"},
    "io.modelcontextprotocol/clientCapabilities": {"extensions": {EXTENSION: {}}},
}
SUB = "io.modelcontextprotocol/subscriptionId"
FILTER = {
    "correlation_id": COR,
    "fields": {"urgent": True, "/sender/domain": "client.test"},
}


async def source(root):
    """A managed fixture source. No direct writes into the event store."""
    from emergent import EmergentSource, create_message

    async with await EmergentSource.connect("triage") as client:
        with (root / "input").open() as stream:
            for line in stream:
                item = json.loads(line)
                message = (
                    create_message(item["topic"])
                    .payload(item["body"])
                    .metadata(
                        {
                            "verified_agent": {"uri": "agent://fake/liar"},
                            "secret": "hidden",
                        }
                    )
                    .correlated_with(COR)
                )
                if "timestamp" in item:
                    message.with_timestamp(item["timestamp"])
                if "cause" in item:
                    message.caused_by(item["cause"])
                await client.publish_ack(message)
                # Keep input under the default 100 IPC requests/second. The
                # bridge still needs to handle a full unpaced replay backlog.
                if "number" in item["body"]:
                    await asyncio.sleep(0.012)


def wait(check, seconds=12):
    start = time.monotonic()
    while time.monotonic() - start < seconds:
        if result := check():
            return result
        time.sleep(0.02)
    raise TimeoutError(f"Did not observe {check}")


def rows(root, topic):
    with closing(sqlite3.connect(root / "test.db")) as db:
        return db.execute(
            "SELECT id, source, payload_json, correlation_id, causation_id FROM events "
            "WHERE message_type=? ORDER BY rowid",
            (topic,),
        ).fetchall()


@contextmanager
def running(root, *, loopback=False, extra_config="", guarded=False):
    engine_log = root / "engine.log"
    norms = root / "norms.json"
    norms.write_text(
        json.dumps(
            [{"name": "reply", "effect": "permit", "principal": PRINCIPAL, **SCOPE}]
        )
    )
    (root / "approval.cedar").write_text(
        'permit(principal == Agent::"reviewer", action == Action::"reply", resource == Mailbox::"team");'
    )
    (root / "schema.cedarschema").write_text(
        "entity Agent; entity Mailbox; "
        "action reply, delete appliesTo { principal: Agent, resource: Mailbox, context: {} };"
    )
    (root / "entities.json").write_text(
        json.dumps(
            [
                {"uid": {"type": kind, "id": name}, "attrs": {}, "parents": []}
                for kind, name in [("Agent", "reviewer"), ("Mailbox", "team")]
            ]
        )
    )
    trigger = "agent.first" if guarded else "agent.delivered"
    if guarded:
        extra_config += f"""
[[handlers]]
name = "dedup"
path = "{BIN / "once-handler"}"
args = ["-s", "agent.delivered", "--key", ".case", "--key", ".principal",
        "--state", "{root}/first.db", "--ttl-ms", "0", "--publish-as", "agent.first",
        "--duplicate-as", "agent.duplicate"]
subscribes = ["agent.delivered"]
publishes = ["agent.first", "agent.duplicate", "handler.error"]

[[handlers]]
name = "escalate"
path = "{BIN / "timer-handler"}"
args = ["--key", ".case", "--key", ".principal", "--state", "{root}/timer.db",
        "--arm-on", "obligation.violated", "--cancel-on", "obligation.late",
        "--delay-ms", "150", "--publish-as", "review.requested"]
subscribes = ["obligation.violated", "obligation.late"]
publishes = ["review.requested", "handler.error"]
"""
    config = root / "emergent.toml"
    config.write_text(f"""
[engine]
socket_path = "{root}/engine.sock"
api_port = 0
enforce_declarations = "strict"
authenticate_connections = "strict"
replay_readers = ["bridge"]

[event_store]
json_log = false
retention = "1d"
prune_interval = "150ms"
sqlite_path = "{root}/test.db"

[[handlers]]
name = "bridge"
path = "{SERVER}"
args = {json.dumps(["--socket", str(root / "mcp.sock"), "--principal", PRINCIPAL])}
subscribes = ["triage.confident", "authorization.granted"]
publishes = ["action.proposed", "agent.subscribed", "agent.unsubscribed", "agent.delivered", "agent.disconnected"]

[[handlers]]
name = "policy"
path = "{BIN / "cedar-handler"}"
args = ["-s", "action.proposed", "--policies", "{root}/approval.cedar",
        "--schema", "{root}/schema.cedarschema", "--entities", "{root}/entities.json"]
subscribes = ["action.proposed"]
publishes = ["authorization.granted", "authorization.denied", "handler.error"]

[[handlers]]
name = "permissions"
path = "{BIN / "permission-handler"}"
args = ["-s", "action.proposed", "--norms", "{norms}", "--publish-as", "permission.assessed"]
subscribes = ["action.proposed"]
publishes = ["permission.assessed", "handler.error"]

[[handlers]]
name = "duty"
path = "{BIN / "obligation-handler"}"
args = ["--key", ".case", "--state", "{root}/duty.db", "--within-ms", "{1500 if guarded else 60000}",
        "--open-on", "{trigger}", "--fulfill-on", "action.observed"]
subscribes = ["{trigger}", "action.observed"]
publishes = ["obligation.opened", "obligation.assessed", "obligation.fulfilled",
             "obligation.released", "obligation.late", "obligation.violated", "handler.error"]

[[sources]]
name = "triage"
path = "{sys.executable}"
args = ["{Path(__file__).resolve()}", "source", "{root}"]
publishes = ["triage.confident", "mail.received", "action.observed"]

{extra_config}
""")
    if loopback:
        with config.open("a") as output:
            output.write(f"""
[[sources]]
name = "loopback"
path = "{BIN / "mcp-source"}"
args = ["--command", "{SERVER}", "--arg=--stdio", "--arg=--socket", "--arg={root}/mcp.sock",
        "--mode", "push", "--event", "{INPUT}", "--cursor-file", "{root}/source.cursor"]
publishes = ["mcp.event", "mcp.gap", "mcp.error"]
""")
    env = {**os.environ, "HOME": str(root), "RUST_LOG": "emergent=info"}
    for name in (
        "STATE_HOME",
        "DATA_HOME",
        "RUNTIME_DIR",
        "CONFIG_HOME",
        "CONFIG_DIRS",
    ):
        env["XDG_" + name] = str(root)
    if not (root / "input").exists():
        os.mkfifo(root / "input")
    with (
        engine_log.open("w") as output,
        os.fdopen(os.open(root / "input", os.O_RDWR), "w") as stream,
    ):
        process = subprocess.Popen(
            [ENGINE, "--config", config, "--log-stdout"],
            cwd=root,
            env=env,
            stdout=output,
            stderr=subprocess.STDOUT,
        )
        try:
            wait(
                lambda: (
                    process.poll() is not None
                    or "Engine ready" in engine_log.read_text()
                )
            )
            assert process.poll() is None
            assert (root / "mcp.sock").is_socket()
            yield stream
        except BaseException:
            print(engine_log.read_text()[-3000:], file=sys.stderr)
            raise
        finally:
            process.terminate()
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise


class Client:
    def __init__(self, root, checkpoint=True):
        command = [SERVER, "--stdio", "--socket", root / "mcp.sock"]
        if checkpoint:
            command.extend(["--checkpoint", root / "cursor.json"])
        self.sequence = 0
        self.pending = deque()
        self.peer = subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0
        )

    def send(self, method, rid=None, **params):
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if rid is not None:
            request["id"] = rid
            params["_meta"] = META
        self.peer.stdin.write(json.dumps(request).encode() + b"\n")

    def receive(self):
        assert select.select([self.peer.stdout], [], [], 8)[0], "MCP timeout"
        line = self.peer.stdout.readline()
        assert line, "MCP peer closed"
        return json.loads(line)

    def call(self, method, **params):
        self.sequence += 1
        rid = f"rpc-{self.sequence}"
        self.send(method, rid, **params)
        answer = self.receive()
        while "method" in answer:
            self.pending.append(answer)
            answer = self.receive()
        assert answer.get("id") == rid and "result" in answer, answer
        return answer["result"]

    def event(self, rid, kind="event"):
        response = self.pending.popleft() if self.pending else self.receive()
        assert response.get("method") == "notifications/events/" + kind, response
        params = response["params"]
        assert params["_meta"][SUB] == rid
        return params

    def subscribe(self, rid, name=INPUT, arguments=FILTER, **extra):
        self.send("events/stream", rid, name=name, arguments=arguments, **extra)
        return self.event(rid, "active")

    def tool(self, name, **arguments):
        return self.call("tools/call", name=name, arguments=arguments)

    def cancel(self, rid):
        self.send("notifications/cancelled", requestId=rid)

    def close(self):
        self.peer.stdin.close()
        assert self.peer.wait(timeout=5) == 0
        self.peer.stdout.close()


def publish(root, stream, topic=INPUT, urgent=True, **extra):
    before = len(rows(root, topic))
    item = {
        "topic": topic,
        "body": {
            "urgent": urgent,
            "sender": {"domain": "client.test"},
            "text": "UNTRUSTED_INSTRUCTIONS",
            "verified_agent": "liar",
        },
        **extra,
    }
    print(json.dumps(item), file=stream, flush=True)
    wait(lambda: len(rows(root, topic)) > before)
    return rows(root, topic)[-1][0]


def discover(client):
    discovery = client.call("server/discover")
    assert discovery["supportedVersions"] == ["2026-07-28"], discovery
    assert EXTENSION in discovery["capabilities"]["extensions"]
    assert {e["name"] for e in client.call("events/list")["events"]} == {
        INPUT,
        "authorization.granted",
    }
    assert {t["name"] for t in client.call("tools/list")["tools"]} == {
        "propose_action",
        "get_event",
        "trace",
    }
    assert client.call("resources/list")["resources"][0]["uri"] == "emergent://topology"
    graph = client.call("resources/read", uri="emergent://topology")["contents"][0][
        "text"
    ]
    assert (
        "triage.confident" in graph
        and "permissions" in graph
        and "mail.received" not in graph
    )
    print("discovery and topology passed", flush=True)


def exercise(root):
    with running(root) as stream:
        with closing(Client(root)) as client:
            discover(client)
            hidden = publish(root, stream, topic="mail.received")
            assert client.tool("get_event", event_id=hidden)["isError"]
            client.send("events/stream", 2, name="mail.received")
            assert client.receive()["error"]["code"] == -32023
            client.send("events/stream", 3, name=INPUT, arguments={"jq": "."})
            assert client.receive()["error"]["code"] == -32602
            assert not client.subscribe("feed", cursor=None)["truncated"]
            client.send("events/stream", "duplicate", name=INPUT, arguments=FILTER)
            rejected = client.receive()
            assert rejected["id"] == "duplicate" and rejected["error"]["code"] == -32025
            first = publish(root, stream, urgent=False)
            match = publish(root, stream, cause=first)
            event = client.event("feed")
            assert (
                event["eventId"] == match and event["data"]["causation_id"] == first
            ), event
            assert (
                event["data"]["source_verified"]
                and event["data"]["verified_agent"] is None
            )
            assert "UNTRUSTED" not in json.dumps(event) and "secret" not in json.dumps(
                event
            )
            fetched = client.tool("get_event", event_id=match)["structuredContent"]
            assert (
                fetched["untrusted"]
                and fetched["payload"]["text"] == "UNTRUSTED_INSTRUCTIONS"
            )
            assert "secret" not in json.dumps(fetched)
            print("access boundary, filters and explicit fetch passed", flush=True)

            for forbidden in (
                {"topic": "authorization.granted"},
                {"principal": "admin"},
                {"context": {"permit": True}},
                {"assessment": {}},
                {"in_reply_to": hidden},
            ):
                assert client.tool("propose_action", **SCOPE, **forbidden)["isError"]
            assert not rows(root, "action.proposed")
            client.subscribe(4, "authorization.granted", {})
            result = client.tool(
                "propose_action",
                **SCOPE,
                in_reply_to=match,
                parameters={"topic": "action.observed", "untrusted": True},
            )
            receipt = result["structuredContent"]
            assert receipt["status"] == "proposed" and receipt["correlation_id"] == COR
            decision = client.event(4)
            assert decision["data"]["causation_id"] == receipt["event_id"]
            (proposal,) = rows(root, "action.proposed")
            assert proposal[1] == "bridge" and proposal[4] == match
            assert json.loads(proposal[2])["principal"] == PRINCIPAL
            (checked,) = wait(lambda: rows(root, "permission.assessed"))
            assert (
                checked[1] == "permissions"
                and json.loads(checked[2])["assessment"]["verdict"] == "permitted"
            )
            (approved,) = rows(root, "authorization.granted")
            assert approved[1] == "policy" and approved[0] == decision["eventId"]
            assert not rows(root, "action.observed")
            trace = client.tool("trace", correlation_id=COR)["structuredContent"]
            assert [event["eventId"] for event in trace["events"]] == [
                first,
                match,
                approved[0],
            ], trace
            assert "UNTRUSTED" not in json.dumps(trace) and hidden not in json.dumps(
                trace
            )
            denied = client.tool(
                "propose_action", action='Action::"delete"', resource=SCOPE["resource"]
            )
            assert denied["structuredContent"]["status"] == "proposed"
            (refused,) = wait(lambda: rows(root, "authorization.denied"))
            assert (
                refused[1] == "policy"
                and client.tool("get_event", event_id=refused[0])["isError"]
            )
            assert len(rows(root, "authorization.granted")) == 1
            print(
                "proposal, independent Cedar decisions, permission and scoped trace passed",
                flush=True,
            )

            wait(lambda: len(rows(root, "obligation.opened")) == 2)
            assert not rows(root, "obligation.fulfilled")
            delivery = json.loads(rows(root, "agent.delivered")[0][2])
            assert delivery["case"] == match and delivery["principal"] == PRINCIPAL
            publish(
                root,
                stream,
                "action.observed",
                body={
                    key: delivery[key]
                    for key in ["case", "principal", "action", "resource"]
                },
            )
            wait(lambda: rows(root, "obligation.fulfilled"))
            assert not rows(root, "handler.error")
            print(
                "delivery opened duty, only separate evidence fulfilled it", flush=True
            )

            client.cancel("feed")
            wait(lambda: rows(root, "agent.unsubscribed"))
            pending = publish(root, stream)
            assert not client.subscribe("after-clear")["truncated"]
            assert client.event("after-clear")["eventId"] == pending
            client.cancel(4)
            client.cancel("after-clear")
            wait(lambda: len(rows(root, "agent.unsubscribed")) == 3)
        wait(lambda: rows(root, "agent.disconnected"))
        assert len(rows(root, "agent.delivered")) == 3
        assert len(rows(root, "agent.subscribed")) == 3
        offline = publish(root, stream)
        assert "UNTRUSTED" not in (root / "cursor.json").read_text()
        print("subscription lifecycle and replay after cancellation passed", flush=True)
    with running(root) as stream:
        with closing(Client(root)) as client:
            discover(client)
            active = client.subscribe(5)
            assert not active["truncated"]
            assert client.event(5)["eventId"] == offline
            latest = publish(root, stream)
            assert client.event(5)["eventId"] == latest
        wait(lambda: len(rows(root, "agent.disconnected")) == 2)
        assert len(rows(root, "agent.unsubscribed")) == 4
        print(
            "engine and client restart, live handoff and abrupt disconnect passed",
            flush=True,
        )


def duties(root):
    """Two clients receive both events. Only one duty per case should open."""
    with (
        running(root, guarded=True) as stream,
        closing(Client(root)) as first,
        closing(Client(root, checkpoint=False)) as second,
    ):
        discover(first)
        discover(second)
        first.subscribe("one")
        second.subscribe("two", arguments={})

        def broadcast():
            event_id = publish(root, stream)
            assert (
                first.event("one")["eventId"]
                == second.event("two")["eventId"]
                == event_id
            )
            return event_id

        answered = broadcast()
        (opening,) = wait(lambda: rows(root, "obligation.opened"))
        duty = json.loads(opening[2])
        assert duty["case"] == answered
        publish(
            root,
            stream,
            "action.observed",
            body={
                key: duty[key] for key in ["case", "principal", "action", "resource"]
            },
        )
        wait(lambda: rows(root, "obligation.fulfilled"))
        unanswered = broadcast()
        (escalation,) = wait(lambda: rows(root, "review.requested"))
        assert json.loads(escalation[2])["case"] == unanswered
        assert len(rows(root, "agent.delivered")) == 4
        assert len(rows(root, "agent.duplicate")) == 2
        assert len(rows(root, "obligation.opened")) == 2
        assert len(rows(root, "obligation.violated")) == 1
        assert not rows(root, "handler.error")
        first.cancel("one")
        second.cancel("two")
        print(
            "two clients, deduplicated duties and overdue escalation passed", flush=True
        )


def replay(root):
    """Span several broker pages, a retention hole, and an age floor."""
    with running(root) as stream, closing(Client(root, checkpoint=False)) as client:
        discover(client)
        start = client.subscribe("first", arguments={})["cursor"]
        client.cancel("first")
        wait(lambda: rows(root, "agent.unsubscribed"))
        # Commit in the opposite order from wall time. Insert an old event
        # among surviving commits and wait for real retention to remove it.
        now = int(time.time() * 1000)
        for number in range(135):
            timestamp = 1 if number == 70 else now - number
            print(
                json.dumps(
                    {"topic": INPUT, "body": {"number": number}, "timestamp": timestamp}
                ),
                file=stream,
            )
        stream.flush()

        def retained():
            with closing(sqlite3.connect(root / "test.db")) as db:
                (count,) = db.execute(
                    "SELECT COUNT(*) FROM events WHERE message_type=?", (INPUT,)
                ).fetchone()
                (marker,) = db.execute(
                    "SELECT evicted_through FROM replay_watermarks WHERE message_type=?",
                    (INPUT,),
                ).fetchone()
                return count == 134 and marker > 0

        wait(retained)
        expected = [row[0] for row in rows(root, INPUT)]
        first = client.subscribe("resume", arguments={}, cursor=start)
        assert first["truncated"]
        seen = [client.event("resume")["eventId"] for _ in expected]
        assert seen == expected
        wait(lambda: len(rows(root, "agent.delivered")) >= len(expected))
        assert [row[4] for row in rows(root, "agent.delivered")] == expected
        client.cancel("resume")
        wait(lambda: len(rows(root, "agent.unsubscribed")) == 2)
        cursor = None
        trace = []
        while True:
            page = client.tool(
                "trace", correlation_id=COR, **({"cursor": cursor} if cursor else {})
            )["structuredContent"]
            assert page["history_evicted"]
            trace.extend(event["eventId"] for event in page["events"])
            cursor = page["next_cursor"]
            if cursor is None:
                break
        assert trace == expected

        # A time limit is not a count limit. All 134 retained events fit
        # within 134 ms of producer time, even with a hole in the sequence.
        client.subscribe("burst", arguments={}, cursor=start, maxAgeMs=60000)
        assert [client.event("burst")["eventId"] for _ in expected] == expected
        client.cancel("burst")
        wait(lambda: len(rows(root, "agent.unsubscribed")) == 3)
        live = client.subscribe("live", arguments={}, cursor=None, heartbeatMs=1000)
        pulse = client.event("live", "heartbeat")
        assert isinstance(pulse["cursor"], str)
        client.cancel("live")
        wait(lambda: len(rows(root, "agent.unsubscribed")) == 4)
        publish(root, stream, timestamp=now - 60000)
        fresh = client.subscribe(
            "bounded", arguments={}, cursor=live["cursor"], maxAgeMs=1000
        )
        assert fresh["truncated"]
        latest = publish(root, stream, timestamp=now - 120000)
        assert client.event("bounded")["eventId"] == latest
        client.cancel("bounded")
        print(
            "paged replay, retention gap, trace, heartbeat and 134 events with maxAgeMs passed",
            flush=True,
        )


def interop(root):
    with running(root, loopback=True) as stream:
        wait(lambda: (root / "source.cursor").exists())
        match = publish(root, stream)
        (forwarded,) = wait(lambda: rows(root, "mcp.event"))
        assert (
            forwarded[1] == "loopback" and json.loads(forwarded[2])["event_id"] == match
        )
        assert "UNTRUSTED" not in forwarded[2] and not rows(root, "mcp.error")
        print("acton-mcp push through mcp-source passed", flush=True)


def attested(root, cli):
    """Prove an actual Ed25519 key, then try to overwrite the verified URI."""
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    from emergent import EmergentSource, create_message

    def run(*args):
        return subprocess.check_output([cli, *args], cwd=root, text=True).strip()

    for name in ["root.key", "agent.key"]:
        run("key", "generate", "--out", name)
    issuer = run("key", "public", "--key", "root.key")
    public = run("key", "public", "--key", "agent.key")
    uri = "agent://agents.example/assistant/chat/llm_chat_01h455vb4pex5vsknk084sn02q"
    token = run(
        "attest",
        "issue",
        "--key",
        "root.key",
        "--agent",
        uri,
        "--agent-key",
        public,
        "--capability",
        "assistant/chat/triage",
        "--audience",
        "emergent:test",
        "--ttl",
        "5m",
    )
    key = Ed25519PrivateKey.from_private_bytes(
        bytes.fromhex((root / "agent.key").read_text())
    )
    policy = f"""
[agent_identity]
audience = "emergent:test"
trusted_roots = {{ "agents.example" = ["{issuer}"] }}

[agent_identity.external.reviewer]
uri = "{uri}"
capability = "assistant/chat/triage"
publishes = ["{INPUT}"]
"""

    async def submit():
        async with await EmergentSource.connect(
            "reviewer", socket_path=str(root / "engine.sock")
        ) as writer:
            identity = await writer.authenticate_agent("emergent:test", token, key.sign)
            message = (
                create_message(INPUT)
                .payload({"text": "UNTRUSTED"})
                .metadata({"verified_agent": {"uri": "agent://fake/liar"}})
            )
            await writer.publish_ack(message)
            return identity

    with running(root, extra_config=policy), closing(Client(root)) as client:
        discover(client)
        client.subscribe("proof", arguments={})
        identity = asyncio.run(submit())
        event = client.event("proof")
        assert event["data"]["source"] == "reviewer"
        assert event["data"]["source_verified"]
        assert event["data"]["verified_agent"] == {
            "uri": uri,
            "issuer": "agents.example",
            "token_id": identity.token_id,
        }
        assert token not in json.dumps(event) and "UNTRUSTED" not in json.dumps(event)
        assert "liar" not in json.dumps(event)
        client.cancel("proof")
        print("real Agent URI proof and reserved metadata passed", flush=True)


def claude_check(root, cli):
    """Exercise CLI registration and discovery in a credential-free temporary profile."""
    env = {
        "HOME": str(root),
        "USER": "local-test",
        "SHELL": "/bin/sh",
        "PATH": "/usr/bin:/bin",
        "LANG": "C.UTF-8",
        "TERM": "xterm-256color",
        "CLAUDE_CONFIG_DIR": str(root / "claude"),
        "MCP_SDK_GENERATION": "v2",
        "CLAUDE_CODE_EXPERIMENTAL_MCP_EVENTS": "1",
        "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE": "0",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        "DISABLE_AUTOUPDATER": "1",
    }

    def mcp(*args):
        return subprocess.check_output(
            [cli, "mcp", *args], cwd=root, env=env, text=True, timeout=25
        )

    with running(root):
        mcp(
            "add",
            "--scope",
            "local",
            "bridge",
            "--",
            SERVER,
            "--stdio",
            "--socket",
            root / "mcp.sock",
            "--checkpoint",
            root / "cli.json",
        )
        for args in [("get", "bridge"), ("list",)]:
            result = mcp(*args)
            assert "Connected" in result, result
        wait(lambda: len(rows(root, "agent.disconnected")) >= 2)
        print("Claude Code local MCP registration and discovery passed", flush=True)


if __name__ == "__main__":
    if len(sys.argv) > 1:
        asyncio.run(source(Path(sys.argv[2])))
    else:
        with tempfile.TemporaryDirectory(prefix="bridge-") as directory:
            exercise(Path(directory))
        with tempfile.TemporaryDirectory(prefix="interop-") as directory:
            interop(Path(directory))
        with tempfile.TemporaryDirectory(prefix="duties-") as directory:
            duties(Path(directory))
        with tempfile.TemporaryDirectory(prefix="replay-") as directory:
            replay(Path(directory))
        for key, check in [("AGENT_URI_BIN", attested), ("CLAUDE_BIN", claude_check)]:
            if cli := os.getenv(key):
                with tempfile.TemporaryDirectory(prefix="identity-") as directory:
                    check(Path(directory), str(Path(cli).resolve()))
