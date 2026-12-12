import { assertEquals, assertThrows } from "@std/assert";
import { FrameStream, parseArgs } from "./chunks.ts";

Deno.test("batching is opt-in and rejects invalid timers", () => {
  assertEquals(parseArgs(["--prefix", "price"]), {
    prefix: "price",
    chunkMs: undefined,
  });
  assertEquals(parseArgs(["--chunk-ms=50", "--prefix", "price"]), {
    prefix: "price",
    chunkMs: 50,
  });
  for (const value of ["", "0", "-5", "1.1", "NaN", "60001"]) {
    assertThrows(() => parseArgs(["--chunk-ms", value]));
  }
  assertThrows(() => parseArgs(["--chunk-ms"]));
  assertThrows(() => parseArgs(["--chunk-ms", "1", "--chunk-ms=2"]));
});

function probe() {
  const calls: unknown[] = [];
  const output = {
    chunk: (data: unknown) => {
      calls.push(data);
      return Promise.resolve();
    },
    interrupt: (reason?: string) => {
      calls.push(reason);
      return Promise.resolve();
    },
    close: () => {
      calls.push("closed");
      return Promise.resolve();
    },
  };
  const failures: string[] = [];
  const failed = (reason: string) => failures.push(reason);
  return { calls, output, failures, failed };
}

Deno.test("one ordered partial batch, even when the connection ends before openStream resolves", async () => {
  const { calls, output, failed } = probe();
  const stream = new FrameStream(5000, Promise.resolve(output), failed);
  stream.push('{"id":1}');
  stream.push("raw");
  stream.push(new Uint8Array([0, 1, 2]).buffer);
  await Promise.all([stream.finish(), stream.finish("late")]);
  stream.push("ignored");
  assertEquals(calls, [{ frames: [{ id: 1 }, "raw", "AAEC"] }, "closed"]);
});

Deno.test("timer publishes before close, no empty batches and peer loss interrupts", async () => {
  const { calls, output, failed } = probe();
  const stream = new FrameStream(5, Promise.resolve(output), failed);
  stream.push("1");
  await new Promise((resolve) => setTimeout(resolve, 25));
  assertEquals(calls, [{ frames: [1] }]);
  stream.push("2");
  await stream.finish("remote_close");
  assertEquals(calls, [{ frames: [1] }, { frames: [2] }, "remote_close"]);
});

Deno.test("large bursts split without overtaking a slow publication", async () => {
  const { calls, output, failed } = probe();
  const gate = Promise.withResolvers<void>();
  const stream = new FrameStream(
    5000,
    Promise.resolve({
      ...output,
      chunk: async (data: unknown) => {
        await gate.promise;
        await output.chunk(data);
      },
    }),
    failed,
  );
  const frames = Array.from({ length: 1024 }, (_, i) => i);
  for (const n of frames) stream.push(String(n));
  stream.push("last");
  const done = stream.finish();
  gate.resolve();
  await done;
  assertEquals(calls, [{ frames }, { frames: ["last"] }, "closed"]);
});

Deno.test("a write failure interrupts output instead of claiming success", async () => {
  const { calls, output, failed, failures } = probe();
  const stream = new FrameStream(
    5000,
    Promise.resolve({
      ...output,
      chunk: () => Promise.reject(new Error("failed")),
    }),
    failed,
  );
  stream.push("text");
  await stream.finish();
  assertEquals(failures, ["Error: failed"]);
  assertEquals(calls, ["Error: failed"]);
});

Deno.test("backlog is bounded while the publisher is stalled", async () => {
  const { calls, output, failed, failures } = probe();
  const stream = new FrameStream(5000, Promise.resolve(output), failed);
  for (let i = 0; i < 10240; i++) stream.push("0");
  await stream.finish();
  assertEquals(failures, ["WebSocket chunk backlog exceeded"]);
  assertEquals(calls, failures);
});

Deno.test("SDK shutdown cannot flush a partial batch after the interrupted end", async () => {
  const { calls, output, failed } = probe();
  const stream = new FrameStream(5000, Promise.resolve(output), failed);
  stream.push("partial");
  await stream.shutdown();
  await stream.finish();
  assertEquals(calls, ["interrupted"]);
});
