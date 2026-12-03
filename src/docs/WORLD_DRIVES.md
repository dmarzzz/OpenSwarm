# Per-run world drives

Status: design for [WORLD_UX.md](WORLD_UX.md) slice 3, written before the code. It
changes how a custom world reaches its two world guests. Everything else about
custom worlds ([RUST_WORLD_GUESTS.md](RUST_WORLD_GUESTS.md) §3a, [NATIVE_KITS.md](NATIVE_KITS.md))
stays as it is.

## What changes

Until now a custom world was part of the kit. `build-kit --world NAME` built a
4 MiB ext4 image holding `bundle.json`, packed it as the kit's `world-bundle`
artifact and bound its digest and entry into the kit's registration template as
`[world.bundle]`. `kit_digest` therefore covered the world, and changing the world
meant building a new kit. The world guest's kernel mounted the ext4 image, so the
kernel's ext4 driver parsed a filesystem whose file contents came from the world
author.

After this change:

1. **The kit carries no world.** `kit pack` refuses a `world-bundle` artifact and a
   `[world.bundle]` template. `kit_digest` covers the runtime only: binaries,
   kernel, agent image and world image. One kit runs any world.
2. **The world drive is a per-run registered artifact.** `kit prepare
   --world-drive FILE` takes the drive for this run. Root registration copies it
   into the run's registry directory, pins its sha256 and its document digest in
   both world recipes and in the descriptor, and binds the document digest (and,
   through `helper_config`, the drive pin) into the Witness registration. The
   world's typed manifest, which the kit used to carry, now comes only from the
   registered drive.
3. **The drive is a raw blob, not a filesystem.** It is a fixed header followed by
   the canonical `bundle.json` bytes. swarm-init reads the block device directly
   and checks the digest before it parses a single byte. The guest kernel never
   mounts it.
4. **The host builds the drive.** `openswarm world drive` builds it from a world
   directory or a project spec without root, in milliseconds, with the same bytes
   every time. e2fsprogs, Nix and `build-world-drive.sh` leave the world path.

## The drive format: `openswarm.world-drive.v1`

| Offset | Bytes | Content |
| --- | --- | --- |
| 0 | 8 | magic `OSWDRV01` (ASCII) |
| 8 | 8 | `N`, the document length, unsigned little-endian |
| 16 | 65520 | zero |
| 65536 | `N` | the document: canonical `bundle.json` bytes |
| 65536 + `N` | to the next multiple of 4096 | zero |

Rules:

- `1 <= N <= MAX_BUNDLE` (512 KiB, `openswarm_bundle::MAX_BUNDLE`). The whole drive is
  `65536 + round_up(N, 4096)` bytes, at most `MAX_WORLD_DRIVE` = 64 KiB + 512 KiB. That
  exact bound replaces the old 4 MiB ext4 cap everywhere: the recipe's
  `max_bytes`, the helper's checks, the admission charge, and `bundle_mib` = 1 for
  the guest's unpacked copy.
- The document is canonical: the bytes equal `openswarm_proto::canonical` of their
  own parse (sorted keys, no whitespace, ASCII escapes). `bundle_sha256` is
  SHA-256 of exactly the `N` document bytes, which is the existing canonical
  bundle digest, unchanged.
- `drive_sha256` is SHA-256 of the whole drive. It is a pure function of the
  document, so one document always yields one drive.
- Partition tables: the first 64 KiB (sectors 0 to 127) are host-written: magic,
  length, zeros. Every partition parser that scans from the start of the disk
  (MS-DOS at offset 510, EFI's protective MBR, Amiga's first 16 sectors, Ultrix at
  sector 31, Mac, Sun, SGI, Atari, OSF) therefore reads only fixed bytes and finds
  no table. EFI reads the backup header at the last LBA only when the command line
  forces `gpt`; the registered boot arguments never contain it (a test pins this).
  The real controls are the host-written header and the boot arguments; as a
  detector only (the scan has already happened), swarm-init refuses the drive if the
  kernel created a partition for it (`/sys/block/vdb/vdb1`). The guest kernel never mounts the drive or parses
  it in any other way.

Encode and decode live in `openswarm-bundle` (`drive::encode`, `drive::decode`),
which the host binary, the helper and swarm-init share. swarm-init gains a
dependency on `openswarm-bundle`, which brings `openswarm-json`, `hex` and
`thiserror` into the guest. The guest's own 1 MiB `MAX_BUNDLE_JSON` and its ext4
mount code are removed.

## Who does what

### Host: `openswarm world drive`

```
openswarm world drive SRC --out FILE [--json]
```

`SRC` is a world directory (flat `.py` files and an API 2 `manifest.json`) or a
spec whose `world.name` names one (`../world/task.py:Class`, a project's
`openswarm.toml`). It runs `project::pack_dir` (the one Rust packer, the same
bytes as the SDK's `pack_directory`), checks the spec's class against the
manifest's entry, encodes the drive and writes `FILE` with `O_EXCL`, mode 0444.
It prints `{bundle_sha256, drive_sha256, bytes, entry, name}`. It needs no root and
no external tool, imports no world code, and produces the same bytes on every run
and every host.

`openswarm plan --world-drive FILE` and `kit plan --world-drive FILE` resolve the
spec against the drive's manifest, not a sidecar file, so the knobs that admission
checks are the ones the guest will run. `kit plan --world-drive` also adds the
drive to the planner's artifacts as `world-bundle`, in the `{path, bytes, sha256}` shape
`native-fixture` expects (path: the registry path the drive will have). `openswarm-host setup`
therefore builds the drive before probe and admit.
The admission plan then charges the world guests' `bundle` (each jail bind-mounts the sealed drive read-only)
(`native-fixture`), and the helper's load-time check (`cap_bytes >= staged
bytes`) passes. A custom world without a drive is refused by the planner, as
before ("custom world requires exact bundle evidence").

### Prepare: `kit prepare --world-drive FILE`

Runs as root on the eventual worker, before registration:

1. Opens `FILE` with `O_NOFOLLOW`, `fstat`s that descriptor (a regular file of at
   most `MAX_WORLD_DRIVE` bytes) and reads from the same descriptor, at most
   `MAX_WORLD_DRIVE + 1` bytes.
2. `drive::decode` checks the header, `N`, the zero padding and the exact length,
   then `openswarm_bundle::parse` checks the document (strict JSON, canonical
   bytes, manifest and file rules). The manifest must be API 2.
3. The spec's world class, if it names one, must be the document's entry. The spec
   is resolved again against the document's typed manifest.
4. It writes the drive bytes it decoded, not the input path, to
   `OUT/world.drive` (`O_EXCL`, 0444), and records `[world.bundle] bundle_sha256,
   entry, drive_sha256` and `drive = OUT/world.drive` in `registration.toml`.
   `prepared.json` records the same three values.

A spec that names a built-in world (`market`) takes no drive. A drive given with a
built-in world is refused, and so is a custom world without one.

### Registration: the root pin

`openswarm native register` (root, `bootstrap.sh`):

1. Reads `world.bundle.drive` once into memory under the sealed-artifact rule, on
   one descriptor: opened `O_NOFOLLOW`, `fstat` of that descriptor (an absolute
   path, a root-owned regular file, link count one, not group- or world-writable,
   at most `MAX_WORLD_DRIVE` bytes), read from that descriptor.
2. Decodes it again, and refuses it unless its sha256 is `drive_sha256` and its
   document digest and entry are `bundle_sha256` and `entry`. The world's typed
   manifest for resolving the spec is taken from this document. A
   `registration.toml` that carries its own `world.manifest` must equal it, or
   registration refuses. The descriptor's `world_manifest` is this document's
   manifest.
3. Writes those in-memory bytes as `<registry>/world/world.drive` (root, 0444,
   `O_EXCL`), next to `deployment.json`, `helper.json` and `witness.json` in the
   root-owned registry `/etc/openswarm/deployments/<run>/`. This copy, not the
   prepared file, is what the helper reads.
4. Both world recipes in `helper.json` get `bundle = {file: "world.drive", sha256:
   drive_sha256, max_bytes: MAX_WORLD_DRIVE}` and the settings `bundle_sha256`,
   `drive_sha256`, `entry` and `bundle_mib = 1`. The helper's live/replay equality
   check covers `entry` and `drive_sha256` as well. An agent recipe with
   `drive_sha256` is refused like one with `bundle_sha256`. The helper config gains
   `world_dir = <registry>/world` (`serde(default, skip_serializing_if =
   "Option::is_none")`, as `templates`). It is absent when the run has no custom
   world, so that config's digest does not change.
5. The descriptor lists the drive as artifact `world-drive`, with the absolute
   registry path and the sha256, beside the kit artifacts.
6. `witness.json` is unchanged: it binds `bundle_sha256` as before, and
   `helper_config`, whose digest covers both recipes and their drive pin. Its
   schema (`deny_unknown_fields`) gains no field.

### Helper: stage, then verify before attach

- `Config::validate`: a recipe with a `bundle` requires `world_dir`, and a
  `world_dir` requires at least one bundle recipe. `bundle.file` is a single
  plain name (`[A-Za-z0-9._-]`, not `.` or `..`). `world_dir` must be absolute and
  must differ from `artifact_dir`.
- `NativeFactory::load` stages the drive from `world_dir` (a root-owned,
  no-follow descriptor walk, as for `artifact_dir`) into the sealed directory with
  `copy_verified`, which refuses a size over `max_bytes` or a hash other than the
  pin. It never reads a bundle from `artifact_dir`.
- `OwnedVmRecipe.bundle` carries the pinned sha256 with the staged path. `launch`
  bind-mounts the sealed `<sha>.drive` into the jail as `world.drive`, read-only,
  nosuid, nodev and noexec. Helper verification retains the verified descriptor's
  identity for the launcher. Each start reopens the source no-follow, checks its
  identity and the registered digest and size bound, and rehashes if its identity
  changed. A mismatch refuses the start before `vm.json` exists. The drive is
  attached `is_read_only: true` as `drive_id: "world"`. Sealed sources remain
  immutable under the trusted root owner for the helper's lifetime.

### Guest: swarm-init

For a world role with `bundle_sha256` set:

1. Refuses if `/sys/block/vdb/vdb1` exists (the kernel found a partition table).
2. Opens `/dev/vdb` read-only and reads it to end of device, at most
   `MAX_WORLD_DRIVE + 1` bytes, refusing more. It SHA-256s the whole drive. **If the
   hash is not the registered `drive_sha256`, the guest fails (`world drive sha256 D
   is not the registered R`) before it looks at a single byte, header included.**
3. Only then does it run `drive::decode`: header, length, padding, then
   `openswarm_bundle::parse`. It also requires the document digest to equal
   `bundle_sha256`, which is what `Fact::World` reports. This is defense in depth
   after the host's registered digest verification and descriptor checks.
4. Writes the bytes to `/run/bundle/bundle.json` (0444) inside a fresh root-owned
   0555 tmpfs of `bundle_mib` MiB, then emits `Fact::World`. Nothing is mounted
   from the drive and there is no `copy_tree`.

The Python world host already loads `--bundle /run/bundle`, which holds only
`bundle.json`, so it does not change.

## Threats and refusals

The world author is untrusted. The operator who runs `register` as root, the kit
producer and the host's root account are trusted, as in
[NATIVE_KITS.md](NATIVE_KITS.md). The kit no longer vouches for the world: what
pins a world is the root registration of this one run.

The root owner must keep sealed sources immutable throughout the helper's
lifetime. Metadata comparisons detect observable identity changes; they do not
prove the absence of a privileged in-place write. A same-size root write can
retain identical timestamps on filesystems with coarse timestamp updates.
Root-only directories, file ownership and read-only jail mounts prevent the
untrusted service and guest UIDs from making such changes. A malicious host or
operator is outside the [threat model](concepts/threat-model.md#trust-zones).

| Threat | What stops it | Where |
| --- | --- | --- |
| A drive is swapped on disk between prepare and register | register reads the drive once, rehashes it against `drive_sha256` and writes its own copy | `register.rs` |
| A registered drive differs when the helper stages it | the helper verifies the staged descriptor against the registered digest; each start checks the retained identity and rehashes an observable change before `vm.json` | `native.rs`, `firecracker.rs` |
| The guest reads bytes that differ from the registered drive | swarm-init hashes the whole drive against `drive_sha256` before decoding, then checks the document digest; the Witness checks `Fact::World`; this is not a guarantee against a privileged concurrent host writer | `world.rs`, Witness |
| The registration points the helper outside its directory (`../x`, an absolute name, a symlink) | `bundle.file` is a plain name; `world_dir` is walked from root with no-follow descriptors | `config.rs`, `fs.rs` |
| The world is a different world from the one the spec or the operator named | the control is `openswarm-host`'s digest comparison (row below); `kit prepare`'s class check and the Witness's `bundle_sha256` only add to it | `kit.rs`, Witness |
| An oversized drive or document exhausts memory | `MAX_WORLD_DRIVE` before reading, `MAX_BUNDLE` for `N`, and bounded reads on the host and in the guest | all |
| Malformed bytes reach a parser | the guest hashes before it parses; the host decodes with the one strict parser and requires canonical bytes; no filesystem driver ever sees the drive | `openswarm-bundle`, `world.rs` |
| Crafted bytes trigger kernel partition parsing | the first 64 KiB are host-written; no `gpt` boot argument; swarm-init refuses a partitioned drive | format, `world.rs` |
| An old world kit is mixed with new tooling | `kit pack` refuses world artifacts; `kit prepare` refuses a kit with a bound world; `openswarm-host` runs a legacy bound kit with that kit's own binaries and passes it no drive | `kit.rs`, `oswhost` |
| An agent guest gets the world | agent recipes carrying a `bundle` are refused, as before | `config.rs` |
| Two runs share a drive copy | each registration writes its own `<registry>/world/world.drive`; the helper's sealed directory is per config digest | `register.rs`, `native.rs` |
| The admission plan does not charge the guests' private drive copy, so the run fails late or over-commits disk | `kit plan --world-drive` adds the drive as the planner's `world-bundle` artifact; the helper refuses a plan whose `bundle` cap is below the staged bytes | `kit.rs`, `native-fixture`, `native.rs` |
| The params and constraints checked at admission are not the drive's | the manifest comes only from the registered drive; `registration.toml` cannot override it; plan, prepare and register all resolve against it | `kit.rs`, `register.rs` |
| The operator meant one world and registered another world that has the same class name | `openswarm-host` compares `bundle_sha256` and `drive_sha256` from its own `world drive` build with `prepared.json` and with the registered descriptor | `oswhost` |
| An audit cannot see which drive a run used | the descriptor lists `world-drive` (path and sha256); the recipes pin it; `Fact::World` reports `bundle_sha256` | `descriptor.rs` |

Each refusal and its message:

| Check | Message (prefix) |
| --- | --- |
| drive larger than `MAX_WORLD_DRIVE` | `world drive: larger than` |
| bad magic, short header | `world drive: not an openswarm.world-drive.v1` |
| `N == 0` or `N > MAX_BUNDLE` | `world drive: document length` |
| nonzero header or tail padding, wrong total length | `world drive: padding` / `world drive: length` |
| document not canonical or fails the bundle rules | `world drive: bundle.json:` |
| API 1 manifest | `world drive: an api 2 typed manifest is required` |
| spec class differs from the entry | `the spec's world class … is not the bundle's entry` |
| drive with a built-in world, or a custom world without a drive | `--world-drive` … |
| prepared drive hash differs from `drive_sha256` at register | `world drive: sha256 … is not the prepared` |
| drive path not absolute, not root-owned, linked or writable | `artifact world-drive:` |
| `bundle.file` not a plain name; bundle without `world_dir` | `invalid bounded artifact registration` / `world bundle needs world_dir` |
| helper staging or launcher pin mismatch | `sealed source differs from its registration` |
| launcher detects changed bytes after an identity change | `sealed source changed since it was first verified` |
| guest drive hash mismatch (before any parse) | `world drive sha256 … is not the registered …` |
| guest document digest mismatch | `world drive digest … is not the registered …` |
| kernel partitioned the drive | `world drive: the kernel found a partition table` |
| planner without a drive for a custom world | `custom world requires exact bundle evidence` |
| `registration.toml` manifest differs from the drive's | `world manifest differs from the registered drive` |
| host's local drive differs from `prepared.json` or the descriptor | `world-mismatch` (openswarm-host refusal code) |
| kit with `world-bundle` artifact or bound world | `kits carry no world` |

## Migration

- `build-kit --world`, the `world-drive-<name>` Nix outputs and
  `scripts/build-world-drive.sh` are removed. `build_kit.sh` builds no world stage.
- A kit built before this change, bound to one world, keeps working for one release
  through `openswarm-host`: when the kit's template has `[world.bundle]`, the host
  runs the old path with the kit's own `openswarm` and passes no drive. The kit's
  own binaries and images read ext4, so nothing in them changes. New binaries
  refuse such a kit with the message above.
- The Witness registration schema does not change.
- `kit.json` no longer carries `world_manifest` for new kits; `openswarm-host`
  reads the manifest from the run's drive, and `setup --world-manifest` is
  replaced by `--world-drive`.
- `bundle_sha256` keeps its meaning and value, so recorded runs, the lock file,
  `openswarm check` and `play` are unaffected.

## Tests

- `openswarm-bundle`: encode/decode round trip; every decode refusal; the drive of
  the `bundle-echo` fixture has a pinned `drive_sha256`; two encodes are
  byte-identical.
- swarm-init: the pure `read_drive` over an in-memory device. A swapped (valid,
  different) drive is refused on the drive hash. A wrong digest is refused. A
  drive with a garbage header or document fails on the hash, not on decoding,
  which shows the order; only a drive whose hash is registered reaches the decoder.
  An oversized device is refused.
- helper config: `bundle.file` of `../x`, `/abs` or `a/b` is refused, and so is a
  bundle without `world_dir`. A config without a world keeps its digest (the
  `cold_digest` test). Live and replay recipes that differ in `entry` or
  `drive_sha256` are refused.
- planner: a drive smaller than the cap is charged and passes; no drive for a
  custom world is refused.
- sandbox: the jail-copy check refuses a drive whose bytes differ from the pin.
- register: a plan with a drive writes `world/world.drive` and sets `world_dir`, the
  recipes and the descriptor; `witness.json` gains no key (it binds `bundle_sha256` and `helper_config` only). A swapped drive (other bytes than
  `drive_sha256`), a wrong `bundle_sha256`, an oversized drive and a relative path
  are refused.
- kit: `pack` refuses a world; `prepare --world-drive` binds a world to a
  world-free kit; one kit prepares three different worlds.
- `world drive`: deterministic, matches the fixture, refuses a class mismatch.
- `openswarm-host`: setup builds the drive with the resolver, uploads it and passes
  `--world-drive` to `kit plan` and `kit prepare`. A legacy bound kit gets no
  drive.

Native acceptance: one kit, built once, runs mapnet, pixels and market (a built-in)
back to back on one host, each completed with a replay match.
