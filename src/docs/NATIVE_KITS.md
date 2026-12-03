# Reuse native builds and fork run settings

`openswarm native kit` packages existing native binaries and guest images once,
then prepares new runs from those same files. For example, a five-agent,
two-episode Nanocodex spec can become a three-agent spec without compiling Rust
or rebuilding the guest image. A **kit** contains pinned build artifacts and a
registration profile. A **spec** contains the world and workload settings. Each
run still needs admission for its worker and workload, a unique registration,
separate secrets and its own evidence.

The five commands are offline operations: `pack`, `verify`, `fork`, `plan` and `prepare`.
They never launch a VM, read a provider key, contact a model provider or create
cloud resources. These commands were implemented and tested with AI assistance.
The host wrapper uses the same resolver before provisioning; a current-source
real-provider native acceptance run remains open.

## What changes between runs

The kit keeps expensive build outputs separate from settings passed at runtime.

| Change | Reuse existing artifact bytes? | Required work |
| --- | --- | --- |
| Agent count, episode count, model supported by the pinned client | Yes | Fork the spec; validate allowlist, capacity and registration for the new workload |
| World settings or selection already supported by the pinned world image | Yes | Edit the spec; validate fresh admission and run evidence |
| Worker size or address, SSH identity, provider key | Yes, with a compatible Linux/KVM host | Fresh host admission, ownership checks, key sealing and registration |
| VM CPU/memory, service limits, identities or host paths | Image bytes may be reused | Review a new registration profile and pack a new manifest; `prepare` rejects VM resource mismatch |
| Runtime, client executable, SDK, world program, launch manifest or kernel | Changed artifacts need rebuilding or replacement | Produce a new kit and retain the corresponding build and native validation receipts |

`fork` reports `build_required: false` for its settings-only operation. It cannot
prove that a particular client build supports a model, that a provider serves it,
or that a worker has capacity. Model forks update a matching singleton allowlist;
mixed-model specs keep their explicit allowlist and are rejected if a model is
missing. Agent overrides use inclusive, one-based ranges.

Native registration honors `sandbox.start_parallel` and refuses values above the
kit's `helper.concurrent_starts`. The example kit permits two simultaneous starts,
so its specs explicitly set `start_parallel = 2`; the general spec default of eight
requires a kit reviewed for eight. The native gateway receives `max_output_tokens`
and `record_bodies` from the resolved spec. An omitted native PID limit uses the
kit's pinned agent limit; an explicit conflicting limit is refused.

`openswarm plan SPEC --json --profile native --kit-manifest KIT/kit.json
--kit-digest HEX` validates the resolved experiment against the pinned kit before
host setup. Custom worlds additionally take `--world-drive`, whose manifest resolves the spec. The host wrapper supplies these inputs through its local Rust
resolver (`--resolver`, `OPENSWARM_RESOLVER`, or PATH). It checks the spec again on
resume. Native plans include both world guests in VM capacity and charge retained
per-episode output against the kit's guest memory limits. Guest init repeats the
memory check against actual guest `MemTotal` after boot. Planning also checks the
exact percent-encoded kernel command line, including the kit's pinned guest limits,
before transfer or run-state creation.

## Pack once and retain the kit

`pack` consumes an operator-reviewed registration TOML after the artifacts have
been built and installed. Start from the
[registration profile](../native/registration.example.toml), replace all example
pins and paths with build receipts, and explicitly include `witness` and
`lifecycle-helper` in `[artifacts]`. A kit also requires `world-image`; it never
depends on neighboring helper binaries being found by convention.

```sh
openswarm native kit pack \
  --input /root/openswarm/registration.toml \
  --source-revision "$SOURCE_COMMIT" \
  --out /opt/openswarm-kits/cold-v1
```

`SOURCE_COMMIT` is the exact 40-character commit declared by the producer. The
command returns `kit_digest`, the SHA-256 of canonical `kit.json`. Retain that
digest through a trusted channel alongside the build receipts. It proves byte
identity when checked later; the declared commit alone does not attest how the
files were built.

`pack` copies the named regular files into `artifacts/` and records their hashes,
sizes and executable bits. It omits the old spec, admission and provider key
reference. It retains role identities, resource limits, launch pins and host
paths from the reviewed profile. The kit supports cold execution only; warm
registrations are refused. Files are bounded at 8 GiB each and a completed kit
at 32 GiB total. A failed pack can leave an incomplete directory; it is never
published as a valid kit without `kit.json`.

Retain the kit outside the disposable worker before teardown. Transfer the
directory to a compatible worker over a verified SSH connection, preserving
permissions and executable bits. Do not use symlinks or hardlinks for kit
artifacts. On the eventual worker, install it under root-owned, protected
ancestors and keep it unchanged throughout registration and execution.

```sh
openswarm native kit verify /opt/openswarm-kits/cold-v1 \
  --digest "$KIT_DIGEST"
```

`verify` requires the external digest and rehashes every artifact. Writable,
aliased, missing or changed artifact files are refused. Treat the producer and
directory ancestors as trusted operator inputs. Verification is a point-in-time
check, not a lock against subsequent modification.

## Fork the workload

`fork` writes a new spec and refuses to overwrite any existing file. The
[five-agent example](../native/specs/nanocodex-5-mock.toml) uses the mock gateway.
Mock mode makes no provider calls and does not establish real-provider acceptance.

```sh
openswarm native kit fork src/native/specs/nanocodex-5-mock.toml \
  --name nanocodex-3-mock --agents 3 --episodes 2 \
  --out /path/to/new-run.toml
```

Optional `--model` changes the model explicitly.
Provider mode, sandbox kind and other settings are preserved. A real-provider
spec needs an explicit model allowlist. Native specs cannot
contain `gateway.key_file`; the host key reference is supplied separately at
preparation. Switching from mock to a provider is an explicit spec edit.

## Plan host admission

After resolving locally, the host wrapper uploads the pinned planner, kit manifest
and spec alongside its fresh probe and policy. The metadata-only plan checks kit
capacity before emitting admission JSON, without transferring all image bytes:

```sh
openswarm native kit plan --kit-manifest kit.json --digest "$KIT_DIGEST" \
  --spec new-run.toml --probe host-probe.json --policy policy.json \
  --artifacts artifacts.json
```

The full kit is rehashed after transfer and again during preparation. A generic
host capacity calculation does not establish that a particular kit admits the run.

## Prepare on the eventual worker

`prepare` reuses the kit files in place and writes a new spec, admission copy,
registration TOML and `prepared.json`. It runs the existing typed native planner
before creating the output directory. The output parent must already exist;
the output directory must be new. Prepare at the final worker paths because the
registration contains absolute paths.

```sh
openswarm native kit prepare /opt/openswarm-kits/cold-v1 \
  --digest "$KIT_DIGEST" \
  --spec /root/openswarm/new-run.toml \
  --admission /root/openswarm/fresh-admission.json \
  --run-id trial-3 --out /root/openswarm/trial-3
```

For a real-provider spec, add `--provider-key-source /root/secrets/provider-key`.
Only the path is placed in the private registration input. Preparation does not
open the key file. Root registration performs the existing gateway-only sealing.
Mock preparation refuses a key reference.

A custom world, such as a catalog world under `src/worlds/`, runs from a per-run world
drive instead of a built-in name ([WORLD_DRIVES.md](WORLD_DRIVES.md)). A kit carries no
world, so one kit runs any world. `openswarm world drive SRC --out FILE` builds the drive
from a world directory or from a spec that names one. It needs no root and no external tool,
imports nothing, and gives the same bytes on every host. The drive is a 64 KiB header and
then the canonical `bundle.json`, with no filesystem. New custom worlds require an API 2
`manifest.json` declaring their parameter types, bounds and defaults.

Pass the drive to `kit plan --world-drive` and `kit prepare --world-drive`. Preparation
decodes it as data and never imports source. It resolves the spec against the drive's own
typed manifest, and a spec that names a class (`path/task.py:Class`) must name the drive's
entry. It then copies the drive to `OUT/world.drive` and records `bundle_sha256`,
`drive_sha256` and `entry` in `registration.toml` and `prepared.json`. A built-in world takes
no drive, and a custom world without one is refused.

Root registration reads the prepared drive once, on one descriptor, and refuses it unless it
is root's, unaliased and hashes to `drive_sha256`. It writes its own copy to
`/etc/openswarm/deployments/<run>/world/world.drive` and lists it in the descriptor as
`world-drive`. Both world recipes, never an agent's, pin it with the settings
`bundle_sha256`, `drive_sha256` and `entry`. The helper stages it only from that `world_dir`
and hashes the jail copy against the pin before Firecracker sees it. swarm-init hashes the
whole device against `drive_sha256` before it decodes a byte, then checks the document
digest. The Witness binds `bundle_sha256` and the helper configuration. `kit plan` charges
the drive as the world guests' private `bundle` copy.

Kits built for one world before this change (`build-kit --world`, a `world-bundle` artifact,
`[world.bundle]` in the template) are refused by new binaries. For one release
`openswarm-host` still runs them with the kit's own binaries and passes no drive.

The first live custom-world runs were made on 2026-10-14 with world-bound kits: mapnet, mock and `gpt-6-luna`
([mapnet README](../worlds/mapnet/README.md#native-runs)).

Admission must be computed from fresh worker observations and the actual
workload through `openswarm_admission::plan`; see
[native fixture preparation](../native-fixture/README.md). The diagnostic fixture
scripts currently enumerate one, three and fifty agents. A new cohort needs a
matching admitted plan, not a renamed old JSON file. Preparation checks typed
compatibility, but cannot establish when the operator observed the host. It does
not derive capacity, CPU topology, cloud prices or a lease from the kit.

The receipt records `registered: false`, `started: false` and
`native_acceptance: false`. The current root registrar rehashes its inputs; it
does not consume the preparation receipt as an enforced expected-digest policy.
Protect the prepared files and kit, and verify the kit again immediately before
the existing [root bootstrap](RUST_NATIVE_CONTROLLER.md#registration-steps-root-over-the-bootstrap-identity).
Bootstrap still owns accounts, registration, key sealing and service startup.
Run the controller under its registered non-root identity, collect replay,
Witness, accounting and cleanup evidence, and verify worker teardown under the
bounded cloud lease.

## Remaining installed workflow

The kit removes repeated artifact copying and image rebuilding between compatible
workloads on the same installed kit. It does not automate the first image build,
choose a cached build from source changes, provision a worker, generate arbitrary
cohort admission, configure provider egress, connect a viewer or destroy cloud
resources. Those steps remain in [roadmap R5](ROADMAP.md#r5-installed-workflow-and-public-contracts-m0-m6).
The infrastructure export preserves
the previous provisioning sources for that integration.

The local CLI tests exercise pack, verify, fork, preparation and the existing
registration planner using fixture files. They establish the offline contract.
A fresh Linux/KVM journey is still required to accept kit-based deployment; the
historical cold campaign remains bound to its own runtime and image pins.
