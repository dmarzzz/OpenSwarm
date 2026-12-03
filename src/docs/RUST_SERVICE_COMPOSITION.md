# Native service composition and controller authority

Status: independently reviewed integration contract for M3/M4/M6; implementation
and native acceptance remain in progress. This defines the missing
composition between the lifecycle helper, service ACLs and the installed CLI.
It is not a native admission receipt. The process/Apple development path keeps
its explicit profile; it cannot substitute for this Linux profile.

The independent history and replay-verification service is named **Witness**.
Earlier review records call the same role recorder/scorer; their archived bytes
remain unchanged. The naming change does not alter the authority or acceptance
contract.

## Registered deployment

A privileged installation step registers a complete run before the nonroot
controller starts it. Registration consumes operator-owned configuration, pinned
artifacts and a bounded swarm specification; it does not import Python or run
caller-supplied host commands. A run identifier, spec digest, role UIDs, service
configuration, VM recipes, resource budgets and socket slots are immutable.
The coordinator selects that registered deployment. It cannot register another
recipe, choose a host path or supply a shell command through the helper protocol.
The installation operator performs registration over the separate bootstrap SSH
identity. The registered controller SSH identity has no sudo or root credentials.
Registration generates the run's HMAC secret and seals separate root-owned
0440 copies for the edge, world and gateway, each under that service's dedicated
read-only group. The native controller never generates or reads this secret.
The provider key has the same sealed-file contract and is readable only by the
gateway's dedicated group. File readers validate the opened fd, owner, link count,
group, mode and trusted ancestors; the existing development secret-file reader
must not silently accept this different ownership policy.

The root-owned public deployment descriptor contains protocol version, run ID,
spec digest, canonical binary/source hashes, expected service UIDs and public
socket/recipe mapping. No provider key or HMAC secret appears in it. The CLI
reads a bounded regular no-follow descriptor through trusted root-owned
ancestors, checks its own nonroot UID against the registered coordinator, and
checks the supplied spec digest. An unknown version, changed spec, missing
service, wrong peer UID or mismatched binary refuses admission.

For the initial native campaign, provisioning creates fixed systemd services
under distinct UIDs and cgroups before the controller connects. Each service binds
its own sockets: systemd socket activation is forbidden because client-side
`SO_PEERCRED` authenticates the process that created the listener. Every ExecStart
is constructed from an installed absolute binary path and a fixed subcommand;
configuration paths come from the root registry. There is no sudo shell, mutable
PATH or arbitrary-argv service launcher. General self-service registration is
outside this interface. Host bootstrap uses root; normal controller SSH uses the
registered nonroot identity with strict host-key checking.

## Identity and socket matrix

| Service or endpoint | Caller | Authority |
| --- | --- | --- |
| Lifecycle normal socket | registered coordinator UID | describe/start/status/read facts for registered VM recipes |
| Lifecycle emergency socket | registered coordinator UID | stop owned handles or START requests only |
| Edge participant socket | registered VM relay for that slot | one infrastructure-bound participant; request identity fields are ignored |
| World agent API | edge UID | signed envelopes; HMAC verification remains required |
| World control API | coordinator UID | preflight/open/close/status for this registered run; no agent action endpoint |
| Gateway model API | edge UID | signed model requests within durable policy |
| Gateway administration | explicitly registered controller/witness roles | bounded read/status/stop-admission; no model forwarding |
| Witness input/publication API | registered world UID | submit bounded ordered entries and final state; Witness owns verification and publication |
| Witness verification API | coordinator UID | status and final independent verdict; no journal mutation |
| Observer API | registered observer UID over its Unix endpoint | read-only views; never world-control authority |

Kernel peer credentials are checked before reading an application request, then
route-specific authority is checked. Socket mode bits are necessary but do not
replace these checks. The client checks the expected service UID too. A gateway
has the HMAC verification secret, so possession of that secret alone must not
allow it to submit an action directly to the world API. A coordinator never gets
the HMAC secret or an all-participant action grant.

The root helper's VM relay authenticates the connecting VMM against that slot's
registered jail UID before copying any bytes, and checks the expected upstream
service UID before connecting it to the stream. Each relay has one immutable
slot-to-participant mapping. An edge connection from UID 0 alone is insufficient
to establish which guest sent it. Native participant and observer endpoints use
Unix sockets; unauthenticated loopback TCP is a development interface only.

Native service directories are precreated with narrow owner/group permissions.
Only the gateway can read the provider key. Edge/world/gateway may read their
run-scoped tag secret as required, but their writable directories are separate.
Witness data is writable only by the witness. The coordinator owns its
controller logs and reads published evidence through an explicit interface; it
cannot rewrite the accepted input log. Services receive no cloud credentials or
operator SSH keys. Service egress is denied except the gateway's explicit model
upstream; mock-only fixtures allow only their registered local mock endpoint.

Provisioning grants each caller traversal and socket-connect permission through
a narrowly scoped endpoint group or ACL. It does not grant directory-write
permission to that caller. The existing 0600 sockets and 0700 edge directories
cannot be reused unchanged across distinct service UIDs. There is no shared
writable socket directory or blanket service group with access to every endpoint.

## Lifecycle and completion

The controller attaches to prestarted services, validates peer identities and
configuration digests, describes the registered VM recipes, then starts guests
through the lifecycle helper. It never starts a native VMM or privileged host
service itself. The existing same-UID HostProc path is confined to its declared
development profiles. A native run with no registered deployment is refused;
there is no fallback to that development path.

Before world open, every expected agent/root probe and host startup readback is
present and valid. Agent-facts streams are pinned to their own root-issued VM
handle and role. An untagged gateway probe from the coordinator may now be
rejected at the peer-credential boundary; it must not be represented as a missing
or skipped check. Actual unauthorized-UID attempts provide the corresponding
native proof. All start/fact tasks have retained handles and bounded shutdown.

The world sequences input, waits for the independent witness's durable append
acknowledgment, then applies the input and replies. Witness acknowledgment cannot
be inferred from a shared writable file. Finalization seals the journal and
publishes hashes through M1's safe format. A separate fresh replay world guest
replays the same input and verifies every event and final state. The witness
publishes an independently obtained verdict, not guest stdout or a coordinator
assertion. No score is accepted without that verdict.

In the native profile the witness owns the only authoritative input journal.
C2's world-local journal remains the development implementation; it is replaced
by a synchronous per-input witness RPC on the native sequencer thread, with a
fixed deadline and exact sequence/input-digest acknowledgment. An unavailable
witness, timeout, wrong acknowledgment or storage failure refuses that input
before application or success acknowledgment. The world enters a fatal state;
it cannot append a fabricated close or publish a successful score without the
witness. Optional local diagnostic copies are explicitly non-authoritative.

The witness obtains VM identity, root facts and STOP proofs directly from
bounded immutable receipts published by the helper into a registered root-owned
directory. The evidence directory is root:witness-group 0710; each receipt is
root:witness-group 0440, regular, and has exactly one link. Unique receipt names
are published atomically without replacement, with file and directory fsync.
Witness verifies opened fds and trusted ancestors, owner, group, mode, schema,
run, configuration digest, role, recipe, handle, kind and sequence bindings.
Only the witness has the read grant;
neither it nor the coordinator can modify those receipts. The coordinator may
signal that evidence is ready but cannot supply authoritative receipt bytes.
Missing, incomplete or evicted evidence refuses publication. This read interface
does not give the witness lifecycle mutation authority.

Normal shutdown orders world close, then a bounded drain for each guest's
root-issued done/episode-cleanup/survivors evidence, then helper STOP and host
readback. Emergency STOP remains available throughout and records missing guest
facts as incomplete, even when host cleanup succeeds. These are distinct proofs.

Completion requires: world closed, every healthy expected episode proven by
root facts, all model calls reconciled without unknown/budget/storage failure,
independent exact replay, and root-helper readback of all owned resources gone.
Host stop and guest episode proofs are separate. If a service disappears, the
controller stops model admission and requests emergency teardown; missing
receipts remain failure. Stopping the controller cannot prevent the independent
helper/watchdog from reclaiming owned resources. M5 owns crash recovery and
resource admission, and production physical-host requirements remain separate.

The completion predicate includes C3's `ledger::verify` complete result, C6's
per-episode cgroup-empty and zero-agent-process observations, and M4's independent
world replay acknowledgment. There is no reconciliation mutation endpoint in
this slice: C3 reserves that record type for a separately reviewed procedure.
The gateway admin endpoint can report status and stop admission only.

The compromised-controller boundary permits bounded start/stop and world
open/close requests within the registered deployment. It does not permit agent
actions, secret access, changing recipes or caps, writing authoritative records,
substituting helper evidence, or producing a successful completion by assertion.

## Development profiles and verification

Process, Docker and Apple development composition continues to use same-UID
HostProc services and C2's local durable journal. It has no independent witness
identity claim; loopback observer access is local development access. Its
manifest explicitly says `hostUsers: development-same-uid`, its provider/profile,
and `securityAcceptance: false`. Native manifests say `hostUsers: native` and
carry the registered role mapping and evidence, but the label itself never proves
acceptance. Development results cannot satisfy this endpoint matrix or M7.

Native tests exercise every matrix row against every forbidden service UID;
gateway-to-world and coordinator-to-model requests with valid tags still fail.
They prove an impostor server receives zero application bytes, authorized peers
still need valid HMACs, observer access is read-only and UID-authenticated, and
one VM cannot reach another participant's slot. They verify socket permissions,
same-UID registration refusal, witness-down refusal before application, bounded
drain followed by STOP, and controller-death cleanup. Receipts and exact commands
live under `.runs/rust-migration/native/`; missing prerequisites fail the native
gate. Portable socket tests prove API contracts only.

## Integration ownership

- Lifecycle contributor owns fixed VM recipes, authenticated helper IPC,
  cancellation and host cleanup. It does not grant world/gateway action rights.
- Service ACL contributor owns narrow Unix peer/route authorization and service
  configuration options. It preserves process development tests with explicit
  development policies and cannot infer native admission from a same-UID test.
- Guest contributor owns root/runner/agent enforcement and root episode facts.
- World-guest/witness contributor owns bounded world execution and independent
  durable input/final acknowledgments.
- Integration owner wires the installed controller, root registration fixture,
  frozen systemd units, nonroot SSH and final lifecycle/acceptance evidence.

The root registration fixture is reviewed infrastructure for the isolated test
host. Test success must come from real distinct UIDs, cgroups and VMs, followed
by independent readback. Portable mocks prove contracts only.
