> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`RUST_SERVICE_COMPOSITION.md`](../RUST_SERVICE_COMPOSITION.md).

# Authenticated world and replica transport

`openswarm.mtls` adds a TLS transport for the existing fixed world RPC API.
Unix RPC remains the default local service boundary. This module does not
launch a distributed Firecracker game, distribute credentials, modify a
firewall, promote a replica, or reconnect a guest automatically.

The trusted supervisor creates an `MTLSWorldService` around the source
sequencer and one immutable `BoxGrant` per remote box. Each grant binds an
exact SHA256 leaf-certificate fingerprint, source IPv4 address, game/box URI,
and a frozen set of agents in that box's namespace. For example, a `beta`
grant can name `beta/b` but cannot name `alpha/a`. Every dispatch goes through
the same fixed `WorldService.dispatch` capability checks used by local RPC.
Remote boxes receive no administrative capability. Replication is an explicit,
separate grant: it reveals the complete private input/event feed and belongs
to a trusted host replica, never an agent guest.

`TLSFiles(ca, certificate, private_key)` requires absolute paths, regular
single-link files, trusted non-writable ancestors, and a private key accessible
only to its owner. Symlinks and group/world-readable private keys are refused.
Both directions require TLS1.3, strict X.509 validation against the supplied
dedicated CA, and the pinned leaf certificate. The client additionally checks
the `openswarm-<game>.internal` DNS identity. Certificates have exactly one URI
identity: `urn:openswarm:game:<game>:server` or
`urn:openswarm:game:<game>:box:<box>`. The context does not load system CAs or
honor an ambient `SSLKEYLOGFILE`; session tickets are disabled. Revocation and
certificate distribution remain supervisor responsibilities. Rotate a grant
by creating a fresh service; do not mutate its identity map in place.
Encrypted private keys are rejected without an interactive password prompt;
loading them would need a separate trusted secret-loader contract.

Python's [SSL context APIs](https://docs.python.org/3.12/library/ssl.html)
provide the certificate, hostname, TLS-version and verification controls.
The listener first accepts a raw socket and accounts for it, then wraps it
with [connect_accepted_socket](https://docs.python.org/3.12/library/asyncio-eventloop.html#asyncio.loop.connect_accepted_socket).
This lets the application enforce connection limits before TLS parsing,
including silent clients that never send a handshake.

The default limits are 128 sockets globally and 64 per explicitly allowed
address, with a configurable ceiling of 256. Unknown source addresses are
closed before TLS. Handshake and initial-frame deadlines are two seconds;
each connection carries one JSON request of at most 32KiB. The response limit
is 1MiB plus envelope overhead; structural JSON limits reject deep, duplicate,
nonfinite, or excessive values. Dispatch is bounded to 30 seconds, writing to
two seconds, and TLS shutdown to one second. A response includes the same
game and fresh request nonce. The client sends an action once. A lost response
raises `RunClosed` with an unknown-outcome warning; it never resubmits an
action or assumes the source did not commit it. The sequencer's fsync and
ordering barrier remains the authority.

## Box loss

The supervisor declares a nonempty set of designated `required_boxes` and a
bounded heartbeat deadline. Start the remote clients' read-only heartbeats,
wait for every designated box to authenticate, call `arm_loss_policy()`, and
only then open the world through the local administrative service. Remote
actions are refused while the loss policy is unarmed. The heartbeat interval
must leave room below the configured deadline; long polls need an independent
heartbeat task.

An expired designated box latches `lost_box`, closes the source world with a
sequenced `box-loss:<box>` input, and sets `loss_event`. A request arriving
after the deadline cannot revive the box. The supervisor must consume that
event and stop all guest cohorts. If source closure itself fails, `loss_error`
is recorded and the same event still requires teardown; successful closure
must not be claimed. Closing an armed transport also closes an unfinished
world. This library has no guest handles, so its event is not evidence that
VMs stopped.

An authenticated replica may read the final closed prefix after box loss.
`MTLSRemote` implements the existing world/replication API, so
`DurableReplica.sync(remote)` uses its normal verified checkpoints and
contiguous source records. Restore replays the validated prefix; it does not
deserialize arbitrary Python state. It cannot reopen a world, acquire a
leader role, invent time, or replay an action to the source. Source loss raises
`RunClosed` and leaves only the previously verified prefix recoverable.

## Verification and deployment scope

`tests/test_mtls.py` exercises actual local TLS sockets, wrong CA/pin/game,
expired and ungranted certificates, missing client certificates, raw-handshake
limits, private-key modes, namespace/admin denial, no retry after a lost
accepted-action response, designated-box loss, ordered replication, and
interrupted-append recovery. The same smoke roles also run locally as a
regression. These tests prove transport behavior; they do not prove a cloud
firewall or a guest network boundary.

`python -m openswarm.mtls_smoke server|client --spec <trusted-launch.json>` is
a bounded two-host proof. The source runs a trusted built-in world; the remote
host submits one scripted action, writes a durable replica checkpoint,
deliberately appends an incomplete staging frame, stops heartbeats, and
restores the final closed prefix. It checks that the accepted action occurs
once, that both source/event heads agree, and that foreign-agent, administrative,
ungranted-certificate and post-loss mutation attempts fail. Neither role starts
a VM or makes a model call. It writes exclusive mode 0600 receipts with source
hashes, process identity, certificate fingerprints and replay results. Private
keys are never included in those receipts. `mtls_test_pki.EphemeralAuthority`
creates short-lived offline test leaves; its CA private key stays in memory.

The existing onebox worker is still a local Unix deployment. Wiring distributed
guest cohorts to this transport requires supervisor credential ownership,
explicit host-egress/firewall allowances for the scoped transport endpoint,
heartbeat and loss-event handling, and full multi-host teardown evidence.
The transport proof must not be described as two complete guest swarms.

On 2026-10-13 the same committed proof (`4261160`) passed between two distinct
Linux workers: source `198.51.100.19` under UID/GID65010 and replica
`198.51.100.41` under UID/GID65014. Both used Python3.12, empty supplementary
groups, zero effective/permitted/inherited/ambient capabilities and
`NoNewPrivs=1`. The source closed after the designated box's three-second
heartbeat deadline. Both hosts agreed on all three inputs, nine events, the
input/event hashes and the exact final state. One action was accepted once;
the incomplete replica append was discarded during recovery. Wrong server
pin, ungranted same-CA leaf, foreign agent, administrative open/finish and
post-loss mutation attempts were all denied.

The root-captured receipts are `.runs/linux-mtls/server-01.json` (SHA256
`7205428a7467d11c8875c5a31e10c74817fe91fdd8a821491361cd2ac7f2e593`)
and `client-01.json` (SHA256
`871a0a1795cf96ac9bd3353691e2a5f72c256b0e38bda0628443df30f4c8d145`).
Each records the exact loaded source hashes. Both processes exited normally;
subsequent `/proc` and listening-socket readback proved them absent. Private
keys and transfer archives were removed on both hosts and the controller.
The temporary cloud ingress rule allowed only the replica's `/32` address to
source TCP28443; the deployment tooling applied and removed it through reviewed Tofu
plans, restoring SSH-only ingress. No installed wheel, proxy environment,
guest image, VM, or model service was changed by this proof.
