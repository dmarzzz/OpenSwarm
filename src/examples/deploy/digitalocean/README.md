# A DigitalOcean host for OpenSwarm

Two ways to use this directory: as a **target plugin**, so `openswarm run --on NAME` leases and destroys hosts
for you, or by hand with Tofu and the host workflow (the second half of this page).

## Writing a target plugin

`openswarm run --on NAME` looks NAME up in an allowlist and runs that executable; it never searches `PATH`. A
plugin creates and destroys hosts. Everything else (the kit, the spec, the provider key, the run, the evidence)
stays with OpenSwarm.

1. Copy this directory outside the repository and rename `openswarm-target-example` to
   `openswarm-target-NAME` (the file name must be exactly that). It and its directory must not be writable by
   group or others.
2. Allowlist it in `~/.config/openswarm/targets.toml` (or `$OPENSWARM_CONFIG_DIR/targets.toml`):

   ```toml
   [targets.mydo]
   path = "/home/me/osw-target/openswarm-target-mydo"
   pass_env = ["DIGITALOCEAN_TOKEN"]   # the plugin's own credential, by name; never a model key
   ```

   A project may ship an `openswarm.targets.toml`; OpenSwarm only shows its entry as a suggestion and never
   runs it. Read the plugin, then copy the entry into your own file.

   `pass_env` cannot name an `OPENSWARM_*` variable ([refusals](../../../docs/reference/refusals.md#bad-config)), so a
   plugin that takes part in archiving reads its archive settings from a file of its own. The the deployment tooling
   `openswarm-target-do` (with `openswarm-cloud`) reads `OPENSWARM_ARCHIVE_URL` and `OPENSWARM_ARCHIVE_TOKEN` (the
   archive gate before `down`), `OPENSWARM_ARCHIVE_PULL_KEY` and `OPENSWARM_ARCHIVE_PULL_CIDR` (the archiver's fallback
   pull into each new lease) and the optional `OPENSWARM_ARCHIVE_PULL_PORT` (the provider's loopback port, default
   8791) from `~/.config/openswarm-viewer/archive.env`: `KEY=value` lines, mode 0600, and a file readable by group or
   others is refused. `OSW_TARGET_DO_ARCHIVE_ENV` names another path and reaches the plugin only when the entry's
   `pass_env` lists it. Without the file the plugin leases and destroys hosts with no archive gate and no pull access.
   The file may already exist (`the author's secrets helper` writes it); append the missing keys rather than
   replace it.

   ```sh
   umask 077
   mkdir -p ~/.config/openswarm-viewer
   cat >> ~/.config/openswarm-viewer/archive.env <<'ENV'
   OPENSWARM_ARCHIVE_URL=https://<ARCHIVE>/v1
   OPENSWARM_ARCHIVE_TOKEN=<CONTROLLER_TOKEN>
   OPENSWARM_ARCHIVE_PULL_KEY=ssh-ed25519 <ARCHIVER_PUBLIC_KEY>
   OPENSWARM_ARCHIVE_PULL_CIDR=<ARCHIVER_IPV4>/32
   ENV
   chmod 600 ~/.config/openswarm-viewer/archive.env
   ```
3. `openswarm run --on mydo --plan` shows what the plugin would create; `openswarm run --on mydo` runs.

### The protocol (`openswarm.target/1`)

One JSON request on stdin, one JSON reply on stdout, five operations (`plan`, `up`, `down`, `status`, `list`).
The reference, with every field, what OpenSwarm does with each answer and the TTL and teardown rules, is
[Target plugins](../../../docs/reference/target-plugins.md). `openswarm-target-example` here implements it over
`main.tf` in about 150 lines; it has no TTL watcher, so treat it as a starting point (the author's `openswarm-target-do`
in the deployment tooling adds the watcher, expiry tags with a reaper, and a power-off inside the droplet).

## By hand

This directory creates one Ubuntu 24.04 droplet with an SSH-only firewall. Its
host key is fixed before boot, so `openswarm-host` can check it strictly from
the first connection. Copy the directory somewhere outside the repository and
keep the Tofu state there. Nothing else in OpenSwarm depends on these files.

```sh
umask 077
ssh-keygen -q -t ed25519 -N '' -f root_ed25519        # root identity for openswarm-host
ssh-keygen -q -t ed25519 -N '' -f host_ed25519        # the droplet's SSH host key
export DIGITALOCEAN_TOKEN=...                          # from your own secret store
tofu init
tofu apply \
  -var "root_public_key=$(cat root_ed25519.pub)" \
  -var "host_key_private=$(cat host_ed25519)" -var "host_key_public=$(cat host_ed25519.pub)" \
  -var "ssh_cidr=$(curl -s https://api.ipify.org)/32"
tofu output -raw known_hosts > known_hosts

python3 -I /path/to/OpenSwarm/src/host/openswarm-host setup trial-3 \
  --host "$(tofu output -raw host)" --identity root_ed25519 --known-hosts known_hosts \
  --spec SPEC --kit KIT --kit-digest DIGEST
# then: run, export, close (src/docs/DEPLOY.md)

tofu destroy
```

The state file contains the host private key. Keep it private, and delete
`host_ed25519` and `root_ed25519` after `tofu destroy`. `tofu destroy` is the
only teardown, and nothing destroys the droplet for you. A powered-off droplet
still exists until you destroy it.

To use another provider, keep the same three outputs: a root SSH target, a
known_hosts line, and an x86_64 host with `/dev/kvm`. For example, a Hetzner
dedicated server or AWS metal instance with its own firewall rules can replace
this file. `openswarm-host setup` fails closed on a host without working KVM.
The cloud-init host-key block works on any image that runs cloud-init.

The provider lock file pins `digitalocean/digitalocean` 2.106.0. `tofu validate`
passed on 2026-10-14; nobody has applied this exact file yet.
