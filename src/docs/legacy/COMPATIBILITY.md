> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`VALIDATION.md`](../VALIDATION.md).

# Compatibility boundaries

OpenSwarm has two optional, limited adapters: an OpenEnv observer bridge and an
ATIF world-action exporter. Neither adapter supplies a turn-based environment,
a world reset, a captured model transcript, or an OpenEnv runtime provider.

## OpenEnv observer client

Mount the observer before starting an existing edge:

```python
from openswarm.compat.openenv import OpenEnvObserver

OpenEnvObserver(edge)  # adds /openenv/ws; default session lifetime is 25 seconds
await edge.start(host, port)
```

Connect from the guest using the official generic client in simulation wire mode:

```python
from openenv.core.generic_client import GenericEnvClient

async with GenericEnvClient(
    base_url="http://<assigned-host-ip>:<edge-port>/openenv",
    mode="simulation",
    max_message_size_mb=1,
) as client:
    attached = await client.reset()
    view = await client.step({"op": "observe"})
    changed = await client.step({
        "op": "wait", "since": view.observation["cursor"],
        "on": ["mine", "board", "closed"], "timeout": 8,
    })
    state = await client.state()
```

`reset()` attaches to the existing shared world and returns the caller's current
view. Any reset options, including a seed, are rejected. `step()` accepts only
`observe` and `wait`; neither operation mutates the world or advances a turn.
Reward is always `None`; `done` is true only when the world view says `closed`.
`state()` returns the caller's view, world rules (a string or object), and bridge
metadata. Other agents can change the world between these observations.
Use the existing HTTP/MCP edge for actions.

The edge still establishes identity from the infrastructure-assigned socket
peer, rejects guest identity headers, and enforces its socket/request bounds.
Each WebSocket frame spends the same agent token budget as HTTP requests.
Incoming messages are limited to 8 KiB; outgoing responses to 1 MiB. Compression
is disabled. A connection occupies a request slot until it closes.

The **total session lifetime** is 25 seconds, including blocked waits; this is
not an idle timeout and does not extend the edge's 30-second request cap. On
expiry the connection closes with code 1012. Reconnect and call `reset()` to
observe the same world. Reconnection does not reset state or cursor. A caller
must tolerate disconnects and retry observations. There is no replay of missed
observations. The official generic client currently has no bearer-header option,
so the bridge does not promise that client works with token-based rehearsal
identity. Tests assign loopback a single trusted infrastructure identity.

Verified upstream: [OpenEnv 8d3455ab91d28b46349b8bf01fc243d339cda260](https://github.com/huggingface/OpenEnv/tree/8d3455ab91d28b46349b8bf01fc243d339cda260),
package metadata `0.8.1.dev0`, specifically
[`GenericEnvClient`](https://github.com/huggingface/OpenEnv/blob/8d3455ab91d28b46349b8bf01fc243d339cda260/src/openenv/core/generic_client.py)
and its [WebSocket protocol](https://github.com/huggingface/OpenEnv/blob/8d3455ab91d28b46349b8bf01fc243d339cda260/src/openenv/core/env_client.py).
OpenEnv is BSD-3-Clause licensed; no upstream source is vendored here. Test it
in a separate environment: this upstream package requires MCP 1.x, while the
OpenSwarm edge uses MCP 2.3. Installing the whole OpenEnv runtime into the core
edge environment is not a supported dependency combination.

## ATIF world-action projection

Install `openswarm[compat]` or use `uv run --extra compat`. Export a completed
host-owned recording to standard output:

```sh
uv run --extra compat python -m openswarm.compat.atif .runs/example box/a
```

The exporter reads a bounded snapshot of the five world evidence files, replays
that snapshot, and requires exact event/final equality and a closed world.
A missing terminal record, altered event, unknown agent, or inconsistent log
fails. It does not trust a previous replay receipt. The output includes hashes
of those exact source bytes, a shared run ID derived from those hashes, and a
separate trajectory ID per agent.

The output is labeled a **partial world-action projection**. ATIF requires a
message and agent system name/version. The initial system message is explicitly
an exporter annotation, and the agent name/version identifies the exporter;
metadata carries the recorded world agent ID and marks its implementation as
unknown. Action messages are empty with `message_status=not-recorded`.
Each recorded action maps to a normalized `world_act` tool call with the exact
input body; the original HTTP/MCP transport and call identifier are unknown.
The generated call ID refers to the source input sequence. World milliseconds
remain milliseconds in metadata, never fabricated wall-clock timestamps.
Refused actions present in the input log remain in this projection.

No observations, model names, prompts, thoughts, token counts, costs, inference
counts, or model completion text are invented. Even a scripted rehearsal is
exported without `llm_call_count` because this adapter does not verify a model
transcript. No-action agents receive only the exporter annotation. Consumers
must not use this projection as a full conversation or a training transcript.

The bundled schema is generated from the official Harbor model at
[4778ceba98314a3b0fe119249f7ac84fc0af08b7](https://github.com/harbor-framework/harbor/tree/4778ceba98314a3b0fe119249f7ac84fc0af08b7/src/harbor/models/trajectories),
whose default is **ATIF-v1.8**. The source models, rather than stale v1.7 public
documentation, determine the claimed version. Schema provenance and Apache-2.0
license are packaged under `openswarm/compat/schema/`. Local validation combines
that JSON schema with checks for the supported projection subset. It is not a
validator for arbitrary multimodal, subagent, or continued ATIF trajectories.

## Verification

`tests/test_compat.py` checks observer-only semantics over real TCP, identity
rejection, shared rate limits, frame bounds, session expiry/reconnect, bounded
wait cancellation, exact export provenance, incomplete/tampered evidence, and
rejection of fabricated transcript fields. Two optional integration tests use
the actual upstream packages in an isolated environment:

```sh
OPENSWARM_UPSTREAM_PYTHON=.research/compat-env/bin/python \
    uv run --extra compat pytest -q tests/test_compat.py
```

The isolated environment must contain the two commits above, with Harbor
installed using `--no-deps` and Pydantic 2.14.1. With the environment variable
unset, these two upstream integration tests are explicitly skipped; the local
wire and projection regressions still run. Passing this suite does not claim
OpenEnv training-loop, container-provider, or full agent transcript support.
