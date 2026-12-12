/** Bridge the SDK's push streams to EventSource without publishing another topic. */
import {
  type EmergentMessage,
  MessageStream,
  type StreamEvent,
  StreamSubscriber,
} from "@govcraft/emergent";

export const STREAM_TIMEOUT_FLAG = "--stream-timeout-ms";

export function parseStreamTimeout(values: readonly string[]) {
  if (!values.length) return { ok: true, timeout: undefined } as const;
  const timeout = Number(values[0]);
  if (
    values.length !== 1 || !/^\d+$/.test(values[0]) ||
    !Number.isSafeInteger(timeout) || timeout < 1 || timeout > 2147483647
  ) {
    return {
      ok: false,
      error:
        `Supply ${STREAM_TIMEOUT_FLAG} once with a whole number from 1 to 2147483647`,
    } as const;
  }
  return { ok: true, timeout } as const;
}

function envelope(msg: EmergentMessage) {
  return {
    id: msg.id,
    type: msg.messageType,
    source: msg.source,
    timestamp: msg.timestampMs,
    payload: msg.payload,
  };
}

function streamEnvelope(event: StreamEvent) {
  const msg = "message" in event ? event.message : undefined;
  return {
    ...(msg ? envelope(msg) : { payload: null }),
    stream: {
      id: event.streamId,
      kind: event.kind,
      index: event.index,
      ...(event.kind === "gap"
        ? { expected: event.expected, received: event.received }
        : {}),
      ...(event.kind === "end" && event.error ? { error: event.error } : {}),
    },
  };
}

type Send = (
  data: ReturnType<typeof envelope> | ReturnType<typeof streamEnvelope>,
) => void;

// StreamSubscriber ignores ordinary messages. Pass those through at the
// point of the read, keeping one reader and preserving order on mixed topics.
class StreamInput extends MessageStream {
  constructor(private input: MessageStream, private send: Send) {
    super(() => input.close());
  }

  override async next(): Promise<EmergentMessage | null> {
    while (true) {
      const msg = await this.input.next();
      if (
        !msg ||
        (msg.metadata?.stream_id !== undefined &&
          msg.metadata.stream !== undefined)
      ) return msg;
      this.send(envelope(msg));
    }
  }
}

/** Track streams once per subscription. All connected browsers see the same observations. */
export async function forward(
  messages: MessageStream,
  timeout: number | undefined,
  send: Send,
): Promise<void> {
  if (timeout === undefined) {
    for await (const msg of messages) send(envelope(msg));
    return;
  }
  const input = new StreamInput(messages, send);
  for await (const event of new StreamSubscriber(input, timeout)) {
    send(streamEnvelope(event));
  }
}
