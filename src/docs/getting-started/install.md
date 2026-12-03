# Install

OpenSwarm is one binary, `openswarm`, built from source once; there is no published release. It then runs
from any directory: it carries the world catalog, the Python world SDK, the host workflow, the 3D viewer and a
bundle of its own source, so nothing else is installed on the machine that types the commands. At the end of this page `openswarm
--version` prints a version and a commit, and `openswarm new` works. The build was timed at about 3 minutes on a
12-core aarch64 Linux host on 2026-10-15; a laptop takes longer.

## Prerequisites

- **Git**, and a clone of this repository. The binary embeds a bundle of the commit it was built from, and a build
  from a tarball carries none; a run host would then need a kit it already holds.
- **Rust**, through [rustup](https://rustup.rs). `src/rust/rust-toolchain.toml` pins 1.94.1 and rustup installs it
  on the first `cargo` command in that directory.
- **Python 3.11 or newer** on `PATH` as `python3`, `python3.11`, `python3.12` or `python3.13`. `play` and the
  project verbs run the carried SDK with it. A stock macOS `python3` is 3.9 and is skipped; `brew install
  python@3.12` or `uv python install 3.12` provides one.
- About 2 GB of disk for the build and 30 MB for the binary. Cargo's target directory goes outside `src/` so that the
  repository's check graph stays valid.

## Build

```sh
git clone https://github.com/dmarzzz/OpenSwarm.git
cd OpenSwarm/src/rust
CARGO_TARGET_DIR=../../.build/target cargo build --locked --release -p openswarm
```

```text
   Compiling openswarm v0.1.0-dev.0 (.../src/rust/bin/openswarm)
    Finished `release` profile [optimized] target(s) in 3m 02s
```

Then put it on `PATH`:

```sh
mkdir -p ~/.local/bin
cp ../../.build/target/release/openswarm ~/.local/bin/
openswarm --version
```

```text
openswarm 0.1.0-dev.0 (<commit>)
```

The first project verb unpacks the carried source tree under `~/.cache/openswarm/support/<digest>/` and checks it by
digest on every later use. `OPENSWARM_DEV_ROOT=<checkout>/src/rust` points the catalog and the SDK at a working tree
instead, for developing worlds in the repository. `openswarm view` copies the carried viewer once more, into
`~/.local/state/openswarm/viewer/<commit12>/` (`OPENSWARM_STATE_DIR`), because the viewer keeps its mirror of a run
beside its own files; `openswarm doctor` names the viewer `view` runs.

## What else, and when

| For | Install | Why |
|---|---|---|
| `play`, `new`, `params`, `check`, `compare`, `sweep --play` | nothing more | the binary and Python 3.11 |
| `run --on do` | a target plugin and its cloud credential; `ssh` | [Run on a cloud host](run-on-a-cloud-host.md) |
| `run --on ssh://root@HOST` | `ssh`, the host's key in `~/.ssh/known_hosts`, an ed25519 identity | the same page |
| the Docker prototype | Docker Desktop 4.95+ (macOS) or rootless Docker (Linux); `uv`; `just`; cargo-zigbuild and Zig for the guest image | [Docker prototype](docker-prototype.md) |
| the Apple sandbox | macOS 26 on Apple Silicon with the `container` CLI 1.5.x | [`SANDBOXES.md`](../../rust/docs/SANDBOXES.md) |
| developing OpenSwarm | `uv`, `just`, `cargo-nextest`, `cargo-deny`, `typos`, Node for the Smithers graph | [`CONTRIBUTING.md`](../../../CONTRIBUTING.md) |

[Host requirements](../reference/host-requirements.md) lists what each machine needs with the command that checks
it; `openswarm doctor SPEC` runs those checks for a spec.

## Updating

Pull, build again with the same command, and copy the binary again. A new binary carries a new source tree; the old
one stays under `~/.cache/openswarm/support/` until removed. Projects made with an older binary keep working: the
lock pins the world's digest, and `openswarm init` writes a new lock against the current catalog when asked.

## Uninstalling

```sh
rm ~/.local/bin/openswarm
rm -r ~/.cache/openswarm            # the carried source trees and the content store
rm -r ~/.config/openswarm           # provider keys and the target allowlist
rm -r ~/.local/state/openswarm      # host runs, leases and the staged viewer: run `openswarm down` first
```

## Next steps

- [Quickstart](quickstart.md): a lab experiment, one knob changed, on real agents.
- [Docker prototype](docker-prototype.md): real guests on a laptop with no cloud account.
