# Environment variables

Every variable the `openswarm` binary and its host workflow read, with its default. None is required: a build on
`PATH` with Python 3.11 works with nothing set. Variables in the last table exist for the test harness and change
nothing in a real run.

## Where things live

| Variable | Default | Meaning |
|---|---|---|
| `OPENSWARM_DEV_ROOT` | unset (the carried tree) | a checkout's `src/rust`: the catalog, the SDK and the host workflow come from this working tree instead of the source tree the binary carries. For developing worlds in the repository |
| `OPENSWARM_CACHE` | `$XDG_CACHE_HOME/openswarm`, else `~/.cache/openswarm` | where the carried source tree unpacks (`support/<digest>/`) and the content store lives |
| `OPENSWARM_CAS` | `<cache>/cas` | the content-addressed store `repeat` resolves worlds, kits and specs from |
| `OPENSWARM_CONFIG_DIR` | `~/.config/openswarm` | provider keys (`keys/<provider>.key`) and the target allowlist (`targets.toml`) |
| `OPENSWARM_STATE_DIR` | `~/.local/state/openswarm` | host runs and leases per project (`projects/<name>-<hash>/`) |
| `OPENSWARM_ARCHIVE_TOKEN` | unset | the archive service's controller token, when the spec's `[archive]` is enabled; the spec's `archive.token_env` names another variable ([`ARCHIVE_CONTRACT.md` §3](../specs/ARCHIVE_CONTRACT.md#3-turning-it-on)). Read from the environment only, never from a file in the project, never sent to a host |

## Keys, hosts and images

| Variable | Default | Meaning |
|---|---|---|
| `OPENSWARM_KEY_FILE` | unset | the provider key file for a development run or `repeat --key-file`, when the spec's `gateway.key_file` and `openswarm key set` are not used |
| `OPENSWARM_SSH_IDENTITY` | `~/.ssh/id_ed25519` | the root identity for `--on ssh://root@HOST` |
| `OPENSWARM_GUEST_IMAGE` | `openswarm-guest:dev` | the guest image, instead of the spec's `sandbox.image` (`run --image` does the same) |
| `OPENSWARM_HOST_PYTHON` | the first of `python3.13`, `python3.12`, `python3.11`, `python3` on `PATH` that is 3.11 or newer | the Python the host workflow and the carried SDK run on |
| `OPENSWARM_PYTHON` | unset | the Python the Docker prototype launcher and the development world host use when `OPENSWARM_DEV_ROOT` is set (the justfile points it at the SDK environment) |
| `OPENSWARM_BIN` | `openswarm` on `PATH` | the binary `scripts/prototype.py` launches |
| `OPENSWARM_SWARM_BIN` | beside `openswarm` | the host `swarm` binary the `process` provider runs |

## Firecracker on a development host

Read by the provider's own tests and `openswarm bench`, not by `run --on`, whose kit carries its own paths.

| Variable | Default | Meaning |
|---|---|---|
| `OPENSWARM_FC_KERNEL` | `/opt/openswarm/kernels/vmlinux` | the guest kernel |
| `OPENSWARM_FC_DRIVES` | `~/.cache/openswarm/drives` | the guest root drives |
| `OPENSWARM_FC_CHROOT` | the jailer's default | the jailer chroot base |
| `OPENSWARM_FC_EVIDENCE_DIR` | `output/e2e/sandbox-firecracker` | where `bench --only firecracker` reads the provider journey's `evidence.json` |

## Building and testing

| Variable | Default | Meaning |
|---|---|---|
| `CARGO_TARGET_DIR` | `<repo>/.build/target` (the justfile's default) | cargo's output, kept outside `src/` so the repository's check graph stays valid |
| `UV_PROJECT_ENVIRONMENT` | `<repo>/.venv-rust-sdk` | the SDK's Python environment |
| `UV_CACHE_DIR`, `RUFF_CACHE_DIR` | `<repo>/.build/uv`, `<repo>/.build/ruff` | tool caches, outside `src/` |
| `OPENSWARM_EVIDENCE_DIR` | `<repo>/.runs/rust-migration/evidence/<UTC stamp>` | where `just e2e` journeys and native evidence land (`e2e/<test>/` under it) |
| `OPENSWARM_COMMIT`, `OPENSWARM_SOURCE_COMMIT`, `OPENSWARM_SOURCE_BUNDLE`, `OPENSWARM_SOURCE_BUNDLE_SHA`, `OPENSWARM_SOURCE_DIRTY`, `OPENSWARM_SUPPORT_SHA` | set by the build and by the binary | the commit and source bundle the binary carries, passed to the host workflow so a run host builds the kit from the same source. Not for setting by hand |
| `OPENSWARM_RESOLVER`, `OPENSWARM_LAB_BIN` | unset | test seams for the resolver and the lab client |
| `OPENSWARM_TEST_HARNESS`, `OPENSWARM_TEST_FAIL_PROBE` | unset | together, make the `process` provider report a named probe as failed so the preflight path can be tested end to end. Without the harness flag the probe variable is ignored with a note; with it, a run can only be stopped, never started |

## Related

- [A project's files](project-layout.md): the directories these defaults point at.
- [`RUST_STANDARDS.md`](../RUST_STANDARDS.md): the isolated build environment the Rust checks run in.
