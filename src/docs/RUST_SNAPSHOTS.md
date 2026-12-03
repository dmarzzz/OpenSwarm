# ADR: pristine snapshots, bounded pool and ownership-safe orphan recovery (M5)

Status: partially implemented; native warm acceptance outstanding. The reviewed
C11 contract below was revision 2 at base `8ac9df7`. Warm source through trial
`6ede19b` is already on main, but warm remains disabled by default and the cold
Witness rejects snapshot facts. Follow [ROADMAP.md](ROADMAP.md#r3-warm-snapshots-and-ownership-safe-recovery-m3-m5)
and HANDOFF.md for integration and acceptance work. Historical code
anchors below describe the proposal's base, not the current file layout.

Scope: the second
half of [RUST_MIGRATION.md](RUST_MIGRATION.md) "M5" (pristine warm snapshots, bounded pool, immutable manifests, normal
and failed restore cleanup, independent orphan recovery, the lifecycle-interruption acceptance). Legacy controls ported:
`src/openswarm/sandbox/snapshot.py`, `sandbox/guest_snapshot.h`, the `TEMPLATE`/`REBIND` arms of
`sandbox/runtime_init.c`, the restore path of `sandbox/firecracker.py`, `tests/test_sandbox_snapshot.py` and
`sandbox/snapshot_smoke.py`. Siblings: [RUST_LIFECYCLE.md](RUST_LIFECYCLE.md) (the helper owns every mutation below),
[RUST_GUEST.md](RUST_GUEST.md) (the restore handshake), [RUST_ADMISSION.md](RUST_ADMISSION.md) (limits and readback
predicates). States assumed: helper `e7da1a5` + `3a8afcb`
(STOP completeness is `HostReadback::complete`, all eight fields, `openswarm-lifecycle/src/protocol.rs:161-184`, with
`uid_processes_gone` and the facts reader joined before UID release, `RUST_LIFECYCLE.md:258-266`); planner C8
`bfc96ad` (canonical `3097def`: `CgroupLimits`, `openswarm-admission/src/plan.rs:75`, is what a pooled or restored
guest is charged with; `StartReadback`/`StopReadback`, `readback.rs:119-127`, `:280-296`, what it is read back
against); guest C6 `swarm-init` at `d670123` for code anchors (`26cc83a` there has the proto ports but a donor-shaped
`main.rs`) and `c541b94` for the `RestoreBind` ruling.

## Context

The donor has no snapshot path (every guest is a cold boot, `note.md:607`); the design asks for a
warm pool with VMGenID reseed and identity injected after restore (`design-note.md:110-111,142,350`). The legacy
runtime had a fail-closed version (`snapshot.py`, `runtime_init.c:287-305`, `guest_snapshot.h`) proven with two
simultaneous clones on 1.17 (`SANDBOX.md:219-226`); §1–§2 port it control by control. The donor's recovery is
name-based (stale claim = jail directory gone, `firecracker.rs:348-350,384-386`; kill by UID sweep, `:683-689`), which
RUST_LIFECYCLE.md forbids (`:137-138`, `:158-160`), deferring crash recovery to M5 (`:161-166`) with a restarted helper
refusing admission until then (`RUST_LIFECYCLE_IMPLEMENTATION.md:35-38`).

## Decision

### 1. The pristine template

**Init phase.** A template is cut in C6's `template-wait` phase, ruled in `RUST_GUEST.md:302-320` at `c541b94` and
adopted here verbatim: entered only with `openswarm.template=1`, after the facts listener is up, `facts v2`,
`Fact::Launches` and the boot timing fact are queued and the launch manifest is verified on its descriptor
(`guest/swarm-init/src/main.rs:467-490`, `RUST_GUEST.md:67-71`), and before `guest()` (`:500`, fn `:537`): before the
hostname (`:538`), the forwarder (`:580`), `/run/control` (`:592`), the runner handshake (`:624`), the probes (`:632`)
and `ready` (`:643`); after `/proc`, cgroup2, sized tmpfs mounts and `lo` (sizes from the recipe-bound command-line
settings, `settings.rs:153`), the sysctls and the no-setuid scan (RUST_GUEST.md §5). No agent-uid or runner-uid process
has ever existed in a template. The command line carries every recipe-bound limit and **no** `openswarm.agent`:
identity is not in the kernel command line, which is frozen into the snapshot (`Settings::resolve`,
`settings.rs:269-276`, refuses without `agent` at `d670123` and **must accept** the template mode, §6). In
`template-wait` init accepts nothing but the one bind message of §2.5; the legacy "armed" arm likewise refused
everything else (`runtime_init.c:279-282`).

**What is captured:** guest kernel and page tables, mounts, the enabled cgroup tree with no episode cgroup, the facts
listener socket (listening, no connection), the verified launch manifest, PID 1 itself. **What must not be in it**, each
checked before the seal and refused otherwise, as `runtime_init.c:287` refused `TEMPLATE` with an episode, a network
port or a prior rebind: any agent state (no `/work`, `/tmp`, `/run/runner`, `/run/prompt` entries; cohort of uid 1000
and 1001 empty, `cohort.rs` scan); any secret (the guest holds none, `design-note.md:109-111`; the restore seed of §2
is generated after the file is sealed); nothing keyed by a pre-seal random value (init's maps are `BTreeMap`s; the
shared `HashMap` seed is a hash-DoS concern only); edge sockets or a forwarder listener on `127.0.0.1:4000`; facts
channel state (the guest buffer is **reset** at the seal: earlier facts are the build's evidence, kept in the
manifest, never replayed; the build-time host reader is closed before the pause); the entropy pool as something a
clone may use (the crng state is unavoidably in the memory file, so no clone consumes randomness before the §2 reseed
proof, and init mints no nonce, id or key before bind; `random.trust_cpu=on`, `firecracker.py:358`, seeds at boot only).

**Build.** Templates are **enumerated by the frozen root configuration** (`RUST_LIFECYCLE.md:38-41`): a `templates`
list, one entry per `recipe_limits_digest`, each naming the expected image, kernel, VMM and jailer digests. No client
request can create, name or select a template; the helper builds each listed template once, under its own ownership,
as a root-initiated START with role `template` whose ownership record (§3) is durable before the jail exists
(`RUST_LIFECYCLE.md:116-121`). Order, each step refusing on any mismatch: (1) start with the planner's limits and
pass the start readback (`RUST_ADMISSION.md:343-352`); (2) read `facts v2`, `launches`, compare `launches_digest`
(`RUST_GUEST.md:81-83`); (3) init **self-seals** on entering `template-wait`, emitting `Fact::Sealed { cohort_empty,
no_workload_started, vmgenid_bound, vmfork_notifications, facts_reset }` (the seal of `runtime_init.c:288-291` with the
sysfs driver check of `guest_snapshot.h:23-35`) and resets its facts buffer only after the build reader has consumed
it; (4) free space ≥ 2 × guest memory in the jail (`snapshot.py:71-72`); (5) `PATCH /vm Paused`,
read `GET /` back as `Paused` with the expected VM id (`:74-76`, `:41-54`); (6) refuse if `template.state` or
`template.memory` preexists, since Firecracker truncates unconditionally (`:77-81`); (7) `PUT /snapshot/create` `Full`
with `sync_snapshot_files` (`:82-84`); (8) **STOP the source before trusting, hashing or restoring its output**
(`:85-86`), with the host readback; (9) check both outputs through opened descriptors: regular, link count 1,
root-owned after `chown 0:0`, state ≤ 16 MiB, memory **exactly** guest memory (`:87-93` allowed ≤; a short file is a
failed build); (10) rename them into `templates/<template_id>/` outside any jail (`:94-102`), named by a root 128-bit
token the coordinator never sees; (11) hash both through the descriptor (`:103-107`); (12) write the manifest to a
temporary file, fsync, rename, fsync the directory. Only a manifest that exists makes a template; anything else in
`templates/` is build residue owned by its record (§4). **Modes:** `templates/` root 0700; `templates/<template_id>/`
root:witness 0710; `template.state` and `template.memory` root 0400 (a guest memory image is never readable by the
Witness or any service UID); `manifest.json` root:witness 0440, link count 1, because the Witness checks restore
receipts against its digest (receipt modes: `RUST_LIFECYCLE_IMPLEMENTATION.md:31-32`).

**Bounds and retirement.** The template count is the length of the root list. Disk is charged by the planner once per
listed template as a `host_files` entry `template_store` (16 MiB state plus guest memory bytes) in the helper's
reservation (`RUST_ADMISSION.md:50`, rule 6 `:149-162`), so `templates/` is inside the budget. A template whose entry
leaves the root configuration is **retired by its build record**: `Retiring`, no new restores, wait until no live
restore record references it, remove the three files by recorded path, read back `Absent`, receipt, `Stopped`.

**Manifest** (`TemplateManifest`, strict typed JSON, immutable, one per directory): `template_id`, `image_digest`,
`kernel_digest`, `vmm_digest`, `jailer_digest`, `vmm_version` (the `GET /version` text of the sealing VMM),
`snapshot_data_version` (the `firecracker --describe-snapshot` output of the pinned 1.17 binary on the sealed state
file; the format version is independent of the binary version), `recipe_limits_digest` (the recipe with its identity,
edge slot and run fields zeroed; a template is bound to limits, never to a participant), `launches_digest`,
`guest_cid`, `state {sha256, bytes, st_dev, st_ino}`, `memory {…}`, `host {kernel_release, cpu_model}` (a snapshot
restores only on the host that built it), `sealed`, `build_record` and `built_at`. Before every restore the helper opens all three
with `O_RDONLY|O_NOFOLLOW|O_CLOEXEC`, checks `fstat` (uid 0, the modes above, nlink 1, size, `st_dev`/`st_ino` equal
to the manifest), stages by `copy_file_range`/`FICLONE` from that descriptor, and rehashes the state file; the memory
file is rehashed at build, helper start, every sweep (§4) and, while `pool.verify_memory_digest` is on (default on
until measured, §7), per restore; the receipt records which ran. A restore also refuses unless the VMM digest and
version and the recipe's limits digest equal the manifest's (`snapshot.py:35-38`, `test_sandbox_snapshot.py:23-33`).

### 2. Restore and the fresh identity

A restore is an ordinary START carrying the recipe digest and at most `warm: bool`; **the helper resolves the
template** from the root list by the recipe's `recipe_limits_digest`, and refuses `warm` when none is listed. The
coordinator never names, learns or receives a template id (`RUST_LIFECYCLE.md:103-106`; STATUS reports `warm: true`
only). Handle, UID, jail, cgroup, netns and host-side vsock path are all new (`snapshot.py:31-34` refused a reused VM
id, UID or GID; `:116-117` refused copied template handles, `tests/test_sandbox_snapshot.py:50-56`). The guest CID is
the template's (3, `firecracker.rs:11`) in every clone: an address inside one VMM's private transport, never identity
(`snapshot.py:3-5`, `test_sandbox_snapshot.py:35-39`; 1.17 has no CID override, `SANDBOX.md:213-215`);
`vsock_override.uds_path` gives each clone its own socket in its own jail (`firecracker.py:466`). No NIC exists, so
`network_overrides` (`:465`) and `restore_mac` (`guest_snapshot.h:73-87`) are not ported. Steps, record durable first:

1. Stage into the new jail from verified descriptors by copy or reflink, never hard link (`RUST_LIFECYCLE.md:59-62`),
   root 0444 to the VMM (`firecracker.py:408-413`). The memory backend is `File` (`firecracker.py:462-467`):
   Firecracker maps it private, so clones never write the template.
2. Create the edge listener `v.sock_4000` in the jail (`firecracker.rs:534-540`) **without** a relay: a restored guest
   has no edge until bound. Launch the jailer, pass the pre-cgroup pidfd and start readback as for a cold start.
3. `PUT /snapshot/load` with `resume_vm: true`, then read `GET /` back as `Running` (`snapshot.py:127`, `:41-54`).
4. **Vsock reconnect.** Every vsock connection open at the snapshot is closed on restore; the facts stream and the
   bind channel are established afresh and the host reader starts fresh on the clone's `uds_path`. The helper
   connects (`CONNECT 4001`) to the guest listener that survived in the guest kernel and reads `facts v2`; nothing
   else is known yet. A parked guest (§3) stays here.
5. **Bind**, as ruled in `RUST_GUEST.md:302-320` at `c541b94` (§10, "the one bounded host→guest message"), which
   this ADR extends under C6's versioned schema (`Sealed`, `Bound`, `launches` re-emission, `bind_wait_s`) and never
   amends. In `template-wait` init dials CID 2 port `VSOCK_RESTORE_PORT 4003` (edge 4000, facts
   4001, world stdio 4002: `openswarm-proto/src/lib.rs:28-31` at `26cc83a`) with bounded retries; at build nothing
   listens, so the seal and pause happen with no connection; after restore the clone's jail `v.sock_4003` answers the
   first successful dial with exactly one `RestoreBind {"v":1, agent, settings (the recipe's delta), seed (32 bytes
   hex), realtime_ns}` in C6's length-prefixed, strictly raw-byte-parsed frame, ≤ 4 KiB. Accepted once, only in
   `template-wait`; at any other time, or a second message, it is a `log` fact and the run ends; no other host→guest
   verb, no execute or control semantics, and only the root helper can send it (the jail's `v.sock` is unreachable to
   the coordinator); the legacy `REBIND` (`runtime_init.c:293-299`) likewise required a *different* identity than the
   sealed one. A guest-side deadline `bind_wait_s` (recipe setting, initial 60 s) ends an unbound guest with `done:
   no bind` and power-off, so a parked guest whose helper died does not idle until the sweeper. After the message
   init waits up to 2 s for the kernel's `crng reseeded due to virtual machine fork` count to rise above
   `Sealed.vmfork_notifications` (`guest_snapshot.h:14-22,38-40`; Linux ≥ 5.18 with `CONFIG_VMGENID`, legacy verified
   on 6.1, `:2`), refusing otherwise (an absent notification is a failed restore, never a skipped check), and emits
   `Fact::Restored { generation }` (notifications beyond the sealed count); then `RNDADDENTROPY` + `RNDRESEEDCRNG`
   and zeroes the seed (`guest_snapshot.h:41-50`, `runtime_init.c:305`); samples 32 bytes from `getrandom`, mints a
   fresh `boot_id` bind-mounted read-only over `/proc/sys/kernel/random/boot_id` and read back (`:52-71`);
   `clock_settime(CLOCK_REALTIME)` read back within 1 s (`runtime_init.c:296-300`; Firecracker leaves the guest wall
   clock at the seal); adopts `agent` (hostname, `OPENSWARM_AGENT`, `short_agent`) and emits `Fact::Bound { boot_id,
   random_sample, realtime_s }`. The host reader's first-facts rule (`RUST_GUEST.md:151-154`) becomes `facts,
   restored, bound, launches, …` for a restored handle; a cold handle receiving `restored` or `bound`, or a template
   handle receiving `ready`, refuses. The helper checks `generation ≥ 1`, the sample and boot id shapes, `|realtime_s
   − sent| ≤ 1` (`snapshot.py:133-138`) and that the sample differs from every other clone's; `ready` requires both
   facts. The seed never enters facts, receipts, argv, environment or guest files (`snapshot.py:129`). Guest
   `CLOCK_MONOTONIC`/`uptime_ms` continue from the seal, so `Timing{phase:"ready"}` is guest-relative; the helper
   records a host-measured `restore` phase.
6. Init re-verifies the launch manifest on a fresh descriptor and emits `launches` again, starts the forwarder (the
   helper now attaches the relay from `v.sock_4000` to the bound edge slot, `RUST_LIFECYCLE.md:67-70`), runs **the
   complete** C6 §6 probe set as uid agent against the live runner, kills the probe cohort, and emits `ready`.
7. Host start readback on the restored VMM (`RUST_ADMISSION.md:343-352`): seccomp on every thread, cgroup limits,
   `cgroup.procs` exactly the VMM (and PIT), nofile, netns. Admission stays closed until 4–7 pass (`snapshot.py:142`).

A failure anywhere in 1–7 is a failed restore: the helper runs the ordinary STOP on the handle and records `Failed`
with the step (`snapshot.py:143-148`): cgroup.kill then the exact pidfd, launcher reap, `populated 0` with the VMM's
start time checked (`firecracker.py:706-743`), then the jail (with the staged files), the netns, the cgroup
directory, the uffd socket and handler if a UFFD backend is ever configured (none here), and last the UID claim.
Success is **the helper's existing `HostReadback::complete`** (`protocol.rs:161-184`): `vmm_gone`, `cgroup_removed`,
`jail_removed`, `namespace_removed`, `uid_claim_released`, `uid_processes_gone` (bounded read-only `/proc/*/status`
discovery that never chooses kill pids, `RUST_LIFECYCLE.md:258-260`), `tasks_drained`, `transient_files_removed`, the
clone's facts reader joined before UID release (`:262-266`), plus the planner's `StopReadback::CLEAN`
(`readback.rs:280-296`, `RUST_ADMISSION.md:361-366`); no second cleanup predicate is added. The consumed handle and
identity are never reissued (`RUST_LIFECYCLE.md:103-104`). Normal cleanup is the same STOP after `done`/`survivors`
(RUST_GUEST.md §9); the template files are untouched by either, which the sweeper proves by digest.

### 3. The bounded pool

A pool entry is a restored guest parked in `template-wait` after step 4 and before step 5, dialing 4003 every
`bind_retry_ms` (initial 250 ms; this is a parked guest's bind latency) with nothing listening: it has a jail, UID,
cgroup, netns, pidfd, ownership record and facts stream, and no identity or edge. Policy (frozen in the root
configuration, `RUST_LIFECYCLE.md:38-41`): `pool.max_warm` per template (initial native value 2; 0 means restore on
demand, same steps); `pool.max_idle_s`, which must satisfy `pool.max_idle_s < bind_wait_s − (seal wait + restore
budget)` because guest `CLOCK_MONOTONIC` continues from the seal (§2.5), so a clone's `bind_wait_s` runs from the
template's entry into `template-wait`, not from resume; a parked guest past `max_idle_s`, or whose facts stream shows
`done`, is stopped through STOP and never bound; and the legacy bound of eight restores in flight
(`snapshot.py:119-120`; 50 agents = seven waves). The native run records restore p50/p95 (load → `ready`) rather than
asserting a budget (legacy 1.17: 8.6–8.9 s vs 9.4 s cold including copy and hash, `SANDBOX.md:228-230`, the hash
cost never isolated). **Every pooled guest is charged by the planner as a full guest of
its recipe**: parked plus bound guests are `WorkloadManifest.agents`, so on the worked host (`RUST_ADMISSION.md:229,244`)
two parked agents leave 48 bindable, and a refill is itself an admission (`CapExceeded` refuses the refill, not a
bound guest). Disk is charged per clone as `host_files` `snapshot_memory` (guest memory bytes) plus `snapshot_state`,
copy or reflink alike (rule 6, `RUST_ADMISSION.md:149-162`). The ownership record is written before the restore (§4)
with the template id and manifest digest; bind writes the identity into it before the §2.5 message. A parked guest is
charged with the recipe's `CgroupLimits` (`plan.rs:75`) and read back with the same `StartReadback` as a bound one
(`readback.rs:119-127`); stopping it, idle or at shutdown, is the ordinary STOP with `HostReadback::complete`, facts
reader joined before UID release. A helper restart stops every parked guest; nothing is rebound across a restart.

### 4. Ownership-safe orphan recovery

**Records.** The helper's durable ownership record (`RUST_LIFECYCLE.md:116-121`) gains a `resources` list, written
before each resource is created and amended as identities become known: `jail {path}`, `cgroup {path}`, `netns
{name}`, `uid_claim {uid, claim_token}`, `vmm {pid, start_time}` (once the pidfd is taken), `api_socket`, `vsock_uds`,
`edge_listener`, `staged {paths}`, `template {template_id, manifest_digest}`, `build_outputs {paths}`, `uffd {socket,
handler pid, start_time}`. Names derive from root handles (`RUST_LIFECYCLE.md:55-56`); only a record can name a resource.

**Sweeper.** `openswarm-lifecycle-helper recover <root-registration.json>` is an independent root invocation; the
same code runs in-process at helper start and every `recover.sweep_s` (initial 300 s) as an observe-only pass that
rehashes templates and reports residue (a template failing its checks is quarantined: refused for restore, reported,
never deleted). It reads every record under the state directory and, for each unresolved one, observes each listed
resource as `Present`, `Absent` or `Unknown` through descriptors and `/proc`, as the stop readback does
(`RUST_ADMISSION.md:361-366`). It reclaims **only what a record owns and only when the observation matches the
record**: a `vmm` through the owned cgroup's `cgroup.kill` and a `pidfd_open` of the recorded pid whose
`/proc/<pid>/stat` start time equals the record (a reused pid is a different task, `RUST_ADMISSION.md:314-316`); a
`cgroup` after `populated 0`; a `jail` only at the recorded path below the jail root; a `netns` only by recorded
name; a `uid_claim` only when the claim file's token equals the record and no process of that UID exists in any
cgroup (`RUST_LIFECYCLE.md:158-160`: directory absence alone never frees a UID). **Refusals:** any `Unknown`
observation, a differing claim token or start time, a process of the UID outside the owned cgroup, a template failing
its fd checks or digest, or two records naming one resource leave the record `unresolved` with the reason; nothing is
moved or killed on that path (the PIT rule, `RUST_ADMISSION.md:319-323`). Anything under the helper's roots that **no
record names** is `foreign` and never touched: the sweeper never globs the jail base, never kills by UID
(`firecracker.rs:683-689` is not ported) and never treats an empty or malformed claim as free
(`RUST_LIFECYCLE.md:157-158`). Build residue (a `template` record without a published manifest) is removed by its
record; a published template goes only through retirement (§1). After reclaiming, it re-observes every reclaimed
record with **the helper's own readback code**: resolved only when `HostReadback::complete` holds
(`protocol.rs:161-184`), `uid_processes_gone` by the same read-only discovery (`RUST_LIFECYCLE.md:258-260`; a live
process of the UID is a refusal, never a kill list), and `validate_stop_readback` is `CLEAN` (`readback.rs:280-296`);
for a record whose facts reader was never joined (the helper died owning it) `tasks_drained` holds because no helper
holds the handle, which the sweeper proves by running only while no helper runs, under the helper's state lock. It
then writes a recovery receipt (root:witness 0440, fsynced, `RUST_LIFECYCLE_IMPLEMENTATION.md:27-33`) and marks the
records `Stopped` with `recovered_by`.

**Restart rule.** The helper's "restart refuses unresolved resources" gate (`RUST_LIFECYCLE.md:161-166`,
`RUST_LIFECYCLE_IMPLEMENTATION.md:35-38`) stays; the sweeper is the one path that resolves a record: every record
`Stopped` or `unresolved` with a reason, the helper admits iff none is unresolved, STOP for a historical unresolved
handle keeps returning `cleanup-incomplete`, and there is no operator override. Service cohorts (`RUST_ADMISSION.md:50`)
are reclaimed only when their launcher wrote a record of this format (M6 decides which); otherwise they are `foreign`.

### 5. Proofs (native, on the dedicated x86-64 worker; a missing prerequisite is recorded, never a pass)

- **Two clones** from one template, concurrently, as `snapshot_smoke.py:87-92,126`: distinct handle, agent id, UID,
  jail, cgroup, netns, `uds_path`, `boot_id`, `random_sample`, `/proc/sys/kernel/random/uuid` and hostname; equal
  `launches` digest; no path of clone A's jail readable by clone B's UID; the template's three files unchanged by
  digest, mode, nlink and inode after both stopped; distinct seeds found in no fact, receipt, console log or jail file.
- **Final-profile confinement probes repeated on a restored guest:** the entire C6 §6 probe set and journeys 1–7 on a
  clone, plus the start readback, the stop readback after STOP and the no-NIC check, with a cold boot's expected values.
- **Interruption at each phase.** A SIGKILL of the helper (and separately of the jailer/VMM and of the coordinator) at
  every row; then the sweeper, then an independent readback (a second process reading only the records) must find no
  owned VMM, cgroup, jail, netns, uid claim or staged file, and every unrelated resource present:

| Phase interrupted | Record state found | Expected outcome after sweeper and helper restart |
|---|---|---|
| Template build: jail made, VMM booting | `Starting`, role template | VMM killed by cgroup/pidfd, jail/cgroup/netns/UID reclaimed, no template; next build repeats |
| Build: `/snapshot/create` in flight, or outputs moved but manifest not renamed | `Sealing` / `Publishing` | as above; partial outputs die with the jail, an unpublished directory is removed by its record; no manifest means no template |
| Build: manifest published, source STOP incomplete | `Stopping` | source reclaimed; template valid and rehashed |
| Restore: record written, staging in progress | `Starting`, template id | staged files, jail, UID claim reclaimed; template untouched |
| Restore: `/snapshot/load` issued or resumed, no `restored` yet | `Starting` | VMM killed, all reclaimed; handle never reissued |
| Pool: parked in `template-wait` | `Parked` | stopped and reclaimed; never rebound after a restart |
| Bind: `RestoreBind` sent, no `ready` | `Binding`, identity set | reclaimed; identity and handle consumed; facts recorded incomplete |
| Running after `ready` | `Running` | reclaimed like any crashed guest; guest facts incomplete, host cleanup proven |
| STOP: `cgroup.kill` written, crash before `populated 0` | `Stopping` | sweeper finishes the kill, proves emptiness, reclaims |
| STOP: partly or fully removed, record not `Stopped` | `Stopping` | the rest removed by recorded path/name, claim released last; all `Absent`; receipt; `Stopped` |
| Sweeper killed mid-reclaim | unchanged (`recovered_by` unset) | the next sweep repeats from the record; partial removal is idempotent by recorded identity |
| Template retirement: files removed, record not `Stopped` | `Retiring` | readback `Absent`, receipt, `Stopped`; no restore admitted meanwhile |
| Any phase, a foreign jail or claim beside ours | n/a | listed as foreign, untouched; helper admits |
| Any phase, a claim token or start time mismatch | unchanged | `unresolved` with reason; helper refuses admission |

### 6. Module seams

- **`openswarm-lifecycle` (helper, owns all mutation) must add:** `snapshot::{TemplateManifest, TemplateStore,
  build_template, restore, bind, retire}`, `pool::{PoolPolicy, WarmPool}`, `recover::{OwnershipRecord (the
  `resources` list), Sweeper, RecoveryReport, Observation}`, a `recover` subcommand, the root `templates` list,
  `warm: bool` on START and the facts-reader join in the parked path; `HostReadback` (`protocol.rs:161-184`) is
  unchanged. New `Role::Template` and `State::{Sealing, Publishing, Parked, Binding, Retiring}` (`protocol.rs:66-76`,
  `:122-132`, `deny_unknown_fields`) change `store::Receipt`, so the receipt protocol becomes
  `openswarm.lifecycle.receipt.v2`. **Acceptance:** the helper's restart reader (`store.rs:117-123`) and the Witness
  verifier accept exactly `{v1, v2}`; a v1 receipt may carry only v1 `Role`/`State` values; anything else blocks
  (fail closed); historical v1 runs stay readable.
- **`openswarm-admission` (C8) must add:** a `pooled` count folded into `agents`; `host_files` `snapshot_memory`,
  `snapshot_state` (per clone) and `template_store` (per listed template, helper reservation); `StopReadback`
  (`readback.rs:280-296`) observations `staged`, `uffd`, `template_untouched`. `CgroupLimits`/`StartReadback` unchanged.
- **C6 guest (ruled at `c541b94`, `RUST_GUEST.md:302-320`):** the template mode (`openswarm.template=1`, no `agent`,
  `settings.rs:269-276`), the `template-wait` phase between `main.rs:490` and `:500`, the one-shot dial and
  acceptance on 4003 (no seccomp change: init carries no filter of its own). C11 adds, under C6's versioned schema:
  the seal and buffer reset, `bind_wait_s`, `bind_retry_ms`, `guest_snapshot.h:14-71` ported into `sys.rs`, launch
  manifest re-verification after bind, and the ordering `restored` → `bound` → `launches` → probes → `ready`.
- **`openswarm-proto` (C11 adds):** `VSOCK_RESTORE_PORT = 4003`, `RestoreBind`, `Fact::{Sealed, Restored, Bound}`.
- **Out of this slice:** used-guest snapshots or fork for rollouts (`design-note.md:202-207`), the UFFD backend, diff
  snapshots, template transfer, world-guest templates (C7), aarch64, service-cohort records (M6), host mitigations (C8 §4).

### 7. M5 bullet map and open questions

| M5 bullet (RUST_MIGRATION.md:276-285) | Section |
|---|---|
| pristine warm snapshots; no agent state or secret in a reusable template | 1 |
| fresh post-restore identity, entropy, clock and VMGenID | 2 |
| immutable manifests | 1 (manifest) |
| bounded pool | 3 |
| normal and failed restore cleanup | 2 (last paragraph), 3 |
| verify at least two clones; repeat final-profile confinement probes | 5 |
| independent orphan recovery; only owned resources reclaimed; readback finds nothing owned | 4, 5 |
| interrupt supervisor/worker/VM at each lifecycle phase | 5 (table) |

Rulings adopted (claude-f8 review, 2026-10-13): (1) **VMGenID** is the one restore signal independent of the bind
message, so a template without it is refused outright; seed-only exists only under C8 §4 `Development
{ security_acceptance: false }`, never for M5/M7. (2) **`RestoreBind`** is a sound one-shot bind datum; C6 accepted it
at `c541b94` and §2.5 matches it. (3) **No per-restore rehash** is sound given 0400 files, fd identity, staging from
that descriptor and the sweep; `pool.verify_memory_digest` stays on until the hash cost is measured apart from the
copy. Open: (4) whether a parked pool is needed once restore-on-demand is measured (`pool.max_warm` 0 vs 2); (5) a
same-model microcode change is invisible to the manifest's `host` binding; (6) `generation` comes from kernel log
lines, which need `crng_ready` and can wrap; a direct sysfs vmgenid readback should replace it when available.
