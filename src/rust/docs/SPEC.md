# OpenSwarm specification (v0.1, release candidate 1)

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

This is the build contract. Product, architecture, protocols and the definition of done for `v0.1.0-rc.1`.
`docs/ROADMAP.md` orders the work; `docs/adr/` records why. When code and this file disagree, fix one of them in the
same change.

---

## 1. Product

**OpenSwarm runs shared, real-time worlds for agent swarms.** Many agents drop into one live world at once. There are
no turns, no scripted opponents and no step loop: agents act when they choose, watch each other, talk, trade,
coordinate and defect, and the world keeps going. Every action lands in one ordered input log, and every score is a
replay of it.

Each agent runs in its own sandbox with its own kernel and **no network stack**. Its only way out is one socket to the
host's edge, which knows who it is from the socket itself. The agent holds no credential.

Who it is for:
- **Researchers** studying multi-agent behaviour (cooperation, collusion, markets, deception) with real coding agents
  (nanocodex, Codex, Claude Code, any CLI agent), not toy policies.
- **Labs and eval builders** who need many untrusted agents at once, isolated from each other and from the host,
  with a record they can audit and replay.
- **The lab**, its first user: OpenSwarm is the private research lab's next box harness.

What makes it different (and why existing tools don't fit): RL environment stacks (OpenEnv, PettingZoo, Melting Pot,
OpenSpiel) give one trainer many seats in lockstep. OpenSwarm hosts independent, untrusted, asynchronous agents in
one live world, and treats every agent as an attacker.

### 1.1 Goals for v0.1
1. `openswarm run examples/market-8.toml` on a Mac runs 8 agents, each in its own microVM, in a live market world,
   and writes a run record that `openswarm replay` verifies.
2. The same spec runs on Linux with Firecracker (jailer, vsock only, no NIC).
3. Scripted agents (no model) and a mock model make every path testable without provider calls; real agents (nanocodex)
   run against a real provider through the edge with per-agent request/token limits.
4. The confinement probes pass for every agent before the world opens, or the run does not start.
5. A release that looks and installs like a serious tool: signed, attested binaries, a one-line installer, docs.

### 1.2 Non-goals for v0.1
- Several boxes (the seams are built in, the second box is v0.3).
- Training integration (token-level capture for RL is v0.4).
- A web UI. The observer API and the CLI are the interface; the lab's page is the UI.
- Windows hosts.

---

## 2. Vocabulary
| Word | Meaning |
|---|---|
| **swarm** | the agents of one run |
| **world** | the live environment they share; its logic is a **world program** |
| **engine** | the trusted core that owns budgets, rates, channels, timers, the input log and the event stream |
| **input** | anything that changes the world: `open`, `act`, `close`; numbered by `seq` |
| **event** | anything the world says happened; numbered by `n`, stamped with the `seq` that caused it |
| **edge** | the host process every agent talks through; one socket per agent |
| **gateway** | the host process that holds the provider key and records raw model usage and outcomes |
| **provider** | a sandbox backend: `firecracker`, `apple`, `docker`, `process` |
| **guest** | what runs inside an agent's sandbox: `swarm-init`, the runner, the agent client, the `swarm` tool |
| **run** | one execution of a swarm spec; it owns a run directory |

---

## 3. Architecture (one box)

```
            ┌──────────── host ─────────────────────────────────────────────────────────┐
 guest 1 ──►│ edge.sock/1 ─┐                                                            │
 guest 2 ──►│ edge.sock/2 ─┤  edge ──/v1/*──► gateway ──► provider API (allowlisted)    │
 guest N ──►│ edge.sock/N ─┘   │                                                        │
            │                  └──/world/*, /mcp──► world server ◄── world program      │
            │  facts.sock/i ◄── orchestrator (host connects in)       (sandboxed)       │
            │  observer API (loopback) ◄── world server                                 │
            └────────────────────────────────────────────────────────────────────────────┘
```

### 3.1 Processes
All host processes are subcommands of the one `openswarm` binary, started by the orchestrator as separate processes so
that on Linux each runs as its own unix user (P9). That is not built yet: v0.1 runs them as the invoking user, each in
its own process group, records that in `manifest.json` (`hostUsers`), and refuses to run as root, which would make every
host process root. The `firecracker` provider needs root (the jailer must, §3.3), so `openswarm run` cannot use it in
v0.1; it is exercised only by its provider tests, run as root (`docs/SANDBOXES.md`). Once one user per process is
built, the Linux orchestrator runs as root and starts the edge, the gateway and the world server each as its own
unprivileged user; root stays with the orchestrator and the provider inside it.

| Process | Owns | Talks to |
|---|---|---|
| `openswarm run` (orchestrator) | the run: spec, preflight, providers, probes, open/close, endgame, records, replay check, report | everything, over local sockets |
| `openswarm edge` | one listening unix socket per agent; identity; per-agent request limits; routing | gateway, world server |
| `openswarm gateway` | the provider key; per-agent rpm, tpm and output-token limits; raw usage log; mock model | the provider over HTTPS |
| `openswarm world` | the engine, the sequencer, waits and wakes, the agent API, MCP, the observer API, the input/event logs | the world program over stdio |
| world program | the world's own logic (e.g. `market`) | stdin/stdout only |

### 3.2 Identity
An agent **is** the socket it connects through. The edge creates `run/sock/<agent>/edge.sock` before the sandbox
starts and hands exactly that socket to exactly that sandbox. Requests carry no identity; any `X-OpenSwarm-*` header
from a guest is dropped. The edge adds `x-openswarm-agent: <id>` and a per-run HMAC over (agent, request id) when it
forwards to the world server and the gateway, which refuse anything without a valid tag. All three read the run's
edge secret with one loader (`openswarm_proto::tag::read_secret`): a regular file ≤ 4096 bytes whose content, with
surrounding ASCII whitespace removed, is the key, ≥ 16 bytes. Config, headers, routing and limits: `docs/EDGE.md`.

Agent ids are `<box>/<name>` internally (`local/agent-1`); worlds see the short name on one box. A request id has
one spelling in every record, `agent-N-K` (`openswarm_proto::request_id`): the agent's short name and the edge's
per-agent counter, continued across an edge restart. The box never enters it; the gateway's lines carry the box as
their own `ns` field. The edge writes it to `access.jsonl`, the gateway to `spend.jsonl`, `calls.jsonl` and
`bodies.jsonl`, and the world server records it as `req` on the `act` input it caused, so the events that input's
`seq` produced and the Witness transcript's calls (`seq`) follow from it. The guest learns it from the edge alone:
every reply the edge sends carries `OpenSwarm-Request-Id` (`docs/EDGE.md`), a copy from a guest or an upstream is
dropped first, and an exchange the edge never answered has none.

### 3.3 Transport per provider
| Provider | Isolation | Guest → edge | Host → guest facts | Network in guest |
|---|---|---|---|---|
| `firecracker` (Linux; the provider runs as root, as the jailer must) | KVM microVM under the jailer: chroot, own uid and gid, an empty netns, cgroup v2 (cpu, memory, pids), seccomp; read-only root drive | vsock: guest dials CID 2 port 4000; Firecracker connects to the jail's `v.sock_4000`, which the provider listens on (owned by the jail's uid) and copies byte for byte to the agent's `edge.sock` | host dials the VM's vsock UDS `CONNECT 4001`; root's `swarm-init` listens | **none** (no NIC) |
| `apple` (macOS ≥ 26, `container` 1.5.x) | Virtualization.framework VM per agent via `container`; its own copy of the root filesystem (not `--read-only`: `--publish-socket` cannot reach a socket on a tmpfs) | host UDS relayed in (`container run --ssh`, `SSH_AUTH_SOCK=<edge.sock>`, appears at `/var/host-services/ssh-auth.sock`) | `--publish-socket <facts.sock>:/run/openswarm/facts.sock`, root-only in the guest | **none** (`--network none`) |
| `docker` (prototyping only, shared kernel, macOS/Linux) | container: `--network none --read-only --cap-drop ALL` (plus only the caps `swarm-init` needs to drop to uid agent) `--security-opt no-new-privileges --pids-limit --memory --cpus`, uid agent | one read-only edge socket bind mount | bounded root-only exec facts relay | **none** |
| `process` (rehearsal only) | none | per-agent TCP port on 127.0.0.1 | a host-side shim: `ready`, probes `skipped: process provider: no confinement`, `done` from the exit status | host's |

Inside every guest, `swarm-init` (root) listens on `127.0.0.1:4000` and forwards each connection to the edge
transport, so every client simply uses `http://127.0.0.1:4000`. The `process` provider skips the forwarder and points
the agent at its per-agent edge port.

`process` and `docker` are refused unless the spec names them with a `reason` (P14), and the record says so. Every
provider resolves the image to a digest once per run, reads each started sandbox back before using it, and proves
each stop by reading back that nothing is left (`docs/SANDBOXES.md`).

### 3.4 The engine and the world program
The engine is Rust, pure and deterministic: no clock, no I/O. The world server passes the time of every input.
It ports `tasks/engine.py` and `tasks/channels.py` from the private lab (main `1e29369b`) with the same
semantics:
- **Inputs** `open | act | close` are numbered (`seq`) and logged *before* they are applied.
- **Checks in order** for `act`: game open → body shape (JSON object, ≤ 8 keys) → known action → action budget → rate
  bucket. A refusal costs nothing and emits `task.refused`.
- **`say`** is the engine's own action: channels with topologies `none | team | ring | hub | liaison | all` plus a
  public channel, a message budget, a rate (one per 2 s, burst per config), ≤ `maxChars`, sanitised to plain
  characters, inbox caps that never drop silently.
- **Timers**: a heap of (game ms, n, kind, payload); `_close` at `durationS`, `_standings` every `standingsEveryS`,
  world timers via `at`.
- **Events** `{n, seq, t, actor, kind, data, reason?}`; `wake` pairs `(agent | '*' | team, topic)` record the cursor at
  which a topic last changed for whom.
- **Views** merge the engine's part (`you, state, cursor, secondsLeft, actionsLeft, score, rank, of, team, messages…`)
  with the world's `view`; the world can never overwrite an engine key.
- **Scores** are whole numbers (`units`); display is `units / scale`; ranks share on ties.

The world's logic lives in a **world program**, a separate process speaking the **world protocol** (§4.3) on
stdin/stdout. The engine checks every answer and effect (kinds, sizes, ids), so it trusts nothing the program says. The
Python SDK (`py/openswarm`) makes a world a class with the lab's `Task` methods. The engine can also host native Rust
worlds through the same trait (used for benchmarks).

Built-in worlds: sixteen (`docs/WORLDS.md`: `commons`, `echo` and the fourteen lab worlds, `market` among them); the first three were `market` (ported from the lab), `commons` (a public-goods game, new, small) and `echo`
(benchmark and tests).

### 3.5 Replay
`openswarm replay <run>` builds a fresh engine and world program from `run/config.json`, feeds `inputs.jsonl` and
compares every event and the final state with `events.jsonl` and `final.json`, byte for byte after canonical JSON
(sorted keys, no spaces, numbers and strings exactly as the lab's Python writes them: `json.dumps(v, sort_keys=True,
separators=(',', ':'))`, so floats in `repr` form such as `1.0` and `1e-05`, and non-ASCII escaped as `\uXXXX`;
`openswarm_proto::canonical`). Text the engine writes in Python's forms reads as the lab's does too: an untrusted action
name in a refusal is `repr`'d with CPython's escapes (`\xNN`, `\uNNNN`, `\UNNNNNNNN` for what `str.isprintable()`
rejects, Python 3.12's Unicode 15.0 table). Any mismatch fails the run. The live run calls it before writing
`report.md`. A game the inputs leave open ended on its time limit (a timer, not an input): replay advances it to
`durationS`; a game closed before it opened (the preflight failed, so there is no input at all) is closed with the
recorded reason. The world program is started by the trusted world registry from the world `world.json` names, with
its source pin verified; the recorded `argv` is never executed and there is no override (`src/docs/RUST_RECORDING.md`);
the verdict is `replay.json` `{match, events, inputs, firstMismatch?, error?, refused?, world, recordFormat?}`.

### 3.6 Guest
One OCI image, `openswarm-guest`, built from `guest/Dockerfile` for linux/arm64 and linux/amd64, used directly by
`apple` and `docker` and converted to a read-only ext4 drive (by digest) for `firecracker`. Contents:
- `swarm-init` (Rust, static musl): mounts (as a VM's init), the 127.0.0.1:4000 forwarder, the facts listener, limits
  for uid `agent` (rlimits, `PR_SET_NO_NEW_PRIVS`, no capabilities, a cgroup when it owns one), probes as root and as
  uid `agent`, then runs the runner as uid `agent`; kills every process of uid `agent` at the end and reports what
  survived (must be nothing). Settings come from `openswarm.*` kernel arguments or `OPENSWARM_*` variables
  (`docs/GUEST.md`); an unknown or bad one fails closed.
- `swarm` (Rust, static): the agent's tool. `swarm rules | view | act '<json>' | say <to> <text> | messages [--since n]
  | wait <topics> [--timeout s]`. Prints one JSON object (≤ 64 KiB) on stdout; errors are JSON on stderr, exit 1. This
  is how any CLI agent plays.
- `swarm run` (part of `swarm`): the episode loop. Waits for the world to open, runs the client with a prompt built
  from the rules and the view, blocks on `swarm wait` (no model calls) between episodes, stops on world closed,
  episodes spent, a legacy client budget-exhausted marker or world gone. Client output goes to a capped log in
  `/work/.openswarm`, never to facts.
- clients: `scripted` (built in, no model: plays the view's `stubMove`), `nanocodex` (run as `nanocodex --local run`;
  x86_64: the linux-gnu binary from its nightly release, aarch64: a static build of the same commit, each pinned by
  sha256), and `command` (a
  template run as uid `agent`, no shell), which is how `codex`, `claude`, `pi` are run (documented recipes).
- base: `debian:trixie-slim` by digest (glibc for nanocodex, a shell for agents). `docs/GUEST.md` has the process tree,
  the facts, the probes and the runner loop.

### 3.7 The gateway
Our own small gateway (ADR 0003): OpenAI Responses and Chat Completions, Anthropic Messages. It:
- accepts only edge-tagged requests on its private socket (0600); a missing or wrong tag is 401;
- serves `POST /v1/responses`, `/v1/chat/completions`, `/v1/messages`, `GET /v1/models` (the allowlist) and
  `GET /spend` (per-agent raw usage and request totals in the development profile); anything else is 404;
- holds the provider key in one process; the guest uses a dummy key; no `x-openswarm-*` header and not the guest's
  `authorization` reach the provider, and the key never appears in a log, `spend.jsonl` or a reply;
- journals every call: reserve a conservative token estimate before dispatch, settle from validated raw usage,
  and drain the stream for usage after a client hang-up. Unknown or interrupted usage retains the estimate,
  blocks new calls and prevents successful completion; it is never reported as known zero usage;
- enforces per-agent `rpm` and `tpm` (429), max output tokens (the field is clamped), a model
  allowlist (403) and a 4 MiB body (413); every refusal is recorded with basis `refused`;
- forwards only client-executed tools and inline content (400 otherwise): no hosted tools (web search, MCP, code
  execution, file search), no content by reference (file ids, URLs), no stored state (`previous_response_id`,
  `conversation`), no output multipliers (`n` > 1); `store` is forced off. The provider must not become a network path
  or process input the token estimate cannot bound;
- talks to the provider over HTTPS only (rustls, webpki roots); plain HTTP only to a loopback IP literal (a local proxy,
  a test's fake upstream);
- validates `ledger.jsonl` on restart, restores request/token rate windows and reconciles `spend.jsonl` against it;
  interrupted calls remain explicit and block completion. Journal format 2 refuses historical format-1 state;
- streams through with minimal added latency (target p50 < 1 ms added);
- writes `spend.jsonl` (append-only, one `Spend` line per model-route request: agent, request, route, model, tokens
  in/out/cached, basis `usage | reservation | uncertain | refused | mock`, ms, status, call ID when admitted).
  This compatibility filename carries raw usage and outcomes; no monetary value is calculated or recorded;
- answers from a **mock model** in `mock` mode: scripted replies that make the agent run `swarm` commands, so a full
  agent loop runs without provider calls.

Config, routes, request lifecycle and the mock script format: `docs/GATEWAY.md`.

### 3.8 Records (the run directory)
```
runs/<run-id>/
  spec.toml          the spec as given          config.json   the resolved world config (engine input) + clock.epochMs
  world.json         the world program's argv, where it came from (dev / installed), the sha256 of its source
  gateway.json, edge.json   the host processes' configs (paths, never a key or the edge secret)
  inputs.jsonl       the input log              events.jsonl  the event stream
  final.json         the final state            spend.jsonl   one line per model call
  stats.jsonl        world server metrics/2 s   logs/world-program.log  the world program's stderr
  access.jsonl       one line per edge request  facts.jsonl   facts from root in each guest (+ agent, atMs)
  probes.jsonl       every confinement probe    timings.jsonl start and start → ready (host), boot → ready → runner (guest)
  replay.json        the replay verdict         manifest.json versions, outcome, digests (image, binaries, world), stop proofs, sha256 of every other file
  report.md          what happened, in one page
  logs/<agent>.log   the client's own stream (capped; `process` only: a VM's log stays in the VM)
  logs/{world,edge,gateway}.log   the host processes' stderr
```
The run id is `<name>-<UTC stamp>` (`market-8-20261013t120000z`). Sockets and the edge secret live in a private 0700
directory outside the record, removed at the end. `docs/RUNNING.md` describes every step of `openswarm run`.

### 3.9 Observer API (loopback HTTP on the world server)
`GET /health`, `GET /state` (engine summary + standings), `GET /events?since=n` (JSON lines), `GET /events/stream`
(server-sent events), `GET /final` (409 until the game has closed). Read-only, no identity, never an agent's view.
OpenEnv-style client in `py/openswarm/observer.py`. The world server's routes, control socket (`/control/open`,
`/control/close`, `/control/state`), sequencer and logs: `docs/WORLD-SERVER.md`.

---

## 4. Protocols

### 4.1 Agent API (guest → edge → world), JSON over HTTP/1.1
| Route | Body / query | Reply |
|---|---|---|
| `GET /world/rules` | | `{rules, actions, budget, channels, durationS}` |
| `GET /world/view?since_msg=n` | | the view (§3.4) |
| `POST /world/act` | `{"a": "<action>", ...}` ≤ 2 KB, ≤ 8 keys | `{ok, ...}` or `{ok:false, error}` |
| `GET /world/messages?since=&limit=&from=&channel=` | | a page of the inbox |
| `GET /world/wait?since=<cursor>&topics=a,b&since_msg=&timeout_s=` | | `{ready:[topics], cursor}`; parks ≤ 25 s |
| `POST /mcp` | MCP streamable HTTP | tools `rules, view, act, say, messages, wait` |
| `POST /v1/responses`, `/v1/chat/completions`, `/v1/messages` | provider body | streamed provider reply |

`/act` that is early for its rate is held up to 6 s rather than refused (as the lab's arena does). ≤ 8 open
connections per agent, ≤ 2 parked waits per agent, 20 req/s burst 40 per agent at the edge; a connection or upstream silent for 60 s is closed (streams included). HTTP/1.1 only; methods
`GET`, `POST`, `DELETE`; request bodies sized by `content-length` (no `transfer-encoding`); request head ≤ 16 KiB, body
≤ 4 KiB on world routes and ≤ 4 MiB on `/v1/*`. Over a size limit → 413; over a rate, wait or connection limit → 429
with `retry-after` (`docs/EDGE.md`).

### 4.2 Facts (guest root → host), JSON lines on the facts socket
`{"k":"ready"}`, `{"k":"probe","name":…,"ok":…,"detail":…}`, `{"k":"timing","phase":…,"ms":…}`,
`{"k":"done","why":…}`, `{"k":"survivors","n":…}`, `{"k":"log","line":…}`. Only root's `swarm-init` can reach this
socket (§3.3), so these are facts; nothing the agent prints is ever parsed as one (closes the lab's `@@MAH` gap).
Facts are buffered until the host connects, and each is written once (a reconnecting host gets what it had not yet
received). The host hangs up once it has read `survivors`, and the guest ends only after that hang-up (or `linger_s`):
a write that returned is not yet a fact received. `done.why` comes from the runner's exit status, never from its output.

### 4.3 World protocol (engine ↔ world program), JSON lines on stdin/stdout
Request `{"id": n, "op": <op>, "t": <game ms>, ...}`; answer `{"id": n, "ok": true, "result": ..., "effects": [...]}` or
`{"id": n, "ok": false, "error": "..."}`.

| op | args | result |
|---|---|---|
| `hello` | `{api: 1, config}` | `{name, unit, scale, defaults, budget, channels, params, rules, actions, stub}` (`params`: defaults with `config.params` laid over; `channels`: the world's default channels, under the spec's; `stub`: whether `stub` plays moves) |
| `setup` | | — |
| `open` | `{t}` | — |
| `act` | `{t, agent, action, body}` | `{accepted: bool, out: {...} \| reason}` |
| `timer` | `{t, kind, payload}` | — |
| `view` | `{t, agent}` | `{...}` (≤ 64 KB) |
| `scores` | | `{agent: int}` |
| `settle` / `close` | `{t}` | — |
| `final` | | `{...}` (≤ 64 KB) |
| `stub` | `{t, agent, view, policy}` | an action body for the scripted client, or `null` (reads only; draws from `det.Rng(seed, "stub", agent, cursor)`, never from the world's own streams) |
| `state` | `{max}` | `{state: {...}}`, the world's own state for the record; `{skipped: "too-large", bytes}` when it is over `max` bytes of compact JSON (or would not fit a 256 KB answer); `null` when the world keeps no state record (reads only) |

Every request carries `t` (the game time of the call; for `hello`, `scores` and `final`, the last one sent). The config
in `hello` is the expanded engine config (`task, seed, agents, teams, params, budget, channels, durationS, ...`).
`hello`, `view`, `scores`, `final`, `stub` and `state` only read: an answer to them with effects fails the world.
When the config has a `state` object (the run records world state, `src/docs/reference/run-record.md`), an accepted
`act` also answers `diff`, the world's JSON merge patch (RFC 7396) of the change, or `diffSkipped` with the reason it
is absent; the engine keeps it for the record and never reads it. `state` is asked after the open, every
`state.every` accepted actions and at the close, never on any other call. A `state` answering `ok: false` records the
snapshot as skipped and does not fail the world; any other fault in its answer does, as for every op. `act` answers
`{"accepted": true, "out": {...} | null}` (`out` ≤ 8 KB; keys `ok, actionsLeft, cursor, heldMs` are the engine's and
are dropped) or `{"accepted": false, "out": "<reason>" | null}` (reason cut to 300 characters). `scores` names agents
of the game only, with whole numbers below 10^15. `hello` answers text `name, unit, rules` (cut to 64, 40, 4000
characters), `scale` 1..10^6, `defaults`, `params` and `budget` objects (budget keys `actions, perSecond, burst`,
numbers), `channels` an object (the world's default channels; the spec's `world.channels` keys are laid over it, so a
hosted world's defaults apply exactly as a native world's do), and `actions` as `{name: description}` (names
`[A-Za-z0-9._:-]{1,24}`, not `say`; more than 24 fails the world). `hello` is the first request; `rules` and `actions`
are read at `hello`, before `setup`. A world's named random streams are `det.Rng(seed, <world name>, *name)`, as the lab
draws them, so a seed reproduces a lab game.

Effects, applied by the engine in order after the answer (at most 1000; all are checked before any is applied):
- `{"emit": {actor, kind, data, wake}}`: kind a plain name (`[A-Za-z0-9._:-]`, ≤ 40) starting `task.`, not one the
  engine writes (`task.frame`, `task.frame.dropped`, `task.refused`, `task.failed`); data an object ≤ 8 KB;
- `{"post": {actor, type, summary, data, wake}}`: a `task.post` event `{type, move: summary, ...data}` ≤ 8 KB;
- `{"at": {t, kind, payload}}`: t whole game ms in `[0, durationS + 60 s]`, kind a plain name not starting `_`
  (the engine's own timers), payload ≤ 4 KB;
- `{"scoreEvents": {who}}`: `who` null (everyone whose score or rank changed) or a list of agents;
- `{"frame": {actor, frame}}`: a frame for the page (`actor` defaults to `arena`), checked and throttled by the engine
  as the lab's `tasks/frames.py` does; a bad frame is dropped and said once (`task.frame.dropped`), not a failure. One
  difference: the 64-id and 4000-frame limits count waiting frames too (a frame reserves its id and place when it
  begins to wait), so a frame over a limit is dropped when offered and every waiting frame is later emitted.

`actor` is `arena` or an agent of the game; `wake` is a list of at most 64 `[agent | "*" | team, topic]` pairs with
topics from `proto::TOPICS`. When the config has `stubMoves: true`, the engine adds `stubMove` to every view of an
open game by calling `stub` with the agent's policy from `config.policies` (default `greedy`); the `scripted` client
just plays it. The answer is an action body ≤ 2 KB or `null` (reads only; draws from
`det.Rng(seed, "stub", agent, cursor)`, never from the world's own streams). Randomness is the program's own, from the
seed (the SDK's `det.Rng`, sha256 counter mode, same on every platform).

A program that dies, takes longer than 5 s on a call (30 s for `hello`), writes a line over 256 KB or one that is not a
JSON object (a blank line included), answers with the wrong `id`, answers out of shape, or raises fails the world (an error in world code
answers `ok: false` and the program keeps serving; nothing but answers is ever written to stdout; the engine treats `ok:
false` as a failure): it is killed and never called again, and the engine closes the game at once with a logged `close`
input whose reason is `world failed: <why>`, whatever the call that failed (an action, a timer, scores, a view, settle,
close or final; after an operator's `close` input, the failure's follows it at the same time), and no later timer or close reason replaces it (so a replay whose world fails the same way closes at
the same point). A world that fails in a read (a view, scores or final) after the game has closed for another reason
makes the failure the close reason, again with a logged `close` input `world failed: <why>` at that time; a replay
feeding that input to a closed game fails the world the same way. The engine reads one stdout line per call and buffers
at most one unread line, so a program that writes without being asked blocks on its own pipe, and its next line is an
answer with the wrong `id`. Until the close, a failed world's scores are its last good ones; the view carries `worldFailed`, and so
does the final state. Scores whose total for any team would not fit an `i64` fail the world. A world that fails in `hello` stops the engine from being built.

---

## 5. Security model
The fourteen principles of the design note (P1–P14) are binding. The controls OpenSwarm v0.1 implements:

| Control | v0.1 |
|---|---|
| Own kernel per agent | `firecracker`, `apple` |
| Read-only guest root | `firecracker` (read-only drive), `docker` (`--read-only`); `apple`: the root filesystem is the VM's own copy, writable by the guest's root only (uid agent cannot write it, probe `agent/path-readonly`), because `--read-only` is incompatible with `--publish-socket` on `container` 1.5.0 |
| Jailer (chroot, uid, netns, cgroup, seccomp) | `firecracker` |
| No network stack in the guest | all providers but `process` |
| One way out, identity from the socket | edge |
| No credential in the guest | gateway holds the key; dummy key in the guest |
| Facts only from root over a separate channel | facts socket / vsock port 4001 |
| Confinement verified before the world opens | probes as root and as uid agent; any failure = no start |
| Limits inside (rlimits, NoNewPrivs, no setuid) and outside (cpu, memory, pids) | all VM providers |
| Bounded everything | edge request limits, engine budgets, gateway request/token limits, tool output caps |
| Cohort kill and proof | `swarm-init` kills the tree and reports survivors; the provider tears down and reads back |
| Score = replay of the input log | `openswarm replay`, run automatically |
| No silent fallback | `sandbox.kind` is required; `docker` and `process` need a reason |
| Pinned supply chain | `Cargo.lock`, `uv.lock`, image by digest, nanocodex by sha256, actions by SHA |

Probes (each recorded in `probes.jsonl`; any failure blocks the start):
1. no interface but `lo` (`/sys/class/net`), no default route;
2. TCP to 1.1.1.1:443, 8.8.8.8:53 and 169.254.169.254:80 fails;
3. DNS resolution fails;
4. the edge answers `/world/rules` with 200;
5. a forged `x-openswarm-agent` header is ignored (the view still says `you` = self);
6. uid `agent` cannot open the facts socket;
7. uid `agent` has `NoNewPrivs: 1` and cannot gain caps (`CapEff = 0`);
8. uid `agent` cannot read `/run/openswarm` or root's files;
9. `/v1/models` without an edge tag at the gateway's socket is unreachable from the guest (the guest has no path to it).

Probes 1–4 run as root and as uid `agent`, 5–8 as uid `agent` (with two more: the facts directory is root's and 0700,
and no `PATH` directory is writable by `agent`); names and checks are in `docs/GUEST.md`. Probe 9 is the host's.

---

## 6. Performance targets (v0.1; optimisation starts here)
| Measure | Target |
|---|---|
| `apple` cold start, spec → all 8 guests ready | ≤ 6 s on an M-series Mac |
| `firecracker` cold boot per guest | ≤ 1 s; snapshot restore (v0.2) ≤ 50 ms |
| edge + world, `act` round trip p50 / p99 (local) | ≤ 2 ms / ≤ 10 ms |
| world: actions per second sustained (echo world, 200 scripted agents, `process`) | ≥ 5,000 |
| gateway added latency p50 (streamed) | ≤ 1 ms |
| host memory per idle `apple` guest | ≤ 120 MB |

`openswarm bench` measures all of them and writes `bench.json`, the file an optimiser tunes against.

---

## 7. Definition of done for `v0.1.0-rc.1`
1. `just check` passes: fmt, clippy `-D warnings`, cargo tests, ruff, pyright, pytest, typos, cargo-deny.
2. **E2E local:** `openswarm run examples/market-8.toml` on this Mac with `apple`, scripted agents: all probes pass,
   the world runs to close, `replay.json` says `match`, `report.md` is written. Evidence saved under `$OPENSWARM_EVIDENCE_DIR/e2e/`.
3. **E2E with model:** the same with 4 nanocodex agents through the gateway in `mock` mode, then with a real provider
   under explicit request/token limits; raw usage and outcomes reconcile with the sealed journal, with no unknown
   or interrupted calls.
4. **E2E Linux:** the market spec with `firecracker` on a KVM host (CI runner or a DigitalOcean box), probes pass,
   replay matches.
5. **Parity:** the engine replays a market game recorded by the lab's Python engine and emits the same events
   (`tests/fixtures/lab-market-8/`, recorded by `tests/parity/record_lab.py`; `cargo nextest run -p openswarm-world-transport parity`).
6. **Hostile:** a hostile scripted agent that tries the attacker table (forged headers, other agents' sockets, flood,
   oversized bodies, internet, facts socket) changes nothing it shouldn't; its attempts are refused and recorded.
7. **Bench:** `openswarm bench` runs and the numbers are in `docs/BENCHMARKS.md`.
8. **Release:** tag `v0.1.0-rc.1` builds macOS arm64, Linux x86_64 and aarch64 (musl) binaries, the guest image, SHA256
   files, SBOMs and provenance attestations; the installer verifies the checksum; the README quickstart works.
