# Validate an experiment before launch

`openswarm check SPEC`, `openswarm plan SPEC --json`, `openswarm run SPEC --plan`,
`doctor SPEC` and launch share the same resolver. It reads TOML and bounded JSON
schema data; it never imports a custom world to discover its parameters.

```sh
openswarm check src/rust/examples/prototype-models.toml
openswarm plan src/rust/examples/prototype-models.toml --json
openswarm run src/rust/examples/prototype-models.toml --plan
```

For a native kit, add `--kit-manifest KIT/kit.json --kit-digest PIN` to `plan`
or `check`. This additionally checks the pinned VM limit, helper concurrency,
resource profile, retained episode memory and exact encoded guest boot command
before printing a valid result.
The host CLI supplies these inputs automatically.

The plan uses `openswarm.resolved-plan/1`. This is separate from the live API's
existing `openswarm.plan/1` event. It contains the profile, defaulted spec,
resolved per-agent settings after overrides, effective world parameters, required
sandboxes/VMs and resource scope. A development run saves a sanitized
`resolved-plan.json` beside its record. Provider key bytes are never read to
construct a plan. Public saved plans omit key paths and upstream addresses.

A plan validates the intended experiment. It does not certify installed images,
credentials, a healthy runtime, isolation or speed. Native host preparation also
checks the pinned kit's resource and lifecycle capacities before creating a run.
Host-side resolution requires an existing host and kit, as described below.
A fifty-agent native run requires 52 VMs: fifty agents, one live world and one
replay world. A kit permitting eight VMs refuses it.

## Defaults and profile support

The shared spec defaults are duration 300 seconds, standings every 10 seconds,
12 episodes, 86400 seconds (24 hours) per episode, one vCPU, 1024 MiB and eight
concurrent starts. The engine's omitted seed is zero. The planner obtains edge
defaults from the edge implementation and the per-request output-token ceiling
from the same constant as the gateway (4096). No token prices or monetary totals
are calculated.

The development and native contracts differ explicitly:

| Setting | Development | Native |
| --- | --- | --- |
| World | Pinned built-ins; custom host imports refused | Built-in or typed bundle in separate world guests |
| Agent count, client, model, policy, overrides, episodes, deadlines | Resolved into guest/runner settings | Resolved into pinned recipes |
| `sandbox.cpus`, `memory_mib` | Apple/Docker: at most 64 CPUs and sufficient bounded guest memory; process is unsandboxed | 1–32 CPUs, 128–8192 MiB; must match the kit VM profile |
| `sandbox.start_parallel` | Honored, 1–64 | Honored, 1–8 and at most the kit helper ceiling |
| `sandbox.image` | Selected image for Apple/Docker; process refuses it | Refused; the kit pins images |
| `sandbox.reason` | Required for Docker/process; retained as rationale | Retained metadata |
| `limits.pids` | Guest setting, default 256 | An explicit value must equal the kit's pinned agent limit |
| `limits.edge_rps`, `edge_burst` | Forwarded to edge | Forwarded to edge |
| `limits.max_body_bytes`, `tool_output_bytes` | Refused: no implemented spec-level owner | Refused |
| Gateway models, RPM/TPM, output tokens, body recording | Forwarded; body recording defaults on | Forwarded; body recording defaults off |
| Gateway mode omitted | No gateway for scripted agents | Mock gateway |
| `gateway.key_file` | Private host file checked before launch | Refused; use the host's provider-key sealing flow |
| `observe.live` | Retained in live plan | `false` refused until native publication supports it |

Process execution remains trusted, unsandboxed rehearsal. Its plan explicitly
says there is no resource isolation; CPU/memory defaults are not enforcement
claims. Docker is prototyping only, with a shared kernel and container-wide
resource limits. Neither substitutes for native acceptance evidence. Docker also
preflights its log export and tmpfs capacity; the current default output cap
permits at most 15 episodes.

Unsupported clients fail with the supported choices. Codex, Claude and other
external clients use `client = "command"` and a pinned guest launch row. A command
or row without a command client is refused; process rehearsal refuses guest launch
rows. Non-scripted clients require an explicit gateway mode. Non-mock gateways
require an effective model allowlist. OpenAI and Anthropic endpoint defaults come
from the gateway owner and are explicit in the plan; host egress checks use that
endpoint. Upstream URLs allow HTTPS or literal-loopback
HTTP, and refuse embedded credentials and queries.

Names, durations, episodes, concurrency, resource values, overrides, teams, action
budgets and channel settings are validated before launch. Team maps must cover
all agents exactly once. Parameter typos name the field and suggest a nearby key.
A spec is limited to 1 MiB. Policies and launch rows use 1–32 ASCII letters, digits,
underscores or hyphens; model identifiers use 1–128 printable ASCII bytes without
spaces. JSON-encoded commands are limited to 16 KiB before per-agent expansion.
The complete compact plan, including escaped commands, must fit 4 MiB. Native kit
checks also apply the stricter 2047-byte percent-encoded kernel command-line limit.

## Typed world parameters

All built-in registry entries have shared declarative schemas packaged with the
SDK and compiled into the Rust resolver. They cover scalar, nullable and bounded
structured values, as well as declared cross-field constraints. Custom worlds
carry an explicit `manifest.json` next to their source:

```json
{
  "name": "example",
  "entry": "task:Example",
  "api": 2,
  "params": {
    "rounds": {"type": "int", "default": 10, "min": 1, "max": 100,
               "doc": "Number of rounds"}
  },
  "constraints": []
}
```

`world.name = "path/to/task.py:Example"` must match that entry. Planning can also
read an explicit `--world-manifest FILE`; it cannot replace a built-in declaration.
The native kit binds the complete typed manifest to the canonical world bundle.
The SDK validates it again when the world starts inside the guest. A typed declaration
is limited to 64 KiB of canonical ASCII JSON; each named parameter needs a default
and finite bounds for numeric, string or collection types. Those bounds limit
inputs; they do not establish a world's runtime capacity or performance. Manifest API 2
is distinct from the unchanged world stdio API 1.

Requested overrides and effective defaults remain separate. Some worlds use a
parameter's presence to enable an optional feature, so the planner does not inject
all display defaults into runtime parameters. Built-in budget/channel defaults
are also shown from declared metadata. Custom-world budget/channel defaults are
reported by the guest handshake and remain `null` in the offline plan; requested
overrides still appear in `spec.world` and are validated.

API 1 bundles remain readable for historical replay. New custom-world launches
require a typed manifest and a rebuilt kit. Historical descriptors remain
readable for inspection and cleanup; a new launch must use a current registration
with the requested lifecycle window. Old acceptance receipts stay bound to their
original source and images.

## Host and sweep entry points

The Python host CLI delegates to the Rust resolver; it never recreates Rust
defaults in Python. Local resolution selects `--resolver /path/to/openswarm`,
`OPENSWARM_RESOLVER`, or the installed binary on `PATH`. It refuses an invalid
experiment or incompatible kit before run-state creation, remote transfer or
provider-key staging. The kit's Linux binary is not assumed executable on a Mac.

For a kit kept on its host, `--resolver host --kit-on-host PATH` instead verifies
the remote kit binary's hash, uploads the spec, kit manifest and optional world
manifest to host scratch, then requests the same resolved plan there. Validation
precedes run-state creation and provider-key staging, but requires SSH and those
metadata transfers. When already on the worker, `--host local` defaults to the
kit's local binary when available. See [DEPLOY.md](DEPLOY.md) for the host workflow.

`openswarm sweep` (WORLD_UX slice 6) validates every arm through the same Rust
resolver, plus the world's bundle limits, before it writes, leases or runs
anything, and names every invalid arm. It refuses more than 1000 arms. Changing
agent count also requires valid teams for every arm; `--set 'world.teams="all"'` is
one valid choice. Relative custom-world references become absolute in the arm
specs. `src/worlds/sweep.py` is a thin shim over `openswarm sweep --out` (select the
binary with `--resolver` or `OPENSWARM_BIN`); `openswarm run` refuses a spec with
`[[sweep]]` tables, so a sweep never runs as one arm.
