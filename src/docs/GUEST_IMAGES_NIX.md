# Guest images without Docker

The agent and world guest drives are built by a Nix flake instead of Docker. For
example, `nix build .#guest-x86_64` on a fresh Ubuntu 24.04 x86_64 host produces
the same `guest-x86_64.ext4` bytes, and the same sha256, as a second build on
another fresh host. Other host distributions and filesystems are untested. Firecracker boots that file; no host ever needs Docker.

Status: steps 1-4 are implemented in an uncommitted working tree as of
2026-10-14; the evidence below came from throwaway commits of that tree. The images
build reproducibly, pass the contract check, and booted a one-agent and a
three-agent world+replay run on fresh hosts. Step 5, an independent review,
approved the change with non-blocking notes.

## Why Nix

Today `guest/Dockerfile` starts from a digest-pinned `debian:trixie-slim`, takes CA
certificates from a dated snapshot.debian.org mirror and copies pinned static
artifacts in; `build-rootfs.sh` then exports the container and runs a deterministic
`mkfs.ext4`. The Docker layer adds a daemon, root, `apt` resolution and a build
cache to the trusted image path, and its package versions are recorded rather than
locked.

A flake replaces the whole path with one locked graph. `flake.lock` names every
input by content hash: nixpkgs, the Rust toolchain (1.94.1, the repo pin) and each
fetched artifact. The build runs in a sandbox without network access, so an
unlisted input fails the build instead of changing the image. Reproducibility is
checked by building twice and comparing digests, not assumed.

`mmdebstrap` against a dated snapshot mirror was the alternative. It would keep
Debian userland and still pin packages, but it leaves the build host's tools and
the mirror's availability in the trust path, and it cannot build the Rust guest
binaries.

## What the image must keep

The Nix image implements the existing contract in [RUST_GUEST.md](RUST_GUEST.md);
it does not change it.

- The same paths and owners: `swarm-init` as the entry point, `swarm`, root-owned
  `/etc/openswarm` (0700), `/work` for uid 1000 `agent`, uid 1001 `runner`, `/root`
  at 0700, the CA bundle and its recorded digest, and `image-role`.
- No setuid or setgid file anywhere in the image.
- `launches.json` with the same row format and checks as `write-manifest.sh`.
  Every row is a root-owned ELF file with one link that group and other cannot
  write. The rows are `swarm`, `sh` and `nanocodex` for the agent image, and
  `swarm`, `sh` and `world-host` for the world image.
- The pinned nanocodex and python-build-standalone executables keep their
  existing sha256 values (`1edec6ab…7869` and `02104489…cec7`; `packages.nix`
  pins the archives and the executables with the same values as
  `guest/Dockerfile`, which `scripts/check-pins.py` checks). Both are glibc binaries, so the image includes a glibc
  closure and the FHS loader path instead of patching the executables.
- The world image installs the SDK wheel by digest and records `sdk.sha256`.
- The ext4 drive keeps `build-rootfs.sh`'s determinism: a fixed UUID and hash seed,
  a fixed creation time, no journal, sorted file order and mode 0444.

## Steps

1. Add the flake under `src/rust/nix/`. The Rust guest binaries are built
   with crane for the static musl target, with the toolchain pinned via
   rust-overlay. The image derivations are `guest-<arch>` and `world-<arch>`, and
   each outputs `<name>.ext4`, `<name>.ext4.sha256` and `inputs.json`, the same
   shape `build-guest.sh` writes today.

   Landed: `flake.nix`, `flake.lock` (nixpkgs `nixos-26.05` at 7993f34, rust-overlay
   8111d2b, crane bd63bf1), `packages.nix`, `build-image.sh`, `image.py`,
   `mke2fs.conf` and `check-image.py`. `nix build .#guest-x86_64 .#world-x86_64`
   from `src/rust/nix` (or `'path:<checkout>?dir=src/rust/nix#…'` for an
   uncommitted tree) outputs `<name>.ext4` (0444), `<name>.ext4.sha256`,
   `launches.json` and `inputs.json`. `inputs.json` keeps every `build-guest.sh`
   key; the Docker-only ones (`image_manifest_digest`, `dockerfile_sha256`,
   `debian_snapshot`) are empty, and `builder`, `drive_sha256`, `nixpkgs_rev` and
   `flake_lock_sha256` are added. How the image is made:
   - The userland is a buildEnv of bash, coreutils, findutils, grep, sed, gawk,
     diffutils, tar, gzip and which, linked into `/usr/bin`, with `/bin -> usr/bin`.
     `/bin/sh` is dash, as on Debian. The store closure (about 90 MB) is copied as
     plain files without hard links.
   - `/lib64/ld-linux-x86-64.so.2` links to the pinned glibc's loader. That
     loader's built-in search path already names its libgcc output, so
     nanocodex's `libgcc_s.so.1` resolves, and neither executable is patched.
   - The CA bundle is nixpkgs `cacert`'s. Its digest (3ba2000f… on the 2026-10-14
     build; recorded in `inputs.json`, asserted by nothing) differs from the Debian
     snapshot's and is recorded as before.
   - The SDK wheel is built with hatchling 1.28.0 (nixpkgs ships 1.29.0, so it is
     overridden by sdist hash) at `SOURCE_DATE_EPOCH=315532800`. It is installed
     with `installer` by digest, without `.pyc`, and its console script points at
     `/opt/python/bin/python3.12`.
   - The tree is assembled under fakeroot, which gives root owners, uid 1000
     `/work` and the Dockerfile's modes. `image.py` writes `launches.json` with
     `write-manifest.sh`'s exact row format and checks, resolving links inside the
     image root, and runs its setuid sweep.
   - `mkfs.ext4 -d` runs with `build-rootfs.sh`'s flags. e2fsprogs 1.47.4 sorts
     directory entries (`alphasort`), and `SOURCE_DATE_EPOCH=0` clamps every inode
     time and the superblock times to 0. The UUID and hash seed come from a digest
     of the tree, the defaults from the pinned `mke2fs.conf`, and the size from
     apparent file sizes, never from the build host's filesystem.
2. Point `build_kit.sh` at `nix build` and drop `docker.io` and `docker-buildx`
   from its packages. The Dockerfile path stays for one release as a fallback that
   nothing selects by default, and is then deleted.

   Landed: `images` builds `git+file://$B/src?dir=src/rust/nix&rev=<commit>`.
   `toolchain` installs nix-installer 3.23.2, pinned by sha256, and no Docker,
   e2fsprogs or hatchling venv. The `guest-bins` stage is skipped because the flake
   builds those binaries. `IMAGE_BUILDER=docker` selects the old path. The build
   receipt records `image_builder` and the Nix version, and hatchling is no longer
   listed as unpinned.
3. On a fresh, leased x86_64 build host, build twice from a clean store and
   compare digests. Then boot the images: a one-agent native diagnostic and a
   three-agent run with world and replay guests, on that same host if it has KVM.

   Reproducibility, 2026-10-14. The final images:

   | Image | ext4 sha256 | launches_digest |
   | --- | --- | --- |
   | `guest-x86_64` | `e8fc33489ed4298c369a4badf85021fd77e62986bf9d11613620c58a302c51e7` | `af20b990…3aee` |
   | `world-x86_64` | `8ecc5bb549c03be1086fa60cfc1972181803964d2d1e9243bccb2f03bd770c8a` | `ffb3dad2…a84d` |

   The final images were byte-identical across these builds:
   - a first build;
   - `nix build --rebuild`;
   - a full rebuild after `nix store gc` (2,886 paths);
   - `build_kit.sh` at commit 68b4fe7;
   - an independent build on a fresh g-8vcpu-32gb droplet, with its own
     nix-installer 3.23.2 (checked by sha256) and its own store.

   Two earlier rounds were reproducible too, and the boot notes say why each was
   replaced. Round 1 (`2d93b5a4…6cce` agent, `6156f4b5…790b` world) had `/bin/sh`
   in the store. Round 2 (`3ef308ca…e91e`, `89c6d358…df5e`) carried ACL xattrs.
   Round 1 was byte-identical across six builds:
   - (a) The first build on a fresh DigitalOcean g-16vcpu-64gb (Ubuntu 24.04,
     Determinate Nix 3.23.2).
   - (b) `nix build --rebuild` of `guest-bins`, `sdk-wheel` and both images, which
     exits 0; Nix fails it on any differing output.
   - (c) All roots removed and `nix store gc` (2,358 paths), then a full rebuild:
     77 crates recompiled and every OpenSwarm derivation rebuilt.
   - (d) An independent build on a second fresh droplet (g-8vcpu-32gb, a different
     CPU count, its own Nix install and store).
   - (e) and (f) `build_kit.sh` from the flake at two different commits through
     `git+file`.

   Contract check (`check-image.py`, root, read-only loop mount) passes for both
   images:
   - paths, owners and modes, as listed in "What the image must keep";
   - zero setuid or setgid entries, and no owner other than root except `/work`;
   - rows `swarm, sh, nanocodex` for agent and `swarm, sh, world-host` for world,
     each regular, root's, one link, not group- or other-writable, ELF, and
     matching its sha256;
   - `launches_digest` equal to `inputs.json`;
   - the nanocodex executable `1edec6ab…7869` and python3.12 `02104489…cec7`;
   - `sdk.sha256` equal to the wheel's digest (`2ed94275…33b8`);
   - CA digest consistent, no journal, and superblock times 0;
   - under chroot, `nanocodex --help`, `sh` and `bash` run, and the world
     interpreter imports `openswarm.host` with `sys.prefix` `/opt/python`.

   The `sh` row is `/usr/bin/dash`, a regular file, as on Debian. `image.py` and
   `check-image.py` also enforce swarm-init's row-path rule
   (`guest/swarm-init/src/manifest.rs` `ROOTS`/`EXACT`).
   Boot, 2026-10-14. Each run used a fresh leased host, because a host takes one
   registration. Each went through `openswarm-cloud up … -- <setup args>`, then
   `run` and `export`, with mock gateway specs (`nanocodex-1-mock` and
   `nanocodex-3-mock`, both derived from `src/native/specs/nanocodex-5-mock.toml`).
   Kit `3df2bb0e…b59a` and the final images were used throughout.

   | Run | Host | Agents | Clean agent episodes | Clean world episodes | Accepted actions | Replay | Root receipts |
   | --- | --- | --- | --- | --- | --- | --- | --- |
   | nixguest-8 | g-8vcpu-32gb | 1 | 2 | 2 | 2 pings | `world_replay_match: true` | 124 |
   | nixguest-9 | g-16vcpu-64gb | 3 | 6 | 2 | 6 pings | `world_replay_match: true` | 220 |

   - Controller outcome `completed`.
   - `export_acceptance_passed: true` from `verify_native.py`.
   - `all_root_stop_readbacks`.
   - `ledger_zero_held`.
   - Host cleanup readback `ok`: no service, VMM, cgroup, jail or netns
     survivors.
   - Archives: nixguest-8 `eb98b877…000c` (270 files); nixguest-9
     `0a025213…c84c` (462 files).

   The guests reported their `launches` fact equal to the recipe's
   `launches_digest`. The world guest's `world` fact carried python `02104489…`
   and sdk `2ed94275…`, and boot timing was about 660 ms. Every confinement
   probe passed.

   On the way there, four failures, each fixed and each now covered by a build-time
   or contract check:
   - (i) The controller's lifecycle client bounded START's reply by the
     10 s control timeout, so drive staging was cancelled. START is now bounded
     by the caller's `start_timeout_s`, as the client's own doc said. There is a
     regression test.
   - (ii) `/bin/sh` resolved into `/nix/store`, a path swarm-init refuses.
     `/usr/bin/dash` is now a regular file, and `image.py` and `check-image.py`
     enforce init's row-path rule.
   - (iii) Under fakeroot, `install -m` left real POSIX ACLs (`u::rw g::- o::-`)
     on five files, and `mkfs.ext4 -d` copied them. uid 1000 could not exec
     `/bin/sh` or swarm-init, so every agent probe failed. The build now copies
     and then chmods, strips every xattr and refuses a tree with one;
     `check-image.py` asserts zero xattrs and execs each row as uid 1000.
   - (iv) `openswarm-host export` ran the cleanup readback while the run's
     services were still active. It now stops them first.

   Not covered: a real model provider (the gateway was mock), aarch64, and any
   other host kernel than Ubuntu 24.04's 6.8.0-142-generic.
4. Pack and verify a kit from the Nix images and record its digest.

   `openswarm-host build-kit` ran end to end on the leased host.
   `build_kit.sh build` needed two fixes along the way, both about the
   builder-owned clone: the clone target directory and root's `git rev-parse`.
   Each commit was a throwaway scratch commit of this uncommitted tree, never
   pushed:

   | Source commit | Kit digest | Note |
   | --- | --- | --- |
   | 28073bd | `ee3f39c57ce96841da34c2e1c95e6c66366ab8b322a1a49ec8727219ec5c7dda` | |
   | ababb8e | `9b79f06061b762b900604999b5345e412a9411b0dfb9e56b9e4d350938465a2e` | with the START deadline fix in step 3's boot notes |
   | ae4a87c | `107f21c8bdce1ce20f3d0c01f05a22c9254fe66f56dca1f55fd05481153f57b0` | round 2 images |
   | 68b4fe7 | `3df2bb0ef31b62c92e6a10d706d08ee2707e9d16a457c6f46963f06809eab59a` | final images, used for the boot runs |

   `kit verify` passed on the host and independently on the controller. Each kit's
   drives match the flake's output for its tree.
5. Get an independent review of the image contract, the reproducibility evidence
   and the boot evidence.

aarch64 images for the Apple development profile use the same flake. They are
built when an aarch64 builder is available, and are not a gate for x86_64.

## What this does not prove

A matching digest proves that the build is reproducible. It does not prove that the
pinned inputs are trustworthy. A boot on one host is a single observation, not
acceptance on every kernel.

## Known differences from the Debian image

The Nix userland has bash, coreutils, findutils, grep, sed, gawk, diffutils,
tar, gzip and which. It does not have perl, util-linux, hostname or mawk, which
the Debian slim image had. An agent task that relies on those breaks. The CA
bundle is pinned only through the nixpkgs revision, so a nixpkgs bump changes the
trust store; `inputs.json` records its digest. Nothing yet asserts the expected
value.
