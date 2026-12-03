# Finite Echo workload

PF-04's guest driver is `swarm benchmark agent-N cohort-size episode model`,
implemented in `src/rust/guest/swarm/src/benchmark.rs`. The existing command-client
runner launches it once per episode. Its command recipe is:

```toml
[agents]
count = 100
client = "command"
model = "gpt-6-luna"
episodes = 3
command_row = "swarm"
command = ["/usr/local/bin/swarm", "benchmark", "{agent}", "100", "{episode}", "{model}"]
```

This fragment is not a runnable native spec. PF-01 admission, pinned images,
gateway limits, budgets, archive handoffs and a supervisor are still required.
`swarm benchmark --describe` emits the driver's fixed recipe for inclusion with
its source and binary hashes in the frozen benchmark manifest. It includes the
shared decoder identifier, decision and response byte bounds, nesting bounds and
requested/served model equality policy and the exact
[request recipe and returned profile](../contract/README.md#fixed-request-recipe-and-returned-profile).
The request explicitly uses `reasoning.effort: "none"` and `service_tier: "default"`.
The returned tier must be `default` and reasoning-token accounting must be integer
zero. An optional effort echo must be `none`. A missing or mismatched profile stops
the episode before retries or world actions, even if its permutation is also invalid.
These are reproducibility requirements, not proof of account/model availability.

Each model request carries `episode`, `index` and `retry` as canonical decimal
strings. The [recipe contract](../contract/README.md#fixed-request-recipe-and-returned-profile)
defines their numbering. A rejected decision consumes a logical retry at the same
index; a valid decision advances the index and resets retries to zero.

Each episode requires ten valid model decisions. Each decision orders the ten
integer items `0..9`, and the driver submits precisely those Echo pings in that
order. Missing, repeated, extra, noninteger or malformed items fail validation.
Twelve model attempts per episode bound each agent to at most 36 attempts across
the three launches. An invalid decision consumes an attempt. Exhaustion fails;
there is no fallback order. The model path passes the complete raw HTTP body to
[`benchmark_decision`](../../../rust/crates/openswarm-proto/src/benchmark_decision.rs)
before JSON normalization. Decoded duplicate keys fail in both the response envelope
and decision text, including escaped spellings and ignored metadata. The command's
model argument independently pins both the requested and served model; aliases are
not inferred from a response. The decoder permits at most 1 MiB of response bytes,
4,096 decision-text bytes and eight/three container levels respectively.

Complete invalid decisions consume attempts. A transport/protocol failure, response
over the HTTP byte cap, empty response, HTTP refusal or model refusal stops the
episode. Transport failures may have an unknown outcome. The diagnostic reason is
a bounded code and never includes upstream text. HTTP requests have no hidden retries. The supervisor owns
the overall active-work deadline; the guest runner owns each episode deadline.

The final ping of every decision follows a wait on `mine`. That request omits
`since`, so the world chooses its current cursor on admission. An action that
overtakes admission can time out. A successful guest response does not independently
establish which event caused its wake. A closed world, empty wake or
timeout never counts as successful work. The fixed 50 ms lead is fixture pacing,
not proof of admission. Per-request server park spans must still prove all 3,000
waits at native acceptance. The workload checker reports that gate as unchecked.

Two public broadcasts exclude the sender. The two direct messages target the
next and previous agent in the numbered ring. Every agent therefore receives
600 messages in the 100-agent run. The existing engine limits messaging to
0.5 messages/s with burst three. The driver spaces messages within each episode
by 2,000 ms; each episode's first message spends one initial burst credit. This
imposes approximately 18 seconds of message pacing across the workload even with
an instantaneous provider. Intentional pacing is not infrastructure latency.
The proposed inbox capacity of 1,024 retains all deliveries without eviction.

The SDK Echo world emits `task.ping`; the engine's separate Rust `EchoWorld` test
adapter has different events. The record checker expects the SDK world selected
by the existing CLI. A frozen campaign must retain that world's bundle digest.

## Optional caller timing hook

[`observe.rs`](../../../rust/guest/swarm/src/observe.rs) provides a bounded terminal
queue for the existing benchmark caller. The installed command leaves it disabled;
there is no CLI flag, guest transport, record file or A14 serialization in this unit.
The observed path uses the same HTTP parser, request bytes, per-operation timeouts,
retry policy and semantic checks. Queue fullness or receiver loss cannot change a
request result. An owner must drain the queue outside the request path and bind it
to the guest and episode incarnation before any future native use.

Each fixed-size record includes caller coordinates, operation, typed outcome,
status, local socket byte counts and private `Instant` offsets. The offsets cover
connect begin/end, write begin/first/last/completion, first/last positive read,
actual socket EOF, successful HTTP parse, HTTP result availability and caller
semantic-validation completion. No request/response body, arbitrary error text,
key or prompt is retained. Socket byte counts include HTTP framing; they are not
machine egress or wire-bandwidth measurements.

The client still reads to connection close even with `Content-Length` or chunked
framing. The last positive read is not labeled body completion. EOF and parsing
are separate; a cap-induced end or partial read failure never invents EOF. Failures
retain partial byte counts, available marks and an error kind. Model decoding and
world acknowledgment checks end the outer interval. A wait's reply is validated
on the main thread after the action and mandatory worker join, as before. Its gap
from HTTP-result availability to validation can include the fixed 50 ms action
lead and action execution. Message pacing precedes that message's interval.
These caller intervals do not decompose server time or align guest and host clocks.

Only an exact canonical `agent-N-counter` echo for the expected Echo agent is
projected from `openswarm-request-id`; absent, malformed or mismatched echoes stay
unavailable without rejecting or modifying the response. This projection carries
no namespace and does not authenticate the caller. Host records and a trusted VM
binding remain necessary for joins and acceptance.

The queue admits 1..=4,096 fixed-size records. Separate cumulative counters track
terminal offers, queue admissions, full/disconnected losses and abandoned calls.
Admission is not receipt or retention. Producer stop/join is required before a
consistent final reconciliation. A stuck call, abort or killed process may leave
no terminal offer; an empty queue never proves coverage. Abandonment also covers
a wait reply intentionally left unvalidated after the action's earlier failure.
Current tests exercise actual loopback HTTP and semantic consumption, not native
clock alignment, guest export, service latency or performance acceptance.

## Local controlled-provider journey

The fixture starts a loopback model server, launches the actual `openswarm run`
command, and drives the existing process rehearsal runner through three child
episodes. Alternating forward/reverse model orders and one invalid first decision
per episode test that model outputs actually control work. It makes no paid calls
and proves no VM isolation or native performance.

From the repository root, after building `openswarm` and `swarm` into the isolated
Cargo target directory:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 src/e2e/performance/workload/fixture.py \
  --openswarm "$CARGO_TARGET_DIR/debug/openswarm" \
  --evidence "$OPENSWARM_EVIDENCE_DIR/echo-first-attempt" --agents 2

OPENSWARM_BIN="$CARGO_TARGET_DIR/debug/openswarm" \
  PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover \
  -s src/e2e/performance/workload -p 'test_*.py' -v
```

`OPENSWARM_EVIDENCE_DIR` must be an absolute directory outside `src/`. Each journey
uses a fresh directory; failed attempts remain in place. The test suite starts
one journey and checks corrupt copies of its retained records. The 100-agent
identity and delivery arithmetic is also checked by the Rust guest tests. Those
tests serve selected raw [shared corpus](../contract/responses-corpus.jsonl) cases
over loopback HTTP and assert the attempt count and absence of world actions on
invalid output. This exercises the guest adapter without treating normalized
`bodies.jsonl` as proof of raw-envelope validity.

`verify_run(run_dir, agents=100, expected_model=...)` in `verify.py` requires a model
pin from the caller's independently frozen execution manifest or fixture configuration. It joins each gateway body to
its booking by call ID, request ID, agent, route and model, and checks the model
in both request and response against that external pin. It compares the complete
post-gateway request to the reviewed descriptor and requires the returned tier and
reasoning count. These normalized fixture bodies cannot establish original raw-byte
validity; the guest HTTP tests independently exercise that boundary. It checks exact task inputs
and acknowledgements, rejects unexpected task events, and checks message routes and delivered counts, model attempt/decision coverage, action
order, replay result and complete accounting. The current model-order adapter
requires complete gateway `bodies.jsonl`, enabled only in the controlled fixture.

The verifier reconstructs each episode's decision/retry sequence in ledger call
order. Every retry needs a distinct authenticated request and booking, an invalid
predecessor, and consecutive numbering. Duplicate, missing, reordered or false
retry claims fail even when the action totals match. The CLI fixture compares
actual upstream requests with joined gateway records and checks invalid retry 0,
valid retry 1, then retry 0 at the next index in all six local episodes.
It must be replaced with archive-owned A14 decision evidence before the baseline
disables optional bodies. Guest stdout is never an acceptance input. The check
always returns `performanceEligible: false`: independent native episode facts,
server park spans, complete scored observations and authoritative verifier
execution remain PF-06/PF-08 gates.

## Native ten-agent smoke evidence

The standalone evidence adapter and census require Python 3.11 or newer. Use the
[isolated SDK interpreter](../../../docs/RUST_STANDARDS.md), not the macOS system
Python. After creating the SDK environment, set
`OPENSWARM_PYTHON="$PWD/.venv-rust-sdk/bin/python"` from the repository root. The
remote census host must also satisfy the 3.11 minimum.

`native_evidence.py` adapts an ordinary native export for the unscored P-SMOKE-10
integration milestone. It takes the manifest and remote archive hashes from the
owned host workflow's successful export receipt. It verifies every manifest
member, copies a private snapshot, and retains the original compressed archive
separately. A local hash of an arbitrary directory is not an authoritative pin.
The seven Witness/gateway files are copied byte for byte into a flat verifier
view, with original paths and hashes in `provenance.json`.

```sh
"$OPENSWARM_PYTHON" src/e2e/performance/workload/native_evidence.py \
  --export "$HOST_RUN/export" --output "$EVIDENCE/native10-check" \
  --manifest-sha256 "$MANIFEST_SHA256" --archive-sha256 "$ARCHIVE_SHA256" \
  --run-id "$NATIVE_RUN_ID" --model gpt-6-luna
```

The existing native audit checks root receipt identities, startup, Ready,
Witness replay and STOP joins. The smoke adapter additionally requires exactly
three `command` episodes per agent, each exited zero with no signal, OOM,
escape, surviving process or truncation. It requires all twelve distinct VM
handles stopped with the exact eight true readback fields. The separate world
guest termination rules stay with the native audit. Model bookings and bodies
must use the exact root-bound `local/agent-N` participant names. The workload
verifier then checks 300 decisions, 3,000 pings, 120 messages and 600 deliveries
against the independently pinned model and complete recorded bodies.

`native_census.py` complements the existing host cleanup check after export and
controller close. Run its reviewed bytes through the retained root SSH alias
`osw-RUN`, using that run's pinned `ssh_config`, with `python3 -I -` and these
arguments: `--run-id RUN --deployment-sha256 SHA --boot-id BOOT`. The registration
receipt supplies the descriptor SHA; retain the host boot ID through the same
root management connection before the run. Controller close removes only its
separate controller key. No credential or public-key content is needed or emitted.
Use the existing bounded SSH transport with a finite deadline and retain its
stdout, stderr and terminal result. A transport failure or incomplete census is
unknown cleanup, never success.

This fresh single-run host check requires a root-owned protected empty
`/etc/openswarm/ssh/controller.authorized_keys` file, or verified absence through
protected parents. It does not inspect root's management authorized keys. It
reads the descriptor-bound coordinator and observer UIDs from `/proc`, with PID
start-time and UID rechecks for matching processes. The result describes a
bounded acquisition interval, not an atomic snapshot or continuous absence.
A ten-second cut, 65,536 PID ceiling, 1,024 matching-process ceiling and 256 KiB
aggregate cgroup text bound make excess or unreadable state explicit failure.

These checks do not delete hosts or claim archive replication, native performance,
park-span coverage or security acceptance. Successful offline verification still
needs a fresh session census and independent cloud deletion readback. Failed
snapshots and the original exception remain retained; a failed diagnostic write
cannot replace that exception. Export copy limits are 32,768 members, 128 MiB per
ordinary file, 1 GiB per compressed member and 2 GiB total. Local file operations
require a responsive filesystem and an external process deadline. The private
snapshot remains owned and must not be edited while verification runs.
