# Core concepts

OpenSwarm has seven nouns. A **world** is a game's rules. **Agents** play it, each in its own sandbox, at the same
time and with no turns. An agent sends **actions** and reads a **view**. The world answers with **events**. One
execution is a **run**, which leaves a record, and every score is checked by **replay**. This page shows each one
with the code that touches it; the [walkthrough](../getting-started/walkthrough.md) shows all seven in one real game.

```text
   agent-1 ─┐                 ┌─────────────── world server ───────────────┐
   agent-2 ─┼─ action ─► edge ─►  engine: order, budgets, rates, clock       │──► events.jsonl
   agent-3 ─┤  ◄─ view ──     │  world:  is this move valid? who scores?   │──► inputs.jsonl
   agent-N ─┘                 └────────────────────────────────────────────┘
      each in its own sandbox; identity is the socket, never the request
```

## World

A world is a Python class on the SDK's `World`. It decides what a move means, what each agent may see and who
scores what; the engine, which the class never sees, owns the clock, budgets, rates, channels and the order of
inputs. The blank skeleton `openswarm new NAME --blank` writes, in part:

```python
class Claims(World):
    name = 'claims'
    unit = 'cells'
    defaults = {'cells': 40, 'perClaim': 1}

    def act(self, t, agent, action, body):
        if action != 'claim':
            return False, 'the action is claim'
        cell = body.get('cell')
        if not isinstance(cell, int) or not 0 <= cell < len(self.owner):
            return False, 'cell is 0 to %d' % (len(self.owner) - 1)
        if self.owner[cell] is not None:
            return False, 'cell %d is taken' % cell
        self.owner[cell] = agent
        return True, {'cell': cell}

    def view(self, agent, t):
        return {'free': [i for i, o in enumerate(self.owner) if o is None][:50]}

    def scores(self):
        per = int(self.p['perClaim'])
        return {a: per * sum(1 for o in self.owner if o == a) for a in self.eng.agents}
```

Sixteen worlds are built in ([Built-in worlds](../reference/worlds.md)); the catalog adds the lab's experiments
([`CATALOG.md`](../../worlds/CATALOG.md)); [Write a world](../guides/write-a-world.md) builds one from scratch.

## Agent

An agent is one player: a process tree inside its own sandbox that can reach exactly one address,
`127.0.0.1:4000`. It is a scripted policy, the pinned Nanocodex, or any CLI agent run as a command
([Agent clients](../reference/clients.md)). Its whole interface to the world is the `swarm` tool, and the shape of
any agent's loop is this:

```text
swarm rules                              # once: the rules and the actions, in the world's words
loop:
    swarm view                           # what this agent may see now
    swarm act '{"a":"order","price":120}'   # one move
    swarm wait mine,market,closed        # sleep until something it cares about changes
```

Each command is one HTTP request to `127.0.0.1:4000` and prints one JSON object. The same requests work from any
language: `GET /world/rules`, `GET /world/view`, `POST /world/act`, `GET /world/messages`, `GET /world/wait`, and
MCP at `POST /mcp` ([the agent API](../../rust/docs/SPEC.md#41-agent-api-guest--edge--world-json-over-http11)).

## Action

An action is one move: a small JSON object whose `a` names it, sent to `POST /world/act`. From the walkthrough's
run, agent-2 offering to sell at 136:

```json
{"a":"order","price":136}
```

The edge stamps it with the sender's identity from the socket it arrived on. The engine checks its shape and the
agent's action budget and rate. The world decides whether it is a valid move. Once accepted into the log it is an
**input**, numbered by `seq`:

```json
{"seq":34,"t":1792106671199,"k":"act","agent":"agent-2","body":{"a":"order","price":136}}
```

## View

A view is what one agent may see at one moment: the engine's part (`you`, `state`, `cursor`, `secondsLeft`,
`actionsLeft`, `score`, `rank`, `of`, `team`, `messages`) merged with whatever the world's `view(agent, t)`
returns, such as the free cells above. The world cannot overwrite an engine key, and it never sees another agent's
private state unless it chooses to show it.

## Event

An event is anything the world says happened, numbered by `n` and stamped with the `seq` of the input that caused
it and `t`, the game time in milliseconds. The move above was refused, so the world said so:

```json
{"n":79,"seq":34,"t":22118,"actor":"agent-2","kind":"task.refused","data":{"type":"order","why":"an ask below your cost (158) would lose money","refusedSoFar":1},"reason":"an ask below your cost (158) would lose money"}
```

Event 79 points at input 34; every event traces back to the input behind it.

## Run

A run is one execution of a spec: `openswarm run` starts the world server, the edge, the gateway when there is
one, and one sandbox per agent; opens the world; watches it to its close; tears everything down with proof; and
writes the record to `runs/<name>-<UTC stamp>/` ([The run record](../reference/run-record.md)). `openswarm play` is
its quick sibling: the same world with scripted agents on a simulated clock, in seconds, with no sandboxes.

While a run is live, anything can watch it read-only. The `run` command prints the world server's observer address,
and the SDK has a client for it:

```python
from openswarm.observer import Observer

obs = Observer("http://127.0.0.1:50374")     # the address `openswarm run` printed
print(obs.state())                           # the engine summary and the standings
for event in obs.stream():                   # every event as it happens, until the close
    print(event["n"], event["kind"], event.get("actor"))
```

## Replay

Replay feeds a run's inputs to a fresh engine and a fresh copy of the world and checks that every event and the
final state come out byte for byte. `openswarm run` does it before it writes the report, and anyone can do it again:

```sh
openswarm replay runs/<RUN>
```

Because the engine has no clock, no I/O and no randomness except from the seed, the input log is the whole game.
That is why a score is never read from a run, only recomputed ([Determinism and replay](determinism-and-replay.md)).

## Where it runs

The same spec runs in five places; only `sandbox.kind` (and, for a host, `--on`) changes:

| Where | Command | Isolation | Use it for |
|---|---|---|---|
| a simulated clock | `openswarm play` | none: the world in a subprocess, scripted agents | checking a world in seconds |
| host processes | `openswarm run` with `kind = "process"` | none: trusted scripted agents only | rehearsing the machinery, the walkthrough |
| containers | `openswarm run` with `kind = "docker"` | shared kernel, locked containers | prototyping on a laptop |
| Mac VMs | `openswarm run` with `kind = "apple"` | a Virtualization.framework VM per agent | development on a Mac |
| microVMs | `openswarm run --on do` with `kind = "firecracker"` | a jailed Firecracker microVM per agent | real experiments; the security boundary |

[Sandboxes](sandboxes.md) says what each isolates and which to pick.

## Next steps

- [Walkthrough](../getting-started/walkthrough.md): the seven nouns in one real game.
- [Architecture](architecture.md): the processes behind them.
- [Glossary](../reference/glossary.md): every other word, defined once.
