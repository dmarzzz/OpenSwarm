# The world server

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

`openswarm world` is the live process around the engine (SPEC §3.1): it owns the clock, orders inputs (the
sequencer), parks and wakes waits, serves the agent API and MCP to the edge, the control API to the orchestrator and
the read-only observer API, and writes the run's logs. Code: `crates/openswarm-world`.

```
openswarm world --config <world.json> --socket <world.sock> --control <control.sock> \
  --observer 127.0.0.1:<port> --out <run dir> --edge-secret-file <path> (--program "<cmd>" | --native echo)
```

- `world.json`: the engine config the orchestrator resolved (SPEC §3.4), a JSON object ≤ 1 MiB.
- `--socket`: the agent socket; only the edge connects. `--control`: the orchestrator's socket. Both are unix sockets
  of mode 0600; a stale socket at the path is replaced, any other file there is an error.
- `--observer`: a loopback address (anything else is refused); port 0 picks one.
- `--program`: the world program, a JSON array of argv (`["uv","run","python","-m","openswarm.host","market"]`) or
  words split on whitespace; no shell. Its stderr goes to `<run dir>/logs/world-program.log`. `--native echo` hosts
  the native echo world instead (benchmarks, tests).
- `--edge-secret-file`: the run's edge secret, read with `openswarm_proto::tag::read_secret` (SPEC §3.2).

Once every listener is bound it prints one line on stdout,
`{"ok":true,"socket":…,"control":…,"observer":"127.0.0.1:<port>"}`, then serves until SIGTERM or SIGINT, which close the
game (reason `the world server was stopped`), write `final.json`, give woken callers up to 2 s to get their replies,
remove both sockets and exit 0. A log it cannot write stops it with an error (exit 1): an input it cannot record is one
it must not apply.

## The sequencer

One OS thread owns the engine (a world program may take up to 5 s to answer, so it is not an async task). Every request
reaches it as a job on a channel; nothing else touches the engine. Between jobs it sleeps until the next deadline: the
engine's next timer (`engine.next_timer()`, then `advance`), a held action, a wait's timeout, the next `*` broadcast
or the next stats sample.

- **Time:** arena time is whole ms of a monotonic clock since start plus the wall-clock epoch at start, recorded in
  `config.json` as `clock.epochMs`. Input times never go backwards and still read as dates.
- **Inputs before effects:** the engine hands every input (`open | act | close`, numbered `seq`) to the input log
  before applying it. The log is the `InputLog` trait (`crates/openswarm-world/src/log.rs`); v0.1's implementation,
  `FileInputLog`, writes `inputs.jsonl` with one write per line (no buffering). The trait is the seam for v0.3's
  split, where the sequencer appends to a replicated log and replicas apply what it ordered.
- **Events** go to `events.jsonl` as the engine emits them (buffered, flushed after every job and before any
  `final.json`), and the observer is told only after the flush.
- **Replay:** `config.json` + `inputs.jsonl` through `openswarm_engine::replay` give `events.jsonl` and `final.json`
  byte for byte (SPEC §3.5). The integration tests check this for the echo world and the Python `market` world.

## Agent API (the world socket)

Every request must carry the edge's `x-openswarm-agent`, `x-openswarm-request` and a valid `x-openswarm-tag`
(SPEC §3.2): otherwise 401 `missing or invalid edge tag`. An agent id the game does not have is 403. The edge's
`<box>/<name>` id is read as `<name>` on box `local`. Errors are `{"ok": false, "error": …}`.

| Route | Reply |
|---|---|
| `GET /world/rules` | `{ok, task, rules, actions, budget, channels, durationS, youMayWrite, waitTopics}` (`say` is listed when channels are on) |
| `GET /world/view?since_msg=n` | the engine's view merged with the world's (SPEC §3.4), `stubMove` included when configured |
| `POST /world/act` | body ≤ 2 KiB (413 over). `{ok: true, …, heldMs}` (200) or `{ok: false, error, …}` (400) |
| `GET /world/messages?since=&limit=&from=&channel=` | a page of the inbox, plus `cursor` |
| `GET /world/wait?since=&topics=a,b&since_msg=&timeout_s=` | `{ok, ready: [topics], cursor, state, timedOut}` |
| `POST /mcp` | MCP, below |

- **Act held for rate:** an action early for its rate by at most 6 s is held until `next_allowed`, then applied and
  answered (`heldMs` says how long); one held action per agent, another one meanwhile is applied (and refused for its
  rate) at once. Later than 6 s, it is refused at once. After the close every act is refused without reaching the
  record.
- **Wait:** topics from `openswarm_proto::TOPICS` (default `mine,messages`, at most 8); `since` defaults to now;
  `timeout_s` ≤ 25 (default 25, `0` answers at once). A wait whose topic already changed after `since` answers at once;
  otherwise it parks. At most 2 parked waits per agent: a third is 429 with `retry-after: 1`. Before the open every
  wait also listens on `open`. Wakes for one agent or a team answer its waits at once; wakes for everyone (`*`) are
  batched, at most one sweep per 250 ms; the open and the close wake every wait at once. A timeout answers
  `{ready: [], timedOut: true}`.
- Not a valid number in a query → 400; another method on a known route → 405; any other path → 404.

## MCP (`POST /mcp`)

Streamable HTTP with JSON replies, JSON-RPC 2.0, one request object per POST (no batches), body ≤ 4 KiB. No sessions:
the agent is the edge's tag on every request. Methods: `initialize` (protocol versions `2025-06-18`, `2025-03-26`,
`2024-11-05`; the newest is offered for any other), `ping`, `tools/list`, `tools/call`; notifications get 202 with no
body. Tools `rules`, `view`, `act`, `say`, `messages`, `wait` call the same operations as the routes above (`say`'s
arguments `{to, text}` become the action `{"a":"say",…}`; `wait`'s `topics` is a list). A tool result carries the
reply as `structuredContent` and as one text item, with `isError` when the route would not have answered 200. An
unknown tool is error -32602; an unknown method -32601.

## Control (the control socket)

| Route | Does |
|---|---|
| `POST /control/open` | opens the game: `{ok, opened, state, cursor}` |
| `POST /control/close` | body `{"why": "…"}` (optional; one printable line ≤ 200 characters, default `closed by the operator`). Closes the game if it is open, writes `final.json` atomically, flushes the logs, then answers `{ok, closed, state, closeReason, final}`. A second close is a no-op (`closed: false`) |
| `GET /control/state` | `{ok, task, state, inputs, events, opened, gameMs, closeReason, worldFailed, agents, waiters, held, clockEpochMs}` |

**Close reasons:** the time limit (the engine's `_close` timer), the operator (`/control/close`), a failed world (the
engine closes with the failure), SIGTERM/SIGINT (`the world server was stopped`). Every close writes `final.json`;
if anything after the close changes the record, it is written again.

## Observer API (loopback TCP)

Read-only (any method but `GET` is 405), no identity. It shows what the event stream already says, never an agent's
view or inbox.

| Route | Reply |
|---|---|
| `GET /health` | `{ok, task, state, events, inputs}` |
| `GET /state` | `{task, state, inputs, events, gameMs, durationS, secondsLeft, agents, teams, unit, closeReason, worldFailed, standings}` |
| `GET /events?since=n` | the events after `n` as JSON lines (the lines of `events.jsonl`), at most 50,000 per page |
| `GET /events/stream?since=n` | server-sent events: `id: <n>` / `data: <event>` for every event after `n` (or `Last-Event-ID`), live; a comment every 15 s; ends after the game has closed and every event is sent |
| `GET /final` | `final.json` once written, else 409 |

The observer reads events from `events.jsonl` itself (the server keeps 8 bytes per event in memory, the line's end).
`/state`'s standings come from the `score` events as they are emitted (each agent's last `value` and `rank`; 0 and
rank 1 before any), never from a call into the world, so no observer can stall the sequencer with a world program's
round trip. A `since` past the published events starts the stream at the newest event. A failed `accept` (out of file
descriptors) is logged and backed off, 10 ms doubling to 1 s; a close answers every held action at once with `the
game is closed`.

## Logs (the run directory)

| File | What |
|---|---|
| `config.json` | `world.json` plus `clock.epochMs`, written atomically at start (the engine's config for replay) |
| `inputs.jsonl` | every input, written before it is applied |
| `events.jsonl` | every event, as emitted |
| `final.json` | the final state, written atomically on close |
| `stats.jsonl` | every 2 s: `t, state, gameMs, requestsPerS, actionsPerS, waitsPerS, viewsPerS, inputsPerS, actP50Ms, actP95Ms, loopLagP95Ms, loopLagMaxMs, waiters, held, inputs, events` |
| `logs/world-program.log` | the world program's stderr |

A record file that already holds anything is refused at start: a run directory is written by one world server.
`actP50Ms`/`actP95Ms` time an act from its arrival (or its release, when held) to its answer; loop lag is how late
the sequencer woke for a deadline.

## Performance

`cargo nextest run -p openswarm --release --test world_cli --run-ignored only --no-capture` runs the throughput test:
N fake agents (`OSW_TP_AGENTS`, default 200) act in a closed loop for 10 s over keep-alive connections against the echo
world. With 8 agents the server does ~53,000 actions/s at p50 0.14 ms; with 200 it does ~6,300/s, bound by the engine
(echo's every ping re-ranks the 200 agents and emits ~100 score events), so a closed loop of 200 queues to p50 ~31 ms.

## Native profile and the peer matrix

Every unix listener authenticates its kernel peer UID before reading a byte (`openswarm_world::access`,
`docs/RUST_SERVICE_COMPOSITION.md`): the agent socket expects the edge UID, the control socket the coordinator UID,
the observer socket the registered observer UID, all from one `NativeRoleUids`. A mismatch drops the connection
unread and unanswered and counts it (`GuardedListener::refused`). The development profile (`openswarm world`) expects
the current UID on every socket and keeps the loopback observer; the native profile (`run_native`) binds `agent.sock`,
`control.sock` and `observer.sock` at `0660` with per-caller groups inside a precreated endpoint directory reached
through root-owned ancestors, refuses a loopback observer, checks it runs as the registered world UID, and journals
only through the Witness seam. Native units must not use systemd socket activation: `SO_PEERCRED` reports the
credentials of whoever called `listen()`.

The mandatory native matrix test, `crates/openswarm-world/tests/access.rs::native_matrix`, runs real distinct UIDs
and **fails** when invoked without its fixture; the portable tests in the same file prove the contract elsewhere.
Root provisions the fixture on the Linux worker as follows and runs:

```sh
sudo -E env OPENSWARM_NATIVE_ROLE_UIDS=... OPENSWARM_NATIVE_ENDPOINT_GROUPS=... \
  cargo test -p openswarm-world --test access native_matrix -- --ignored --nocapture
```

| Requirement | Form |
|---|---|
| Platform | Linux, run as root (UID 0); `setpriv` (util-linux) on `PATH` |
| `OPENSWARM_NATIVE_ROLE_UIDS` | `coordinator=UID,edge=UID,world=UID,gateway=UID,witness=UID,observer=UID`: all six, any order, distinct, nonzero; no passwd entries needed |
| `OPENSWARM_NATIVE_ENDPOINT_GROUPS` | `agent=GID,control=GID,observer=GID`: three distinct groups (suggested names `osw-ep-agent`, `osw-ep-control`, `osw-ep-observer`); no membership needed, `setpriv` grants them to the child world |
| `OPENSWARM_NATIVE_RUN_DIR` | optional, default `/run`: a root-owned `0755` directory under root-owned, non-writable ancestors; the test creates and removes `<dir>/openswarm-native-<pid>/` (`endpoints/`, world-owned `0750`, group `agent`; `reports/`) |

The test re-executes its own binary through `setpriv` as the world UID (with the three groups) and as each probe UID,
and asserts: a child started as the coordinator UID is refused before binding; socket modes `0660`, groups and the
directory's owner and mode; every forbidden UID on every socket (every other role, root, an unregistered UID)
connects, sends a request first, and receives zero bytes; the authorized UID gets `200`; the refusal counters equal
the probe counts and each socket accepted exactly one connection; a bounded shutdown aborted nothing and unlinked the
sockets. Receipts go under `.runs/rust-migration/native/`.
