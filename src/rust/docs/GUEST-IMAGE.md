# Building the guest image (M3 contract)

The reproducible steps that turn this tree into the agent guest the lifecycle helper boots: static binaries, the
root-owned launch manifest and its digest, the OCI image, the ext4 drive. Written for the Linux worker (Firecracker
1.17, kernel 6.1.188, x86-64); `docs/RUST_GUEST.md` §2 and §3 are the design, `docs/GUEST.md` the running guest.
Everything the helper's recipe consumes is printed by the scripts; nothing is typed in by hand.

## 1. Static binaries

From `src/rust/`, with the pinned toolchain (`rust-toolchain.toml`, 1.94.1) and the musl target installed:

```sh
export CARGO_TARGET_DIR=<outside src/, e.g. /opt/openswarm-rust/build/target>
cargo zigbuild --locked --release --target x86_64-unknown-linux-musl -p swarm-init -p swarm
# or, with a musl-capable linker on the box: cargo build --locked --release --target x86_64-unknown-linux-musl -p swarm-init -p swarm
```

`just guest-bins x86_64` runs the same. The outputs are `$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/{swarm-init,swarm}`;
`build-guest.sh` refuses a binary that `file` does not report as statically linked. Record both sha256s.

## 2. nanocodex

nanocodex is pinned at nightly `30b36413…` by two sha256 values that digest two different objects:
- the x86_64 release asset `nanocodex-x86_64-unknown-linux-gnu.gz` (the archive): `d51260fe…`, checked by
  `ADD --checksum` when `guest/Dockerfile` downloads it and by `nix/packages.nix` (`nanocodexGz`);
- the executable unpacked from it: `1edec6ab…`, checked after `gunzip` by the Dockerfile
  (`NANOCODEX_X86_64_EXE_SHA256`), by `scripts/build-guest.sh` (`NANOCODEX_X86_64_SHA256`), by `nix/packages.nix`
  (`nanocodexExeSha256`) and by `nix/check-image.py`. It is the value of the `nanocodex` manifest row and of
  `nanocodex_sha256` in `inputs.json`, and the digest `src/smithers/gate.py` (`PINNED_NANOCODEX`) approves for
  `rust-pinned-client`.

The Dockerfile and the flake pin the same two values; `scripts/check-pins.py` (the last step of `just docs-check`)
fails when a source or this page drifts. aarch64 has no release asset: the Dockerfile and `build-guest.sh` pin an
executable built from the same commit at `89d67098…` (`docs/GUEST.md`), and the flake builds its aarch64 image
without nanocodex.

The worker holds the unpacked executable at `/opt/openswarm-rust/build/pinned-clients/nanocodex-30b36413`; pass it
instead of downloading:

```sh
NANOCODEX_X86_64=/opt/openswarm-rust/build/pinned-clients/nanocodex-30b36413 scripts/build-guest.sh x86_64 openswarm-guest:m3
```

The script verifies the file's sha256 against the executable pin (`1edec6ab…`, not the archive's) before it enters
the build context and fails otherwise (the same rule as `NANOCODEX_ARM64`); the Dockerfile's `local` stage checks it
again and installs it without unpacking. The binary must be the glibc `linux-gnu` build of that commit, which is why
the base image is `debian:trixie-slim` by index digest.

## 3. The launch manifest

`/etc/openswarm/launches.json`, root:root 0600, written by the image build (never by hand, never at run time). It
pins the **executables** init may exec; the launches themselves (argv shapes) are compiled into `swarm-init`
(`docs/RUST_GUEST.md` §2) and name a row each: `nanocodex` → row `nanocodex`, `scripted` and `hostile` → row `swarm`,
`command` → the recipe's `command_row`.

```json
{
  "v": 1,
  "arch": "x86_64",
  "rows": {
    "nanocodex": {"path": "/usr/local/bin/nanocodex", "sha256": "<hex>"},
    "swarm":     {"path": "/usr/local/bin/swarm",     "sha256": "<hex>"},
    "sh":        {"path": "/usr/bin/dash",            "sha256": "<hex>"}
  }
}
```

Rules, checked by the build (the image build fails) and again by init at boot and before every launch (the guest
fails closed):
- a row id is a plain name (`[A-Za-z0-9_-]`, ≤ 32 bytes); `path` is absolute, under `/usr/local/bin`, `/usr/bin`
  or `/usr/sbin`, or exactly `/opt/python/bin/python3.12` (C7's world-host row), and is the **resolved** path:
  `/bin/sh` is `readlink -f` → `/usr/bin/dash` (merged `/usr`), because init opens a row's path with `O_NOFOLLOW`
  and execs the opened descriptor (`execveat(fd, "", AT_EMPTY_PATH)`). That hashed descriptor stays open in the
  child until `execveat` (it is the fourth thing the ready-gate fd proof allows besides 0–2 and the gate pipes) and
  is `O_CLOEXEC`, so it is absent after exec;
- the file is regular, root-owned, link count 1, mode without group/other write, and starts with `\x7fELF`. A
  script (`#!`) is refused: execveat on an `O_CLOEXEC` descriptor cannot run an interpreter line;
- `sha256` is the file's; init re-hashes the opened descriptor and refuses a mismatch;
- no file anywhere in the image carries a setuid or setgid bit (`find / -xdev -perm /6000 -type f` is empty after
  the build strips them), and `/etc/openswarm` is root 0700.

The build writes the rows from the files it has just copied (`sha256sum` inside the final stage), so a rebuilt binary
cannot disagree with its row.

**`launches_digest`** is `sha256` over the manifest's canonical bytes, not its file bytes: keys sorted at every
level, no whitespace, non-ASCII escaped, which is Python's `json.dumps(obj, sort_keys=True, separators=(",", ":"))`
and `openswarm_proto::canonical` in Rust. Init parses the file, canonicalises, hashes, and emits that hex as its
second fact, `{"k":"launches","digest":…}`, right after `{"k":"facts","v":2}`; the helper compares it with the
recipe's `launches_digest`. The build computes the same value:

```sh
python3 -c 'import hashlib, json, sys
d = json.load(open(sys.argv[1]))
print(hashlib.sha256(json.dumps(d, sort_keys=True, separators=(",", ":")).encode()).hexdigest())' launches.json
```

## 4. Image layout

`guest/Dockerfile` (one platform per build, `scripts/build-guest.sh`):
- base `debian:trixie-slim` by index digest; the CA bundle only (nanocodex refuses to start without system roots),
  taken from the `ca-certificates` package of a pinned `snapshot.debian.org` date (the Dockerfile's apt source is
  that snapshot, not the mutable archive) and checked against a recorded sha256 of `ca-certificates.crt`;
- every input is recorded beside the build as `inputs.json`: base index digest, snapshot date, CA bundle sha256,
  nanocodex sha256, `swarm-init`/`swarm` sha256, Dockerfile sha256, `launches_digest`. Byte reproducibility is
  claimed only after two clean builds from those inputs give the same image manifest digest and drive sha256; until
  then the build is "deterministic where the tooling allows", as `build-rootfs.sh` says of the drive;
- `/usr/local/bin/{swarm-init,swarm}` 0755 root, `/usr/local/bin/nanocodex` 0755 root;
- user `agent` uid/gid 1000, home `/work` (dir 0700 agent, a mount point: init mounts a tmpfs of `work_mib` over it);
  user `runner` uid/gid 1001, home `/run/runner` (made by init on the `/run` tmpfs, 16 MiB);
- `/run/openswarm` 0700 root (facts socket, `episodes/` output files), `/etc/openswarm` 0700 root with the manifest;
- `/tmp` is a mount point: init mounts a 0700 agent-owned tmpfs of `tmp_mib` over it (not 1777);
- `/run/control` (root:runner 0710) and `/run/prompt` (root 0755) are made by init at boot;
- `ENTRYPOINT ["/usr/local/bin/swarm-init"]`; no shell runs at start; no setuid bits.

Nothing in the image is sized: `work_mib`, `tmp_mib`, `mem_mib`, `cpu_quota`, `pids`, `output_cap_kib`, `grace_s`,
`headroom_mib`, `episodes` and `command_row` are recipe settings on the kernel command line (`openswarm.<key>=`),
checked by init against `MemTotal` before anything runs (`docs/RUST_GUEST.md` §3).

`scripts/build-guest.sh <arch> [tag]` prints one line: `<tag> <image manifest digest> <launches_digest>`, and
leaves a copy of the manifest beside the build metadata as `launches.json` for the recipe author.

## 5. The ext4 drive

As root on the worker (the provider runs as root):

```sh
scripts/build-rootfs.sh openswarm-guest:m3 /opt/openswarm-rust/drives     # → <image id> <drive path> <drive sha256>
```

The drive is `<drives dir>/<image id hex>.ext4`, 0444, read-only at boot (`BOOT_ARGS` in
`openswarm-sandbox/src/firecracker.rs`: `root=/dev/vda ro`, `cgroup_no_v1=all`, `init=/usr/local/bin/swarm-init`),
with `<hex>.ext4.sha256` beside it; `prepare` checks that sha256 before a run. The export keeps owners (`--same-owner`),
so `/work` stays 1000:1000 and the manifest root:root; the script adds the empty mount points.

## 6. What the recipe consumes

| Field | From |
|---|---|
| image digest (the pin) | `build-guest.sh`: the image manifest digest; `build-rootfs.sh`: the image id the drive is keyed by |
| drive path and sha256 | `build-rootfs.sh` |
| `launches_digest` | `build-guest.sh` (and `launches.json` beside it) |
| swarm-init / swarm / nanocodex sha256 | step 1 and the manifest rows |
| kernel path and sha256, Firecracker and jailer versions | the worker's pinned artifacts (helper side) |

## 7. Kernel and host requirements the guest verifies at boot

Init fails closed (`done: …`, no runner, no episode facts) unless, inside the guest: `/sys/fs/cgroup` mounts as
`cgroup2` and `cgroup.controllers` lists `cpu`, `memory` and `pids` (kernel: `CONFIG_CGROUPS`, `CGROUP_PIDS`,
`MEMCG`, `CFS_BANDWIDTH`); `cgroup.kill` exists (5.14+); `memory.peak` exists; `prctl(PR_SET_SECCOMP)` with a filter
is accepted (`CONFIG_SECCOMP_FILTER`); `/proc/<pid>/status` reports `Seccomp_filters`; `user.max_user_namespaces`,
`kernel.dmesg_restrict` and `kernel.kptr_restrict` are writable. `kernel.yama.ptrace_scope` is optional and reported.
The native boot readback journey (`docs/RUST_GUEST.md` §7) records each of these for the pinned 6.1.188 kernel.

## 8. Checks before the drive is used

```sh
docker run --rm --entrypoint /bin/sh openswarm-guest:m3 -c 'find / -xdev -perm /6000 -type f; stat -c "%U %a" /etc/openswarm/launches.json; head -c 4 /usr/bin/dash | od -c | head -1'
```

must print nothing for the first command, `root 600` for the second, and `\177 E L F` for the third. The same checks
run inside the Dockerfile; this is the reviewer's readback, not the gate.

## 9. The world image (`--target world`)

The world guest (`src/docs/RUST_WORLD_GUESTS.md` §3f, C7 lane c7b123f; `guest/swarm-init/src/world.rs`) is the agent
image's base plus a pinned interpreter and the SDK; it never serves an agent role and the agent image never serves a
world role (`/etc/openswarm/image-role` says which; the two have distinct image digests). The frozen build, on the
worker (x86-64 only; nothing is built on the Mac):

```sh
cd src/rust && export CARGO_TARGET_DIR=/opt/openswarm-rust/build/target
cargo zigbuild --locked --release --target x86_64-unknown-linux-musl -p swarm-init -p swarm
# the SDK wheel, once, from the registered source commit (hatchling 1.28.0 must be the installed backend):
SOURCE_DATE_EPOCH=315532800 python3 -m pip wheel --no-deps --no-build-isolation --no-cache-dir \
  -w /opt/openswarm-rust/build/world-sdk py/openswarm
# the image:
TARGET=world BUILD_NETWORK=host \
  WORLD_PYTHON_ARCHIVE=/opt/openswarm-rust/build/world-python/cpython-3.12.13+20260807-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz \
  WORLD_SDK_WHEEL=/opt/openswarm-rust/build/world-sdk/openswarm-0.1.0.dev0-py3-none-any.whl \
  scripts/build-guest.sh x86_64 openswarm-world:m3
```

- **Interpreter:** python-build-standalone 20260807, `cpython-3.12.13+20260807-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz`,
  archive sha256 `506191be3ee7bd190a8834dcdc1b3bc70aab50608deccc711935aa007239cabd` (34163738 bytes), checked by the
  script before it enters the context and again in the image; unpacked to `/opt/python`; the executable
  `/opt/python/bin/python3.12` must hash to `021044895e95be79dc2f110367607e684119afbc8ce75f6f0eec94844e0acec7`
  (checked in the image, and what the manifest row carries). Without `WORLD_PYTHON_ARCHIVE` the Dockerfile fetches
  the pinned URL with the same checksum.
- **SDK:** the `openswarm` wheel from `py/openswarm` (hatchling 1.28.0, `SOURCE_DATE_EPOCH=315532800`), verified by
  sha256 (`WORLD_SDK_SHA256`, computed by the script), installed with `pip install --no-index --no-deps --no-compile`
  into `/opt/python`'s site-packages. **`/etc/openswarm/sdk.sha256`** is that wheel's lowercase 64-hex sha256 and a
  newline (`printf '%s\n'`), root 0600; `world.rs` reads it trimmed and emits it as `Fact::World.sdk_sha256`, which
  the helper compares with the recipe's `sdk_sha256`. The wheel's digest is computed on the worker from the
  registered commit; `inputs.json` records it as `sdk_wheel_sha256`.
- **Manifest row:** `"world-host":{"path":"/opt/python/bin/python3.12","sha256":"021044895e95…acec7"}`, beside the
  `swarm` and `sh` rows (no `nanocodex` row in the world image). `world.rs` opens this row's file, hashes the
  descriptor, requires it to equal the recipe's `python_sha256`, and emits it as `Fact::World.python`.
- **argv contract:** `/opt/python/bin/python3.12 -sPB -m openswarm.host --world NAME` (built-in) or
  `… --bundle /bundle --entry ENTRY` (custom bundle; `/bundle` is the 0555 tmpfs the verified drive is unpacked to),
  with `PYTHONHASHSEED=0` in init's otherwise fixed environment (`-sPB` is `-IB` without `-E`, which would ignore it).
- **Outputs:** `build-guest.sh` prints `<tag> <manifest digest> <launches_digest>` as for the agent image;
  `inputs.json` adds `target`, `sdk_wheel_sha256`, `world_host_sha256`. The drive is made by `build-rootfs.sh` as in
  §5; the world recipe pins this image's digest, `launches_digest`, `python_sha256` and `sdk_sha256`.
