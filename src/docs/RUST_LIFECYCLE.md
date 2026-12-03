# Rust lifecycle helper contract

Status: approved interface and independently approved helper through `3a8afcb`;
C7 world-role implementation awaiting code review and native VM acceptance.
Host-only native fixtures are recorded below; no native admission is claimed.
This slice implements the VM lifecycle boundary; service peer authorization,
guest root/runner/agent enforcement and final orchestration have separate owners.
The approved [migration plan](RUST_MIGRATION.md) defines M3 and M5 acceptance.

## Authority and source ownership

The nonroot coordinator controls the lifecycle of a root-registered run. It has
no provider key, world participant signing grant or guest execution capability.
A separate root helper owns Firecracker, jailer, VM resources and teardown.
Each guest retains its own episode loop. The protocol cannot launch an episode,
run a host command, import a world, set a filesystem path or change a recipe.

The new `src/rust/crates/openswarm-lifecycle` crate owns wire types, client,
server, recipe admission and the `openswarm-lifecycle-helper` binary. It depends
on `openswarm-sandbox`; the dependency never points back from sandbox to
lifecycle. A `RemoteProvider` adapter implements the existing provider traits
in this new crate. The sandbox changes are limited to explicit pinned
Firecracker configuration, cancellation ownership, independently callable
emergency teardown, readback and UID claims. CLI composition is a later joint
change. No guest or world/edge/gateway authorization files change in this slice.

## Root configuration and paths

The helper starts with a root-supplied configuration file. It refuses nonroot
execution and unsupported platforms for native operation. Configuration and all
its ancestors must be root-owned, without group/other write access, symlinks or
ambiguous components. The bounded regular configuration is opened no-follow;
its file descriptor and metadata are checked rather than trusting a prior stat.
Root configuration, artifact and state regular files require link count one.
Only the root invocation accepts paths. Neither a client request nor a recording
can update this configuration.
CLI selection is limited to an already registered recipe set. An untrusted
experiment spec never causes implicit root provisioning or registration.

The root configuration binds one run ID, one nonroot coordinator UID, a maximum
VM count, limits/deadlines, immutable artifact manifests and per-participant
recipes. It enumerates every edge, gateway, world, witness and scorer UID;
the coordinator UID must be nonzero and distinct from every service UID.
An edge caller cannot acquire lifecycle authority by sharing the coordinator UID.
A recipe binds the run, participant, role, CPU/memory/PID/output caps,
guest settings, image digest, kernel/jailer/VMM digests and one edge slot. Roles
include agent, live world and replay world; this slice must not collapse their
identities. The helper hashes canonical recipe bytes and returns their digest.
Client-selected digests must already exist in the root mapping.

### Registered world recipes

`Recipe` additionally requires `bundle: Option<Artifact>`, `upstream_port: u32`
and `single_connection: bool`. Agents are fixed to `None`, 4000 and false.
Live/replay worlds use 4002 and true, one vCPU and 512 MiB, and the literal
`role=world`/`role=world-replay`. A world uses either a registered built-in `world`
name with no bundle, or a registered read-only bundle drive capped at 4 MiB and
`bundle_sha256` identifying its canonical JSON. Drive SHA-256 and JSON SHA-256
are distinct pins. Each jail bind-mounts the sealed bundle read-only (nosuid,
nodev, noexec) from a descriptor the helper verified against the pin; it is still
charged by admission's `host_files` entry named `bundle`; absent or undersized
reservations refuse native loading.
The optional second drive is never a writable scratch drive.

Every world recipe pins lowercase 64-hex `python_sha256` and `sdk_sha256` settings.
Live/replay image, launch manifest, bundle drive and world/provenance settings
must match; an image registered for agents cannot serve a world. Replay's
upstream UID must be Witness's UID; live's must differ. All relay socket paths
are distinct. The full recipe/config digest binds these fields without expanding
the unprivileged command surface or changing `PublicRecipe` fields.

Before Ready or Survivors, world facts require exactly one
`RootFact::World { bundle_sha256, python, sdk_sha256 }` after matching Launches.
All three values must match registration; the bundle value is an empty string
only for a registered built-in. Wrong or missing identity cancels the owned VM.
The root relay authenticates the VMM UID before accepting its first connection,
then authenticates the registered upstream service UID before forwarding bytes.
A second authenticated VMM connection closes unread and independently cancels
the VM. The retained receipt is a fixed
`RootFact::Log { line: "world relay rejected a second connection" }` with
`facts=Failed` and `failure=EvidenceIncomplete`. One fact and 256 encoded bytes
are reserved outside guest output caps for this root event. The internal
`GuestEvent::HostFault` is never a client command or guest-provided authority.

The root fault watcher is owned before dispatch, retained after Survivors and
joined during STOP. Guest facts ending cannot hide a later relay fault. The
first cancellation cause is atomic: a second connection that wins before STOP
poisons evidence; a queued connection after STOP cannot replace its already
recorded normal cancellation cause. Failed facts remain failed after complete
host cleanup. Wrong-UID peers are closed before bytes; this implementation does
not retain an event for each rejected unauthenticated connection.

Artifact paths name root-owned regular files below the configured artifact
root. The helper verifies their expected SHA-256 and type/ownership/mode through
the opened descriptor, then uses sealed root-owned staging paths. Artifacts and
staging remain unwritable by every service UID. Executables use fixed absolute
paths; there is no PATH lookup, shell, mutable Docker image
resolution or runtime Docker dependency. The helper fixes its namespace/cgroup
and jail roots. Generated resource names derive from root handles, not agent
strings. It retains exact owned resource identities before dispatch.
The implementation walks ancestors with directory descriptors using
`openat(O_PATH|O_NOFOLLOW|O_DIRECTORY)` on Linux and checks each opened inode;
an earlier `lstat` walk is insufficient. Staging copies or reflinks from verified
descriptors and rechecks the staged descriptor's digest, ownership and link count.
It never hardlinks an artifact into a jail: that would violate link-count-one
admission on the next VM and couple otherwise sealed files.

The root-owned run directory has a root-owned public IPC ancestor and private
state/evidence children. The coordinator can reach only the control socket and
its returned bounded facts/readback, not root state, artifacts or console logs.
The edge slot resolves through the frozen root mapping to an expected edge UID
and socket. The helper checks trusted ancestors, socket ownership and peer UID
when connecting. A nonroot edge process owns only its specific precreated socket
directory. Directory permission alone never establishes peer authority.

The helper registration carries a required `endpoint_gid`: the registered
lifecycle endpoint group (`lc`). The helper binds `control.sock` and
`stop.sock`, chowns each to `root:endpoint_gid` and sets mode `0660`
explicitly (never inherited from the service umask), and on restart replaces
only an existing entry that reads back as exactly `root:endpoint_gid 0660`, a
socket with link count one. The group is filesystem reachability only, never
authority: every connection is still authorized by `SO_PEERCRED` UID equal to
`coordinator_uid`, so a member of the group without that UID is closed before
any frame is read. `endpoint_gid` must be nonzero and is never assumed equal to
any UID.

## Local wire protocol

Use version `openswarm.lifecycle.v1`, a four-byte big-endian length prefix and
strict typed JSON. Requests are at most 16 KiB; responses at most 256 KiB.
Unknown/duplicate fields, trailing data, unknown versions/verbs, malformed
digests/handles and excessive nesting refuse. Authenticate the kernel peer UID
before reading any frame. The client checks root-owned socket ancestors and
kernel peer UID 0. Linux `SO_PEERCRED` is mandatory in production; transport
tests may explicitly choose their current UID without becoming native evidence.

There is one request per connection. Initial/read/write deadlines are bounded,
connections have a hard cap and refused work is not queued indefinitely. Reserve
capacity for STOP through a separate fixed `stop.sock` listener, distinct from
the normal `control.sock` connection pool; the emergency listener accepts only
STOP. Helper shutdown also bypasses both admission pools. Silent normal clients
cannot consume emergency capacity. No caller chooses either socket's location.
Errors use typed codes (refused, busy, invalid, unknown-outcome, cleanup-incomplete,
storage-failed); clients do not parse strings or receive private host paths.

| Verb | Request fields beyond version | Result and authority |
| --- | --- | --- |
| DESCRIBE | recipe digest | Frozen public recipe/image metadata for an authorized registered recipe. |
| START | recipe digest, request ID | An opaque root-generated handle after startup readback; a request ID can never create a second VM. |
| STATUS | owned handle or START request ID | Bounded retained lifecycle state and outcome; resolves a lost reply without relaunch. |
| FACTS | owned handle, cursor | Bounded ordered page of authenticated guest-root facts, with an explicit end/failure state. |
| STOP | owned handle or START request ID | Independent bounded teardown plus retained host readback; idempotent after confirmed death. |

Each handle is an unguessable 128-bit value bound to the root configuration,
coordinator UID, recipe and immutable participant identity. Possession of another
run's handle grants nothing. START IDs are bounded 128-bit tokens, permanently
bound to the first recipe for that run. Reuse with a different recipe refuses.
Handle and request-ID selectors are distinct tagged variants; handles are never
reused during the registered run or its retained recovery history.
There is no LIST of foreign handles, mutable PREPARE, arbitrary settings, caller
UID field, filename, argv, environment, executable or host-network operation.

`RemoteProvider` is constructed with a registered recipe mapping and the helper
socket. `prepare` returns the root-verified image metadata; `start` verifies that
the caller's `AgentSandbox` matches the public frozen recipe before sending its
digest. The server executes only its root recipe regardless of client checks.
The adapter's facts stream wraps FACTS pages. Dropping a client request never
transfers resource ownership away from the helper and is never a stop proof.

## State, cancellation and evidence

The helper durably registers request/handle ownership before any resource or
process creation. States are Registered, Starting, Running, Stopping, Stopped
or Failed; failures retain owned resources until cleanup is independently proven.
Ownership publication writes a complete temporary file, fsyncs it, atomically
renames it and fsyncs the containing directory before dispatch or acknowledgment.
Repeated START reports retained state and never redispatches. On a lost START
reply, the client reports unknown outcome and queries STATUS or issues STOP.
A client disconnect during START requests cancellation, drains the owned start
task and tears down any partial VM, but only for the original dispatching
connection. A duplicate START is a retained-state query and cannot cancel the
original creation when its own connection ends. Request write-half-close is
prohibited: the client retains full duplex until it reads the response.
Disconnecting while merely reading facts
does not manufacture completion or kill another caller's resources.

Each creation task has an owner and cancellation channel. An emergency-stop
handle exists before dispatch and bypasses the ordinary operation mutex and
guest facts transport. STOP first marks cancellation, then uses owned pidfd or
validated process identity and cgroup identity to kill the VMM/cohort, drains
creation and relay tasks, and removes only owned jail/namespace/UID resources.
Use the owned cgroup's `cgroup.kill` and verify `cgroup.events` reports
`populated 0`; sweeping every process with a UID is not the teardown authority.
The retained pre-cgroup jailer pidfd covers the spawn-to-cgroup transition.
It does not depend on guest replies. Late creation must observe cancellation
and cannot publish Running after Stopping. Unread facts and nonreading clients
must not hold the shutdown path. Bounded fact overflow marks evidence failure
and stops the owned guest; silently dropping facts is forbidden.
The frozen root policy separately caps lifetime request IDs, total retained
fact count/bytes per guest and total retained bytes per run. A concurrent-VM cap
alone does not bound the cost of completed requests or unread evidence.

Root records lifecycle transitions and readback durably before success replies.
Host death proves VMM/cohort removal, never an absent guest episode receipt.
Every guest-root facts transport is pinned to its owned VM handle and role.
Missing root facts remain missing even after valid independent host teardown.
STOP retains both host cleanup and guest-facts completeness separately. A failed
readback or storage operation cannot yield successful completion. Helper close
stops admission, cancels/drains owned tasks and reports cleanup failures.

M3's UID allocator publishes complete claims atomically under an exclusive lock,
with file and directory fsync. A malformed/empty claim is occupied/uncertain,
never stale. Directory absence alone cannot free a UID: a process or cgroup can
outlive its jail. Release requires exact claim identity and independently proven
death; uncertain claims remain reserved. Tests inject crashes at every claim
publication/removal step and concurrent starts. Full independent helper-crash
orphan recovery remains M5; until recovery is proven, a restarted helper refuses
new admission when durable ownership is unresolved. STATUS can still return
retained state. STOP for unresolved historical ownership returns
`cleanup-incomplete` until independent recovery can establish exact live resource
identity; it must not signal a recycled PID or remove a guessed path.

Startup readback records each VMM thread's seccomp mode/filter count, effective
capabilities, UID/GID, root inode, expected cgroup membership/limits, and each
required namespace inode/ownership against the admitted profile. Cleanup readback
requires owned VMM/pidfd death, owned cgroup unpopulated and removed, drained
start/relay/facts/console tasks, removed jail and namespace, and released exact
UID claim. Metadata/read errors are failures, not equivalent to absence.

## Required evidence for this slice

Portable tests cover strict bounded framing, forged/missing identity, foreign
recipe/handle, START idempotency and lost replies, cancellation at each start
phase, stalled read/write/facts clients, reserved STOP capacity, storage failure
and retained cleanup failures. Scripted backends prove lifecycle contracts only.
UID tests prove complete claims and no reuse after ambiguous crashes; they never
kill unrelated host processes to manufacture cleanup.

Linux-only tests use actual distinct service UIDs and Unix peer credentials on
the dedicated worker. Native Firecracker tests then verify pinned artifacts,
each VMM thread's seccomp/capabilities, expected chroot/cgroup/namespaces, no NIC,
normal and emergency teardown with blocked facts/guest control, and independent
absence of owned processes/cgroups/jails/namespaces/UID claims. Missing KVM or
root prerequisites are recorded as not run, never a passing native gate.
Guest root/runner/agent tests are integrated from their separate author.
Exercise every verb from both the authorized coordinator UID and every forbidden
service UID, plus same-UID configuration refusal. Flood the normal socket with
silent authenticated clients while STOP completes through its independent lane.
Fuzz frames and identities, inject crashes at every ownership publication step,
and swap artifact symlinks/hardlinks between inspection and staging. Two starts
using the same artifact must pass without increasing its link count.

Final service egress/resource admission, PIT attribution, independent crash
recovery, snapshots, production-host mitigations and the 50-agent campaign are
M5/M7 work. This helper's implementation and unit tests do not complete those gates.


## Implemented C8/Witness receipt seam (follow-up to the approved contract)

`Config.admission` is the complete root-registered `openswarm_admission::AdmittedPlan`.
Native loading refuses its absence, changed role counts, VM shape, or an unreviewed
kernel/Firecracker/jailer pin. Requests still contain only immutable recipe/request/handle IDs.
`start_admitted` writes the plan's exact CPU, memory, swap, OOM-group, PID and NOFILE
limits. It returns the actual C8 `StartReadback`; the helper checks every field against
that same plan before it can publish Running. This is a Linux implementation awaiting
native VM execution evidence, not a production acceptance claim.

`Status.startup: Option<RecipeDigest>` binds the first immutable
`store::Receipt.startup: Option<store::StartupReadback>`. The startup struct includes
the exact C8 readback, every VMM thread's IDs/capabilities/seccomp mode and filter count,
root/network/mount inode observations, the identified PIT task, the released placement
pin, and read-only drive/console bounds. Digest v1 is SHA256 of the ASCII bytes
`openswarm.lifecycle.startup.v1`, one NUL byte, then compact `serde_json` encoding of
this typed v1 struct in declaration field order. Maps/sets serialize in sorted order;
thread order is increasing TID. Witness must deserialize the typed value and use
`store::startup_digest`, reject a missing first receipt, repeated startup payload,
changed digest or invalid shape, and never accept coordinator-supplied substitutes.
Startup is durable in both directories before Running can be acknowledged. Profiles
have at most 256 fixed-shape threads, 16 bounded controller names, two cgroup members,
and 128-byte kernel text fields; a maximum-profile serialization test stays below
96 KiB, inside the 128 KiB receipt cap. Oversized or incomplete evidence refuses.

The PIT creation interval uses the same root-owned `/run/openswarm-kvm-pit.lock`
as the legacy reviewed provider. A process-local FIFO queue prevents later STARTs
from overtaking local waiters between file-lock retries. The original ten-second
deadline covers both queues, and cancellation removes a waiter without a detached
task. The file lock remains held through placement or failed-start teardown and
is released before the local queue guard. It snapshots bounded kernel-task identities, pins
the exact VMM's `anon_inode:kvm-vm` with `pidfd_getfd`, requires one new root-cgroup
PIT kernel task, places that task and reads back PID/starttime/cgroup, then releases
the VM-file pin before publication. Cancellation can independently kill the VMM;
the temporary pin prevents PID reuse during the numeric placement write. Cleanup
requires the retained PIT identity to be gone; an ambiguous failed-start baseline
cannot release a UID. M5 independent orphan recovery is still fail-closed.

## Native host fixture evidence

Actual source at `ebfe281` was compiled as the nonroot build UID on the dedicated
Ubuntu worker running kernel `6.8.0-142-generic`. Ordinary Linux tests passed
(lifecycle 23, sandbox 36). Root-only fixtures passed three lifecycle tests and two
sandbox tests: descriptor-based immutable publication, authorization of every
lifecycle verb using distinct kernel UIDs, interrupted publication refusal, exact
pidfd cancellation, and relay rejection of another VMM slot or the wrong upstream
service UID. All fixture processes and temporary directories were absent afterward.
Only root-owned, single-link, mode-0555 test binaries were retained.

Source/archive and executable hashes, commands, original failure logs and cleanup
readbacks are retained in `.runs/lifecycle/native-3a8afcb/` and
`.runs/lifecycle/native-ebfe281/`. The first ordinary Linux run found a test-only
handshake/drop race; `ebfe281` synchronizes that fixture before retaining its EOF
assertion. Production facts-reader code was unchanged. These tests do not launch
a guest, exercise actual PIT placement, establish a world/Witness integration
result, or complete M3/M5 acceptance. Those gates still require the reviewed C6
image, registered admitted recipes and independent code review.

Root drives must be declared in `GuestDisk`: `SharedReadOnly` (each jail
bind-mounts the one sealed image read-only, no bytes per guest) or a charged
`ReadOnlyCopy`/`ReadOnlyReflink`; root image bytes must exactly match the sealed
image, scratch must be `GuestTmpfsBoundedByVm`, and named host files must
cover `kernel` (actual kernel size), `vmm` (actual executable size), `config` (16 KiB),
`console` (1 MiB), and `facts` (both immutable streams). The exact per-stream history
cap is `Limits::history_bytes_per_guest()`: source fact bytes plus 2048 bytes per
allowed event plus 512 KiB for startup/lifecycle history. The store independently
checks actual encoded bytes, so repeated failed STOPs cannot grow history without
bound. Running out of storage closes admission and leaves kernel cancellation
available. Shared sealed artifacts, root state filesystem overhead and service
storage must additionally fit the registration's service/kernel reservations.

`HostReadback.transient_files_removed` additionally requires the owned temporary
facts/console directory to be absent. It is removed only after the reader and
console tasks are joined. A joined facts task is drained even if its result is an
error; failed/missing guest evidence remains a separate `FactsState`. Running's
publication checks Starting and cancellation under the same status lock as STOP.
The client uses a search-only fd walk, so its sealed socket directory need only
permit traversal. Native fixtures require their explicit worker environment and
exercise every authorized verb plus cross-VMM ingress and wrong-upstream UID denial.


The follow-up UID proof is explicit as `HostReadback.uid_processes_gone`.
It performs bounded read-only `/proc/*/status` discovery; it never chooses kill
PIDs. Allocation records an uncertain-claim state before any durable claim mutation,
so a failed write/fsync cannot be mistaken for no claim. The independent cancellation
signal wakes the owned facts reader, including its pre-handshake socket wait. The
native adapter joins the facts consumer/reader before the sandbox may release its
UID. A joined consumer panic still counts as a joined outer task, but cannot grant
claim release without proof that its inner reader was joined. This preserves the
separation between guest evidence completeness and host resource ownership.
