/** Parse timer durations before opening an engine connection. */
function duration(
  flag: string,
  raw: string | undefined,
  previous: number | undefined,
  maximum: number,
): number {
  const value = Number(raw);
  if (
    previous !== undefined || !raw || !/^\d+$/.test(raw) ||
    value < 1 || value > maximum
  ) {
    throw new Error(
      `Supply ${flag} once with an integer from 1 to ${maximum}`,
    );
  }
  return value;
}

export function parseArgs(args: readonly string[]) {
  let prefix = "ws";
  let chunkMs: number | undefined;
  let idleTimeoutMs: number | undefined;
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    const [flag] = arg.split("=", 1);
    if (arg === "--prefix") {
      const value = args[++i];
      if (!value || value.startsWith("--")) {
        throw new Error("Supply --prefix with a message type prefix");
      }
      prefix = value;
    } else if (flag === "--chunk-ms" || flag === "--idle-timeout-ms") {
      const raw = arg === flag ? args[++i] : arg.slice(flag.length + 1);
      if (flag === "--chunk-ms") {
        chunkMs = duration(flag, raw, chunkMs, 60_000);
      } else {
        // Longer delays overflow the signed 32-bit setTimeout argument.
        idleTimeoutMs = duration(flag, raw, idleTimeoutMs, 2_147_483_647);
      }
    }
  }
  return { prefix, chunkMs, idleTimeoutMs };
}
