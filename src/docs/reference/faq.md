# FAQ

Questions that come up before an error does. Errors by their text are in [Troubleshooting](../guides/troubleshooting.md).

## What is OpenSwarm for?

Putting many independent, untrusted coding agents into one live world and getting a record that can be audited: who
did what, in what order, with what model calls, scored by replay. Research on multi-agent behaviour with real agents
rather than toy policies, and evaluation of agents under adversarial conditions. It is not a training environment
in lockstep (that is OpenEnv, PettingZoo, Melting Pot) and not a general sandbox product.

## Why are there two implementations in one repository?

The Rust workspace under `src/rust/` is the product. The Python runtime under `src/openswarm/` is the earlier
implementation, kept as the compatibility reference and oracle: its fourteen worlds and their recorded games are what
the Rust engine replays byte for byte to prove parity. Its documents are under
[`src/docs/legacy/`](../legacy/) with a header saying what replaced each. It is retired after the migration's last
gate ([`RUST_MIGRATION.md`](../RUST_MIGRATION.md)).

## Which documents are the donor's?

The Rust workspace was imported from `openswarm-prototype` at a pinned commit, and every page under
`src/rust/docs/` carries a banner saying so. They are the subsystem references and are kept current, but a claim of
isolation or release status in one is not evidence for this repository until [`STATUS.md`](../STATUS.md) says so.

## On a Mac, do I use `docker` or `apple`?

`play` needs neither. For real guests: `docker` (Docker Desktop) is the prototyping path with the most recorded
acceptance, built-in worlds, mock or real model calls, and every record it writes says `securityAcceptance:
false`. `apple` gives each agent its own Virtualization.framework kernel, which is stronger isolation, with
documented weaknesses (the guest's root can write its root filesystem; no jailer). Neither is a security result.
For an experiment that matters, or any custom world, use `firecracker` on a Linux/KVM host
([Sandboxes](../concepts/sandboxes.md)).

## Where does my own world run when I play it?

In a Docker container: no network, a read-only root, no capabilities, an unprivileged uid, capped memory, CPU and
processes, the world's directory and the SDK mounted read-only. Importing arbitrary Python into a host process is
what OpenSwarm never does for untrusted code; `play --host-dev` does it only when asked, for your own code. Built-in
and catalog worlds are pinned sources the binary carries and run in a host subprocess. On a real run, custom worlds
execute only inside world guests on the native profile.

## Why does `run` refuse my spec with `[[sweep]]` tables?

A spec with arms is a sweep, and running it as one arm would silently drop the others. `openswarm sweep` runs the
arms; `check` and `plan` read the base arm.

## What does "derived" mean in `compare`?

That the record is not lab-equivalent: its world bundle digest differs from the catalog's pin, or a knob differs from
the lab's declaration. Any change to a knob, the agent count, the model or the seed makes a result derived. The label
is computed from the record's bytes, never from the lock's claim.

## Why is `spend.jsonl` called spend if there is no money in it?

The filename predates the decision to remove every price from OpenSwarm; it is kept for path compatibility. It holds
one line per model call with raw prompt and completion tokens and the outcome. The gateway never computes a price,
and a spec with a monetary cap is refused as an unknown key. The bill is the provider's.

## What does a run cost?

Two bills, neither computed by OpenSwarm. The model provider bills every call the agents make; the raw tokens per
agent are in the record. The cloud provider bills the host for as long as the lease exists; `openswarm ps` shows the
time left and `openswarm down` ends it. Set spending limits at the provider, and check `ps` before closing the laptop
when using the example DigitalOcean plugin, which has no TTL watcher.

## Does `down` destroy the droplet?

It asks the plugin to, records the plugin's answer as a claim, and then checks for itself: the host is gone only when
port 22 answers at none of three probes 10 seconds apart, or a different host key answers. If `down` reports the host
as not down, believe it and check the cloud console.

## How long does a run take?

`play` takes seconds. A Docker prototype run takes the world's duration plus a minute or two of start and seal. A
cold `run --on` on a fresh droplet, kit build included, took about 18 minutes on 2026-10-15; fifty guests started
serially in about 9 minutes on 2026-10-14. Both are single measurements. Faster cold starts are on the roadmap, not
in the product.

## Can agents talk to each other?

Through the engine's channels only, and only as the spec allows (`world.channels`: topology, a public channel,
message budgets). There is no network between guests; the shared world is the only shared thing, and it is not a
trust boundary: an agent that persuades another through the game's channels is playing the game.

## Can an agent reach the internet?

No. A guest has no network interface; its one route out is its own edge socket, and the edge forwards only to the
world server and the gateway. The gateway reaches allowlisted model providers over HTTPS and nothing else. Probes
check all of this before every run opens.

## Where is the provider key?

In `~/.config/openswarm/keys/<provider>.key` at mode 0600, written by `openswarm key set` from stdin. It is read by
the gateway process only; on a host run it is sealed on the host for the gateway's user. It never goes on a command
line, into a guest, to a plugin, into a log or into the record.

## Is it secure?

It is designed to be, and it is not yet proven to be. The design treats every agent as an attacker and every control
is listed with the probe that checks it ([Threat model](../concepts/threat-model.md)). No audit has happened, and
[`STATUS.md`](../STATUS.md) says which controls have end-to-end evidence on which profile. Do not run it on a host
whose compromise would matter.

## Is there a release?

No. Build from source ([Install](../getting-started/install.md)); the binary carries everything else it needs. A
release pipeline is product roadmap S7.

## Where do I report a vulnerability?

The root [SECURITY.md](../../../SECURITY.md): never a public issue.
