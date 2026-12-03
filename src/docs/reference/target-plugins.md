# Target plugins

A target plugin is an executable that creates and destroys hosts for `openswarm run --on NAME`. OpenSwarm owns
everything else about a run on that host (the kit, the spec, the provider key, the run, the evidence, the teardown
check); the plugin owns the machine. This page is the protocol, `openswarm.target/1`, the allowlist that names a
plugin, what OpenSwarm does with each reply, and the rules a plugin must keep. The copyable example, for
DigitalOcean over OpenTofu, is [`src/examples/deploy/digitalocean/`](../../examples/deploy/digitalocean/README.md).

## The allowlist

`run --on NAME` looks `NAME` up in `~/.config/openswarm/targets.toml` (or `$OPENSWARM_CONFIG_DIR/targets.toml`) and
runs the executable it names. It never searches `PATH`.

```toml
[targets.do]
path = "/home/me/osw-target/openswarm-target-do"
pass_env = ["DIGITALOCEAN_TOKEN"]
```

| Key | Meaning |
|---|---|
| `path` | the executable, whose file name must be exactly `openswarm-target-<NAME>`; it and its directory must not be writable by group or others |
| `pass_env` | the environment variable names the plugin receives, by name: its own cloud credential. The provider key is never among them and cannot be named here |

A project may ship an `openswarm.targets.toml`; OpenSwarm shows its entry as a suggestion and never runs it. Read the
plugin, then copy the entry into your own file. The allowlist, not a sandbox, is the boundary: a plugin runs as the
user who typed the command.

## The protocol

One JSON object on stdin, one JSON object on stdout (the last line that parses as an object), with `"ok": true` on
success or `"ok": false, "error": "..."`. Stderr goes to `plugin.log` in the project's state directory
(`~/.local/state/openswarm/projects/<name>-<hash>/targets/<NAME>/`). The plugin runs in that directory with a
scrubbed environment (`PATH`, `HOME`, `USER`, `LANG`, `TMPDIR` and its `pass_env` names), no inherited descriptors and
an empty temporary working directory.

| Operation | Request | Reply |
|---|---|---|
| `plan` | `need` (`vcpus`, `memory_mib`, `disk_gib`, `arch`, `kvm`, `agents`, `build`, `kit`), `ttl_s` | what it would create (`size`, `region`, ...); no side effects. May name a prebuilt kit it can provide (`kit.prebuilt`) |
| `up` | `lease` (an id OpenSwarm chose), `need`, `ttl_s`, `root_public_key`, `ssh_cidr` (`auto` means the controller's public address) | `host`, `port` (22), `host_key` (`ssh-ed25519 AAAA...`), `expires_at` (unix seconds) |
| `status` | `lease` | `state`: `up`, `gone` or `unknown`; a plugin that firewalls SSH re-resolves the controller's address here |
| `down` | `lease`; `archive_gate` (optional, below) | `verified` and a `readback` (for example each resource's HTTP 404) |
| `list` | | `leases` |

## What OpenSwarm does with the answers

- **`up`.** OpenSwarm installs nothing on the host itself; the plugin must authorize `root_public_key` for root on
  the new host (cloud-init `ssh_authorized_keys`, or the provider's SSH-key resource) and report the host's SSH host
  key. OpenSwarm makes a fresh root key per lease and sends only its public half. It writes the reported host key
  into its own `known_hosts` before the first connection (trust on first use) and records the fingerprint in
  `openswarm.lock`; fix the host key before boot, as the example does with cloud-init, so the key reported is the
  key the host presents.
- **The TTL.** `ttl_s` is the lease's time to live (`--ttl`, 15 minutes to 6 hours, default 3 hours). Enforcing it
  is the plugin's job: the host must not outlive `expires_at` even when the controller's machine is off. OpenSwarm
  refuses to start a run on a lease without enough time left ([`lease-short`](refusals.md#lease-short) gives the
  need), reuses a lease that has, and cuts a leased run's controller 15 minutes before `expires_at`: it kills the
  controller, stops the run's services and exports the evidence first, then collects and pushes the bundle only
  with the time left, best effort ([`lease-short`](refusals.md#lease-short)).
- **`status`.** Called every two minutes while a run holds the host, and before `logs` and `stop`. A plugin that
  firewalls port 22 to the controller's address should re-resolve that address on each call, so a laptop that changed
  networks keeps its connection; the DigitalOcean plugin adds a changed /32 to the lease's firewall.
- **`down`.** The reply is recorded as the plugin's claim. OpenSwarm then probes the host's address itself and calls
  the host gone only when nothing accepts on port 22 at three probes 10 seconds apart, or a different host key
  answers. A host that still answers is reported as not down, whatever the plugin said.
- **`archive_gate` on `down`** (optional and additive, #8 A13). What OpenSwarm's own archive gate
  ([`ARCHIVE_CONTRACT.md` §5.4](../specs/ARCHIVE_CONTRACT.md#54-the-teardown-gate)) decided before this `down`:
  `passed` (the gate ran and every gated run is stored), `overridden` (`--discard-unarchived` discarded runs, which
  OpenSwarm printed and recorded), or `not-gated` (the project does not archive, and the `down` of a lease whose `up`
  never answered). A plugin with a gate of its own may skip it for `passed` and `overridden`. A plugin that does not
  know the field ignores it: the example plugin reads only `lease` from a `down` request.

## What a plugin never gets

The model provider key, the root identity's private half, any path on the controller, and any environment variable
not named in `pass_env`.

## State

OpenSwarm keeps its side under `~/.local/state/openswarm/projects/<name>-<hash>/` (`OPENSWARM_STATE_DIR`): the
leases per target, the host run receipts and `runs/<run>.json`. Nothing about a host lives in the project directory,
because a cloned project is untrusted input. `openswarm ps` reads this state; `openswarm down --on NAME` ends every
lease of this project on that target, or `down` with no target ends them all.

## Writing one

1. Copy `src/examples/deploy/digitalocean/` outside the repository and rename `openswarm-target-example` to
   `openswarm-target-<NAME>`.
2. Implement the five operations over the cloud API or an infrastructure tool. The example does it over OpenTofu
   with one directory per lease under `leases/`.
3. Enforce the TTL out of band: a tag the provider's scheduler can reap by expiry, a watcher on an always-on host,
   or a power-off timer inside the machine. The example has none of these.
4. Allowlist it, then `openswarm run --on <NAME> --plan` shows what it would create and `openswarm run --on <NAME>`
   runs.

Another provider works the same way: the three things OpenSwarm needs from a host are a root SSH target, a host-key
line, and an x86_64 Linux machine with `/dev/kvm` ([Host requirements](host-requirements.md)).
