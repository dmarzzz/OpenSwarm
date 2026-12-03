> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [Agent clients](../reference/clients.md).

# CLI adapter recipes

`openswarm.adapters` provides deterministic configuration recipes for Codex,
Claude Code and pi. **All three remain unadmitted by the production runner.**
The separate fixture below tests actual guest and mocked protocol compatibility;
it does not establish real-provider or proxy-accounting compatibility. The
currently integrated runtime adapter remains nanocodex; see
[RUNNER.md](RUNNER.md) and [SANDBOX.md](SANDBOX.md).

## Pins and provenance

| CLI | Version / source commit | Linux x86-64 distribution | License |
| --- | --- | --- | --- |
| Codex | `0.162.1` / `092d3acd6bec3e3a14bdc7e7a2810ab628ab759d` | [musl release archive](https://github.com/openai/codex/releases/download/rust-v0.162.1/codex-x86_64-unknown-linux-musl.tar.gz) | Apache-2.0 |
| Claude Code | `2.1.296` / public repository `2301018b1f61073c501a8e7a4813ef48c239163b` | [official native npm archive](https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-2.1.296.tgz) | Proprietary; archive `LICENSE.md` refers to Anthropic legal agreements |
| pi | `1.2.0` / `06a466935536f8c9bcacb2d5efc0fc021be1bdff` | [complete Linux archive](https://github.com/earendil-works/pi/releases/download/v1.2.0/pi-linux-x64.tar.gz) | MIT |

The full SHA-256 or SHA-512 archive integrity values are in the immutable
`AdapterPin` constants in [adapters.py](../../openswarm/adapters.py). These are
research pins, separate from the installed guest manifest. Claude's public
repository commit identifies its release documentation, not the proprietary
CLI source or a reproducible build. Its archive integrity is the executable
distribution pin. The old `badlogic/pi-mono` repository redirects to
[`earendil-works/pi`](https://github.com/earendil-works/pi).

## Recipe boundary

```python
from openswarm.adapters import codex_recipe, claude_recipe, pi_recipe

codex = codex_recipe("172.30.0.1", 8080, "Inspect the shared world.")
claude = claude_recipe("172.30.0.1", 8080, "Inspect the shared world.",
                       model="claude-sonnet-5")
pi = pi_recipe("172.30.0.1", 8080, "Inspect the shared world.")
assert not any(item.guest_admitted for item in (codex, claude, pi))
```

A recipe exposes `command`, `guest_environment`, `config_files`, capabilities
and blockers. It intentionally lacks `Episode.argv` and `Episode.environment`;
passing it to `GuestExecutor` cannot launch it as an episode. No recipe builder starts
processes, writes files or merges the operator's environment. The dummy string
`openswarm-no-credential` only satisfies CLI authentication checks. It conveys
no authority: guest network provenance supplies world identity, and the host
proxy owns credentials, model authorization and budget enforcement.

Inputs require an RFC1918 IPv4 literal and explicit port. Model IDs, prompt
length, deadline and output limits are bounded. A prompt is one argument after
`--`, without shell interpolation. pi interprets `@file` positional arguments
even there, so its builder adds a fixed text prefix. File paths and all MCP
endpoints are generated internally; callers cannot add headers, identities,
arbitrary config files or arbitrary executable paths through these builders.

The deadline and output cap describe the supervised episode contract. Merely
executing `recipe.command` would not enforce those limits. Admission must add
supervision and the same runtime evidence checks used by nanocodex.

## Protocol details

Codex uses `exec`, JSONL output, ephemeral state, explicit config overrides,
`--ignore-user-config` and a custom Responses provider at `<edge>/v1`.
WebSockets, request compression and provider retries are disabled. The world
MCP endpoint is `<edge>/mcp`, required at startup with explicit tool names.
MCP-level parallelism is disabled. The actual fixture below additionally checks
model request fields against the unchanged edge policy. The requested full filesystem access is inside
the guest boundary; this recipe is not authorized for host execution.
The pinned [CLI implementation](https://github.com/openai/codex/blob/092d3acd6bec3e3a14bdc7e7a2810ab628ab759d/codex-rs/exec/src/cli.rs)
and [configuration schema](https://github.com/openai/codex/blob/092d3acd6bec3e3a14bdc7e7a2810ab628ab759d/codex-rs/core/config.schema.json)
define the accepted interface.

Claude uses noninteractive stream-JSON output, low effort, explicit MCP config,
`dontAsk` permission mode and a small tool allowlist. Its API base omits `/v1`:
the client appends the Messages path. The current edge only serves Responses;
Anthropic Messages, token counting, request validation, streaming and accounting
must be added before admission. A GPT model alias is refused for this recipe.
Update and telemetry controls are explicit. These flags follow the official
[CLI reference](https://code.claude.com/docs/en/cli-reference),
[environment reference](https://code.claude.com/docs/en/env-vars) and
[gateway protocol](https://code.claude.com/docs/en/llm-gateway-protocol).

pi uses print/JSON mode with an explicit `openai-responses` custom provider,
SSE, disabled model retries/compaction/cache warming, and no project discovery.
Only `builtin:mcp` is explicitly reenabled after disabling extension discovery.
Its three generated files are `models.json`, `settings.json` and `mcp.json`
under `/work/.pi/agent`. They need staging in a fresh guest configuration
directory before launch. The complete release bundle belongs at
`/opt/openswarm/agents/pi`; moving only its executable loses package metadata
and required assets. The recipe's 32,768 context and 4,096 output settings are
conservative client configuration, not claims about the provider's limits.
Pinned [CLI arguments](https://github.com/earendil-works/pi/blob/06a466935536f8c9bcacb2d5efc0fc021be1bdff/packages/coding-agent/src/cli/args.ts),
[model configuration](https://github.com/earendil-works/pi/blob/06a466935536f8c9bcacb2d5efc0fc021be1bdff/packages/coding-agent/docs/models.md)
and [MCP documentation](https://github.com/earendil-works/pi/blob/06a466935536f8c9bcacb2d5efc0fc021be1bdff/packages/coding-agent/docs/mcp.md)
describe this interface.

pi's HTTP transport can reconnect GET event streams; this must not be confused
with retrying a mutating tool POST. Its pinned transport sends the POST once
apart from authorization recovery, and the resource documentation explicitly
excludes tool-call retries. Our MCP config supplies no authentication recovery
credentials. The guest fault fixture below verifies one dropped action reply;
it does not cover every stream reconnect or authentication failure. See the pinned
[HTTP transport](https://github.com/earendil-works/pi/blob/06a466935536f8c9bcacb2d5efc0fc021be1bdff/packages/mcp/src/transports/streamable-http.ts).

## Verification and remaining gates

On 2026-10-13, the dedicated Linux worker downloaded all three official archives
and verified their published integrity values. Version/help and complete recipe
argument parsing ran as UID/GID 65015 with no supplementary groups, no-new-privs,
a fresh environment and `unshare --net` with no configured network interfaces.
Codex reported `0.162.1`, Claude Code `2.1.296`, and the complete pi bundle `1.2.0`.
These commands made no model requests. The initial binary-only pi check reported
`0.0.0`; it is retained as evidence of the sidecar requirement, not a passing
version check.

The generated Codex config validated against its pinned upstream JSON schema.
pi's model/settings files validated against its pinned schemas. Claude and pi
MCP config checks rely on documented shapes and focused tests; no official
schema validation is claimed for those files. Raw help, exact command receipts,
archive pins and schema receipts live in `.runs/adapter-contracts/`.

`uv run pytest -q tests/test_adapters.py` verifies input bounds, credential
separation, literal prompt handling, protocol differences, staged files and
unadmitted status. The separate guest fixture now covers pinned image dependencies,
confined CLI/tool execution, model-body/SSE compatibility, lost action replies,
bounded process/output handling and exact world replay. Production admission still
requires integrated runner/service boundaries and real-provider/proxy-accounting
verification. CLI permissions and client token estimates are
never substitutes for those host controls.

## Separate guest fixture

`python -m openswarm.sandbox.build_adapter_image` constructs a new isolated
`/opt/openswarm/adapter-image-*` image from a verified base manifest and the
three pinned archives. It never edits the active image. Extraction admits only
bounded regular files and directories; links and traversal are refused. The
manifest records vendor archive pins, copied dependencies, init sources and
the resulting root filesystem digest. pi's complete standalone bundle needs
no extra Node installation. Claude's binary is included for version/help
compatibility only; its Messages route remains unsupported.

`openswarm.adapter_episode.diagnostic_episode` creates a bounded launch capsule
for Codex or pi. The fixed image helper runs only as guest UID/GID 1000, writes
only the generated pi paths or Codex model catalog, and execs a pinned CLI with a
fresh explicit environment. It uses the existing Python launcher, guest UID,
cgroup limits, read-only mounts and syscall filtering. The host's `start_adapter_diagnostic`
entry point requires the chosen CLI's own version/help receipts, the complete
base compatibility and lifecycle probes, guest network proof and sealed host
egress. The production broker does not expose that entry point. Ordinary
`start_episode` rejects the fixture capsule and direct unadmitted binaries.
These are compatibility gates, not a claim that arbitrary guest shell code
cannot itself exec files available inside the guest.

The `openswarm.sandbox.adapter_smoke` diagnostic can first run all six CLI
version/help probes with `--probes-only`, then exercise each Responses CLI with
three scripted model responses: one world view, one world action, and one final
message. It retains actual requests, SSE, MCP calls, root-owned episode output,
world replay and teardown evidence. Every actual request must pass the default
model policy. Its small mock receives requests without provider credentials;
no model spending or real provider response is involved. Root-owned local
services make this a focused guest/protocol diagnostic, not a production
service-UID or proxy-accounting proof. A passing diagnostic alone does not
change `AdapterRecipe.guest_admitted` or select that adapter in the runner.

The first Codex mock episode refused to start because the pinned musl executable
uses legacy `stat`/`open` calls. A no-network `--version` syscall trace confirmed
those entry points. The fixture profile adds only `open`, `stat` and `lstat`,
equivalents of already allowed filesystem operations under the same UID and
mount restrictions; it does not add mount, namespace, tracing, BPF or vsock
authority. Linux's [open implementation](https://github.com/torvalds/linux/blob/v6.1/fs/open.c)
and [stat implementation](https://github.com/torvalds/linux/blob/v6.1/fs/stat.c)
show the shared VFS checks. The helper also creates the guest-owned directory
required by Codex's pinned [home resolver](https://github.com/openai/codex/blob/092d3acd6bec3e3a14bdc7e7a2810ab628ab759d/codex-rs/utils/home-dir/src/lib.rs).

The initial pi guest episode completed its mocked tool cycle and exact world
replay but failed the policy gate: pi defaults to `reasoning.summary="auto"`.
The recipe uses its documented model `samplingParams` override to send only
`reasoning.effort="low"`, disable provider parallel calls and request low text
verbosity. This follows the final `Object.assign` in the pinned
[Responses builder](https://github.com/earendil-works/pi/blob/06a466935536f8c9bcacb2d5efc0fc021be1bdff/packages/ai/src/api/openai-responses.ts);
the edge policy remains unchanged. Failed receipts are retained alongside
successful probes so these failures cannot be mistaken for admission.

Codex's embedded `gpt-6-luna` metadata selects `code_mode_only`, overriding
feature flags even when they are false. The single-binary release does not
include `codex-code-mode-host`. The recipe therefore supplies an explicit
custom-edge catalog at `/work/.codex/models.json`, using the supported
`model_catalog_json` configuration. This selects direct function tools, plain
text, low reasoning and a conservative 32,768-token context. It supplies a small
participant instruction without remote model instructions. Those settings describe
this edge integration, not the real model's maximum capacity. The precedence
is explicit in pinned [tool-mode selection](https://github.com/openai/codex/blob/092d3acd6bec3e3a14bdc7e7a2810ab628ab759d/codex-rs/core/src/tools/mod.rs)
and its [model schema](https://github.com/openai/codex/blob/092d3acd6bec3e3a14bdc7e7a2810ab628ab759d/codex-rs/protocol/src/openai_models.rs).

Actual fixture receipts on 2026-10-13:

| Receipt | Result and limit |
| --- | --- |
| `probes-01.json` | All three pinned version/help pairs exited zero as confined UID1000. Base confinement bits2047, network bits255, deadline/output/descendant probes and teardown passed. |
| `pi-wire-02.json` | Pi exited zero after three mocked Responses calls accepted by unchanged model policy, one MCP view and one accepted action. Exact world replay and full teardown passed. No real provider or proxy-accounting claim. |
| `codex-wire-05.json` | Codex's explicit direct catalog parsed successfully; three mocked Responses calls passed unchanged policy and returned HTTP200 SSE. One MCP view, one accepted action, exit zero, exact replay and full teardown passed. |
| `codex-loss-01.json`, `pi-loss-01.json` | Each actual CLI saw its action connection closed after commitment. Exactly one action POST and one accepted action remained; three mock calls, exit zero, exact replay and full teardown passed. |
| `codex-wire-01.json` | Refused before model/MCP traffic on legacy filesystem syscall EPERM. |
| `codex-wire-02.json`, `codex-wire-03.json` | Filesystem fix and MCP initialize/list succeeded; actual model request passed policy, but Code Mode's absent/disabled sidecar prevented the tool cycle. Superseded by the passing direct-catalog run. |
| `codex-wire-04.json` | The CLI refused a catalog missing its required instruction template before model/MCP traffic; the final recipe supplies its own small participant instruction. |

Receipts are under `.runs/adapter-guest/`. `probes-01.json` SHA-256 is
`28596b1056059916936c21f46ecdd34df59cd19b3e4acd7cad009380560247fa`;
`pi-wire-02.json` is
`b9031f862e9943e6b361b46eec1298ddc93a4b1213383a87ecfd49f53244baa4`.
The final Codex normal receipt is
`63c6ed8f5e286fa11e2e955f35ebea88d9459c588b5261c5b091a4d218a37362`;
Codex loss is `699f1f0a900c5fb9f70cc9646ac07caa6d36a00aef7ecb89c9ffa8ff49e09c85`;
pi loss is `6491040d4ee287a414084d5fd1ffc654e1fa67e06e6afa12b647adece4cf2cf4`.
Each includes exact image/source pins and root-owned outcomes. After the final
run, independent readback at 11:42:54 UTC found no Firecracker processes, TAPs
or nftables tables, and a fresh SSH command succeeded. Raw root-owned world
journals are preserved in `native-worlds-01.tar.gz`. None of this admits Claude
Messages support.

Independent replay of all ten copied journals, including failed diagnostic
attempts, matched every event and final state. The archive SHA-256 is
`ff9bd8df0fa15c4ace8f7186372aaab1eefe320fe3121b03d37aac9b90ad0e13`.

For a separate transport-failure check, `--drop-action-reply` aborts the MCP
socket after the action handler has returned, discarding the successful reply.
The diagnostic then requires one accepted action, exactly one action POST,
three model attempts and matching replay. Refused extra requests count as
failures too. Its local regression uses a real TCP connection and confirms the
handler committed before the client saw disconnection; the corresponding guest
receipts establish that these pinned CLIs did not transport-retry the action in
this case. The mock then supplies a final message; this does not prove a real
model could never decide to issue another action. This fault mode is not a
production MCP behavior and never enables mutation retries. Model HTTP status,
content type, exact generated SSE and bounded non-streaming error bodies are
retained, including refusals; an extra request cannot disappear from the count.

## Experimental native proxy integration

The root-only `openswarm.onebox` command has an explicit
`--participant-adapter codex|pi` selector for the next native mock gate. The
installed worker request and normal CLI still select nanocodex. Omitting the
selector preserves the existing launch record and behavior. Claude has no
selection or Messages path.

For this experimental path, the root supervisor requires the exact selected
distribution pin in the separate adapter image manifest and binds it to the
actual owned guest's rootfs path and digest. It runs the base compatibility,
confinement, lifecycle and network probes plus that CLI's own version/help.
The broker-facing `BoundAdapterRuntime` fixes the adapter, model and owned TAP
edge endpoint. It reconstructs the generated capsule before START; a runner
cannot replace its program, credentials, configuration, endpoint or adapter.
Only the bounded episode prompt and policy-limited deadline/output cap vary.
The underlying runtime still reads back network and sealed egress admission.

No broker operation or model service protocol is added. UID65015 runs the
participant loop, the root broker owns control and retains output before
FINISH replies, and UID65011 sends model requests through the existing
LiteLLM/Postgres virtual-key, reservation and reconciliation path. Root retains
the existing recorder/scorer, key revocation and VMM/TAP/fence cleanup sequence.
Adapter recipes continue to report `guest_admitted=False`: local integration
tests do not mint production or real-provider admission.

The separately selected `direct-market-v1` mock scenario emits three Responses
rounds: a direct world view, one fixed price-30 market order, and a final message.
It recognizes both top-level tools and Codex's inline/namespace declarations.
The existing `market-v1` scenario remains unchanged. Its output is scripted;
the world journal determines whether an action succeeded, and native accounting
must independently establish actual charges, zero unresolved reservations and
revoked per-agent keys. Passing local tests cover strict selection, real Unix
broker transport, cancellation during START, HTTP/SSE and the accounting parser.
The actual guest-to-native-proxy run is still pending and must also verify exact
world replay and complete teardown before this integration can be called proven.

For that bounded market proof, `check_native_evidence(receipt, accounting, adapter)`
checks the retained supervisor receipt against the edge's `model-accounting.json`.
It requires three complete, successful `proxy_actual` calls per participant,
distinct virtual-key hashes, matching native charges and totals, zero held funds,
one accepted action per participant, exact independent replay, revocation and
guest/network teardown. Conservative unknown charges or a zero-exit episode
without its world action fail the gate. This is a consistency check over retained
host evidence, not a signed attestation or a replacement for live readback.
