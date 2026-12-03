> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: the guest runner `swarm run`: [`GUEST.md`](../../rust/docs/GUEST.md) and [`RUST_GUEST.md`](../RUST_GUEST.md).

# Guest episodes

The host runner starts bounded agent episodes and parks between world changes.
The world continues while an agent thinks. A wait timeout by itself never starts
another episode or calls a model. The current policy permits at most twelve
episodes per participant, sixty seconds per episode and one MiB of combined
stdout/stderr; callers can choose smaller bounds.

`agents.py` produces a launch recipe for the checksum-pinned Nanocodex 0.6.7
Linux executable. It has no host execution path. Model and MCP endpoints use
the guest's assigned edge address. Public MCP discovery, persisted provider
responses, hosted memory, subagents and external search are disabled. The
API-key argument is a fixed public placeholder, accepted only by the model
route; guest identity still comes from its socket address.

The pinned release's actual guest `run --help` differs from current upstream
source. Launch flags follow that tested binary: `nanocodex run`, with explicit
Codex harness selection. The recorded failed attempt is retained alongside the
corrected guest version/help checks.

`GuestExecutor` calls the privileged init protocol through the Firecracker
provider. The runtime must first pass its final confinement profile and network
canaries and verify both the TAP policy and sealed host egress. An episode ends
only after root init kills its complete cohort and proves it empty. Output is
retained as bounded raw bytes; text resembling a status marker or score has no
authority. `/work/notes.md` can survive between episodes in the same guest.

Cancellation waits for any already-dispatched control operation to finish before
issuing STOP. Cancelling a Python thread future cannot stop that thread; this
ordering prevents a delayed START from creating a cohort after cleanup. A broken
control channel triggers VMM teardown and leaves the executor failed. A recording
failure also prevents another episode.

`RunEvidence` keeps host events and collected bytes in a fresh private directory.
Events are append-only and synced. Blobs publish atomically without replacement;
a byte-cap or storage failure poisons the writer. The world journal remains a
separate authority. A successful episode alone does not certify model accounting,
recorder acknowledgement, final replay, scratch removal or VMM teardown.

The separate world and edge worker entry points read one bounded launch record
from a private stdin pipe. The supervisor assigns their Unix users and prepares
their directories. Edge model configuration may contain virtual keys and a scoped
database credential; it must never enter a guest, command line or run log. See
[service boundaries](SERVICES.md), [model accounting](../MODELS.md) and
[network controls](NETWORK.md). End-to-end shared-world orchestration is still
under development; these APIs do not establish a finished release candidate.

## Native wake and notes proof

`python -m openswarm.sandbox.wake_smoke MANIFEST OPERATOR OUTPUT_PARENT MOCK_HASHES`
is a separate bounded acceptance harness. It requires an already provisioned
Linux worker and the explicitly selected `wake-notes-v1` local mock scenario;
it does not install or switch the scenario. `MOCK_HASHES` is a JSON mapping of
the four deployed mock Python filenames to their expected SHA256 hashes. The
mock captures these hashes at startup, so copying new files cannot make a stale
process pass the health check. Coordinate installation and restoration with
other runs; `market-v1` retains its existing three-round, four-call behavior.
The proof receipt hashes every OpenSwarm Python source file used by the fixed
package and retains service launch identities. Every ready or terminal message
must match its owned child PID, assigned UID and expected kind. Recorder and
scorer have no separate worker-ready message; their generic launch gate checks
kernel identity before work, and their terminal envelopes carry UID and PID.

The harness runs two confined Nanocodex guests through the existing runner with
two episodes each. Each episode has three model calls: discover the world view,
execute the guest-local note program, then finish. The first episode generates
a random nonce in `/work/notes.md`. After privileged init confirms that the
complete cohort is empty, root collects that bounded regular file. During the
four-second parked interval, repeated root broker snapshots, world cursors and
read-only PostgreSQL observations must remain unchanged: exactly six completed
`proxy_actual` attempts, no held reservation, and no active guest cohort.

Two host-injected public messages then wake the guests. The receipt and host
log explicitly identify these as controlled fixture inputs, not agent choices;
two are required because public messages exclude their sender. There are no
stimuli or other cursor changes inside the parked interval. The second episode
gets only rules and the current view, and root checks that its launch prompt
contains neither the old nonce nor prior conversation history. Its guest tool
must read the existing note and preserve both its nonce and original byte hash.
Root collects the second note only after another privileged cohort-empty check.

Success additionally requires twelve reconciled native proxy attempts, an exact
four-input world replay (open, two messages, close), acknowledgments from the
separate recorder and scorer, fresh scratch, complete VMM/TAP/service teardown,
host-fence removal and verified virtual-key absence. This is a scripted mock
proof of runtime behavior, not evidence of autonomous model decisions.

The native gate passed on 2026-10-13 using frozen candidate `44ee20a`, run
`wake-8ff47d5eeb8d`. Both agents completed two fresh episodes with their notes
preserved. Twelve actual LiteLLM/PostgreSQL mock calls reconciled 240,000
simulated nanoUSD with zero held reservations. During the four-second parked
interval, both cohorts stayed empty and the cursor and six-call ledger stayed
unchanged. The recorder and separate scorer agreed on all four inputs and ten
events; replay of the copied journal on the Mac also passed. Two messages were
injected by the trusted test controller; no autonomous wake decision is claimed.

The deployment wrapper held the exclusive run lock across the mock switch,
proof and restoration. It restored the exact baseline two-module `market-v1`
source and configuration, verified the unchanged proxy identity and 99 baseline
Python sources, and read back absent VMMs, empty guest/service cgroups and absent
TAPs/firewall rules. Mock process counters intentionally reset on restart.
Forty-five raw files were copied and individually checked against remote SHA256
values under `.runs/linux-wake/attempt-01/`. The proof receipt SHA256 is
`43a99531fc2accbdd54f0229d2a82e1a4fe111f6b8df814cc909b25f394f8c25`;
the raw archive is
`3fe551e10bd5fbb3654684ddc5f22a0ca53a9b18891ff346fe614e190defb6ae`.
This frozen fixture predates strict PIT-helper accounting and uses no real
provider. It establishes the bounded wake/notes behavior, not production host
mitigations, strict-provider capacity or paid-model behavior.
