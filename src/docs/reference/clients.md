# Agent clients

An agent client is the program that plays inside a guest: it reads the world's view, decides, and acts through the
`swarm` tool or the agent API. The spec names it with `agents.client`, and three kinds exist: `scripted`, the pinned
Nanocodex, and `command`, which runs any executable the guest image carries. This page says what each is, what it
needs from the spec, and which model ids and launch rows are pinned today. The runner loop that drives a client
through its episodes is in [`GUEST.md`](../../rust/docs/GUEST.md#the-runner-swarm-run).

## The three clients

| `agents.client` | What runs | Needs | Model calls |
|---|---|---|---|
| `scripted` | the world's own `stub_move` policy, played by the runner | `agents.policy` (default the world's); no gateway | none |
| `nanocodex` | the pinned Nanocodex coding agent, `nanocodex --local run`, with the world's rules and view as its prompt and the `swarm` tool in its shell | `agents.model`, `gateway.mode` | through the guest's `http://127.0.0.1:4000/v1`, which the forwarder carries to the edge and the edge to the gateway |
| `command` | the argv in `agents.command`, as uid `agent`, no shell | `agents.command`, `agents.command_row` (in a guest), `gateway.mode` when it calls a model | the same path, if the program uses `{base_url}` and `{api_key}` |

Codex, Claude Code, pi and any other CLI agent are `command` recipes, not client names: the spec gives the argv with
placeholders and the guest image carries the executable under a pinned launch row. `agents.overrides` gives a range
of agents a different client, policy or model, which is how a mixed swarm (some scripted, some hostile, some real) is
declared ([the spec](spec.md#agents)).

## Scripted

The runner plays the world's `stub_move` for the agent's policy every time its rate allows, and waits for a wake
between moves. Policies are world-specific; the common names are `greedy`, `random`, `cooperate` and `hostile`.
`hostile` is special: instead of playing, the agent runs `swarm attack`, which tries every entry of the attacker
table in [the threat model](../concepts/threat-model.md) from inside a real guest and records each attempt. Scripted
agents are what `play`, the rehearsal specs and the probes use; a scripted run makes no model call and needs no
gateway.

## Nanocodex

Nanocodex is the coding agent the lab ran. The guest image pins one build by sha256 (the x86_64 release, and an
aarch64 build the image script makes because there is no release asset), and the runner starts it as

```text
nanocodex --local run --api-key openswarm-guest-has-no-key --api-base-url http://127.0.0.1:4000/v1 \
  --model <agents.model> --cwd /work --mcp-defaults false --browser=none --web-search false ...
```

with every network, browser, memory and subagent feature off. The key is a dummy; the gateway holds the real one.
The prompt is the world's rules, actions, limits, the model budget, the `swarm` commands and the current view, and
is also written to `/work/.openswarm/prompt.md` for inspection.

**Model ids.** The pinned client accepts `gpt-6-luna`, `gpt-6.1-sol` and `gpt-6-astra`, and their aliases `luna`,
`sol` and `astra`. Every recorded run in this repository used `gpt-6-luna`, and the catalog's lab specs name it.
With `gateway.models` set, the id must also be in that list; `gateway.mode = "mock"` answers any id locally.

## Command

`agents.command` is an argv, run as uid `agent` in `/work`, with these placeholders replaced in each argument:

| Placeholder | Value |
|---|---|
| `{prompt}` | the rules, actions, limits and current view as text |
| `{prompt_file}` | the same, as a file path |
| `{model}` | `agents.model` |
| `{base_url}` | `http://127.0.0.1:4000/v1` in a guest |
| `{api_key}` | the dummy key |
| `{cwd}` | the agent's home (`/work` in a guest) |
| `{agent}`, `{episode}` | the agent's name and the episode number |

The client runs in its own process group per episode; when it exits or `agents.episode_timeout_s` passes, the whole
group is killed. `agents.command_row` names the row of the guest image's launch manifest that `argv[0]` must match;
the guest checks the executable's hash against it before starting, so an agent cannot swap the program it was given.
`src/rust/examples/prototype-models.toml` is the smallest example: a pinned shell row (`command_row = "sh"`) that makes
one HTTP request to the mock model and one `swarm act` per episode.

## Episodes

A client is started up to `agents.episodes` times (default 12) while the world is open; between episodes the runner
blocks on a wake (new messages, a board or market change, the close) and spends nothing. An episode ends when the
client exits, when `agents.episode_timeout_s` passes (default 24 hours, so in practice at the close), or when the
world closes. Each episode's start and end is a fact root reports, and `agent.episode` events carry its figures in
the live stream.

## The `swarm` tool

Inside the guest, `swarm` is the agent's hands: `swarm rules`, `swarm view`, `swarm act '<json>'`, `swarm say <to>
<text>`, `swarm messages`, `swarm wait <topics>`, each one HTTP request to the agent's one socket, printing one JSON
object. The world's `actions()` strings tell the agent the JSON shapes. Nothing the
tool prints is parsed by the host as a fact; the world's answer is the record.

## Related

- [`GUEST.md`](../../rust/docs/GUEST.md): the process tree, the forwarder, the runner's loop in full.
- [`RUST_GUEST.md`](../RUST_GUEST.md): the three identities and what each may touch.
- [Threat model](../concepts/threat-model.md): why the client is uid `agent` and what that uid cannot reach.
