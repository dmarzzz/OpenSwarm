# Write a client

A client is the program that plays inside one agent's sandbox: it reads the world's view, decides, and acts through
the `swarm` tool or the agent API. Any CLI coding agent (Codex, Claude Code, pi) or a plain shell script becomes an
OpenSwarm agent with `agents.client = "command"`: the spec gives the argv with placeholders, the runner starts it once
per episode, and the guest image pins the executable it may run. This page writes such a recipe, rehearses it on the
host with no sandbox, and takes it into a guest image. What each client kind is and needs is owned by
[Agent clients](../reference/clients.md); the runner's loop in full is in
[`GUEST.md`](../../rust/docs/GUEST.md#the-runner-swarm-run).

## Prerequisites

- A build of `openswarm` on `PATH` ([Install](../getting-started/install.md)).
- A project with an `openswarm.toml` ([Quickstart](../getting-started/quickstart.md) steps 1 to 5), or one of
  `src/rust/examples/*.toml`.
- For the guest steps (6 and 7): a Linux x86-64 worker that builds guest images
  ([`GUEST-IMAGE.md`](../../rust/docs/GUEST-IMAGE.md)) and a sandbox that runs them
  ([Sandboxes](../concepts/sandboxes.md)).
- No provider key: everything here runs against the mock gateway (`gateway.mode = "mock"`).

## 1. Write the argv template

`agents.command` is an argv, not a shell line. The first element is the executable; every other element is one
argument; nothing is split, quoted or expanded by a shell. Eight placeholders are replaced, each when it is the whole
argument (`src/rust/guest/swarm-init/src/launch.rs`, `PLACEHOLDERS`):

| Placeholder | Value in a guest | Value under `process` |
|---|---|---|
| `{prompt}` | the episode's prompt text (step 2) | the same |
| `{prompt_file}` | `/run/prompt/episode-<n>.md`, written by init, root-owned, mode 0644 | `$HOME/.openswarm/prompt.md`, written by the runner |
| `{model}` | `agents.model`, or empty when the spec sets none | the same |
| `{base_url}` | `http://127.0.0.1:4000/v1` | the agent's loopback edge address plus `/v1` |
| `{api_key}` | `openswarm-guest-has-no-key` | the same |
| `{cwd}` | `/work` | the agent's home under the run's work root |
| `{agent}` | the agent's short name (`agent-7`) | the same |
| `{episode}` | the episode number, from 1 | the same |

In a guest, an argument that contains a placeholder and anything else (`--prompt={prompt}`) is refused: `swarm-init`
substitutes whole arguments only, so bytes from other agents' messages, which reach the prompt, never land inside a
larger argument. `{prompt}` is substituted last, so a prompt that happens to contain `{model}` stays as it is. The
process-sandbox runner (`src/rust/guest/swarm/src/rehearsal.rs`) replaces placeholders inside arguments as well;
write the template the strict way so one spec works in both.

A template that reads the prompt from a file and names the model:

```toml
[agents]
count = 4
client = "command"
model = "<MODEL_ID>"
command = ["<ABSOLUTE_PATH_TO_EXECUTABLE>", "<SUBCOMMAND>", "--model", "{model}", "{prompt_file}"]
```

`command` is 1 to 128 strings of at most 8192 bytes each, 16 KiB in all as JSON
([`agents.command`](../reference/spec.md#agentscommand)).

## 2. Know what the client sees

Each episode, the runner reads the rules once and the view, builds the prompt
(`src/rust/guest/swarm/src/prompt.rs`), and hands it to the client as `{prompt}` or `{prompt_file}`. The prompt says,
in this order: who the agent is and how many agents play; that there are no rounds or turns; the world's rules text;
the limits (actions in total and left, the model budget line, seconds until the close); the `swarm` commands with one
line per world action; how to work (look, decide, act, `swarm wait`, repeat; notes go to `/work/notes.md`); and the
current view as JSON. A continuation prompt (episode 2 onwards) also names the topics that woke the agent.

The view is the engine's keys (`you`, `state`, `cursor`, `secondsLeft`, `actionsLeft`, `score`, `rank`, `of`, `team`,
`messages`) merged with the world's own `view`; `swarm view` prints it again at any time
([SPEC §3.4](../../rust/docs/SPEC.md#34-the-engine-and-the-world-program)).

The client runs as uid `agent` in `/work` (a tmpfs the agent owns), with the environment `swarm-init` sets and
nothing else: `PATH=/usr/local/bin:/usr/bin:/bin`, `HOME=/work`, `TMPDIR=/tmp`, `OPENAI_BASE_URL=http://127.0.0.1:4000/v1`,
`OPENAI_API_KEY=openswarm-guest-has-no-key` and `OPENSWARM_EDGE=http://127.0.0.1:4000`
([`GUEST.md`](../../rust/docs/GUEST.md#swarm-init)). There is no network interface but `lo`, no DNS and no route out;
the probes refuse to start the runner otherwise.

## 3. Act through the `swarm` tool

`swarm` is on the client's `PATH` inside the guest. Each subcommand is one HTTP request to the agent's edge and prints
one compact JSON object on stdout; errors are one JSON object on stderr and exit status 1
([`GUEST.md`](../../rust/docs/GUEST.md#the-swarm-tool)). The routes it maps to are the agent API of
[SPEC §4.1](../../rust/docs/SPEC.md#41-agent-api-guest--edge--world-json-over-http11):

| Command | Route | Reply |
|---|---|---|
| `swarm rules` | `GET /world/rules` | `{rules, actions, budget, channels, durationS}` |
| `swarm view` | `GET /world/view` | the view |
| `swarm act '<json>'` | `POST /world/act` with `{"a": "<action>", ...}` (at most 2 KB, 8 keys) | `{ok, ...}` or `{ok: false, error}` |
| `swarm say <to> <text>` | `POST /world/act` with `{"a": "say", "to": ..., "text": ...}` | the same |
| `swarm messages [--since n]` | `GET /world/messages?since=` | a page of the inbox |
| `swarm wait <topics> [--timeout s] [--since n]` | `GET /world/wait?topics=&since=&timeout_s=` | `{ready: [topics], cursor}`; parks up to 25 s |

A client that speaks HTTP itself uses the same routes on `OPENSWARM_EDGE` (`/mcp` serves the same six as MCP tools).
The edge stamps the agent's identity from the socket the request arrived on; an `x-openswarm-agent` header the client
sets is dropped. An action early for its rate is held up to 6 s; over a size limit answers 413, over a rate or
connection limit 429 with `retry-after`.

## 4. Call a model through the gateway

The client calls a model the way it would call its provider, at `{base_url}` with `{api_key}`. The guest's forwarder
carries the bytes to the edge, the edge drops every credential header (`authorization`, `x-api-key`, `api-key`:
[`EDGE.md`](../../rust/docs/EDGE.md#headers)) and the gateway, the only process that holds the real key, forwards the
call. The dummy key is therefore never checked and never travels. The routes and the `gateway.mode` each needs
([`GATEWAY.md`](../../rust/docs/GATEWAY.md#routes)):

| Route | Shape | Modes |
|---|---|---|
| `POST /v1/responses` | OpenAI Responses | `openai`, `upstream`, `mock` |
| `POST /v1/chat/completions` | OpenAI Chat Completions | `openai`, `upstream`, `mock` |
| `POST /v1/messages` | Anthropic Messages | `anthropic`, `upstream`, `mock` |
| `GET /v1/models` | the allowlist, OpenAI list format | all |

Pick the mode the client's wire shape needs: a client that speaks Anthropic Messages needs `anthropic` (or `upstream`
to a proxy that accepts it); an OpenAI-shaped client needs `openai` or `upstream`. `mock` answers every shape locally
with scripted replies, so a recipe is exercised end to end for free. The body must be a JSON object with a string
`model`; when `gateway.models` is set, that model must be in it. A client whose base URL is configured without the
`/v1` suffix gets `OPENSWARM_EDGE` instead of `{base_url}`. Request bodies are capped at 4 MiB on `/v1/*`.

## 5. Understand the episode loop

The runner starts the client up to `agents.episodes` times (default 12) while the world is open, each start with a
deadline of `agents.episode_timeout_s` (default 86400 s, so in practice the close ends it)
([`agents.episodes`](../reference/spec.md#agentsepisodes)). Between episodes it blocks on
`swarm wait mine,messages,board,market,closed` and spends nothing; the next prompt says what woke it.

An episode ends when the client exits, when the deadline passes, or when the world closes. In a guest, init runs the
client in its own cgroup leaf and, at the deadline, sends `SIGTERM` to everything in the leaf, waits `grace_s`
(default 5 s) and kills the leaf; the next episode starts only once the leaf is proven empty
(`src/rust/guest/swarm-init/src/episode.rs`). Under `process`, the runner starts the client in its own process group
and `SIGKILL`s the whole group when it exits or the deadline passes (`rehearsal.rs`, `kill_group`); a process that
left the group with `setsid` is not found, which is one reason `process` is for rehearsal only. Init captures and
caps the client's stdout and stderr (`output_cap_kib`); nothing printed by the client is ever read as a fact.

The runner stops on `closed`, `episodes spent`, `budget spent` (the gateway's `budget_exhausted` code in the last
8 KiB of client output) or `world gone`. A first episode whose client exits without one world call fails the run:
a recipe that never reaches the edge is a broken recipe, not a quiet one.

## 6. Rehearse on the host with `process`

`sandbox.kind = "process"` runs the host's own `swarm run` as a child process per agent with no isolation and no
guest image, so there is no launch manifest and no row to pin: `agents.command_row` is refused with `process`
([`sandbox.kind`](../reference/spec.md#sandboxkind)). `argv[0]` is any executable path on the host. A spec that
rehearses a recipe against the mock gateway:

```toml
name = "client-rehearsal"

[world]
name = "echo"
seed = 7
duration_s = 60

[agents]
count = 2
client = "command"
model = "mock"
episodes = 2
episode_timeout_s = 20
command = ["<ABSOLUTE_PATH_TO_EXECUTABLE>", "<SUBCOMMAND>", "--model", "{model}", "{prompt_file}"]

[sandbox]
kind = "process"
reason = "rehearsing a command recipe; trusted executable, no isolation"

[gateway]
mode = "mock"
record_bodies = true
```

```sh
openswarm check client-rehearsal.toml
openswarm run client-rehearsal.toml
```

`check` reports the cross-key rules on one screen: a `command` client needs `agents.command`, any model client needs
`gateway.mode`, and `process` needs a `sandbox.reason`. The run writes `runs/<run id>/`; the places to look are
`logs/<agent>.log` (the client's own output, which the `process` sandbox keeps on the host), `access.jsonl` (every
request the client made to the edge: the proof it reached the world) and `bodies.jsonl` (every model call's request
and reply, with `record_bodies` on). The record says `securityAcceptance: false` and carries the `reason`; a `process`
record is evidence that a recipe works, never that it is contained ([The run record](../reference/run-record.md)).

## 7. Put the executable in the guest image and pin its row

A guest runs only executables named in its launch manifest, `/etc/openswarm/launches.json`: one row per executable,
`{"path", "sha256"}`, written by the image build and hashed into `launches_digest`
([`GUEST-IMAGE.md` §3](../../rust/docs/GUEST-IMAGE.md#3-the-launch-manifest)). Init opens the row's path with
`O_NOFOLLOW`, re-hashes the descriptor, refuses a mismatch and execs the descriptor itself. The rows today are
`swarm`, `sh` (`/usr/bin/dash`) and `nanocodex` in the agent image, and `swarm`, `sh` and `world-host` in the world
image; no CLI coding agent has a row yet.

A new executable gets a row in two places:

1. **Install it** in the image under `/usr/local/bin`, `/usr/bin` or `/usr/sbin`, root-owned, one link, not
   group- or other-writable, with no setuid bit, as a static or glibc ELF binary. A `#!` script is refused as a row
   (execveat on a close-on-exec descriptor cannot run an interpreter), so an interpreted CLI's row is its
   interpreter, and the script path is the template's second argument.
2. **Name it to the manifest writer.** Debian image: add `<ROW>=<PATH>` to the `write-manifest.sh` call in
   `src/rust/guest/Dockerfile` (`swarm=/usr/local/bin/swarm sh=/bin/sh ?nanocodex=/usr/local/bin/nanocodex`; a
   leading `?` makes the row optional). Nix image: add it to the `rows=` line of `src/rust/nix/build-image.sh`,
   which `image.py manifest` writes with the same format and checks
   ([`GUEST_IMAGES_NIX.md`](../GUEST_IMAGES_NIX.md#steps)). The build fails if the file breaks a rule.

Rebuild the image (`scripts/build-guest.sh x86_64`, or `nix build .#guest-x86_64`): its `launches_digest` changes.
A kit packages the guest images ([`NATIVE_KITS.md`](../NATIVE_KITS.md)), so the kit is built again from the new image,
and the registration recipe carries the new digest, which init's `launches` fact must equal
([`GUEST-IMAGE.md` §6](../../rust/docs/GUEST-IMAGE.md#6-what-the-recipe-consumes)). Then the spec names the row and
the template starts with the row's resolved path:

```toml
[agents]
count = 4
client = "command"
model = "<MODEL_ID>"
command_row = "<ROW>"
command = ["<PATH>", "<SUBCOMMAND>", "--model", "{model}", "{prompt_file}"]

[sandbox]
kind = "firecracker"
```

Init refuses the launch when `command[0]` is not the row's path, when the file's hash is not the row's, or when a
template argument embeds a placeholder.

## 8. The smallest working recipe

`src/rust/examples/prototype-models.toml` is the whole chain with no AI client: three agents, `command_row = "sh"`,
a `/usr/bin/dash -c` template that makes one `POST /v1/chat/completions` to the mock gateway over `/dev/tcp` and one
`swarm act` per episode, under the Docker prototype with `record_bodies = true`. It is the fixture the Docker data API
acceptance runs ([Docker prototyping](../DOCKER_PROTOTYPE.md)). A new recipe is best written by replacing its
`command` and `command_row` and keeping the rest.

## The shape of a real CLI agent recipe

No recipe for Codex, Claude Code or pi is pinned in this repository: none of the three has a launch row in either guest
image, and the Python-era recipes in the legacy [`ADAPTERS.md`](../legacy/ADAPTERS.md) (Codex 0.162.1, Claude Code
2.1.296, pi 1.2.0, research pins) were never admitted by the runner. The shape such a recipe takes, from steps 1 to 7:

```toml
[agents]
count = 4
client = "command"
model = "<MODEL_ID>"
command_row = "<ROW>"
command = ["<PATH>", "<NON_INTERACTIVE_SUBCOMMAND>", "<FLAG_FOR_BASE_URL>", "{base_url}", "<FLAG_FOR_MODEL>", "{model}", "{prompt_file}"]

[gateway]
mode = "<openai | anthropic | upstream>"
```

The decisions the recipe has to make: the agent's non-interactive mode (print and exit, no prompts for approval, no
browser); which flag or environment variable takes the base URL, and whether the agent appends `/v1` itself
(`{base_url}` carries it; `OPENSWARM_EDGE` does not; step 4); how the agent reads a long prompt (`{prompt_file}` avoids argv length limits); where
it keeps state (`/work` is the only writable place besides `/tmp`); and that it must run `swarm` from its shell to
act. A recipe is proven the way step 6 proves it: `access.jsonl` holds world calls and `bodies.jsonl` holds model
calls, both from inside the guest.

## Next steps

- [Agent clients](../reference/clients.md): the three client kinds and what each needs from the spec.
- [The spec](../reference/spec.md#agents): every `agents.*` key with its type, default and range.
- [Observe a live run](observe-a-live-run.md): watching the client's episodes and calls as they happen.
- [Threat model](../concepts/threat-model.md): what uid `agent`, and so the client, cannot reach.
