# Run on a cloud host

At the end of this page a project's spec has run on fifty Firecracker guests on a leased Linux/KVM host, with real
model calls, and its sealed record is in `runs/<run>/export` on the laptop. `openswarm run --on TARGET` does the
whole thing: it leases the host, puts the software and the world on it, registers and runs the swarm, follows it
live, exports the record and proves the cleanup. This page sets up the one thing it cannot do alone, which is get a
machine. The host workflow underneath is [`DEPLOY.md`](../DEPLOY.md); the plugin protocol is
[Target plugins](../reference/target-plugins.md).

## Prerequisites

- A build of `openswarm` on `PATH` and a project ([Quickstart](quickstart.md) steps 1 to 5).
- `ssh` on `PATH`. OpenSwarm makes a root key per lease; nothing else about SSH is configured by hand.
- A provider key for the spec's `gateway.mode` (`openai` for the catalog's lab experiments), stored with
  `openswarm key set openai < FILE`. There is no spending cap in OpenSwarm; set one at the provider.
- One of: a DigitalOcean account and token (the example plugin), or an x86_64 Linux host with `/dev/kvm` you reach
  as root over SSH ([Host requirements](../reference/host-requirements.md#the-native-profile-a-linuxkvm-host)).

## 1. Get a target

### A DigitalOcean droplet through the example plugin

A target plugin is an executable that creates and destroys hosts. OpenSwarm runs it only from an allowlist, never
from `PATH`, with a scrubbed environment, and never sends it the provider key. The repository ships one for
DigitalOcean, written over OpenTofu, in `src/examples/deploy/digitalocean/`.

```sh
cp -r src/examples/deploy/digitalocean ~/osw-target
mv ~/osw-target/openswarm-target-example ~/osw-target/openswarm-target-do
chmod -R go-w ~/osw-target
mkdir -p ~/.config/openswarm
cat >> ~/.config/openswarm/targets.toml <<'EOF'
[targets.do]
path = "/home/me/osw-target/openswarm-target-do"
pass_env = ["DIGITALOCEAN_TOKEN"]
EOF
export DIGITALOCEAN_TOKEN=<token>
```

The plugin needs `tofu` on `PATH` ([OpenTofu](https://opentofu.org)). The file and its directory must not be
writable by group or others, and the name must be exactly `openswarm-target-<name>` for `--on <name>`. `pass_env`
names the plugin's own credential, by name; the provider key is never among them.

> [!CAUTION]
> The example plugin has no TTL watcher. A droplet it created exists, and is billed by DigitalOcean, until
> `openswarm down --on do` succeeds, even if the laptop that created it is off. Check `openswarm ps` before
> closing the lid.

### A host you already have

```sh
ssh-keyscan HOST >> ~/.ssh/known_hosts
ssh root@HOST true
```

`--on ssh://root@HOST` uses that host with the identity `OPENSWARM_SSH_IDENTITY` or `~/.ssh/id_ed25519`; its key
must already be in `~/.ssh/known_hosts`. `down` leaves the machine running. `--on local` is this machine itself, as
root, on Linux with `/dev/kvm`.

## 2. Store the provider key

```sh
openswarm key set openai < ~/openai.key
```

The key is read from stdin (never from an argument) and written to `~/.config/openswarm/keys/openai.key` at mode
0600. `run --on` hands its path to the host workflow, which seals it on the run host for the gateway's user alone. It
never reaches a plugin, a guest, a log or the record.

## 3. See the plan

```sh
cd road-trust
openswarm run --on do --plan
```

The plan prints what the run needs with no side effects: the host size the cohort requires (fifty agents of 1 vCPU
and 1 GiB, two world guests, the services, a kernel reserve, and a build floor of 8 vCPU and 16 GiB when the kit is
built there), what the plugin would create, the kit (built from this commit on the host, or a prebuilt one the
target or the host already holds), the world drive and the models. Native cold starts run
eight at once (`sandbox.start_parallel = 8`, the kit helper's bound).

## 4. Run

```sh
openswarm run --on do
```

The run goes: lease (the plugin's `up`, or a lease already held with enough time left), the kit (built on the host
once per commit, about 395 seconds measured once on 2026-10-15, or fetched when prebuilt), `setup` (connect, probe the
host's KVM and cgroups, admit the cohort, transfer and verify the kit), `run` (register as root, start the services,
start the guests, open the world), with one live line while it plays: agents ready and acting, actions, model calls,
raw tokens, polled every 10 seconds. At the close the record is exported, every file checked against the host's
manifest, and copied to `runs/<run>/export/` with `lineage.json` beside it; then `close` revokes the controller's
key. The host stays up for the next run until `down` or the lease's TTL (`--ttl`, default 3 hours).

A cold `run --on` on a fresh droplet, kit build included, took about 18 minutes end to end on 2026-10-15, and fifty
guests about 9 minutes to start serially on a 40 vCPU host on 2026-10-14. Both are single measurements from
`notes/LOG.md`, not a benchmark. Ctrl-C ends the controller, stops the run's services on the host, checks for
survivors there and re-probes the host.

## 5. Compare, then tear down

```sh
openswarm compare runs/ --lab
openswarm ps
openswarm down --on do
```

`compare` reads the export like any record and labels it. `ps` shows this project's runs on hosts and the leases it
holds with their time left. `down` stops any live run, calls the plugin's `down`, records the reply as the plugin's
claim, and then probes the host's address itself: the host is gone only when port 22 answers at none of three probes
10 seconds apart, or a different host key answers. A host that still answers is reported as not down, whatever the
plugin said.

## While it runs

```sh
openswarm ps                 # runs and leases: state, time left, kits
openswarm logs RUN -f        # the controller log, followed
openswarm view [RUN]         # the 3D viewer at http://127.0.0.1:8788/, live (the newest run by default)
openswarm stop RUN           # end a run: services stopped, survivors re-probed
```

`view` mirrors the run's record from the host every 2 seconds over the operator's SSH (receipts, the Witness, world
stats, edge and gateway lines; never `secrets/`, the drives or the kit) and the stage replays it about 4.5 seconds
behind, so calls that land in one mirror pass keep their true spacing. The viewer is the copy `openswarm` carries,
pinned to one commit of the author's separate viewer repository (`openswarm-viewer`, not published) ([provenance](../../viewer/PROVENANCE.md)); no other
checkout is needed, and `OPENSWARM_VIZ` names another `osviz.py` to run instead. `view` can start any time after
`run` prints `setup`.

A run in which no agent acted (no action, whatever the services, replay and record say) ends `inert` with exit code
3 and prints each agent episode's state, CPU time and peak memory, never `completed`.

The controller calls the plugin's `status` every two minutes while it holds a host and before `logs` and `stop`, and
the DigitalOcean plugin re-pins the host's firewall to the controller's current address on each call, so a laptop
that changes networks mid-run keeps its connection. The host workflow's step receipts live under
`.runs/host/<run id>/receipts/` ([`DEPLOY.md`](../DEPLOY.md#the-steps-and-their-receipts)).

## Next steps

- Run several arms on one lease: `openswarm sweep --on do --vary 'world.params.inventedPenalty=[1, 4]'`
  ([Sweeps, compare and repeat](../guides/sweeps-and-compare.md)).
- Watch the run from the laptop ([Observe a live run](../guides/observe-a-live-run.md)).
- What the export holds ([The run record](../reference/run-record.md#the-export-of-a-host-run)).
- When something refuses ([Troubleshooting](../guides/troubleshooting.md)).
