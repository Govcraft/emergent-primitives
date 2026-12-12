import { assertEquals } from "@std/assert";
import {
  createMessage,
  type EmergentMessage,
  MessageStream,
} from "@govcraft/emergent";
import { forward, parseStreamTimeout } from "./stream.ts";

Deno.test("stream tracking is opt-in with one bounded timeout", () => {
  assertEquals(parseStreamTimeout([]), { ok: true, timeout: undefined });
  assertEquals(parseStreamTimeout(["90000"]), { ok: true, timeout: 90000 });
  for (
    const values of [[""], ["0"], ["-1"], ["1.5"], ["1e3"], ["2147483648"], [
      "20",
      "30",
    ]]
  ) {
    assertEquals(parseStreamTimeout(values).ok, false);
  }
});

function frame(id: string, kind: string, index: number, error?: string) {
  return createMessage("job.output").source("writer").correlatedWith("cor_test")
    .metadata({ stream_id: id, stream: kind, index, error, private: "omit" })
    .payload({ line: "a\nb" }).build();
}

function original(msg: EmergentMessage) {
  return {
    id: msg.id,
    type: msg.messageType,
    source: msg.source,
    timestamp: msg.timestampMs,
    payload: msg.payload,
  };
}

Deno.test("default keeps the five existing fields even for SDK messages", async () => {
  const messages = new MessageStream();
  const output: unknown[] = [];
  const done = forward(messages, undefined, (value) => output.push(value));
  const msg = frame("str_a", "start", 0);
  messages.push(msg);
  await new Promise((resolve) => setTimeout(resolve, 0));
  messages.close();
  await done;
  assertEquals(output, [original(msg)]);
});

Deno.test("mixed subscriptions retain order, expose only stream fields and report a gap before its chunk", async () => {
  const messages = new MessageStream();
  const output: unknown[] = [];
  const done = forward(messages, 10000, (value) => output.push(value));
  const a = frame("str_a", "start", 0);
  const b = frame("str_b", "start", 0);
  const plain = createMessage("job.state").metadata({ stream_id: "external" })
    .payload({ state: "busy" }).build();
  const chunk = frame("str_a", "chunk", 2);
  const end = frame("str_b", "end", 1, "cancelled");
  const complete = frame("str_a", "end", 3);
  for (const message of [a, plain, b, chunk, chunk, end, complete]) {
    messages.push(message);
  }
  messages.close();
  await done;
  assertEquals(output, [
    { ...original(a), stream: { id: "str_a", kind: "start", index: 0 } },
    original(plain),
    { ...original(b), stream: { id: "str_b", kind: "start", index: 0 } },
    {
      payload: null,
      stream: { id: "str_a", kind: "gap", index: 2, expected: 1, received: 2 },
    },
    { ...original(chunk), stream: { id: "str_a", kind: "chunk", index: 2 } },
    {
      ...original(end),
      stream: { id: "str_b", kind: "end", index: 1, error: "cancelled" },
    },
    { ...original(complete), stream: { id: "str_a", kind: "end", index: 3 } },
  ]);
});

Deno.test("idle stream expires even when regular messages arrive, and an open stream ends on EOF", async () => {
  const messages = new MessageStream();
  const output: unknown[] = [];
  const start = frame("str_a", "start", 0);
  const plain = createMessage("job.state").build();
  const second = frame("str_b", "start", 0);
  const done = forward(messages, 10, (value) => {
    output.push(value);
    if ("stream" in value && value.stream.kind === "timeout") {
      messages.push(second);
      messages.close();
    }
  });
  messages.push(start);
  messages.push(plain);
  await done;
  assertEquals(output, [
    { ...original(start), stream: { id: "str_a", kind: "start", index: 0 } },
    original(plain),
    { payload: null, stream: { id: "str_a", kind: "timeout", index: 1 } },
    { ...original(second), stream: { id: "str_b", kind: "start", index: 0 } },
    {
      payload: null,
      stream: { id: "str_b", kind: "end", index: 1, error: "interrupted" },
    },
  ]);
});
