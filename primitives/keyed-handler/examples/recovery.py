"""Run from the workspace root on Linux after building the shards example."""

import json
import os
import signal
import sqlite3
import subprocess
import tempfile
import time
from pathlib import Path


def exercise(root):
    env = {**os.environ, "DEMO_RUN": "trial", "EMERGENT_ENGINE_NAME": "keyed-demo"}
    for variable in ("STATE_HOME", "DATA_HOME", "RUNTIME_DIR", "CONFIG_HOME"):
        directory = root / variable
        directory.mkdir(mode=0o700)
        env["XDG_" + variable] = str(directory)
    config = Path(__file__).with_name("emergent.toml")
    text = config.read_text()
    recovery = root / "recovery.toml"
    recovery.write_text(
        text[: text.index("[[sources]]")] + text[text.index("[[handlers]]") :]
    )

    def run(topology, ready, *, crash=False):
        log = root / "engine.log"
        with log.open("w") as output:
            engine = subprocess.Popen(
                [env.get("EMERGENT_BIN", "emergent"), "--config", topology],
                env=env,
                stdout=output,
                stderr=subprocess.STDOUT,
            )
            try:
                end = time.monotonic() + 10
                while time.monotonic() < end and engine.poll() is None:
                    lines = log.read_text().splitlines(keepends=True)
                    messages = [
                        json.loads(line)
                        for line in lines
                        if line.startswith('{"id":') and line.endswith("\n")
                    ]
                    if ready([m["message_type"] for m in messages]):
                        return messages
                    time.sleep(0.02)
                raise RuntimeError(log.read_text())
            finally:
                if crash:
                    engine.kill()
                else:
                    engine.send_signal(signal.SIGINT)
                try:
                    engine.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    engine.kill()
                    engine.wait()
                    raise

    # The first worker completed twice before the declaration. One timer
    # was cancelled and the second worker reset its deadline.
    before = run(
        config,
        lambda t: t.count("join.changed") == 3 and t.count("timer.changed") == 4,
        crash=True,
    )
    assert not any(m["message_type"] == "stage.closed" for m in before)
    time.sleep(1.7)  # Past the timer deadline but inside the join window.
    after = run(recovery, lambda t: "stage.first" in t and "stage.join-timed-out" in t)
    (fired,) = [m for m in after if m["message_type"] == "shard.silent"]
    (closed,) = [m for m in after if m["message_type"] == "stage.closed"]
    (partial,) = [m for m in after if m["message_type"] == "stage.join-timed-out"]
    assert (
        fired["payload"]["timer"]["late"] and fired["payload"]["timer"]["resets"] == 1
    )
    assert closed["correlation_id"] == fired["correlation_id"]
    assert closed["causation_id"] == fired["id"]
    assert closed["payload"]["join"]["missing"] == []
    assert [r["shard_id"] for r in closed["payload"]["join"]["results"]] == [
        "fast",
        "slow",
    ]
    assert partial["payload"]["join"]["missing"] == ["missing"]
    assert partial["payload"]["join"]["timed_out"]

    # Recreate the state on disk if the broker accepted the join but the
    # handler died before recording its receipt. Only edit our private copy.
    db = root / "STATE_HOME/emergent/keyed-demo/join-stage.db"
    with sqlite3.connect(db) as connection:
        connection.execute(
            "INSERT INTO outbox(message) VALUES (?)", (json.dumps(closed),)
        )
    connection.close()
    replay = run(recovery, lambda t: "stage.duplicate" in t)
    assert [m["id"] for m in replay if m["message_type"] == "stage.closed"] == [
        closed["id"]
    ]
    assert not any(m["message_type"] == "stage.first" for m in replay)
    print(
        "Recovered both joins and the overdue timer. The once handler caught the replay."
    )


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(directory))
