> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: none; multi-host execution is after the product roadmap ([`PRODUCT_ROADMAP.md`](../PRODUCT_ROADMAP.md)).

# Experimental two-box contract and follower bridge

`distributed_contract.GameContract` and `world_bridge.BetaWorldBridge` provide
a local, tested integration seam for a trusted built-in world. They are not
connected to `openswarm run`, worker admission, service UID allocation, capacity
admission or host firewall policy. No whole-swarm two-box acceptance gate is
closed by these modules. Guest-world transcript replication is still separate.

## Immutable contract

`GameContract(document)` snapshots strictly bounded JSON into immutable canonical
bytes. `GameContract.loads(raw_bytes)` additionally rejects duplicate JSON keys,
non-finite numbers and overlong/deep input. The maximum encoded document is
64 KiB. `digest` is SHA-256 over the repository's canonical newline-terminated
JSON encoding; `document()` and `world()` return fresh copies. Frozen box records
contain immutable agent sets. Both durable jobs must eventually persist the same
digest; this library does not implement that publication barrier.

Version 2 removes monetary partitions. Version 1 is refused; no old amount is
reinterpreted as an attempt count. The exact document fields are:

| Field | Required contents |
| --- | --- |
| `protocol` | `openswarm.two-box-contract.v2` |
| `game` | Bounded game identifier |
| `source` | `box`, literal IPv4 `address`, TLS `port`, `certificate_sha256`, `source_id` |
| `boxes` | Exactly two records, each with `box`, literal IPv4 `address`, `certificate_sha256`, explicit namespaced `agents`, `max_attempts`, `image_sha256`, `mock_sha256` |
| `world` | Expanded trusted built-in configuration, with explicit agents exactly matching the box assignments |
| `code_sha256` | Declared source inventory digest |
| `model` | Local `alias`, `policy_sha256`, game `max_attempts`, `agent_max_attempts` |
| `runner` | Existing bounded `max_episodes`, `episode_seconds`, `output_bytes` policy |
| `liveness` | `probe_interval_seconds`, `probe_deadline_seconds`, `loss_seconds`, `max_lifetime_seconds` |

Box names and all three leaf pins must be distinct. The source address must equal
its declared box address. Repeated IP addresses are permitted for local transport
tests; they do not establish that two independent hosts exist. Each box controls
only its own `box/agent` namespace. Model attempt limits are disjoint declared box
ceilings whose sum cannot exceed the game ceiling; enforcing/reconciling those
ceilings remains each box's future ledger integration. Code/image/mock/policy
digests are declarations, not evidence that those bytes were deployed. No TLS
key, provider credential, arbitrary remote URL or filesystem path is a field.

The source journal must be prepared before contract publication. Its random
`source_id` comes from `journal.replication.identity`, and its exact original
configuration must match `world`. Creating a replacement journal requires a new
contract; the follower cannot choose a new source on reconnection. Parsing a
contract never instantiates a world or imports a bundle.

## Transport and local capability boundary

Create the source's existing `MTLSWorldService` with `source_id=contract.source_id`,
`grants=contract.grants()` and an explicit required-box loss policy. Only the
follower grant includes replication. The required-box readiness policy and source
open decision remain supervisor responsibilities; network authentication alone
does not demonstrate guest preflight.

The follower constructs:

```python
bridge = BetaWorldBridge(contract, "beta", tls_files, socket_path, {
    edge_uid: Access(frozenset(beta_agents)),
    runner_uid: Access(frozenset(beta_agents)),
    replica_uid: Access(frozenset(), replication=True),
})
await bridge.start()
# Only after a future supervisor has independently verified both ready receipts:
bridge.enable_actions(contract.digest)
```

The constructor refuses source-box use, foreign agents, administrative grants and
grants that combine agent and replication authority. It checks the local client
certificate against the declared box pin before constructing the TLS context.
The existing local socket server authenticates each caller's kernel UID; its
grant mapping is frozen. The edge and runner need only their existing Unix
`WorldRemote`, and never receive the box private key. The bridge owns both kinds
of upstream authority, so it remains a trusted service with its own future UID
and resource allocation; the two local permissions are not distinct certificates.

Every bound mTLS request and response includes the exact `source_id`, alongside
the game identity, pinned leaf and request nonce. The source checks its current
journal identity before and after awaiting its loss policy and immediately
before dispatch. A live service's journal/sequencer is immutable; replacing it
requires a new service. These are event-loop checks, not a lock permitting
concurrent journal replacement. A restart that reuses the game certificate
but creates a different journal cannot receive an old contract's action between
a health probe and dispatch. Response omission/mismatch also fails closed.
Legacy `MTLSRemote`/`MTLSWorldService` use their existing envelope when
`source_id=None`; bound and unbound envelopes are incompatible. The follower
bridge always requires binding.

No local caller can open, tick or finish the remote world through the bridge.
Initial action admission is closed. `enable_actions()` opens only the local
gate and must name the exact contract digest; it does not open the source world
or attest a distributed ready barrier. Once lost or closed, this instance cannot
reopen. Actions are sent once. An incomplete, cancelled or lost action reply is
unknown even when the source already committed it. Such uncertainty seals the
bridge and is never converted into an automatic retry. The transport marks
uncertain responses with `TransportLost`, a `RunClosed` subclass. An authenticated
semantic `RunClosed` refusal of an action after normal world closure disables
further action admission but leaves final replication reads available.

## Independent loss detection and cleanup

Before opening its Unix listener, the bridge verifies a bounded read-only health
and replication-head probe. The head must match the contract's exact source and
configuration. The same probe runs independently of long polls and model work.
The configured probe interval and deadline must together be shorter than the
source loss grace. Each probe has its own timeout (at most five seconds), rather
than inheriting the transport's 35-second request timeout. A single failed probe
seals admission; it does not wait for another attempt. Successful probes never
extend the fixed maximum lifetime measured from startup.

On timeout, `loss_event` is set before TLS cancellation drains. Under normal
event-loop scheduling, detection is bounded by the probe interval plus deadline;
TLS shutdown may consume a further second after that signal. CPU starvation is
not a real-time scheduling guarantee. Other transport failures also seal the
bridge and cancel its outstanding forwarding tasks. The supervisor must observe
the event, stop guest cohorts/model admission and retain honest incomplete
evidence. This module neither kills a VM nor asserts that the source or follower
has died. A valid normally closed source remains readable for final replication.

`close()` retains and drains one owned cleanup task across repeated cancellation.
It aborts owned local socket transports before draining, so an unread response
cannot hold shutdown in `wait_closed()`. It cancels forwarding and the independent
probe; it never sends remote administration. Source dispatch may already have
committed an action, or may finish a read-only long poll after the bridge closes.
The source's own bounded dispatcher and supervisor remain responsible for that
work. `evidence()` contains nonsecret contract, scope, probe and local lifecycle
facts; it is not recorder/replay acknowledgment or guest teardown evidence.

## Verification and remaining integration

Local tests use real TLS 1.3 and Unix peer credentials: scoped calls, no local or
remote admin inheritance, exact replica replay, pin/config/journal refusal,
replacement after a successful health check, lost and cancelled action replies,
normal closed-world action refusal followed by exact final replication,
stalled health independent of dispatch, fixed lifetime, repeated cancellation,
and an unread local response during shutdown. Existing unbound mTLS tests remain
in the suite. These are local protocol tests, not a native two-host swarm run.

The next integration needs separately capped bridge/replica service roles,
per-host capacity admission, exact cross-box firewall readback, durable two-box
prepare/open/finalize receipts, local model usage reconciliation, source and
follower loss cleanup, and a shipped recording independently acknowledged by the
recorder/scorer. The existing single-box CLI and its acceptance claims are
unchanged. No promotion or resubmission of an uncertain action is planned.
