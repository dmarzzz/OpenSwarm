# Run a kit on a Linux/KVM host

OpenSwarm deploys to a host you bring: an x86_64 Linux machine with `/dev/kvm`,
reachable as root over SSH, with its host key already in a `known_hosts` file.
`openswarm-host` takes one packed [native kit](NATIVE_KITS.md) and one spec to
that host. It checks the host, registers the run, runs it, and exports and
verifies the evidence. Creating, paying for and destroying the host is not part
of OpenSwarm. [`src/examples/deploy/digitalocean`](../examples/deploy/digitalocean/README.md)
is a copyable template.

```sh
openswarm-host build-kit --host root@198.51.100.4 --identity build_ed25519 \
  --known-hosts build_known_hosts                       # once per commit
openswarm-host setup trial-3 --host root@203.0.113.7 --identity root_ed25519 \
  --known-hosts known_hosts --spec /tmp/nanocodex-3-mock.toml \
  --kit .runs/kits/<commit>/kit --kit-digest "$KIT_DIGEST"
openswarm-host run trial-3
openswarm-host view trial-3          # optional, second terminal
openswarm-host export trial-3
openswarm-host close trial-3
```

## From a project: `openswarm run --on`

The verbs a user types (WORLD_UX slices 4 and 5); `openswarm` hands them to this workflow:

```sh
openswarm key set openai < ~/key                  # stdin only; 0600 under ~/.config/openswarm/keys/
openswarm run --on do --plan                      # host size, kit, world, models, sweep arms; no side effects
openswarm run --on do                             # or --on ssh://root@HOST, or --on local (Linux, root)
openswarm compare RUN --lab                       # the run kept in runs/RUN, beside the lab's measures
openswarm sweep --on do --vary 'world.params.inventedPenalty=[1, 4]'   # every arm through run --on, one lease
openswarm ps                                      # runs and held targets: state, lease time left, kits
openswarm logs RUN [-f]                           # the controller log, followed while live
openswarm stop RUN                                # end the controller, stop the services, re-probe the host (or recover)
openswarm down [--on do]                          # stop live runs, release or destroy the hosts
```

`run --on` resolves the project's `openswarm.toml` with this binary, sizes the host from the cohort (agents x
VM size, the live and replay worlds, the capped services and the kernel reserve from the reviewed registration
profile and admission policy; plus a build floor of 8 vCPU / 16 GiB when the kit is built there) and prints the
plan. Then it gets the host (a plugin's `up`, or the lease it already holds when enough TTL is left; the lease a
run needs is in [`lease-short`](reference/refusals.md#lease-short)), the kit,
and runs `setup`, `run` (with a live line: agents ready and acting, actions, model calls, raw tokens, polled
every 10 s), `export` and `close` below. A finished run's export is copied to `runs/<run>/export` (each file
checked against the export's own `manifest.json`) with the lock's lineage as `runs/<run>/lineage.json`;
`openswarm compare <run>` (or `runs/`) reads it like any record, checking every file against that manifest before
it labels the run. The host stays up for the next run until `down` or the TTL. Ctrl-C or SIGTERM ends the controller, stops the run's services, runs
`cleanup_check.py` on the host (no service, VMM, cgroup, jail or netns of the run left) and revokes the
controller key; a second Ctrl-C does not interrupt that.

**No checkout.** An installed `openswarm` is the whole controller: besides `python3` (3.11 or newer) and `ssh`,
nothing else is needed. The binary carries this workflow (`src/host`, `src/native*`), the catalog worlds
(`src/worlds`), the world SDK, the viewer (`src/viewer`) and a git bundle of the commit it was built from; it writes them once,
content-addressed, under `~/.cache/openswarm/support/<sha256>/` and `~/.cache/openswarm/source/<commit>.bundle`
(`OPENSWARM_CACHE`), checks every file against its own copy on each use (an edited file is replaced) and runs
this workflow from there with `python3 -I`. A developer's binary does the same; `OPENSWARM_DEV_ROOT` only points
the catalog and the SDK at a working tree.

**Kit by digest.** `openswarm.lock` pins `kit.digest` (and the commit and world it was built from). The run host
keeps every kit it built under `/var/cache/openswarm/kits/<digest>`, so a later run whose pin is there builds
nothing (`setup --kit-on-host`, every artifact's hash read back). Otherwise the kit is built on the run host
from the commit this `openswarm` was built from (the bundle it carries) with `build-kit --keep-on-host`: only
`kit.json` comes back, and the kit never crosses the controller's network. The first build pins the digest; a
rebuild of the pinned commit that does not reproduce its digest is refused (`--rekit` pins the new one), and a
build for another commit with the same kit source replaces the pin. The kit's own `openswarm` embeds no source
bundle (`OPENSWARM_NO_SOURCE_BUNDLE=1`, `build.rs`): only `run --on` and `guest` on a controller read one, and
its bytes followed git's packing of the uploaded bundle (on 2026-10-17 a bake and a run host built commit
5af8ab8 into kits that differed only in that artifact). The kit's digest therefore does not depend on git;
Ubuntu's package versions stay recorded, not pinned. `openswarm init` on an existing project keeps the kit pin
only when it comes from this binary's kit source; any other pin is dropped, and the next run resolves the kit.
A kit carries no world: `run` builds the run's world drive here with this binary (`openswarm world drive`; a mod
is flattened with its base) before any lease, refuses it unless its bundle digest equals the lock's, and passes
it to `setup --world-drive`.

**Prebuilt kits.** A kit is a function of its *kit source*: the git object ids, at the commit, of the paths
`src/host/worker/kit-source-paths` lists there (the Rust workspace's build inputs, the two image scripts, the
worker, `src/native*` and the catalog worlds; sha256 over `<path>=<id>` lines). `workflow.kit_source`,
`build.rs` (the binary's own `OPENSWARM_KIT_SOURCE`) and the deployment tooling's bake read that one file. A docs or host
workflow commit keeps the kit source, so a kit prepared for it still serves: two such kits differ only in the
commit id the binaries embed and in the host workflow and viewer the kit's `openswarm` carries, which a run host
never runs.
The plan's `need.kit` names the kit this run wants (`{commit, source, digest}`: the pinned digest, else the kit
source), and a plugin whose `plan` reply says `kit: {prebuilt: true, digest, image}` has it: the plan drops the
build floor and says "prebuilt on the target's image ...; nothing to build". On the host, a kit is found by kit
source as well as by digest: `/var/cache/openswarm/kits/by-source/<source>` links to its digest (and
`by-commit/<commit>`), written by every build and by whoever prepared the host. Before `run` adopts the kit that
link names, it checks: when the lease booted a prebuilt image, the digest is the one the plugin's `up` reply
named; the manifest, fetched to the controller, hashes to the digest; the host's `sha256sum` of `kit.json` and
every artifact matches that manifest; then the kit's own `native kit verify` agrees, run on the directory
the digest link resolves to (it refuses a symlinked kit path). A refusal prints the check's reason. Only then is it pinned in
`openswarm.lock` (`kit.source`, `kit.commit` from the manifest, `kit.origin: prebuilt on the ... host`),
replacing a pin from the same kit source with a note, with and without `--rekit`. A kit that fails any check is
ignored and the kit is built. A pin from other kit sources is refused (`--rekit`). A live lease is reused only
when the plugin's `status` says it is up at the same address; the plan asks once and the run keeps that answer.
A reused lease keeps the image its own `up` booted, so the plan resolves the kit from that `up` reply and the
kits the lease already keeps, not from the plugin's offer for a fresh lease, and names the newer image with
`openswarm down` as the way to it. The DigitalOcean plugin in `the deployment tooling` does this with a snapshot per kit
source (`openswarm-cloud bake`, image `osw-kit-<source12>-<digest>`; the pinned digest in any region first, else
the newest image for the kit source): a `run --on do` boots from the image and starts in the time it takes to
lease a droplet, probe it and register the run. There are still no published release kits (PRODUCT_ROADMAP S7);
a baked image is one operator's.

**Host metrics.** A host that keeps its own measurements (a baked image with Prometheus: the deployment tooling
`openswarm-cloud bake`) has `/opt/openswarm-metrics/snapshot`; `export` runs it and keeps the Prometheus TSDB
snapshot as `metrics/prometheus-snapshot.tar.gz` with `metrics.json` beside the evidence. They are unsealed host
metrics (node_exporter, the OpenSwarm exporter's per-run gauges and counters), never part of the record's verdict,
and absent on a plain host. While a run is live the host's Prometheus is reachable only through the lease's SSH key
(`ssh -F <state>/targets/<target>/ssh_config -L 9090:127.0.0.1:9090 osw-build`).

**Admission at scale.** The planner admits the guests the run registers, and the helper applies what was admitted:
each agent VM's vCPUs and memory from the spec's `sandbox`, its CPU quota from the registration profile's
`agent_limits.cpu_quota` (half a core; `OPENSWARM_AGENT_CPU_US` overrides it for one run, to measure how little an
agent needs: a tenth or a twentieth of a core left nanocodex unable to start, 2026-10-15), the world guests' quota
and memory from the profile, and a per-VM reserve of `VMM_OVERHEAD_MIB` (64 MiB) above the guest's RAM
(`workflow.guest_recipes`, `policy.json` `guest_recipes`). The plan and the pre-transfer host check size the host
with the same figures. The profile's agent budget (256/32/32 MiB plus the 128 MiB headroom and the episodes'
outputs, 489 MiB for 12 episodes) fits a 576 MiB guest (512 leaves 448 after the kernel reserve). At half a core
per agent, 100 agents need a 57-vCPU host without overcommit.

**CPU overcommit.** Admission charges each VM its full CPU cap, and caps are not usage: 100 agents capped at a
quarter core used about 0.08 core each (Prometheus on the host, 2026-10-15). The admission policy's
`policy.cpu_overcommit` (example policy: 4; `OPENSWARM_CPU_OVERCOMMIT` for one run) lets the agent VMs' caps add up
to that multiple of the CPU the services, world guests and kernel reserve leave. Every agent VM keeps its full
`cpu.max`, services and worlds are never overcommitted, and a production host refuses any value above 1. The plan
and the pre-transfer host check charge the agents the same way. Memory is not overcommitted.

**Sweeps.** `openswarm sweep --on TARGET` validates every arm first (as `sweep` does), then runs the arms one
after another through this same `run --on`, each from its arm directory with the project as its home: one lease,
one kit pin and one state for the whole sweep, so later arms find the host and its kit. Each arm's record is
`runs/sweeps/<sweep>/<arm>/runs/<run>/`, listed in `sweep.json`, and `openswarm compare runs/sweeps/<sweep>`
pairs them. If the host refuses another registration (fixed account ids until same-host deregistration,
PRODUCT_ROADMAP S1b), the sweep says so, releases that host and runs the arm on a fresh one: one host per arm
from then on.

**Targets.** `local` is this machine as root (Linux, `/dev/kvm`). `ssh://root@HOST` is a host you bring: its key
must already be in `~/.ssh/known_hosts`, the root identity is `OPENSWARM_SSH_IDENTITY` or `~/.ssh/id_ed25519`,
and `down` leaves the machine running. Any other name is a target plugin from the allowlist, never from `PATH`;
[the DigitalOcean example](../examples/deploy/digitalocean/README.md) documents writing one and the protocol.
For a plugin OpenSwarm makes a root key per lease and sends only its public half; it pins the host key the plugin
returns before the first connection (trust on first use, fingerprint in `openswarm.lock`); it records `down`'s
readback as the plugin's claim and re-probes the address itself (gone only when port 22 answers at none of three
probes, or a different key answers). The plugin gets a scrubbed environment and an empty working directory, and is
never sent the provider key or any `OPENSWARM_*` variable (archive settings reach the DigitalOcean plugin through
its own file, [Archiving a host's runs](#archiving-a-hosts-runs)); it runs as you, so the allowlist is the boundary.
While a run holds a plugin's host, OpenSwarm calls the plugin's `status` every two minutes, and before `logs` and
`stop`; a plugin that firewalls SSH to the controller's address re-resolves that address on each call (the DigitalOcean plugin adds a changed /32 to
the lease's firewall), so a laptop that changes networks mid-run keeps its connection. A project's
`openswarm.targets.toml` is only shown as a suggestion. State lives in your own directory, never the project (a
cloned project is untrusted): `~/.local/state/openswarm/projects/<name>-<hash>/` (`OPENSWARM_STATE_DIR`) holds
`targets/<name>/`, `host/<run>/` for the receipts below and `runs/<run>.json`. Lock values are validated before
use.

## The host workflow (`openswarm-host`)

`openswarm-host` is `python3 -I src/host/openswarm-host`. Add
`--provider-key-file ~/path/key` (mode 0600) to `setup` for a real model
provider. `openswarm-host simulate` runs every verb against a scripted host in
a temporary directory. That checks the workflow's order and receipts, not any
host behaviour.

## Build the kit

`build-kit` turns one committed ref into one kit under `.runs/kits/<commit>/`.
Run it again whenever the code is ready. If that commit already has a verified
kit, the kit is reused without contacting any host. Otherwise the steps are:

1. Bundle the ref with `git bundle` (a dirty tree never enters a kit).
2. Upload `src/host/worker/build_kit.sh` and the bundle.
3. Run the stages in order. Each stamps itself when it succeeds, so a rerun
   resumes at the first stage that failed:
   - pinned Rust toolchain;
   - clone and check out the exact commit;
   - x86_64 host binaries (`openswarm`, Witness, lifecycle helper);
   - pinned Firecracker/jailer, kernel and Nanocodex downloads;
   - agent and world drives from the Nix flake in `src/rust/nix`
     ([GUEST_IMAGES_NIX.md](GUEST_IMAGES_NIX.md)), which also builds the static
     musl guest binaries. No Docker is installed. `IMAGE_BUILDER=docker` selects
     the old `build-guest.sh` + `build-rootfs.sh` path for one release;
   - `registration.toml` rendered from
     [the reviewed profile](../native/registration.example.toml) with the image
     pins;
   - `openswarm native kit pack` and `kit verify`.
4. Download the kit and verify every hash locally.

`--check` runs only the first-stage host check.

**Why a separate x86_64 build host, not cross-compiling on the aarch64 controller.** Most
of the kit is images, not Rust. The images are now a Nix build of x86_64
packages, and on an aarch64 controller that would need an x86_64 builder or
emulation. The host binaries were last built and accepted as native x86_64 glibc binaries.
Cross-compiling them needs an x86_64 cross linker or a switch to musl, and the
native campaign tested neither. A cross build also cannot run the `openswarm`
binary it just made, so it cannot run `kit pack` or `kit verify` itself. An
x86_64 Ubuntu 24.04 build host avoids all three problems. It meets the same
"host over SSH" contract as a deploy target, builds natively with the pinned
toolchain, packs and verifies with its own output, and is discarded afterwards.
It does not need KVM.

What still blocks a real kit:

1. `build_kit.sh build` ran end to end on 2026-10-14, on leased DigitalOcean
   hosts, from throwaway scratch commits of an uncommitted tree. It has not yet
   run from a published commit.
2. Ubuntu package versions for the host-binary toolchain are recorded but not
   pinned. They no longer enter the guest images, whose every input is locked
   in `flake.lock` or pinned by hash; hatchling 1.28.0 included.
3. The kit carries `ip` from the build host's iproute2 (a dynamic glibc binary),
   so run hosts should use the same Ubuntu 24.04 release as the build host.
4. The role, cap and limit profile is the example profile as reviewed. A
   production profile is a separate review.

## The steps and their receipts

Each run lives at `.runs/host/<run id>/`, which git ignores. `config.json` is
written once; a rerun with different settings refuses with `config-changed`.
Each step writes `receipts/<nn>-<step>.json` with `proves` and
`does_not_prove`. An ok receipt makes that step a no-op when it runs again.
When a step is retried after failing, its earlier failure stays as
`<nn>-<step>.failed-<k>.json`. Refusals exit 2 with a stable code.

| # | Verb | Step | The receipt proves | It does not prove |
| --- | --- | --- | --- | --- |
| 1 | setup | preflight | kit.json hashes to the digest and every artifact matches it; spec, kit and key inputs agree; the host key is pinned; the root identity is mode 0600 | anything about the host |
| 2 | setup | connect | SSH works as root under the pinned host key | that the host image is trustworthy |
| 3 | setup | probe | a real `KVM_CREATE_VM` ioctl, cgroup v2 controllers, tools and the capacity floor; a fresh `native-fixture/probe.py` observation | typed admission, production isolation |
| 4 | setup | admit | a typed plan computed from this run's own probe admits the spec's cohort | enforcement of planned caps |
| 5 | setup | transfer | `sha256sum` on the host and `kit verify` both match every pin | how the artifacts were built (the build-kit receipt records that) |
| 6 | run | prepare | `kit prepare` planned fresh registration inputs | registration or start |
| 7 | run | register | the kit was re-verified; `bootstrap.sh` registered and started the services; the staged key was deleted and the sealed copy read back; the controller identity was installed | isolation under load |
| 8 | run | egress | the gateway uid reaches the provider over TLS (401/403 without a key) | that the provider serves the model |
| 9 | run | execute | `test_nonroot_ssh.sh` passed and the nonroot controller reported `completed` | replay, accounting or cleanup |
| 10 | export | export | the archive hash matches the host's, `verify_native.py` accepted it and `cleanup_check.py` found no service, VMM, cgroup, jail or netns survivors | anything about the host after export |
| 10 | recover | recover | the host's registration for this run id is this run's, its controller was not running, the run's services were stopped and the cleanup readback left nothing unresolved | that the run completed or its evidence is valid |
| 11 | close | close | the run's controller key is revoked on the host and deleted locally | that the host was destroyed |

Retry the verb whose step failed; successful receipts are reused. After `run`
fails in `execute`, run `export` to collect diagnostics and perform cleanup:

```sh
openswarm-host export trial-3
openswarm-host status trial-3
openswarm-host close trial-3
```

Export accepts a retained terminal `execute` failure once all earlier steps
succeeded. It attempts to stop all five registered services, reads cleanup
independently even when the stop command exits nonzero, and retains the archive,
original execution error, stop result and cleanup result under `export/`.
Diagnostic collection after failed execution still exits 2 (`evidence-rejected`);
it never turns that experiment into an accepted result. Inspect `manifest.json`,
`service-stop.json` and `host-cleanup.json` alongside `status`. A repeated export
keeps the earlier archive as `evidence.N.tar.gz`; `salvage` keeps earlier copies as
`salvage.N.tar.gz` the same way, so a later failed fetch loses nothing.

### Recovery before execute ended

After a failed `prepare`, `register` or `egress`, or a `run` process that died
before `execute` wrote a receipt (an interruption, a lost connection), `recover`
takes the place of `export`:

```sh
openswarm-host recover trial-3
openswarm-host status trial-3
openswarm-host close trial-3
```

`recover` needs `setup` to have succeeded and refuses after a successful
`execute`. Its first step is one root script in one SSH call, so nothing can
start between the check and the stop. It reads whether this run id's descriptor
on the host names this run (after a successful `register`, it must be present
with the sha256 the receipt recorded), and whether the controller's authorized
keys hold this run's locally owned key or none. A foreign or missing descriptor,
or a foreign key, refuses `not-owned`. It then takes the controller's start lock
(`controller-run.rc.lock`): the launch in `execute` takes the same lock before
it starts the controller, and the launch's wrapper holds it until the
controller's exit code is written (the controller and its children run with the
descriptor closed, so a leftover child never keeps it). A held lock refuses
`controller-alive`, as does a controller pid that is still alive. Under the lock
it writes `controller-run.rc.recovered`, which makes a launch that was waiting
for the lock refuse, and stops the run's units. A launch resent after a dropped
SSH session never starts a second controller: when the exit code exists or the
recorded pid is alive, it starts nothing and the caller polls the same run. Nothing
is stopped after a refusal or a readback it cannot parse. Then it runs
`cleanup_check.py` independently of the stop's exit (with the fault campaign's
foreign sentinels when the run has a fault plan, removed after the readback, as
`export` does) and packs the `salvage` diagnostics into `recovery/`. One overall
deadline (`RECOVER_DEADLINE_S`, 900 seconds) bounds all of it; each SSH call's
timeout is what is left, and the stop inside the host script ends 60 seconds
before its SSH call would.

The controller's `.rc`, `.started` and `.lock` files sit in its own evidence
directory, which the controller can write. What they say is trusted only about
this run; the script opens them without following links. The cleanup readback
is host-wide: VMM processes, guest cgroups and `os-*` netns of another run on the
same host are listed as unresolved too. They are reported, never stopped.

Every attempt writes `recovery/recovery.json` with the run's first failure (the
earliest failed receipt, kept as `<nn>-<step>.failed-1.json` across retries) and
an explicit `unresolved` list: each survivor the cleanup readback names, and
each step that timed out, passed the deadline, could not be read or raised. The
record is written even when a step raises. A non-empty list exits 2
(`recovery-incomplete`); `status` shows the list under `recovery` and the first
failure under `first_failure`. `recover` never revokes the controller key
(`close` does) and never turns a run into an accepted result. `run --on` runs
`recover` and then `close` itself when a refusal comes after `setup` succeeded
and no execute receipt exists, and prints each unresolved entry. A refusal
inside `setup` runs neither: nothing of the run is registered yet.

A `run --on` process that died before `execute` wrote a receipt (killed, or its
machine lost) leaves its run record in flight, and `ps` reads `(process gone)`
(the process is matched by pid, start time and command; the start time is read
in UTC, so another shell's time zone does not change it). `openswarm stop RUN`
then runs `recover` in place of its stop; a clean `recover` already done with
`openswarm-host recover` is read back from its receipt and
`recovery/recovery.json`, not repeated. What it records, with the summary under
`recovery`:

| `recover` ended | `close` | run record |
|---|---|---|
| clean: no refusal, nothing unresolved | yes | `recovered` |
| `recovery-incomplete`, its ownership probe stopped the run's units (verdict `stopped`, the stop exited 0) | yes | `failed`, the unresolved list kept |
| `out-of-order` with no `prepare` or `register` receipt: the process died inside `setup`, nothing was registered | yes | `failed` |
| `not-owned`: another registration owns this run id on the host | no: nothing there is this run's to stop or revoke | `failed` |
| `controller-alive`: the launch got as far as the controller | the ordinary stop ends it | `stopped` |
| anything else: an unreadable ownership readback, a unit stop that did not exit 0, a timeout, a transport failure, a raised step, `out-of-order` with a `prepare` or `register` receipt | the ordinary stop, as for a live run | unchanged, in flight, with `recovery`, `stop` and `message`; `stop` exits 1 and can be rerun |

One `stop` of a run runs at a time (a lock beside the run record); a second one
refuses `bad-input` instead of reading the first's recovery as a live
controller. The stop re-reads the record once it holds the lock, and every
write of `stop` and `down` re-reads it and leaves one that another writer
already ended. A `close` that fails after a settled recovery keeps the record
terminal and is named on the `stop` line (`close FAILED`). Once `down` has confirmed a lease destroyed, every run of that
target still in flight with no live process, on that lease or with no lease
recorded (a record written before the lease was), is recorded `gone-with-host`,
with `gone_with_host: {down_lease, was}`; its own `lease` stays as recorded.

These paths are covered by scripted SSH contracts only. A native fault campaign
for recovery remains required, and a second registration on one host still
collides until the first is deregistered (roadmap S1b). `close` revokes the
controller key; host destruction remains an operator action.

## Admission

`probe` creates `/sys/fs/cgroup/firecracker` with delegated controllers and
records a fresh host observation. `admit` then:

1. writes `admission/policy.json`, the policy with the run's cgroup names
   substituted;
2. writes `admission/artifacts.json`, which holds the kit's host paths, sizes
   and hashes;
3. runs the kit's own planner on the host. It uploads the kit's `openswarm`
   binary plus bounded kit/spec metadata, reads back its sha256 against the kit pin, and runs `openswarm
   native kit plan --kit-manifest kit.json --digest PIN --spec spec.toml
   --probe … --policy … --artifacts …`. That is the
   `src/native-fixture` planner compiled into the binary, so no toolchain is
   needed anywhere. `--admission-command` overrides this with a local command.
   Alternatively, compute `admission/plans.json` elsewhere and rerun `setup`.

The probe does not run again, so plans stay bound to it: their `observed_utc`
must match it, or `admit` refuses with `stale-admission`. `admit` selects the
plan for exactly the spec's agent count, with one live and one replay world. The
planner plans that one cohort. A cohort the host cannot hold refuses with
`cohort-not-admitted` and the planner's reason. The policy's
`reviewed_kernel_releases` must list the host's kernel.

## A catalog world

A kit carries no world ([WORLD_DRIVES.md](WORLD_DRIVES.md)), so the kit from `build-kit` runs
every world. `setup` builds the run's world drive with the local resolver (`openswarm world drive
SPEC`), stores it as `.runs/host/<run>/world.drive` and records its `bundle_sha256`,
`drive_sha256` and entry in `config.json`. `admit` sends it to the kit's planner (`kit plan
--world-drive`), which charges the world guests' copy. `prepare` sends it to `kit prepare
--world-drive`, and the host refuses with `world-mismatch` unless `prepared.json` and the
registry's copy name exactly that drive. `--world-drive FILE` supplies a drive built elsewhere. A
built-in world (`market`) takes none.

```sh
openswarm-host build-kit --host root@BUILD --identity K --known-hosts KH     # once per commit
openswarm-host setup m1 --host root@RUN ... --spec src/worlds/mapnet/specs/native-smoke-3-mock.toml \
  --kit .runs/kits/<commit>/kit --kit-digest D
openswarm-host setup p1 --host root@RUN ... --spec src/worlds/pixels/specs/native-smoke-3-mock.toml \
  --kit .runs/kits/<commit>/kit --kit-digest D                               # same kit, another world
```

`build-kit --keep-on-host` downloads only `kit.json`, and the kit stays on the build host. On that same host,
`setup --kit-on-host <dir>` copies it into place. `transfer` still reads back every artifact's sha256 against
`kit.json`'s pins and runs `kit verify`; the controller holds `kit.json` and its digest. The kit then never
crosses the controller's network (about 1 GB each way otherwise). the deployment tooling `openswarm-cloud world
<family> <spec> --one-host` uses this mode. With `--resolver host`, the kit's own `openswarm world drive`
builds the run's drive on that host from the uploaded world sources; a mod's drive is built where its base is
and passed with `--world-drive`.

Long steps run detached on the host (`remote.detached`): the build and the controller's `openswarm run`. They are
started with `setsid nohup`, their exit code goes to a file, and short SSH calls poll it. Each call is retried on
an SSH transport failure (exit 255). A dropped controller connection therefore no longer ends a build or a run. A
rerun polls the same process instead of starting a second one. A controller run that died without an exit code
is refused, never restarted.

`setup <run> --host local` runs the workflow on the worker itself, as root, without SSH: commands run here, the
controller's through `runuser`, files are copied. `view` is refused in this mode.


A kit built for one world before this change (`build-kit --world`) still runs for one release:
`setup` sees its bound world and passes no drive. For the 2026-10-14 world-bound runs, see
[the mapnet README](../worlds/mapnet/README.md#native-runs).

## Secrets and identities

The root identity and the `known_hosts` file belong to the operator.
`openswarm-host` never writes them, and it refuses a host whose key is not
already pinned. Each run gets its own controller keypair under `keys/`, mode
0600. It is installed as `restrict,pty` for `openswarm-controller`, and `close`
revokes and deletes it.

The provider key file is read from disk straight into the SSH stdin to stage
`/root/openswarm-host/<run>/provider.key` (0400). Only its path is passed to
`kit prepare`. `bootstrap.sh` seals the gateway copy. `register` then deletes
the staged file and reads back that it is absent. The key never appears in a
command line, guest, log, receipt or the run directory. A test sweeps every
file and recorded command for the bytes.

## Live data on the host

A registration from the example (`src/native/registration.example.toml`) names two more accounts beside the six
service roles: `openswarm-collector` (uid 2007) and `openswarm-provider` (uid 2008), the live API's roles
([`LIVE_API.md` N5](specs/LIVE_API.md#6-producer-changes)). `bootstrap.sh` creates them with the others. The
producers publish approved projections under `/var/lib/openswarm/<run>/public/`
([`run-record.md`](reference/run-record.md#a-native-runs-public-directory)); after the controller exits, completed,
failed or interrupted, the host workflow starts `openswarm-<run>-collector.service`, a oneshot `openswarm collector
--final --group-readable` as the collector user, which builds `/var/lib/openswarm/<run>/live/` from `public/` alone
(and, with archiving on, the run's bundle, `partial` when the run failed or never sealed).
`openswarm-<run>-provider.service`
runs with the run's services and serves `live/` on `/var/lib/openswarm/<run>/provider/provider.sock`. The export
copies `public/` and `live/` with the record. On a leased host (`run --on` with a plugin) the collector runs after
the evidence export instead ([`lease-short`](reference/refusals.md#lease-short)), so the local export's `live/`
lacks the collector's final output; the pushed bundle has it. A kit registered without the two roles renders neither unit; the
workflow records the collector as absent and the run is unaffected. The workflow's collector step waits for the
oneshot to finish (`COLLECT_TIMEOUT_S`, 30 minutes) and records its verdict as `finished`, `failed` (the unit's
`Result`) or `timed_out`, never silently; a failed or timed-out collector does not fail the run. The host
cleanup readback (`src/host/worker/cleanup_check.py`) counts all seven roles: the five services and the provider
stopped, the collector finished or failed (a collector still running is `pending`, and the host is not idle).
Archive packing and upload idle are the provider's `archiveIdle` in `/v1/host`
([`LIVE_API.md` §3.1](specs/LIVE_API.md#31-host)).

## Archiving a host's runs

With an `[archive]` table in the project's spec ([the spec reference](reference/spec.md#archive)), every run the project
starts is kept by an archive service through the contract in [`ARCHIVE_CONTRACT.md`](specs/ARCHIVE_CONTRACT.md).
Without the table nothing below happens.

```toml
[archive]
enabled = true
url = "https://<archive>/v1"
```

The controller token is read from the environment variable `archive.token_env` names (default
`OPENSWARM_ARCHIVE_TOKEN`, [environment variables](reference/environment.md)); `run --on` refuses before leasing a host
when it is unset. Then, in the background, the controller registers the host after `up`, asks an upload grant for the
run's rid and announces the run as planned. After the export it writes the grant to the host as
`/etc/openswarm/deployments/<run>/archive.json` (root, 0600; the grant and the run it is for, never the token) and
runs the kit's `openswarm archive push` there: the host's collector wrote `archive/bundle.tar.zst` at the seal, the
push PUTs it to the grant's URL, sends the sealed notice with the grant's own credential and writes
`archive/push.json`, which comes back into the run's state record (`runs/<run>.json`) beside the grant.

`openswarm run --on TARGET --no-archive` opts one run out: it is announced with `archive: false`, never bundled,
pushed or gated. `openswarm down` asks the gate (`GET /archive/has`) before a plugin's `down` and keeps asking every
15 s while the service's `missing` list still shrinks, for at most `--archive-wait` seconds (default 600); when the
service is unreachable it checks each expected run's object in the blob store from the state record's grant and
push receipt, and refuses only when one is missing or differs. A refusal leaves the host up and names the rids.
`openswarm down --discard-unarchived` destroys the host anyway: every run discarded is printed and recorded in the
target's `down` entry and in its state record, and a scored performance trial (a `benchmark.json` in its export)
is flagged. After OpenSwarm's own readback says the host is gone, the controller retires it (`PATCH /hosts`). A
retire that fails (the archiver unreachable after its retries, or an answer other than 200) does not fail `down`:
the output line says `archive registry: host row not retired (<reason>)`, the printed JSON's `archive_registry`
entry has `retired: false` and the reason, and the row stays `up`. The archiver's tag sweep, where it is deployed,
retires rows of target `do` only; a row of any other target stays `up` until retired by hand with
`PATCH /hosts/<target>/<lease>` `{"state": "gone"}` and the controller token. A host never registered is
registered and retired at `down` (`registered_at_down: true`); a host not confirmed down is not retired
(`skipped`).

A target plugin never receives the controller's `OPENSWARM_ARCHIVE_*` variables, because `pass_env` refuses every
`OPENSWARM_*` name ([refusals](reference/refusals.md#bad-config)). The DigitalOcean plugin therefore reads its own
copy of the archive settings from `~/.config/openswarm-viewer/archive.env` (mode 0600); the file, its keys and its path
override are described with [the plugin's allowlist entry](../examples/deploy/digitalocean/README.md#writing-a-target-plugin).

`openswarm archive backfill RUN...` archives runs recorded before the archive was on, from the machine that holds
their record: a target run's directory (`runs/<id>/` with its `run.json` and `export/`) under its own host key, any
other run directory on this machine's `dev` host key. Run it when nothing is in flight: it refuses a target run whose
`run.json` state is not an end state or whose lease is the project's current `up` lease, but a development run still
playing is not detectable from its directory. It rebuilds each bundle with the collector's `--once` pass in a staging
copy (the record is never written), keeps the bundle's rid (`imp-<digest>` for a run recorded before rids), asks the
gate, registers the host without an address, pushes, and sends the sealed notice with `backfill: {source, host}`
([`ARCHIVE_CONTRACT.md` §5.3](specs/ARCHIVE_CONTRACT.md#53-push-a-run)); it retires a target host only on OpenSwarm's
own teardown readback and writes `archive/backfill.json` in the run directory. A run that opted out, one the service
already took or knows in any state but `dead`, and one whose record never sealed are skipped and named; `--recheck`
ignores the local receipts and lets the gate decide. `--plan` builds and prints every line with no network call:

```sh
set -a; . ~/.config/openswarm-viewer/archive.env; set +a
openswarm archive backfill --plan ~/osw-journeys/*/runs/* ~/osw-projects/*/runs/*
openswarm archive backfill --url "$OPENSWARM_ARCHIVE_URL" ~/osw-journeys/*/runs/* ~/osw-projects/*/runs/*
```

## Viewer

```sh
openswarm-host view trial-3 --port 8788       # or: openswarm-cloud view <run>; then open http://127.0.0.1:8788
```

`view` starts the viewer's tap, `osviz.py serve --ssh osw-<id> --native --remote-root /var/lib/openswarm/<id>`,
with `RSYNC_RSH` pointing at the run's `ssh_config`. The tap is the carried copy of `openswarm-viewer`'s
`src/viewer` at the commit [`src/viewer/PROVENANCE.md`](../viewer/PROVENANCE.md) names, staged under
`~/.local/state/openswarm/viewer/<commit12>/` (the first 12 hex digits; `OPENSWARM_STATE_DIR`): the tap keeps its
mirror beside its own files, so it never runs from the checked carried tree. On each start everything under the
staged `tap/` and `web/` that the record does not name is removed (a symbolic link is unlinked, never followed), a
recorded file that differs is rewritten, and the directories are set to 0700; the stage root and the rest of its
contents, `.remote-cache/` and `.ghost-runs/` included, are kept. `OPENSWARM_VIZ` (or `openswarm-host view --viz`)
runs another `osviz.py` in place, such as an openswarm-viewer checkout's. The run's record is root-owned, so the mirror reads it as the
operator (the root identity the operator already holds) through rsync's read-only sender, every 2 s. An allowlist
copies only what the viewer reads: `evidence/receipts`, `witness/`, `world/stats.jsonl`, `edge/access.jsonl`,
`gateway/{spend,calls,bodies}.jsonl` and `controller/evidence`; never `secrets/`, the drives or the kit. A remote
viewer follows only that run (no local run roots). It can start any time after `setup`; it waits until `run`
registers the run, then shows the VMs starting, the world opening, every act and model call, and the seal.
The mirror lands in batches, so the tap holds each event and releases it at its own record time plus a
fixed delay (`--pace`, default the interval + 2.5 s): the stage replays the true spacing about 4.5 s behind.
Proven live on 2026-10-15 with a 20-agent mapnet run on a DigitalOcean g-32vcpu-128gb host (map20-a-h).

## What is proven and what remains

The offline tests in `src/host/tests` (25 tests) use a scripted host. They cover:

- step order and resume after a mid-`setup` failure;
- kit, key, spec, host-key, identity, host-check and admission refusals;
- unsafe archives and secret handling;
- registration rendering;
- build-kit orchestration: check-only, refusal of a wrong host, local
  verification of the download, reuse, a tampered download, and a bare commit
  with no ref.

The historical 2026-10-13 `native1` evidence archive passes through export and
`verify_native.py`. On an aarch64 controller, a native aarch64 debug build of `openswarm`
packed and verified a kit from a registration rendered by `build_kit.sh`'s
renderer, and refused the unrendered example. `build_kit.sh check` failed closed
there (aarch64, non-root). The worker scripts ran on real Linux and failed
closed as non-root.

On 2026-10-14 fresh DigitalOcean hosts, created through the deployment tooling
`openswarm-cloud`, ran every step:
- `build-kit` end to end;
- `setup`, with the probe's real `KVM_CREATE_VM`, the cgroup parent and admission;
- `run`, with `kit prepare`, `bootstrap.sh`, the controller shell and the nonroot
  checks;
- `export`, with `verify_native.py` and `cleanup_check.py` after real guests.

The runs were a one-agent and a three-agent world+replay run with the mock
gateway (evidence in [GUEST_IMAGES_NIX.md](GUEST_IMAGES_NIX.md) step 3). Fixes
made on the way:
- `build_kit.sh`: clone into a builder-owned directory, and run `rev-parse` as the
  builder;
- `test_nonroot_ssh.sh`: check endpoint sockets at their registered paths;
- the controller's START reply deadline;
- `export` stops the run's services before the cleanup readback.

Those runs used the `run.py plan` adapter on the build host. Admission now runs the kit's own
planner on the run host (see Admission).

On 2026-10-14 the integration of the lab-worlds and cloud-deploy lanes ran mapnet and pixels on fresh
hosts with real `gpt-6-luna` agents; the mapnet README has the evidence. Two design changes came out of it:
- **No spend caps.** `usd_per_agent` and `usd_total` were removed from the spec, the kit, registration and
  the gateway (`agent.usd`, `total_usd`). The gateway records spend and never refuses a call for it, and there
  is no over-reservation block. Under the lab's $0.02 per-agent caps, its 1-token-per-byte reservation
  had refused nanocodex mid-game; the run then failed on the client's exit.
- **Zero edge refusals.** A real 5-agent run saw 9,160 `connections` refusals at the edge. There were two
  causes. First, Firecracker's vsock does not carry a guest half-close to the host, so when nanocodex
  closed (or was killed with) a keep-alive connection, the forwarder's `shutdown(Write)` never reached the
  edge. Each dead connection held one of the agent's 8 slots for the edge's 60 s idle timeout. The
  forwarder then closed both ways when no reply was owed. S4 (2026-10-21) replaced that direction heuristic:
  a client EOF is passed on as a half-close, and the upstream is closed both ways once the reply ends, the
  client is gone, or, after a first reply byte, the edge has sent nothing for 5 s (`DRAIN` in
  `src/rust/guest/swarm-init/src/forward.rs`). Before a first reply byte only the edge's own deadlines
  apply. Second, the runner's wake loop re-read at once on a 429; it now waits out the 1 s `retry-after`.
  `verify_native.py` fails an export with any edge 429 and reports every refusal reason.

Fixes made on the way:
- the ledger: after `/stop-admission`, the gateway waits as long as a call may run (`timeout_s` + `drain_s`, not a
  fixed minute) before it seals; the sealed summary keeps the seal's report check, so a refusal after the seal can
  no longer republish it unreconciled (both made "the ledger did not reconcile" in real 5-agent runs);
- the close: the controller STOPs the agent guests (a cancelled, neutral episode) before it stops model admission,
  so an agent mid-loop no longer meets 503s and exits 1;
- Firecracker START: `pin` skips a VMM descriptor that closes between the listing and the readlink (the
  intermittent pathless "No such file or directory" at agent 11 of 50), and every staging step names its path;
- guest lifetimes default to 24 h (the world guest's wall and CPU cap, the agents' episode timeout): a 900 s
  boot-anchored default killed a 50-agent world mid-game. A hit deadline names itself;
- registration derives the helper's guest bound from the spec (agents + 2) and clears a dead run's per-run groups;
- the bundle tmpfs is sized to the drive;
- the bundle mount points moved under `/run`;
- the gateway reads its key from the 0711 `secrets/` directory;
- the spec reader parses inline tables;
- `verify_native.py` accepts a world that closes itself and treats agent episodes as a cap;
- `openswarm-cloud` waits for DigitalOcean's key readback to settle.

These remain unproven:
- a second registration on one host (fixed GIDs collide; a host takes one run).

A Rust port (`openswarm host`) should keep these steps and receipts. Admission already calls
`openswarm_admission::plan` for any cohort, through `openswarm native kit plan`.
