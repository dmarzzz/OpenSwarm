# Native controller and root registration

Status: slice C9 of [RUST_SERVICE_COMPOSITION.md](RUST_SERVICE_COMPOSITION.md) (the approved
contract this implements), with the lifecycle helper from [RUST_LIFECYCLE.md](RUST_LIFECYCLE.md)
and the guest contract from [RUST_GUEST.md](RUST_GUEST.md). It adds the root registration fixture
(`src/native/`), the nonroot controller (`openswarm run --deployment`) and their evidence. It is
not a native admission receipt: the helper, Witness and gateway-administration clients are typed
seams that refuse at runtime until their owners' crates land (see "Seams").

## Pieces

| Path | What |
| --- | --- |
| `src/rust/bin/openswarm/src/native/descriptor.rs` | The public deployment descriptor: strict parse, bounded no-follow read, the admission predicate |
| `src/rust/bin/openswarm/src/native/peers.rs` | `Peers`: every `ExpectedPeer`, from `NativeRoleUids` built from the descriptor |
| `src/rust/bin/openswarm/src/native/client.rs` | Typed clients per endpoint; the `NativeCall`, lifecycle, Witness and gateway-admin seams |
| `src/rust/bin/openswarm/src/native/controller.rs` | `openswarm run --deployment`: admit, attach, drive, evidence |
| `src/rust/bin/openswarm/src/native/register.rs` | `openswarm native register|plan|accounts|inspect` |
| `src/native/units/*.in` | The fixed unit, slice, target and tmpfiles templates `register` renders |
| `src/native/registration.example.toml` | The operator's registration input |
| `src/native/bootstrap.sh` | Root-only bootstrap: accounts, register, tmpfiles, units, immutability, start |
| `src/native/ssh/` | The controller's sshd match block and `authorized_keys` form |
| `src/native/test_nonroot_ssh.sh` | The nonroot-SSH check run from the controller identity |
| `src/rust/bin/openswarm/tests/native_cli.rs` | Refusal paths through the binary; the `#[ignore]` client journey |

## Descriptor schema (`openswarm.deployment.v1`)

The descriptor is JSON at `<root>/deployments/<run>/deployment.json`, root-owned, 0444, link
count one, at most 256 KiB, written once (`O_EXCL`; `bootstrap.sh` adds `chattr +i`). Parsing is
strict: unknown or duplicate fields, trailing data and deep nesting refuse. No secret bytes appear
in it; secrets are *paths*.

| Field | Type | Admission rule |
| --- | --- | --- |
| `version` | string | exactly `openswarm.deployment.v1` |
| `run_id` | string | 1..=64 of `[a-z0-9-]` (registration caps it at 24 so group names fit 32) |
| `spec_digest` | `sha256:<64 hex>` | must equal the digest of the spec bytes the controller is given |
| `artifacts` | map name → `{path, sha256}` | `openswarm`, `kernel`, `firecracker`, `jailer`, `guest-image` required; absolute paths; pinned clients (`nanocodex`) travel here and by digest in recipes |
| `roles` | `{coordinator, edge, world, gateway, witness, observer}` → `{uid, gid}` | `NativeRoleUids::new`: nonzero and pairwise distinct; gids nonzero |
| `edge_slots` | `[{slot, participant, jail_uid, socket}]` | unique slot, participant and jail uid; jail uid ∉ {0, role uids}; coordinator ∉ jail uids |
| `recipes` | map recipe digest → `{role, participant, edge_slot?, cpus, memory_mib, pids, image}` | 1..=`max_vms`; exactly one `world-live` and one `world-replay`; every `agent` recipe on exactly one registered slot naming that slot's participant; nonzero caps |
| `caps` | map service → `{memory_max_mib, cpu_quota_percent, tasks_max}` | all of `edge, world, gateway, witness, helper`, nonzero |
| `sockets` | map endpoint → `{path, server_uid, group, mode}` | exactly the six coordinator endpoints of the matrix; `server_uid` is the serving role's uid (0 for the helper); mode `0660` |
| `secrets` | `{tag_secret: {edge, world, gateway → path}, provider_key: path}` | exactly those three copies, absolute |
| `limits` | `{max_vms, control_timeout_s, start_timeout_s, ready_timeout_s, drain_timeout_s, stop_timeout_s}` | `max_vms` 1..=1000; every timeout 1..=86400 |
| `receipts_dir` | path | absolute; root-owned, only the Witness has the read grant |

The recipe digest is the SHA-256 of the canonical JSON of the *root* recipe
(`openswarm.recipe.v1`: the public fields plus the run id, the kernel/firecracker/jailer digests
and the guest settings, the pinned client's digest among them). The root recipes are written to
`<root>/deployments/<run>/recipes/<hex>.json`, 0400 root, for the helper. Whether the lifecycle
crate hashes the same canonical bytes is a question for root (below).

## Registration steps (root, over the bootstrap identity)

1. Install the pinned artifacts under `/usr/libexec/openswarm/` as root-owned regular files with
   link count one, writable by nobody else (`hash_artifacts` refuses anything else; symlinks are
   refused by `lstat`). Put the bounded spec under `/etc/openswarm/specs/`.
2. Write `registration.toml` from `src/native/registration.example.toml`: run id, spec, artifacts,
   six role accounts with fixed uids/gids, the jail base uid, guest caps, service caps, limits,
   paths and the gateway policy (`provider_key_source` for a real provider).
3. `sudo sh src/native/bootstrap.sh /etc/openswarm/registration.toml`:
   - `openswarm native accounts` lists users, endpoint groups and memberships; the script creates
     them with `useradd -u`/`groupadd -g`/`usermod -aG` and refuses if the controller has a sudoers entry.
   - `openswarm native register` (refuses nonroot and non-Linux first, then an existing
     deployment or secrets directory, then an account whose id differs from `/etc/passwd`)
     writes, each `O_EXCL|O_NOFOLLOW` and fsynced: the descriptor, `spec.toml`, the root recipes,
     `edge.json` (with the native `auth` block: `profile: native-linux`, `edge_uid`, `world_uid`,
     `gateway_uid`, `relay: root-helper`; Unix listeners only), `gateway.json`, `world.json`,
     `helper.json`, `witness.json`, the units and the tmpfiles entry. It then generates the run's
     tag secret from `/dev/urandom` and seals three copies `root:<role gid> 0440` at
     `<state>/<run>/secrets/tag.{edge,world,gateway}`, and the provider key copy at
     `.../provider.key` `root:<gateway gid> 0440` when a source is given. Nothing is printed but
     paths and digests; no child process runs; no network is touched.
   - `systemd-tmpfiles --create` makes the directories; `daemon-reload`; `chattr +i` on the
     descriptor; `systemctl enable --now openswarm-<run>.target`.
4. Install `src/native/ssh/sshd-openswarm-controller.conf` and the controller's key in
   `/etc/openswarm/ssh/controller.authorized_keys` (`restrict,pty`). The controller user has a
   nologin-free shell for SSH, no sudo and no password.
5. From the controller identity: `sh src/native/test_nonroot_ssh.sh <run>` writes the SSH
   receipt; then `openswarm run --deployment /etc/openswarm/deployments/<run>/deployment.json
   /etc/openswarm/deployments/<run>/spec.toml --evidence <dir>`.

`openswarm native plan --input X --out DIR` renders everything `register` would write under `DIR`
as any user, without secrets or ownership, for review; `openswarm native inspect` validates a
descriptor (`--development` for a user-owned one, never for a native run).

## Unit layout

For run `R` and every service `S ∈ {edge, world, gateway, witness, helper}`:

- `openswarm-R.slice` (parent), `openswarm-R-S.slice` with `MemoryMax`, `MemorySwapMax=0`,
  `CPUQuota`, `TasksMax` from `caps`; `openswarm-R.target` wants every service.
- `openswarm-R-S.service`: `User`/`Group` of the role (root for the helper), `Slice`, a fixed
  `ExecStart` built from the installed absolute `openswarm` path (or the helper binary) and a fixed
  subcommand with registry paths only, `NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`,
  `PrivateTmp`, `PrivateDevices` (helper: no, it needs `/dev/kvm`), `ProtectKernel*`,
  `ProtectControlGroups` (helper: no), `RestrictNamespaces` (helper: no), `RestrictSUIDSGID`,
  `MemoryDenyWriteExecute`, `SystemCallFilter=@system-service` minus the privileged groups, an
  empty `CapabilityBoundingSet` (the helper keeps the jailer's set), `RestrictAddressFamilies=AF_UNIX`
  (gateway: plus inet), `IPAddressDeny=any` (gateway in mock mode: localhost only; real upstream
  egress is M5's), `ReadWritePaths` = the service's state and endpoint directories,
  `ReadOnlyPaths` = its own sealed secret (gateway: plus the provider key; witness: the receipts),
  `InaccessiblePaths` = every other service's state and secrets, `UnsetEnvironment` for keys and
  SSH. Dependency order: witness → world → gateway/edge → helper.
- `tmpfiles.d/openswarm-R.conf`: `/run/openswarm/R/<endpoint>` `0750 <server user>:<endpoint group>`
  (edge slots `0700 edge:edge`; the relay is root), `<state>/R/<service>` `0700`, `secrets` `0711
  root` with `0440` files, `receipts` `0750 root:<witness group>`, `controller` `0700` for the
  coordinator.

**No socket activation.** No `.socket` unit and no `ListenStream=` is rendered, and a test
(`units_are_fixed_hardened_and_never_socket_activated`) refuses either. A listener created by PID 1
would present uid 0 to the client's `SO_PEERCRED` check and fail every expected service uid; each
service binds its own sockets inside its precreated endpoint directory at `ExecStart`. The
endpoint group (`osw-R-<xx>`, members: the caller role and the server) is what grants connect: the
server joins it through `SupplementaryGroups=` so it can `chgrp` the socket it binds to `0660
<server>:<group>`; the socket mode and group are the service ACL contributor's configuration
option (a question for root below). Group membership never grants directory write.

## What the controller can and cannot do

`openswarm run --deployment <descriptor> <spec>` (`native::controller::run`), in order:

1. Refuses off Linux. Reads the descriptor bounded, `O_NOFOLLOW`, checking the opened file
   (regular, link count one, root-owned, not group/other writable) and every ancestor (root-owned
   directory, not a symlink, not group/other writable; an `lstat` walk, weaker than the helper's
   `openat` walk, noted below).
2. `admit`: constructs `NativeRoleUids` from the roles (root or shared uid refuses even for a
   descriptor that skipped validation); its own uid (from a socket pair's peer credentials, no
   `/proc`) must be the coordinator; its own binary's digest must be `artifacts.openswarm`; the
   spec bytes must hash to `spec_digest`; the spec must be `sandbox.kind = "firecracker"` (any
   HostProc development kind refuses: no same-UID services are started under a deployment); every
   planned agent must have a registered `agent` recipe for its participant and there must be a
   live and a replay world recipe. The controller selects only these frozen digests.
3. `attach`: for each of the six endpoints, `connect_checked` with the expectation `Peers` holds
   for it (helper endpoints: `ExpectedPeer::native_helper()`; others: `NativeRoleUids::expected`)
   and drops the stream: zero application bytes before the kernel uid check, a wrong uid or a
   missing socket refuses the run (tested with a live listener under the wrong uid on Linux).
4. `drive`: DESCRIBE every selected recipe and compare role/participant; the Witness must report
   up; START the live world first, then require its API to answer `waiting` within the existing
   control deadline. A running VMM alone does not establish readiness of the world program.
   START agents in the registered concurrent window, with retained task handles and START ids
   generated before dispatch (a lost reply is resolved by STATUS, never a second START); FACTS pages
   until every guest is `ready` with no failed probe and its recipe role's required probe set
   (`openswarm_proto::probes`: 26 for an agent guest, 20 for a world guest) passed, with no probe
   missing, skipped, conflicting or unknown, as of its `ready` fact (the replay world guest is held to
   the world set once it is ready, before the verdict), bounded by `ready_timeout_s`; world open;
   watch the world state, draining facts, until closed (all agents done → `all agents done`;
   Ctrl-C → `interrupted by the operator`; the bound → `watch deadline elapsed`); a vanished world
   control peer → gateway stop-admission and emergency teardown; endgame: drain facts to
   `survivors`, normal-lane STOP per handle, Witness `evidence_ready` then `verdict`. Any failure
   before the endgame issues emergency STOP for every retained selector (handle or START id)
   through the reserved lane. Every verb is bounded by the descriptor's limits.
5. Completion is `world closed ∧ every guest done with zero survivors and a complete facts stream
   ∧ every STOP with host cleanup proven and guest facts complete ∧ the Witness's verdict (journal
   sealed, replay matched, receipts complete)`. The controller records no score of its own.

The compromised-CLI envelope: a controller running arbitrary code with the coordinator's uid and
SSH key can issue DESCRIBE/START/STATUS/FACTS/STOP for registered recipes within `max_vms`, open
and close the registered world, read its own evidence and the public descriptor, and stop model
admission. It cannot register a recipe, choose a path, supply argv or environment, start a host
service or a VMM, read any sealed secret or the receipts, write the registry, the journal or the
receipts, submit an agent action, obtain an all-participant grant, change caps, or produce a
successful completion by assertion (the Witness's verdict is the only accepted one). Stopping the
controller does not stop the helper's teardown. These hold only on the registered Linux host with
real distinct uids; the development profile proves contracts, not separation.

## Seams (refuse at runtime; root wires them)

| Seam | Trait in `native/client.rs` | Stub | Owner of the real client |
| --- | --- | --- | --- |
| Peer-checked one-shot HTTP | `NativeCall::call_checked(sock, ExpectedPeer, method, path, body, limit)` | `UnwiredCall` → `not wired` | root (`uds.rs` `call_checked`; same signature, authenticates before any header) |
| Lifecycle helper | `LifecycleClient` (DESCRIBE/START/STATUS/FACTS/STOP + emergency STOP; typed `ClientError` codes) | `UnregisteredHelper` → `helper not registered` | lifecycle contributor (`openswarm-lifecycle` client over `openswarm.lifecycle.v1`) |
| Witness verification | `WitnessClient` (status, evidence_ready, verdict with `ReceiptRef`s) | `UnregisteredWitness` | world-guest/Witness contributor |
| Gateway administration | `GatewayAdmin` (status, stop_admission) | `UnregisteredGatewayAdmin` | gateway/ACL contributor |

World control is real over `NativeCall` (`/control/open`, `/control/state`, `/control/close`), so
the first native run ends at `describe` with `helper not registered` and records exactly that.
`ReceiptRef` mirrors `openswarm_lifecycle::store::Receipt` (`protocol
openswarm.lifecycle.receipt.v1`, `run`, `config`, `sequence`, `status`, `fact`; files
`<evidence_dir>/receipts/event-<12-digit sequence>.json`, `root:witness_gid 0440`, link count one,
0710 directory) by name; the controller never reads or writes those files.

## Evidence

Under `--evidence` (default `.runs/rust-migration/native/`):

- `<run id>/<unix ms>/controller.json`: `outcome` (`refused | failed | completed`), the typed
  `refusal` with its message, the descriptor file facts (path, bytes, owner, mode, trust profile,
  digest), `agents`, every `attached` endpoint with its server uid and the peer profile, the
  `selected` recipes, and the whole `drive` (phase, failure, every guest's handle, cursor, ready,
  failed probes, done, survivors, facts end, stop report or error, emergency flag; the world state;
  the verdict), plus which seams were stubs. A refusal before the descriptor is readable lands
  under `unregistered/`.
- `ssh-<stamp>.json` from `test_nonroot_ssh.sh`: every check with its detail.

Tests: `cargo test -p openswarm native` (descriptor parsing and validation, `Peers`, the drive
against a scripted helper, registration planning and rendering, the CLI refusal paths); `cargo
test -p openswarm --test native_cli -- --ignored` on the Linux worker with
`OPENSWARM_NATIVE_DEPLOYMENT=/etc/openswarm/deployments/<run>/deployment.json` as the controller
uid for the journey. A missing prerequisite fails that journey; it never passes by early return.

## Questions for root

1. Recipe digests: the registry hashes the canonical JSON of `openswarm.recipe.v1` above. The
   lifecycle crate must hash the same bytes, or registration should call its canonicalizer.
2. Socket group and mode: the services must bind `0660 <server>:<endpoint group>` inside their
   precreated directory (`SupplementaryGroups=` is rendered for it). That is a config option of
   the service ACL slice; until it exists the directory `0750` traversal is the only gate.
3. The world and Witness `ExecStart`s pin the donor's `openswarm world` flags (`--native` with the
   registry's `world.json`) and an `openswarm witness --config` subcommand that does not exist yet;
   M4/Witness owners fix the final argv, the template needs only the string.
4. The descriptor read walks ancestors with `lstat`; if root wants the helper's `openat` walk in
   the CLI too, it belongs in a shared crate rather than a copy here.
5. The helper's `helper.json` written by registration is my guess at the root configuration shape
   from RUST_LIFECYCLE.md; the lifecycle contributor owns the real schema.
