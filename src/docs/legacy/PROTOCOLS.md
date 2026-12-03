> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`SPEC.md`](../../rust/docs/SPEC.md).

# Protocols and compatibility

OpenSwarm exposes world tools over MCP at the edge's `/mcp` endpoint. The
implementation uses the official Python SDK, pinned to `mcp==2.3.0`; its resolved
dependencies and distribution hashes are recorded in `uv.lock`.

The tested primary revision is **2026-07-28**, using stateless Streamable HTTP
and `server/discover`. The same endpoint also passes official SDK client tests
for the **2025-11-25** initialize handshake. These tests cover discovery, tool
schemas, structured results, actions, waits, concurrent identities and replay.
They do not establish compatibility with every client application or with OpenEnv.

The [official SDK release](https://github.com/modelcontextprotocol/python-sdk/releases/tag/v2.3.0)
supplies protocol processing. The
[2026 transport specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports)
defines per-request metadata and cancellation; the
[2025 transport specification](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)
defines the legacy handshake, HTTP version header and Origin requirements.

## World tools

| Tool | Arguments | Result |
| --- | --- | --- |
| `world_view` | none | Caller's private observation and public state |
| `world_rules` | none | Rules, action descriptions and action budget |
| `world_act` | `action`: game action object, including its `a` name | Accepted action or game refusal |
| `world_wait` | `since`: event cursor, `topics`: topic names, `timeout`: seconds | Fresh observation after change, closure or timeout |
| `world_messages` | optional `since`: message cursor, `limit`: 1–200 | Caller's bounded inbox page |

All tools return JSON structured content. Game refusals are ordinary
`{"ok":false,...}` results; invalid tool arguments and unavailable worlds use
MCP tool errors. Unknown tool names are SDK errors. A successful transport
exchange is not proof that an action was accepted: inspect `ok`.

`world_act` is not idempotent. A dropped response does not prove the action was
unapplied. Read the world before choosing a subsequent action; the client must
not automatically retry a write. Waits have no model call and consume no model
budget. There are at most two parked waits per agent, each at most 25 seconds.

## Identity and transport boundary

`MCPWorld(sequencer, identity).mount(edge)` mounts the SDK's ASGI application
inside the existing aiohttp edge. It uses the same port, rate limits and request
concurrency limit as the HTTP API. The bridge constructs ASGI `client` directly
from the original socket peer; it never uses a forwarded address. Do not deploy
the internal ASGI application separately without equivalent edge limits.

Guest identity is the configured peer-address mapping. Guests send no credential.
`X-Agent-Id`, forwarding headers, guest Authorization, duplicate HTTP headers,
explicit identity arguments and session IDs are refused. Identity is stored in a
request-local ContextVar while SDK handlers run. The edge must still be fenced
at the host network layer; source-address mapping alone is not a sandbox.

The development rehearsal uses distinct ephemeral tokens accepted only on
loopback. These tokens are a declared development mechanism, never guest
credentials. Concurrent SDK-client tests check that these callers cannot inherit
each other's request context or read each other's private messages.

Host validation is enabled; default authorities are loopback hosts. A real box
must explicitly configure `allowed_hosts` for its tap-side edge addresses. Origins
are denied unless configured in `allowed_origins`; clients without Origin are
permitted. There is no CORS browser access or forwarded-proxy mode. `GET` and
`DELETE` return 405 because this endpoint exposes no standalone event stream or
MCP session. Responses use JSON. Request bodies are capped at 8 KiB, response
bodies at 1 MiB and edge request lifetime at 30 seconds.

TCP admission happens before constructing the HTTP parser. Each configured guest
peer has at most eight sockets, with 1,024 sockets across the edge. Rehearsal uses
a separate aggregate limit of 512 because all callers share loopback. Unknown
guest peers are dropped immediately. Initial headers have a fixed five-second
deadline that partial bytes cannot renew. Disconnects cancel request handlers
and release their request and wait slots. Real-socket tests cover these bounds;
the aiohttp integration is pinned and must be retested on dependency upgrades.

In protocol 2026-07-28, closing an in-flight request cancels a parked wait; tests
verify its slot is released and the world remains available. In the older
protocol, SDK cancellation semantics apply and the wait's own timeout is the
backstop. Cancellation cannot undo an action already committed to the input log.

## Recording and replay

`openswarm.worlds.replay.replay(config, inputs, finish=False)` is a pure reducer.
It verifies input sequence and timestamp order. The default `finish=True`
reproduces the predecessor's implicit time-limit closure for complete recordings.
New sequencers record due timer advances as ordered `tick` inputs, including
duration closure. A replica therefore reaches the same timer state without
consulting its own clock. Polls with no due timer add no input or file sync.

`openswarm.replay.check(run_dir)` verifies all required evidence files, every
event and the complete deterministic final state. The caller selects a trusted,
host-owned run directory; this is not an arbitrary guest-directory collector.
Leaf files use bounded `O_NOFOLLOW`/`O_NONBLOCK` reads and descriptor-level
regular-file checks. Ancestor directories must remain under host control; leaf
checks do not establish that an arbitrary path's ancestors are trusted.

One-shot records are synced in a temporary file and published atomically without
replacing an existing record. Failed publication removes a new final record on a
best-effort basis and poisons the sequencer. Replay verifies the bytes currently
read and world determinism; it does not certify storage crash durability, runner
completion, model accounting or sandbox teardown. Those need separate evidence.

The explicit `legacy=True` mode is only for the unchanged predecessor fixtures.
It permits their nondeterministic service statistics and old final counters
captured before late refusals, while still comparing every event and score.
New OpenSwarm runs use the default strict check. Replaying a scripted fixture
proves deterministic compatibility, not model competence or guest isolation.

## Current compatibility limits

The HTTP routes are OpenSwarm-specific. No Gym step loop, OpenEnv provider/API
compatibility or ATIF trajectory compatibility is claimed by the MCP tests.
External world bundles remain refused until a separate sandboxed world host is
available. MCP tool schemas describe the transport; `world_rules` describes each
game's action contract.

Run the protocol evidence with:

```sh
uv run pytest tests/test_mcp.py tests/test_worlds.py -q
```
