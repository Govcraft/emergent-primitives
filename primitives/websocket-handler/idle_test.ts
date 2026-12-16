import { assertEquals, assertExists } from "@std/assert";
import { IdleTimer } from "./idle.ts";

function probe() {
  let now = 0;
  let alarm: (() => void) | undefined;
  const delays: number[] = [];
  const expirations: number[] = [];
  const timer = new IdleTimer(100, () => expirations.push(now), {
    now: () => now,
    schedule(delay, wake) {
      assertEquals(alarm, undefined, "at most one pending alarm");
      delays.push(delay);
      alarm = wake;
      return () => alarm = undefined;
    },
  });
  return {
    timer,
    delays,
    expirations,
    pending: () => alarm,
    receive(at: number) {
      now = at;
      timer.received();
    },
    wake(at: number) {
      now = at;
      const run = alarm;
      assertExists(run);
      alarm = undefined;
      run();
    },
  };
}

Deno.test("a silent socket expires once, even without a first message", () => {
  const socket = probe();
  const late = socket.pending();
  assertExists(late);
  socket.wake(100);
  late();
  socket.receive(200);
  assertEquals(socket.expirations, [100]);
  assertEquals(socket.pending(), undefined);
});

Deno.test("each inbound message extends the same alarm, including partial milliseconds", () => {
  const socket = probe();
  for (let i = 1; i < 100; i++) socket.receive(i);
  assertEquals(socket.delays, [100]);
  socket.wake(100);
  socket.receive(180.25);
  socket.wake(199);
  socket.wake(280);
  assertEquals(socket.delays, [100, 99, 82, 1]);
  assertEquals(socket.expirations, []);
  socket.wake(281);
  assertEquals(socket.expirations, [281]);
});

Deno.test("closing a socket cancels its alarm and ignores stale callbacks", () => {
  const old = probe();
  const late = old.pending();
  assertExists(late);
  old.timer.stop();
  old.timer.stop();
  assertEquals(old.pending(), undefined);
  const replacement = probe();
  old.receive(90);
  late();
  replacement.wake(150);
  assertEquals(old.expirations, []);
  assertEquals(old.pending(), undefined);
  assertEquals(replacement.expirations, [150]);
});
