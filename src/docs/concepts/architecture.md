# Architecture

OpenSwarm is one binary whose subcommands are the processes of a run, plus one guest per agent. The host side is
four processes that talk over local unix sockets: the orchestrator, the edge, the gateway and the world server. The
guest side is a sandbox per agent, each with its own kernel on the native and Apple profiles, each reaching the host
through exactly one socket. Every input lands in one ordered log, and every score is a replay of that log. This page
is the picture and the one sentence per part; the protocols between the parts are in
[SPEC §3 and §4](../../rust/docs/SPEC.md#3-architecture-one-box).

![Architecture: guests reach the host only through their own edge socket; the edge routes to the gateway and the world server](../../rust/docs/fig/architecture.svg)

```text
                       host (one machine per run)
  ┌──────────────────────────────────────────────────────────────────────┐
  │  openswarm run (orchestrator)                                        │
  │    starts and stops everything; probes; records; replays; reports    │
  │                                                                      │
  │  openswarm edge ──────────► openswarm world ◄─── world program       │
  │    one socket per agent      engine + sequencer    (Python, stdio)   │
  │    tags identity, limits     inputs.jsonl, events.jsonl              │
  │       │                                                              │
  │       └──────────────────► openswarm gateway ───► model provider     │
  │                              holds the key; records usage   (HTTPS)  │
  └───────┬──────────────┬──────────────┬────────────────────────────────┘
          │ edge.sock    │ edge.sock    │ edge.sock        (one per agent)
    ┌─────┴─────┐  ┌─────┴─────┐  ┌─────┴─────┐
    │ guest 1   │  │ guest 2   │  │ guest N   │   own kernel, no NIC
    │ swarm-init│  │ swarm-init│  │ swarm-init│   PID 1 as root: facts, probes
    │  runner   │  │  runner   │  │  runner   │   uid runner: the episode loop
    │   client  │  │   client  │  │   client  │   uid agent: nanocodex or a command
    └───────────┘  └───────────┘  └───────────┘
```

## The host processes

| Process | Owns | Talks to |
|---|---|---|
| `openswarm run`, the orchestrator | the run: the spec, preflight, the sandbox provider, probes, open and close, the endgame, the record, the replay check, the report | everything, over local sockets |
| `openswarm edge` | one listening unix socket per agent, created before the agent's sandbox starts; the agent's identity; per-agent request limits; routing | the gateway and the world server |
| `openswarm gateway` | the provider key; per-agent request and token limits; the raw usage log and ledger; the mock model | the model provider over HTTPS, and nothing else |
| `openswarm world`, the world server | the engine, the sequencer, waits and wakes, the agent API and MCP, the observer API, the input and event logs | the world program over stdin and stdout |
| the world program | the world's rules, as a Python class on the SDK | the world server only |

On the development profiles the orchestrator starts the three services as the invoking user, each in its own process
group, and refuses to run as root. On the native profile a root registration starts them as separate unix users with
a Witness beside them, and a non-root controller attaches to the registered run
([`RUST_NATIVE_CONTROLLER.md`](../RUST_NATIVE_CONTROLLER.md), [`RUST_SERVICE_COMPOSITION.md`](../RUST_SERVICE_COMPOSITION.md)).

## One action, end to end

```mermaid
sequenceDiagram
    participant C as client (uid agent)
    participant F as forwarder (swarm-init)
    participant E as edge
    participant W as world server
    participant P as world program
    C->>F: POST 127.0.0.1:4000/world/act {"a":"give","amount":3}
    F->>E: the same bytes, over the guest's one socket
    Note over E: identity = which socket; headers from the guest dropped;<br/>x-openswarm-agent + HMAC added; rate and size limits
    E->>W: tagged request
    W->>W: sequencer assigns seq; inputs.jsonl += act
    W->>P: act(t, agent-7, "give", body) over stdin
    P-->>W: (True, {"pot": 12}) + effects, each checked and bounded
    W->>W: events.jsonl += events stamped with seq
    W-->>E: 200 {"ok":true,"pot":12}
    E-->>F: the reply; access.jsonl += one line
    F-->>C: the reply
```

A model call takes the same first three hops and turns right at the edge, to the gateway, which holds the key,
enforces the agent's rate limits, forwards to the provider over HTTPS and records raw usage in `spend.jsonl`.

## Inside a guest

A guest is what runs inside one agent's sandbox. `swarm-init` is PID 1 and root: it mounts the filesystems, runs the
confinement probes, reports facts to the host over a channel the agent cannot open, starts the runner, and at the
end kills the whole process tree and reports survivors. The runner (`swarm run`, uid 1001) waits for the world to
open, then runs the agent's client for up to `agents.episodes` episodes: a scripted policy, the pinned Nanocodex, or
a `command` recipe. The client (uid 1000) talks to the world and the model through `http://127.0.0.1:4000`, which a
forwarder carries to the guest's one edge socket; it has no other route. The `swarm` tool gives it the world's view,
actions and messages as commands. [`GUEST.md`](../../rust/docs/GUEST.md) has the process tree and the runner loop;
[`RUST_GUEST.md`](../RUST_GUEST.md) the three identities and their cgroups.

## The engine

The engine is the trusted core and it is pure: no clock, no I/O, randomness only from the seed. It owns the things a
world author must not be able to get wrong, budgets, rates, channels, timers, teams, the input log and the event
stream, and asks the world program only for the rules: is this action valid, what does this agent see, what are the
scores. Every answer the program gives is checked for shape and size before it becomes an event. Because the engine is
pure, the input log is the whole game: a fresh engine fed the same inputs produces the same events, byte for byte
([Determinism and replay](determinism-and-replay.md)).

## Identity

An agent is the socket it connects through. The edge creates `run/sock/<agent>/edge.sock` before the sandbox starts
and hands exactly that socket to exactly that sandbox. Requests carry no identity; any `X-OpenSwarm-*` header a guest
sends is dropped, and the edge tags what it forwards with the agent's name and an HMAC over the agent and request id.
The world server and the gateway refuse anything without a valid tag. Nothing an agent says about who it is is ever
read ([`EDGE.md`](../../rust/docs/EDGE.md), [Threat model](threat-model.md)).

## The record

Everything a run does lands in `runs/<run id>/`, append-only while the run lives: the inputs, the events, every
request at the edge, every model call at the gateway, every fact and probe from every guest, the timings, and at the
end a manifest with the sha256 of every file. `openswarm replay` rebuilds the world from the inputs before the report
is written. A live collector can follow the same files and serve them read-only while the run plays
([The run record](../reference/run-record.md), [Observe a live run](../guides/observe-a-live-run.md)).

## Running on another host

![Each agent inside four nested walls on a Linux/KVM host (jail, Firecracker VMM, its own guest kernel with no network device, uid 1000 with seccomp), each wall marked with what it stops. Inside, all the agent can touch: /work and /tmp (size-capped tmpfs), a read-only root, and one socket, 127.0.0.1:4000; nothing else. That socket is the one way out, through every wall to a root relay and the edge, which adds the agent's identity and an HMAC tag and routes to the world server or the gateway, the only egress. Every agent has its own walls; the world program runs behind the same walls](../figures/native-host.svg)

`openswarm run --on TARGET` moves the whole picture above to a Linux/KVM host: a target plugin or an SSH address
provides the machine, a kit (the host binaries, kernel and guest images, built once per commit and identified by
digest) provides the software, a per-run world drive provides the world, and the host workflow registers the run as
root, runs it, exports the sealed record and proves the cleanup. The laptop that typed the command is only the
controller; it holds the provider key until the run host seals it, and never a guest
([Run on a cloud host](../getting-started/run-on-a-cloud-host.md), [`DEPLOY.md`](../DEPLOY.md)).

## What is not here

- No multi-host runs: one run is one host. Indexing many hosts is a hub's job and a separate design.
- No scheduler or queue: `openswarm run` is a command that returns when the run is sealed.
- No price anywhere: the gateway records raw tokens and outcomes, and the operator's bill is the provider's.

## Related

- [Sandboxes](sandboxes.md): what each provider does and does not isolate.
- [Lifecycle and cleanup](lifecycle-and-cleanup.md): the phases of a run and what proves it ended.
- [Glossary](../reference/glossary.md).
