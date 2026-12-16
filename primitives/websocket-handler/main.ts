#!/usr/bin/env -S deno run --allow-env --allow-read --allow-write --allow-net
/**
 * WebSocket Handler: bidirectional WebSocket bridge for Emergent pipelines.
 *
 * Fully message-driven: inert until it receives a connect message.
 *
 * Subscribe messages:
 *   {prefix}.connect     open a WebSocket to the URL in the payload
 *   {prefix}.send        send payload as a frame to the open WebSocket
 *   {prefix}.disconnect  close the connection
 *
 * Publish messages:
 *   {prefix}.connected     connection established
 *   {prefix}.frame         incoming WebSocket frame
 *   {prefix}.closed        connection ended because the handler was asked to
 *                          end it (disconnect message, a newer connect message,
 *                          handler shutdown). Do not reconnect.
 *   {prefix}.disconnected  peer closed it, network dropped it, idle deadline
 *                          passed or it never opened. Reconnect if needed.
 *   {prefix}.error         connection or send error (diagnostic, not terminal)
 *
 * Every connection publishes exactly one of `closed` and `disconnected`. Both
 * carry { url, code, reason, was_clean, cause, opened, error } and are caused
 * by the connect message that opened the connection. The rules live in
 * lifecycle.ts as pure functions.
 *
 * Usage:
 *   websocket-handler --prefix ws
 *
 * The prefix defaults to "ws". When running under the engine, message types
 * are resolved from EMERGENT_SUBSCRIBES and EMERGENT_PUBLISHES env vars
 * using suffix matching (see message_types.ts).
 *
 * @module
 */

import {
  createMessage,
  EmergentHandler,
  type EmergentMessage,
} from "@govcraft/emergent";
import { parseArgs } from "./args.ts";
import { FrameStream } from "./chunks.ts";
import { decodeFrame } from "./frames.ts";
import { IdleTimer } from "./idle.ts";
import {
  type CloseRequester,
  type ConnectionState,
  endConnection,
  type EndObservation,
  markError,
  markOpened,
  newConnection,
  requestClose,
} from "./lifecycle.ts";
import { resolvePublishTypes, resolveSubscribeTypes } from "./message_types.ts";

// ============================================================================
// Environment
// ============================================================================

/** An env var, or undefined when it is unset or env access is not granted. */
function readEnv(name: string): string | undefined {
  try {
    return Deno.env.get(name);
  } catch {
    return undefined;
  }
}

// ============================================================================
// Startup
// ============================================================================

const { prefix, chunkMs, idleTimeoutMs } = parseArgs(Deno.args);
const subTypes = resolveSubscribeTypes(prefix, readEnv("EMERGENT_SUBSCRIBES"));
const pubTypes = resolvePublishTypes(prefix, readEnv("EMERGENT_PUBLISHES"));

const handler = await EmergentHandler.connect(
  readEnv("EMERGENT_NAME") ?? "websocket_handler",
);

// ============================================================================
// WebSocket Management
// ============================================================================

/**
 * How long shutdown waits for peers to answer the close frame before the
 * handler reports the connection closed anyway. The engine sends SIGKILL
 * `shutdown_grace_ms` (default 2000) after SIGTERM, so this stays well inside.
 */
const SHUTDOWN_CLOSE_DEADLINE_MS = 1000;

/** One socket and everything known about it. */
interface Connection {
  state: ConnectionState;
  readonly ws: WebSocket;
  chunks?: FrameStream;
  idle?: IdleTimer;
  /** Resolves once the terminal event has been handed to the engine. */
  readonly settled: Promise<void>;
  readonly settle: () => void;
}

/** The connection that send and disconnect messages act on. */
let current: Connection | null = null;

/** Every connection that has not published its terminal event yet. */
const live = new Set<Connection>();

/** Publish, reporting a failure on stderr instead of throwing. */
async function publish(
  messageType: string,
  causedBy: string,
  payload: Record<string, unknown>,
): Promise<void> {
  try {
    await handler.publish(
      createMessage(messageType).causedBy(causedBy).payload(payload),
    );
  } catch (e) {
    console.error(`websocket-handler: could not publish ${messageType}:`, e);
  }
}

/** Ask a connection to close on behalf of `requester`. */
function closeConnection(conn: Connection, requester: CloseRequester): void {
  conn.idle?.stop();
  conn.state = requestClose(conn.state, requester);
  conn.ws.close();
}

/**
 * End a connection and publish its terminal event. Only the first call
 * publishes. A later call waits for that publish, so shutdown never closes the
 * engine connection underneath it.
 */
async function finishConnection(
  conn: Connection,
  observed: EndObservation,
): Promise<void> {
  conn.idle?.stop();
  const { state, event } = endConnection(conn.state, observed);
  conn.state = state;
  if (current === conn) current = null;
  if (event === null) return await conn.settled;

  await conn.chunks?.finish(
    event.kind === "disconnected" ? event.payload.cause : undefined,
  );
  await publish(pubTypes[event.kind], state.connectId, { ...event.payload });
  live.delete(conn);
  conn.settle();
}

async function handleConnect(
  msg: EmergentMessage,
  payload: { url: string },
): Promise<void> {
  const msgId = msg.id;
  if (current) closeConnection(current, "reconnect");

  const url = payload.url;
  let ws: WebSocket;
  try {
    ws = new WebSocket(url);
  } catch (e) {
    // No socket was created, so there is no connection to end: error only.
    const error = e instanceof Error ? e.message : String(e);
    await publish(pubTypes.error, msgId, { url, error });
    return;
  }

  const { promise: settled, resolve: settle } = Promise.withResolvers<void>();
  const conn: Connection = {
    state: newConnection(url, msgId),
    ws,
    settled,
    settle,
  };
  current = conn;
  live.add(conn);

  // The default is "blob", which would reach decodeFrame as "[object Blob]".
  ws.binaryType = "arraybuffer";

  ws.onopen = async () => {
    if (conn.state.requestedBy || current !== conn || stream.closed) return;
    conn.state = markOpened(conn.state);
    if (idleTimeoutMs !== undefined) {
      conn.idle = new IdleTimer(idleTimeoutMs, () => {
        if (
          current !== conn || stream.closed || ws.readyState !== WebSocket.OPEN
        ) return;
        // Decide the terminal event before close(). A half-open peer might
        // never answer, and a late close event must not change the cause.
        void finishConnection(conn, "idle_timeout");
        ws.close();
      });
    }
    if (chunkMs !== undefined) {
      conn.chunks = new FrameStream(
        chunkMs,
        handler.openStream(pubTypes.frame, msg),
        (error) => {
          conn.idle?.stop();
          conn.state = markError(conn.state, error);
          console.error("websocket-handler: stream failed", error);
          ws.close();
          void publish(pubTypes.error, msgId, { url, error });
        },
      );
    }
    await publish(pubTypes.connected, msgId, { url });
  };

  ws.onmessage = async (event: MessageEvent) => {
    if (conn.state.ended) return;
    conn.idle?.received();
    if (conn.chunks) return conn.chunks.push(event.data);
    await publish(pubTypes.frame, msgId, { data: decodeFrame(event.data) });
  };

  ws.onerror = async (event: Event) => {
    if (conn.state.ended) return;
    conn.idle?.stop();
    const error = event instanceof ErrorEvent
      ? event.message
      : "WebSocket error";
    conn.state = markError(conn.state, error);
    await publish(pubTypes.error, msgId, { url, error });
  };

  ws.onclose = async (event: CloseEvent) => {
    await finishConnection(conn, {
      code: event.code,
      reason: event.reason,
      wasClean: event.wasClean,
    });
  };
}

async function handleSend(msgId: string, payload: unknown): Promise<void> {
  if (!current || current.ws.readyState !== WebSocket.OPEN) {
    await publish(pubTypes.error, msgId, {
      url: current?.state.url ?? null,
      error: "No active WebSocket connection",
    });
    return;
  }

  const data = typeof payload === "string" ? payload : JSON.stringify(payload);
  current.ws.send(data);
}

function handleDisconnect(): void {
  // The close event publishes the terminal event.
  if (current) closeConnection(current, "disconnect");
}

/**
 * Close every connection for shutdown and wait until each has published its
 * terminal event. A peer that does not answer the close frame in time is
 * reported closed without a close observation.
 */
async function closeAllForShutdown(): Promise<void> {
  const pending = [...live];
  if (pending.length === 0) return;
  for (const conn of pending) {
    if (!signalled) void conn.chunks?.shutdown();
    closeConnection(conn, "shutdown");
  }

  let timer: ReturnType<typeof setTimeout> | undefined;
  const deadline = new Promise<void>((resolve) => {
    timer = setTimeout(resolve, SHUTDOWN_CLOSE_DEADLINE_MS);
  });
  await Promise.race([
    Promise.all(pending.map((conn) => conn.settled)),
    deadline,
  ]);
  clearTimeout(timer);

  await Promise.all(pending.map((conn) => finishConnection(conn, null)));
}

// ============================================================================
// Message Loop
// ============================================================================

const stream = await handler.subscribe([
  subTypes.connect,
  subTypes.send,
  subTypes.disconnect,
]);

// A signal ends the message loop. The engine's system.shutdown does the same
// inside the SDK. Either way the code after the loop closes the connections.
let signalled = false;
const stopLoop = () => {
  signalled = true;
  stream.close();
};
Deno.addSignalListener("SIGTERM", stopLoop);
Deno.addSignalListener("SIGINT", stopLoop);

for await (const msg of stream) {
  const msgType = msg.messageType;

  if (msgType === subTypes.connect) {
    const payload = msg.payloadAs<{ url: string }>();
    await handleConnect(msg, payload);
  } else if (msgType === subTypes.send) {
    await handleSend(msg.id, msg.payload);
  } else if (msgType === subTypes.disconnect) {
    handleDisconnect();
  }
}

// Publish every terminal event before the engine connection goes away.
await closeAllForShutdown();
handler.close();

// A socket whose peer never answers the close frame would keep the event loop
// alive until the engine sends SIGKILL. Every terminal event is published, so
// there is nothing left to wait for.
Deno.exit(0);
