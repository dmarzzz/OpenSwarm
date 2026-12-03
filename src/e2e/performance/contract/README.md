# Finite performance workload contract

Status: local PF-01 groundwork, 2026-10-16. This is the external harness's input
contract, not the archive's A14 wire schema or `benchmark.json` schema. H0 joint
acceptance remains open. The authoritative plan is
RM-0005, with
[ADR-0006](../../../rust/docs/adr/0006-run-archive.md) owning the archive data path.

`baseline.json` pins the proposed 100-agent Echo work and finite upper bounds.
`profile.py` rejects missing/unknown fields, duplicate JSON keys, noninteger counts,
inconsistent attempt caps, insufficient inbox capacity and unsupported expansion.
The local profile supports reduced fixtures within the baseline's bounds. Larger
capacity campaigns use a separately reviewed profile, not a silent override.

Run from the repository root:

```sh
python3 -I src/e2e/performance/contract/profile.py
python3 -B -I -m unittest discover -s src/e2e/performance/contract -p 'test_*.py'
```

The first command reports the canonical profile digest and expected counts. The
second checks arithmetic, routing and refusals. Neither contacts a model, starts a
guest, proves a parked wait or accepts a performance run.

## Work and bounds

Each of 100 agents completes three real episodes. Each episode has ten successful
model decisions, ten actions per decision, two public broadcasts, two direct
messages, ten views and ten parked waits. Invalid model output consumes an attempt
without completing a decision. The driver permits at most 12 attempts per episode,
36 per agent and 3,600 per trial, with one model call in flight per agent.

The nominal census is 3,000 decisions, 30,000 actions, 1,200 messages, 3,000 views
and 3,000 waits: 40,200 application requests. Setup, polling, response reads and
retry attempts are counted separately. These are exact-work targets, not observed
performance or an allowance to omit other traffic.

Agent identities are `agent-1` through `agent-100`. A public broadcast excludes its
sender. The first direct message reaches the next agent in the ring; the second
reaches the previous agent. Each recipient receives 600 messages over three
episodes. The 1,024-message inbox must retain all of them. In two-agent fixtures,
the two direct messages reach the same peer and remain separate messages.

The profile caps active work at 600 seconds and requested output at 128 tokens.
Setup, replay, retention and host lease deadlines belong to the supervisor. Model
identity/settings, guest and host resource limits, requests per minute, token and
dollar limits, retention reserve and wait scheduling parameters must enter the
frozen execution manifest before a paid test. This file does not authorize a paid
campaign or claim that those admission checks pass.

`Profile.digest()` hashes sorted compact JSON. `fixtures/manifest.json` pins exact
input bytes and negative-case bytes for cross-language consumers. A changed input
requires a new digest; a baseline comparison cannot silently mix the two.

## Responses decision decoding

The pure Rust [benchmark decoder](../../../rust/crates/openswarm-proto/src/benchmark_decision.rs)
and independent Python [decoder](responses_decoder.py) consume the same
[raw-byte corpus](responses-corpus.jsonl). Rust guest and gateway callers already
depend on `openswarm-proto`; this slice adds no crate, runtime wiring or body-record
adapter. The corpus carries raw bytes as hex, with bounded trailing-space expansion
for the 1 MiB boundary cases. Both test suites pin its exact SHA-256 and check the
same verdict, order, canonical bytes and decision digest.

Requested and served models are separate external pins. A completed response must
match them exactly and contain exactly one `output_text` across its message items.
Reasoning items may accompany it. Refusals, other output kinds and malformed message
shapes fail. The decision contains only `order`, exactly one each of the integers
0 through 9; booleans, floats, exponent notation and negative zero fail. Unknown
provider envelope fields are tolerated but still checked for JSON validity and
duplicate keys, including keys whose escaped spellings decode to the same string.

| Input | Bound |
| --- | --- |
| Complete raw response | At most 1 MiB, valid UTF-8, container depth at most 8 |
| Decision text | Caller-pinned UTF-8 byte cap from 1 through 4,096, container depth at most 3 |
| Numeric token outside strings | At most 128 ASCII bytes, including signs, decimal point and exponent; absolute explicit exponent at most 100 |
| Model pins | Each 1 through 128 UTF-8 bytes, without control characters |
| Returned decision | Ten bytes of validated order; canonical JSON and its SHA-256 are derived |

Depth counts object/array containers, with the root object at one; braces within
strings do not count. Size, UTF-8, depth and numeric-token checks precede JSON
parsing. Numeric bounds fail as `json`, including in ignored envelope metadata;
they avoid runtime-dependent overflow/underflow behavior. They do not alter
numeric-looking strings or permit malformed JSON numbers. Syntax and numeric-bound
errors precede duplicate-key errors. The decoder's API documents subsequent
semantic precedence. Failure codes contain no body fragments or arbitrary keys.
Canonical decision hashing is separate from hashing all upstream response bytes.

Explicit no-body and interrupted-transport inputs never become malformed JSON.
`configuration` and `transport` are local adapter failures, not new A14 verdict
spellings. Capture completeness, observed served-model absence, raw-body digests,
request/call/attempt joins and archive coverage remain the production adapter's
responsibility. The [guest benchmark](../workload/README.md) uses this decoder before
body normalization. The normalized-body fixture verifier remains separate; guest
integration does not close H0, enable native decision capture or establish
performance eligibility.

Focused corpus checks:

```sh
python3 -B -I -m unittest discover -s src/e2e/performance/contract -p test_responses_decoder.py
# From src/rust, with the isolated CARGO_TARGET_DIR required by RUST_STANDARDS:
cargo test --locked -p openswarm-proto --test benchmark_decision
```

## Fixed request recipe and returned profile

The guest's settings owner builds both actual requests and `modelRecipe` in
`swarm benchmark --describe`. The fixed recipe explicitly requests
`reasoning.effort: "none"`, `service_tier: "default"`, nonstreaming responses,
`store: false`, 128 output tokens and the strict ten-item JSON schema. Prompt and
metadata identity rules are part of the descriptor. The model still comes from the
independently pinned command argument; this change neither chooses a model version
nor proves the account can serve it.

Metadata carries canonical decimal strings `episode`, `index` and `retry`, matching
the claims in [PERF_DATA §9](../../../docs/specs/PERF_DATA.md#9-benchmark-decisions-openswarmbenchmark-decisions1).
`index` is the decision number from 1 through 10. `retry` starts at 0 for each
decision and increments only after an invalid output. The next valid decision
starts a new index at retry 0. Logical retries are distinct from the cumulative
episode attempt count and the gateway's upstream attempt. Metadata is a claim;
the authenticated request/call join and native episode evidence supply authority.

[recipe.py](recipe.py) accepts the actual descriptor only when it matches the
[reviewed fixture](fixtures/echo-describe.json). `descriptor_bytes(raw_output)`
returns sorted, compact ASCII JSON, without a trailing newline. Those entire
canonical descriptor bytes supply the manifest's `model.settings_sha256` hash.
Arbitrary bytes with a matching hash do not establish recipe consistency. The launch adapter must separately bind the actual
baked executable, image and command to the observed descriptor.

`decode_echo` adds `openswarm.echo-model-profile/1` alongside unchanged
`openswarm.responses-decoder/1`. It shares the strict envelope parser, then requires
returned `service_tier == "default"` and integer
`usage.output_tokens_details.reasoning_tokens == 0`. Missing values fail. The
optional `reasoning.effort` echo, when present, must be `"none"`; omission does not
invalidate independently captured request settings and zero reasoning accounting.
A profile mismatch terminates the episode before permutation retries or world
actions, including a reply that also contains an invalid permutation. Malformed or
duplicate-key envelopes retain decoder errors. The shared
[profile cases](fixtures/echo-profile.jsonl) exercise both implementations.

`observe_echo_profile` exposes typed observations through that same strict response
stage, independently of later output interpretation. Configuration, transport, HTTP
and envelope failures make every field unavailable with the existing bounded error.
A completed content refusal or invalid decision can still have a matching or
mismatching profile. `decode_echo` uses the same profile calculation and retains
its precedence over output errors. The generic decoder's valid/why is unchanged.

Tier and effort values retain only fixed enums. Unknown strings and wrong types
become invalid without retaining provider text. The reasoning count must be a
nonnegative integer no greater than 9,007,199,254,740,991; booleans, floats and
negative zero are invalid. Missing usage, details or count properties remain
missing; supplied non-object usage/details are invalid. An absent or null reasoning
container, or an object without effort, means an optional missing effort echo;
an explicitly null effort value is invalid. These are in-memory types, with no
A14 serialization or capture hook. The shared
[observation cases](fixtures/echo-profile-observation.jsonl) retain the original
profile bytes and cover refusal, missingness and error precedence in both languages.

OpenAI's [generated Responses request types](https://github.com/openai/openai-python/blob/main/src/openai/types/responses/response_create_params.py)
define `default` as Standard pricing/performance; omission uses `auto`, which can
inherit project configuration. The returned tier can differ from the requested tier.
The [model reference](https://developers.openai.com/api/docs/models/gpt-6-luna)
lists `none` as a supported reasoning effort. The
[usage type](https://github.com/openai/openai-python/blob/main/src/openai/types/responses/response_usage.py)
provides the reasoning-token count. Output-token limits include reasoning tokens.

The request pin and returned profile require authoritative, complete post-gateway
request and response evidence. Guest stdout, a descriptor hash or normalized body
values alone cannot prove native capture or raw duplicate-key rejection. The local
fixture records full bodies; the body-off baseline remains blocked on its accepted
capture adapter. This unit changes neither A14 nor provider cache policy and adds
no spend enforcement.

## Execution inputs and model admission

[execution.py](execution.py) owns `openswarm.performance-execution/1`, the strict
performance input document. It remains separate from the archive's pending A14
`benchmark.json` envelope. `build_manifest(profile, **configuration)` derives the
profile bytes, hash and exact count oracle; every other choice is caller-supplied.
`load_execution_manifest(path)` accepts at most 65,536 bytes and rejects duplicate
keys, unknown fields, booleans, floats, unbounded integers and excessive nesting.
Canonical sorted JSON and its SHA-256 identify the accepted inputs.

| Input | Meaning and bound |
| --- | --- |
| `mode`, `campaign`, `trial`, `role`, `seed` | Explicit fixture/live intent and comparison identity. `live` is a label, not authorization. |
| `pins` | SHA-256 identities for workload, host profile, kit, agent/world images, probe set, evaluator, inventory, decoder, decision schema and price quote. Warm starts require a template hash; cold starts require null. No operational defaults are supplied. |
| `model` | Provider, exact model name, settings hash, input/output token ceilings and quoted integer rates. Rates are micro-USD per million tokens and micro-USD per host hour. The host rate is included in this block. |
| `budget` | Total upstream attempts, input/output tokens, model/host micro-USD, host milliseconds, workload TTL and setup/work/replay/retention milliseconds. Phase time fits the TTL; TTL fits host time. Work time and output tokens match the profile. |
| `retention` | Separate time/spend reserve, named quarantine owner and `stop-and-quarantine` on exhaustion. Expiry is not permission to delete evidence or reuse a host. |
| `cache_policy` | Cold/warm agent VM start, fresh/verified-clean host reuse, and allowed/disabled provider prompt caching. External adapters must verify these policies. |
| `traffic` | Guest model retries, one upstream attempt per call, and per-operation auxiliary ceilings for `guest_setup`, `guest_runtime` and `host_probe`. Each category requires explicit values, including zeros. |
| `required_observations` | Unique origin/boundary/operation scopes with nominal minimums and exact admitted maximums. These are semantic scope names; the accepted A14 adapter must preserve them. |

The current gateway permits one durable upstream dispatch per logical call.
`upstream_attempts_per_call` must therefore be 1. The 3,600-call workload ceiling
already includes guest retries after invalid output; it is not multiplied by an
assumed gateway retry policy. Auxiliary model calls add a separately declared
allocation. Setup model calls are unsupported because model admission is work-only.
`host_probe` and `guest_runtime` model calls must occur during the work phase.

Auxiliary ceilings bound requests that traverse the measured edge/gateway path.
They do not pretend that local lifecycle probes are edge requests. Other probe
inventory, sample and byte bounds belong to the pinned inventory/probe-set inputs
and accepted A14 limits. World messages sent as actions count under `world.act`;
`world.messages` covers additional inbox reads.

Required scopes include caller-consumed and edge-response-sent model/action
observations, plus host `gateway-upstream-complete` model observations. Host scope
ceilings include host probes; guest caller ceilings exclude them. A required
scope's minimum is the successful nominal workload, not proof that it occurred.
Actual offered/completed/failed/unsent work and missing observations still require
authoritative reconciliation. Early refusals can yield fewer upstream observations
than edge observations; they cannot produce an accepted complete workload.

`ExecutionManifest.supervisor_budget()` supplies the existing `Trial` time/attempt
limits. Constructing `ModelAdmission(manifest, trial)` requires a matching unused
trial and binds canonical bytes before setup. The supervisor writes a new
trial-owned `execution.json`, fsyncs it and its directory, then records the digest
in the append-only ledger. A partial persistence failure retains the host claim
and refuses subsequent work. This file is external harness evidence, not a new
native run-record file or the A14 archive envelope.

During work, `ModelAdmission.reserve(...)` takes a unique harness call id, the
pinned model/settings, trusted input-token upper bound, requested output limit,
and either an agent/episode or auxiliary category. It checks per-agent/episode and
total allocations, then reserves one durable upstream attempt. That same ledger
row retains the manifest hash, call identity, model settings, token ceilings and
micro-USD charge before the caller can send. Reusing a call id refuses; a guest
retry uses a new call id and consumes its existing profile allowance.

Costs round each input/output charge upward to a micro-USD. The total model budget
must cover every admitted attempt at its maximum input/output allocation. Refused,
timed-out and invalid-output attempts receive no refund. A single admission owner
serializes reservations; crash recovery and resuming partially used budgets are
unsupported. The persistent host claim remains after a crash.

Live guest calls already pass through the native gateway. Production integration
must reserve the finite trial allocation off host before activation and render
matching gateway request/token caps. It must not add an off-host admission round
trip to every model call. Per-call `ModelAdmission` is for controlled senders and
fixtures; it does not intercept arbitrary guest traffic. The gateway's durable
ledger must reconcile actual calls and unknown outcomes after the run. Rendering
and verifying those native caps remains an adapter gate.

This unit supplies configuration validation and conservative model reservations.
It does not launch VMs, schedule inflight calls, enforce provider rate limits,
verify actual host/image/price pins, meter host billing, authenticate credentials,
or prove archive readiness. Native adapters must enforce those gates, retain
refusals, bind the manifest before launch and translate it to the jointly accepted
A14 envelope. The fixture pins and prices in [test_execution.py](test_execution.py)
are controlled test inputs and cannot be used as production defaults. No paid
run or native acceptance follows from a valid document.

## H0 consumer checklist

[requirements.md](requirements.md) defines the source and evidence requirements
for the archive owner's A14 draft. It defines no producer record layout. Both
owners must name the accepted A14 version, fixtures and clock semantics before
runtime probes emit records. Profile-only tests cannot close PF-01.

[inventory.md](inventory.md) maps current native process, task, thread and cgroup
ownership, readiness boundaries and proposed probe locations. Archive-owned file
overlap and native collector/provider placement require handoff agreement.
