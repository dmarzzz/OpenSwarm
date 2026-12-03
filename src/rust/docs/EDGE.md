# The edge

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

`openswarm edge` is the one door out of every guest (SPEC §3.2, ADR 0002). It listens on one socket per agent; the
socket a request arrives on **is** the agent. It drops anything identity-shaped from the request, adds the agent's
identity and an HMAC tag, applies the agent's limits, and routes to the world server or the gateway over their private
unix sockets. Code: `crates/openswarm-edge`.

```
openswarm edge --config <edge.json> --access <access.jsonl>
```

Once every listener is bound it prints one line, `{"ok":true,"listeners":[{"agent":…,"unix":…}|{"agent":…,"tcp":…}]}`,
then serves until SIGINT or SIGTERM. On stop it removes its unix sockets and stops accepting; idle connections close at
once, requests in flight get 5 s to finish, then are cut (logged with `refused: "edge stopped"`); it exits once every
request's access line and every connection's close line is written. If `access.jsonl` cannot be written, the edge
stops routing (each new request gets 503 `access log unavailable` and a close) and exits with an error: a request it
cannot record is one it must not route. `connections.jsonl` never stops the edge (below).

## Config (`edge.json`)

```json
{
  "agents": [
    {"agent": "agent-1", "unix": "/run/x/sock/agent-1/edge.sock"},
    {"agent": "agent-2", "unix": "/srv/jail/vm-2/v.sock_4000"},
    {"agent": "agent-3", "tcp": "127.0.0.1:41003"}
  ],
  "world": "/run/x/world.sock",
  "gateway": "/run/x/gateway.sock",
  "secret_file": "/run/x/edge.secret",
  "limits": {"rps": 20}
}
```

| Key | Meaning |
|---|---|
| `agents[].agent` | the agent id: 1–64 of `[A-Za-z0-9._/-]`, unique |
| `agents[].unix` | a unix listener path chosen by the provider. Firecracker: the VM's vsock UDS is `<dir>/v.sock` and guest port 4000 lands on `<dir>/v.sock_4000`, so that is the path |
| `agents[].tcp` | a loopback TCP address, for the `process` provider only; non-loopback is refused. Port 0 picks one (reported in the ready line) |
| `world` | the world server's unix socket |
| `gateway` | the gateway's unix socket; absent means `/v1/*` answers 503 |
| `secret_file` | the run's edge secret: a regular file ≤ 4096 bytes; its content with surrounding ASCII whitespace removed keys the tag and must be ≥ 16 bytes (`openswarm_proto::tag::read_secret`, the loader the world server and the gateway use too). Must not be readable by group or others |
| `limits` | per-agent limits, below; every field optional |

Unknown keys are refused. Exactly one of `unix`, `tcp` per agent. No two agents may share a listener (the same unix
path, after folding `.` and repeated `/`, or the same TCP address; port 0 excepted), and no listener may be the
world or gateway socket: two agents on one socket would share one identity.

**Unix listeners** are created mode 0600 inside a directory that is mode 0700 and owned by the edge's uid: the edge
creates the directory (0700) if it is missing, and refuses one that is a symlink, open to group or others, or owned by
anyone else (its owner could unlink the socket and bind their own, taking that agent's identity). A stale socket at the path (nothing accepts on it) is
replaced; a live socket or any other file there is refused. The provider then hands that one socket to that one sandbox.

## Routing

| Path | Goes to | Body cap | Stream |
|---|---|---|---|
| `/world/wait` | world socket | `world_max_body_bytes` | always; counts against `max_parked_waits` |
| `/world/*` (any other) | world socket | `world_max_body_bytes` | if the reply is `text/event-stream` |
| `/mcp` | world socket | `world_max_body_bytes` | if the reply is `text/event-stream` |
| `/v1/*` | gateway socket | `model_max_body_bytes` | if the reply is `text/event-stream` |
| `/edge/health` (GET, no body) | the edge: `{"ok":true,"agent":…,"limits":{…}}` | | |
| anything else | 404 | | |

The path and query are forwarded unchanged. Only origin-form targets are accepted, and a path that a lenient parser
could read as a different path is refused with 400: dot segments, empty segments (`//`), any percent escape in the path
(the edge routes on the exact bytes it forwards, so `/world/%77ait` must not reach an upstream that decodes it to
`/world/wait`), a backslash, a fragment. The query is not inspected. Methods: `GET`, `POST`, `DELETE`; others get 405.

Replies stream back as they arrive (SSE from the gateway, long-poll from `/world/wait`): each upstream read is written
to the guest at once.

## Headers

From the guest, dropped before forwarding:
- every header starting with `x-openswarm-`;
- credentials: `authorization`, `proxy-authorization`, `x-api-key`, `api-key`;
- hop-by-hop and framing: `host`, `connection`, `keep-alive`, `proxy-connection`, `te`, `trailer`,
  `transfer-encoding`, `upgrade`, `content-length`, `expect` (the edge frames the upstream hop itself).

Added by the edge (constants in `openswarm_proto`):

| Header | Value |
|---|---|
| `x-openswarm-agent` | the agent id of the listener |
| `x-openswarm-request` | `agent-N-K` (SPEC §3.2): the agent's short name without its box and `K` counting from 1 per agent (continued across an edge restart, see `access.jsonl`), so unique within the run |
| `x-openswarm-tag` | hex HMAC-SHA256 over `"<agent>\n<request>"` keyed with the edge secret |

The world server and the gateway check the tag with `openswarm_proto::tag::verify(secret, agent, request, tag)`
(constant time) and refuse anything without a valid one.

Added to every reply the edge sends a guest, edge-made or relayed (`openswarm_proto::HDR_RESPONSE_REQUEST`):

| Header | Value |
|---|---|
| `OpenSwarm-Request-Id` | the authenticated request id the request was handled under, `agent-N-K`, so a guest's own observation of the exchange joins `access.jsonl`, the gateway's lines and the `act` input's `req` |

The edge drops a copy of that header from a guest's request and from an upstream's reply before adding its own,
so the value is always the edge's. A request the edge never answered (the guest left, a cut connection, a request
never sent) has no id on the guest side, and nothing invents one; the guest client (`guest/swarm/src/http.rs`,
`Resp.req`) keeps it as nullable. Upstream requests carry `host: openswarm`, an exact
`content-length`, and `connection: close` (one upstream connection per request).

## HTTP and limits

HTTP/1.1 only (anything else: 505). Guest connections are keep-alive unless the guest sends `connection: close`.
Between requests a connection that has carried one waits only `keepalive_idle_ms` for the next: a guest client that
keeps an idle connection in its pool, or closes one over vsock (which carries no close, so the edge would otherwise
see it only when the guest forwarder's 5 s drain ends), gives the agent's slot back within it. The trade-off is reuse:
a client that pauses longer between requests on one connection reconnects, which costs a connect and an accept.
Request bodies must be sized with `content-length`; `transfer-encoding` gets 411 and conflicting lengths 400, which
also rules out request smuggling. These checks apply to every route, `/edge/health` included. `expect: 100-continue` gets `100 Continue` once the length is within the cap; any
other `expect` gets 417.

Limits apply per agent; every agent has its own bucket and counters. The defaults for parked waits, connections, head
size, body sizes and the idle timeout are also the SPEC §4.1 ceilings: a config may lower them, and one that raises any
of them is refused. `keepalive_idle_ms` is not a ceiling: it may be raised to 60 s, and the smaller of it and
`idle_timeout_ms` applies.

| Limit | Default | Over it |
|---|---|---|
| `rps`, `burst`: token bucket over every request (including 404s and `/world/wait`) | 20 /s, 40 | 429, `retry-after` = seconds until a token |
| `max_parked_waits`: `/world/wait` open at once | 2 | 429, `retry-after: 1` |
| `max_connections`: open connections | 8 | 429, `retry-after: 1`, then close |
| `max_head_bytes`: request line + headers (also > 64 headers) | 16 KiB | 413, close |
| `world_max_body_bytes` | 4 KiB | 413, close (refused before the body is read) |
| `model_max_body_bytes` | 4 MiB | 413, close |
| `idle_timeout_ms`: no request and no byte; also any single read or write to the guest, upstream response-body silence, and world response-head silence | 60 s | close (408 if mid-head or mid-body; 504 if a world upstream is silent before its reply starts) |
| `keepalive_idle_ms`: no byte between requests, once the connection has carried one (the wait for its first request is `idle_timeout_ms`) | 1 s | close, logged `how: "idle"` without the linger (no reply was sent) |
| `request_timeout_ms`: head, body and the whole reply on world routes and `/mcp`, except streams | 30 s | 504 before the reply starts, else close |
| `model_request_timeout_ms`: the same on `/v1/*` (a non-streamed completion can take minutes) | 600 s | 504 before the reply starts, else close |

Streams (`/world/wait`, and any reply that is `text/event-stream`) have no total cap once the reply starts (`/world/wait`
none at all, since it parks ≤ 25 s by SPEC §4.1), but the upstream may not go silent longer than `idle_timeout_ms`.
Waiting for the gateway's model response head uses `model_request_timeout_ms` rather than the
ordinary idle limit. A buffered completion can compute for more than sixty seconds without sending a
response head. Guest uploads, upstream connection establishment, request forwarding and response-body
reads retain the idle limit. The model's total deadline still bounds all non-streamed responses.

Order of checks: head size and syntax, rate, method, target, route, body size, parked waits. Edge-made errors are JSON,
`{"ok":false,"error":"<why>"}`. A refusal that leaves body bytes unread closes the connection. After closing, the edge
drains what the guest is still sending (≤ 1 MiB, ≤ 1 s) so the guest reads the reply rather than a broken pipe.
An unreachable upstream is 502.

## `access.jsonl`

One `openswarm_proto::Access` line per request, appended (file mode 0600, tightened if the file already exists; a
non-regular file is refused), written by one writer and flushed per batch. Request ids continue from the highest
`agent-N-K` already in the file (a file from before the one spelling, `local/agent-N-K`, counts too), so a restarted
edge in the same run never reuses one. Fields:
`at_ms` (wall clock at the first byte), `agent`, `request`, `method`, `path` (without query, ≤ 256 chars), `status`
(0 if the guest left before a reply), `ms`, `bytes_in`, `bytes_out`, and `refused` with the reason for anything the edge
refused or cut short (`rate limited`, `too many parked waits`, `connections`, `body too large`, `no such route`,
`upstream unavailable`, `client closed mid-body`, `upstream broke mid-reply`, `edge stopped`, …).

## `connections.jsonl`

One `openswarm_proto::Connection` line per connection event, in a file beside `access.jsonl` (same mode, append-only
and single-writer rules, 64 MiB retained). The access log records requests; this records what held each agent's
connection slots, so a burst of new connections can be told from idle keep-alive connections that kept theirs. Every
field is the edge's own: `agent` is the listener's, never anything the guest sent.

It is a diagnostic, not evidence, and never gates the run. At its cap (less 1 KiB kept for the purpose), on a record
over 4 KiB or on a failed write, the edge appends one `truncated` line with `why` (best effort, within the cap), says so
on stderr, logs no more connections and goes on routing; shutdown does not fail for it. A log that cannot be opened at
start (not a regular file, or already over the cap) is reported on stderr and the edge runs without one. An edge that
crashes leaves `open` lines without their `close`.

| `event` | When | Fields beside `at_ms`, `agent`, `conn`, `open` |
|---|---|---|
| `open` | a connection took a slot | none |
| `close` | the connection ended and gave its slot back (written after the linger, so `ms` is the whole hold) | `ms` (held for), `requests` (carried), `idle_ms` (since its last request, or since the open if it carried none), `how` |
| `refused` | every slot was taken: 429 and a close | `request`, the id of the refusal's `access.jsonl` line (`refused: "connections"`) |
| `truncated` | the last line this edge process writes: cap reached or a write failed (a restarted edge may append more) | `why`; `agent` is empty, `conn` and `open` are 0 |

`conn` numbers connections from 1 across all agents and continues from the highest in the file after a restart; an
`open` and its `close` share it. On `open` and `close`, `open` is the agent's connections holding a slot just after the
event, as the slot semaphore reports it: approximate under concurrent accepts and closes. On `refused` it is the agent's
slot limit, since a refusal means every slot was taken. Lines are queued from concurrent connection tasks, so their
order in the file may differ from `at_ms` order. `how` is `client` (the guest closed or a write to it failed),
`idle` (nothing arrived within the idle timeout, or within `keepalive_idle_ms` after a request; `idle_ms` tells which), `drain` (between requests when the edge stopped), `cut` (a request in
flight at the end of the shutdown grace), `closed` (a request ended it: `connection: close` or a closing refusal) or
`error` (an upstream failed mid-reply, or a record could not be written).

## Tests and numbers

`cargo nextest run -p openswarm-edge` drives the edge over per-agent sockets against fake world and gateway servers
(identity, stripping, routing, 413, 429, streams, malformed input). `cargo nextest run -p openswarm` runs the
subcommand as a process. The load test is ignored by default:

```
cargo nextest run -p openswarm-edge --release --run-ignored only --no-capture
```

It sends 50 agents × 200 requests (keep-alive, one socket per agent, concurrent) to a fake world and reports
throughput and the latency the edge adds over going to the fake world directly.
