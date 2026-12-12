# sse-sink

Push pipeline events to browsers and other HTTP clients as
[Server-Sent Events](https://developer.mozilla.org/en-US/docs/Web/API/Server-sent_events).
Every event the sink receives is broadcast to every client connected to
`/events`.

**Subscribes:** whatever the topology configures, `*` (everything) when nothing
is configured

## Installation

```bash
emergent marketplace install sse-sink
```

Or download from
[GitHub Releases](https://github.com/Govcraft/emergent-primitives/releases).

## Configuration

### CLI Arguments

| Argument              | Default     | Description                                                                                                                               |
| --------------------- | ----------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `--host`              | `127.0.0.1` | Address the stream is served on                                                                                                           |
| `-p, --port`          | `8080`      | Port the stream is served on                                                                                                              |
| `--allow-host`        | none        | A host name the sink answers to besides IP addresses and `localhost`, such as the public name of a reverse proxy. Repeat it for each name |
| `--allow-origin`      | none        | A browser origin allowed to read the stream, such as `http://localhost:3000`. Repeat it for each origin. `*` allows every origin          |
| `--stream-timeout-ms` | disabled    | Track SDK streams and report inactivity per stream after this many milliseconds (1 to 2147483647)                                         |

Each takes `--flag value` or `--flag=value`. An argument the sink does not know,
a missing value, a port outside 1 to 65535, an `--allow-origin` that is not `*`
or an origin, or an `--allow-host` that is not a bare host name prints one line
and exits `1`.

### emergent.toml

```toml
[[sinks]]
name = "sse-sink"
path = "sse-sink"
args = ["--port", "8080", "--allow-origin", "https://app.example"]
enabled = true
subscribes = ["order.created", "order.shipped"]
```

List the topics a browser should see in `subscribes`. Leaving it out subscribes
the sink to `*`, which is every event in the pipeline, payloads included.

### Who can reach the stream

From primitives 0.12.0 the sink listens on `127.0.0.1` unless `--host` says
otherwise. The startup line prints the address that was bound:

```text
[sse-sink] Listening on http://127.0.0.1:8080/events
```

**This is a behavior change.** On 0.11.0 and earlier there was no `--host`, the
sink listened on every interface (`0.0.0.0`), and the startup line said
`http://localhost:8080/events` regardless. The stream has no authentication, so
on every interface it handed each event, payload and all, to anyone who could
reach the port.

A browser on the same machine, and a reverse proxy in front of the sink, both
reach `127.0.0.1` and need no change. A browser on another machine, or a sink in
a container with a published port, needs the sink on a reachable address:

```toml
args = ["--host", "0.0.0.0", "--port", "8080"]
```

Prefer a specific interface address (`--host 192.168.1.20`), or a reverse proxy
that adds TLS and authentication, over `0.0.0.0` on a network you do not
control. `--host ::1` and `--host ::` select IPv6. An address the machine does
not have, or a port already in use, prints one line
(`Cannot listen on http://203.0.113.1:8080/: ...`) and exits `1`.

### Which host names it answers to

From primitives 0.12.0 the sink looks at the host every request names and
answers `421 Misdirected Request` unless it is one of:

- an IP address (`127.0.0.1:8080`, `192.168.1.20:8080`, `[::1]:8080`), whatever
  address the sink is bound to,
- `localhost`,
- the name given to `--host`, when that is a name,
- a name listed with `--allow-host` (repeatable).

The port is not compared. The startup line says which hosts are answered:

```text
[sse-sink] Listening on http://127.0.0.1:8080/events, answering to any IP address, localhost, app.example, readable from a browser by https://app.example
```

This is what stops DNS rebinding. Binding `127.0.0.1` keeps other machines out
and the absence of `Access-Control-Allow-Origin` keeps other origins out, but a
page on `attacker.example` can re-resolve its own name to `127.0.0.1`, and from
then on the browser treats the sink as that page's own origin. The one thing the
page cannot choose is the `Host` the browser sends, which stays
`attacker.example`. An address cannot be rebound and `localhost` is not the
attacker's to resolve, so those are always answered; every other name has to be
one you listed.

**This is a behavior change.** On 0.11.0 and earlier the `Host` was never looked
at. A sink reached by IP address or as `localhost` needs no change, and that
covers a published container port and an SSH port forward. What needs
`--allow-host` is a name:

| You open the stream as                                                                                                                             | Needs                                              |
| -------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| `http://127.0.0.1:8080`, `http://localhost:8080`, `http://192.168.1.20:8080`                                                                       | nothing                                            |
| `http://myhost:8080`, `http://myhost.local:8080`                                                                                                   | `--allow-host myhost`, `--allow-host myhost.local` |
| `https://app.example` through a reverse proxy that forwards the name it was asked for (Caddy by default, nginx with `proxy_set_header Host $host`) | `--allow-host app.example`                         |
| the same through a proxy that sends the upstream address as `Host` (nginx by default)                                                              | nothing                                            |

This holds whatever `--host` is: `--host 0.0.0.0` exposes the sink to other
machines and does not make it answer to their names for it. A value is a bare
host name, stored lower case and in its ASCII form. A scheme, a port, a path or
a `*` is refused with one line and exit `1`: names are compared whole, there are
no patterns, so `--allow-host '*.app.example'` would be listed and never match.
`attacker.localhost` and other names under `localhost` are names like any other
and need listing.

### Which pages can read the stream

Listening on `127.0.0.1` keeps other machines out. It does not keep out a web
page: any site open in a browser on the same machine can ask that browser to
connect to `http://127.0.0.1:8080/events`. What stops the page from reading the
reply is the browser's same-origin rule, which the server lifts by naming the
page's origin in `Access-Control-Allow-Origin`.

From primitives 0.12.0 the sink sends that header only for the origins listed
with `--allow-origin`, and the startup line says who they are:

```toml
args = ["--port", "8080", "--allow-origin", "http://localhost:3000", "--allow-origin", "https://app.example"]
```

```text
[sse-sink] Listening on http://127.0.0.1:8080/events, readable from a browser by http://localhost:3000, https://app.example
```

| `--allow-origin`      | A request from `https://app.example`                                  | A request from any other origin  |
| --------------------- | --------------------------------------------------------------------- | -------------------------------- |
| not given             | no header, the browser refuses the page                               | no header                        |
| `https://app.example` | `Access-Control-Allow-Origin: https://app.example` and `Vary: Origin` | `Vary: Origin` only              |
| `*`                   | `Access-Control-Allow-Origin: *`                                      | `Access-Control-Allow-Origin: *` |

**This is a behavior change.** On 0.11.0 and earlier the sink answered every
request with `Access-Control-Allow-Origin: *`, so every page in a local browser
could read every event. A page that reads the stream from another origin now
needs that origin listed. `--allow-origin '*'` restores the old behavior; use it
only for a stream that carries nothing you would mind a stranger's page reading.

An origin is a scheme, a host and a port, and all three count:
`http://localhost:3000`, `http://127.0.0.1:3000` and `https://localhost:3000`
are three origins. The value is stored the way a browser sends it, lower case
and without the scheme's default port, so `https://App.Example:443/` lists
`https://app.example`. A value with a path, a query or credentials, a scheme
other than `http` or `https`, the word `null`, and a wildcard host such as
`https://*.app.example` are refused: origins are compared whole, there are no
patterns.

The header is a rule for browsers and nothing more. curl, a proxy, or any
program that can reach the port reads the stream whatever the header says; that
is what `--host` and a reverse proxy with authentication are for. A proxy that
serves the stream under the page's own origin needs no `--allow-origin` at all.
`GET /health` never carries the header. `--allow-origin` and `--allow-host`
answer different questions and a page behind a proxy may need both: the first
names the origin of the page that reads the stream, the second names the host
the stream itself is asked for under.

## HTTP endpoints

| Method and path | Reply                                          |
| --------------- | ---------------------------------------------- |
| `GET /events`   | The event stream                               |
| `GET /health`   | `{"ok": true, "clients": <connected clients>}` |

Each event is one `data:` line holding JSON:

```json
{
  "id": "msg_01m2xzp97xf419pf5gz4nnjmyb",
  "type": "order.created",
  "source": "http-source",
  "timestamp": 1789860193533,
  "payload": { "order": 42 }
}
```

From a page whose origin is listed with `--allow-origin`:

```js
const source = new EventSource("http://localhost:8080/events");
source.onmessage = (e) => console.log(JSON.parse(e.data));
```

## Follow chunked results

For a command that publishes lines as it runs, subscribe directly to its SDK
stream topic. Set the idle timeout longer than the longest expected silence
between chunks.

```toml
[[sinks]]
name = "progress"
path = "~/.local/share/emergent/primitives/bin/sse-sink"
args = ["--port", "8080", "--stream-timeout-ms", "90000"]
subscribes = ["tests.output", "tests.requested"]
```

With this option, SDK frames keep their original envelope and payload. An
additional `stream` field identifies the result and its position. Ordinary
events keep the format shown above, even on a mixed subscription. Without the
option the sink forwards every message in the original format.

```json
{
  "id": "msg_01m2xzp97xf419pf5gz4nnjmyb",
  "type": "tests.output",
  "source": "runner",
  "timestamp": 1789860193533,
  "payload": { "line": "Running 18 tests" },
  "stream": {
    "id": "str_01h455vb4pex5vsknk084sn02q",
    "kind": "chunk",
    "index": 1
  }
}
```

Track each `stream.id` separately. The SDK handles interleaved streams, rejects
invalid frames and ignores duplicates. The sink exposes the following
observations without republishing them through the engine.

| `stream.kind` | Meaning                                                                                                                   |
| ------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `start`       | A result opened at index 0.                                                                                               |
| `chunk`       | Consume `payload` immediately.                                                                                            |
| `gap`         | Indices from `stream.expected` up to but excluding `stream.received` are missing. The received frame follows the warning. |
| `end`         | The result closed. Check `stream.error` for an interruption or publisher error.                                           |
| `timeout`     | The sink saw no frame for this stream within the configured interval. Completion is unknown.                              |

For example, a gap before frame 5 looks like this.

```json
{
  "payload": null,
  "stream": {
    "id": "str_01h455vb4pex5vsknk084sn02q",
    "kind": "gap",
    "index": 5,
    "expected": 3,
    "received": 5
  }
}
```

Local observations (gaps, timeouts and an interrupted end on subscription
closure) have no originating message, so they carry only `stream` and a null
`payload`. The sink tracks delivery from the engine once for all clients. A
browser that joins late or reconnects receives only subsequent events. Check
indices in the browser too and keep a result marked incomplete after a gap even
if a successful end arrives. A timeout ends tracking of that stream ID. See the
[SDK streaming guide](https://github.com/Govcraft/emergent/blob/main/docs/streaming.md).

## Development

```bash
deno fmt --check
deno lint
deno check main.ts
deno test -A
```

`args.ts` parses the arguments as a pure function, tested in `args_test.ts`. It
is the same file as topology-viewer's, byte for byte: it collects the values of
the repeatable flags a caller names and leaves their meaning to the caller, so
`--allow-origin` exists here and is an unknown argument there. `cors.ts` parses
the origins and decides the header for one request, both pure and tested in
`cors_test.ts`. `host.ts` parses the `--allow-host` names and decides
`(Host header, bound address, allowed hosts) -> accept | refuse`, pure and
tested in `host_test.ts`, and like `args.ts` it is the same file as
topology-viewer's, byte for byte. `http.ts` answers one request against an
interface, so `http_test.ts` drives it with plain `Request` objects and no
listening socket. `main.ts` is the shell: arguments, the client set, the engine
connection and `Deno.serve`.
