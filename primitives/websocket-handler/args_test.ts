import { assertEquals, assertThrows } from "@std/assert";
import { parseArgs } from "./args.ts";

Deno.test("batching and idle detection are independent and opt-in", () => {
  assertEquals(parseArgs([]), {
    prefix: "ws",
    chunkMs: undefined,
    idleTimeoutMs: undefined,
  });
  assertEquals(parseArgs(["--chunk-ms=50", "--prefix", "price"]), {
    prefix: "price",
    chunkMs: 50,
    idleTimeoutMs: undefined,
  });
  assertEquals(parseArgs(["--idle-timeout-ms=1"]), {
    prefix: "ws",
    chunkMs: undefined,
    idleTimeoutMs: 1,
  });
  assertEquals(
    parseArgs([
      "--prefix",
      "price",
      "--idle-timeout-ms",
      "2147483647",
      "--chunk-ms",
      "60000",
    ]),
    { prefix: "price", chunkMs: 60000, idleTimeoutMs: 2147483647 },
  );
});

Deno.test("timers reject invalid, missing, repeated and overflowing durations", () => {
  for (const flag of ["--chunk-ms", "--idle-timeout-ms"]) {
    for (const value of ["", "0", "-5", "1.1", "1e3", "NaN", "2147483648"]) {
      assertThrows(() => parseArgs([flag, value]), Error, flag);
      assertThrows(() => parseArgs([`${flag}=${value}`]), Error, flag);
    }
    assertThrows(() => parseArgs([flag]), Error, flag);
    assertThrows(() => parseArgs([flag, "1", `${flag}=2`]), Error, flag);
  }
  assertThrows(() => parseArgs(["--chunk-ms", "60001"]));
  assertThrows(
    () => parseArgs(["--prefix", "--idle-timeout-ms", "10"]),
    Error,
    "--prefix",
  );
});
