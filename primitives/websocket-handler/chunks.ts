/** Optional, connection-local push delivery on the existing frame topic. */
import type { StreamPublisher } from "@govcraft/emergent";
import { decodeFrame } from "./frames.ts";

export function parseArgs(args: string[]) {
  let prefix = "ws";
  let chunkMs: number | undefined;
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--prefix" && args[i + 1]) {
      prefix = args[++i];
    } else if (arg === "--chunk-ms" || arg.startsWith("--chunk-ms=")) {
      const raw = arg === "--chunk-ms"
        ? args[++i]
        : arg.slice("--chunk-ms=".length);
      if (
        chunkMs !== undefined || !raw || !/^\d+$/.test(raw) ||
        Number(raw) < 1 || Number(raw) > 60000
      ) {
        throw new Error(
          "Supply --chunk-ms once with an integer from 1 to 60000",
        );
      }
      chunkMs = Number(raw);
    }
  }
  return { prefix, chunkMs };
}

type Output = Pick<StreamPublisher, "chunk" | "close" | "interrupt">;
const MAX_FRAMES = 1024;
const MAX_BYTES = 1024 * 1024;
const MAX_PENDING = 8;
const encoder = new TextEncoder();

/** One timer per nonempty batch. Serialize writes, including the final partial batch. */
export class FrameStream {
  #timer?: ReturnType<typeof setTimeout>;
  #frames: unknown[] = [];
  #bytes = 0;
  #pending = 0;
  #failure?: string;
  #output?: Output;
  #tail: Promise<void>;
  #end?: Promise<void>;

  constructor(
    private interval: number,
    opening: Promise<Output>,
    private onFailure: (reason: string) => void,
  ) {
    this.#tail = opening.then((output) => {
      this.#output = output;
    }).catch((error) => this.#fail(error));
  }

  #fail(error: unknown) {
    if (this.#failure) return;
    this.#failure = String(error) || "WebSocket stream failed";
    this.onFailure(this.#failure);
  }

  push(raw: string | ArrayBuffer) {
    if (this.#end || this.#failure) return;
    const size = typeof raw === "string"
      ? encoder.encode(raw).length
      : raw.byteLength;
    if (this.#bytes + size > MAX_BYTES) this.#flush();
    if (this.#failure) return;
    this.#frames.push(decodeFrame(raw));
    this.#bytes += size;
    if (this.#frames.length >= MAX_FRAMES || this.#bytes >= MAX_BYTES) {
      this.#flush();
    } else this.#timer ??= setTimeout(() => this.#flush(), this.interval);
  }

  #flush() {
    clearTimeout(this.#timer);
    this.#timer = undefined;
    if (!this.#frames.length || this.#failure) return;
    if (this.#pending >= MAX_PENDING) {
      this.#fail("WebSocket chunk backlog exceeded");
      return;
    }
    const frames = this.#frames;
    this.#frames = [];
    this.#bytes = 0;
    this.#pending++;
    this.#tail = this.#tail.then(async () => {
      if (!this.#failure) await this.#output?.chunk({ frames });
    }).catch((error) => this.#fail(error)).finally(() => {
      this.#pending--;
    });
  }

  // On system.shutdown the SDK queues its interrupted end before releasing
  // the input subscription. No further batch can be written to that stream.
  shutdown() {
    clearTimeout(this.#timer);
    this.#frames = [];
    return this.finish("interrupted");
  }

  finish(reason?: string): Promise<void> {
    if (!this.#end) {
      this.#flush();
      this.#end = this.#tail.then(async () => {
        const error = this.#failure ?? reason;
        if (error) await this.#output?.interrupt(error);
        else await this.#output?.close();
      }).catch((error) => this.#fail(error));
    }
    return this.#end;
  }
}
