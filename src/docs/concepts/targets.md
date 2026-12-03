# Where runs go: targets

OpenSwarm's core is provider-neutral: a run needs one x86_64 Linux host with `/dev/kvm`, reachable as root over
SSH, running a kernel the admission policy has reviewed. Everything after that (the kit, the world drive, the
registration, the run, the live view, the export, the cleanup proof) is the same on every host. A **target** is
what gets that host. This page says how targets are built and why; the wire protocol is
[Target plugins](../reference/target-plugins.md).

## The decision

- **The core never learns a provider.** `run --on NAME` calls an allowlisted plugin with four operations (`plan`,
  `up`, `status`, `down`); the plugin never receives the model key, and OpenSwarm checks a host is gone by probing
  it itself, whatever the plugin claims. `--on ssh://root@HOST` is any machine already running.
- **Providers are first-class plugins in this repository**, under `src/targets/<provider>/`, each with offline tests
  against a scripted provider CLI. Google Cloud is the first (`src/targets/gcp/`); the DigitalOcean example in
  `src/examples/deploy/digitalocean/` moves here next.
- **The lease's lifetime belongs to the provider where the provider can enforce it.** Compute Engine deletes a VM at
  its `--max-run-duration`; a laptop that is off cannot leak a host. Where a provider cannot, the plugin must say so.
- **Capacity is found, not assumed.** A plugin walks its configured zones and the machine types that fit the plan's
  need, and takes the first that exists; a sold-out zone moves on instead of failing the run. Several providers in
  one `--on` (try GCP, then DigitalOcean) is the next step of the same idea.
- **Fast deploys are a cache, keyed by what the host runs.** A baked image holds a kit built from one kit source
  (the reviewed kernel too); `plan` offers it (`kit.prebuilt`) and OpenSwarm adopts it only after the host's kit
  manifest hashes to the digest. Every provider bakes from the same reproducible kit build, so an image is an
  optimisation, never a different artifact.

## Google Cloud (`src/targets/gcp`)

- **KVM:** nested virtualization on Intel N2 machine types (`--enable-nested-virtualization`), or a `*-metal` type
  with KVM natively. `up` returns only after the host reports `/dev/kvm` on its serial console; a host without it is
  deleted and refused.
- **Kernel:** Ubuntu 24.04 on Compute Engine boots the `-gcp` flavour, which the admission policy has not reviewed;
  cloud-init installs the reviewed generic release and reboots once (a baked image already boots it).
- **Host key:** read from the guest agent's guest attributes over the authenticated Compute API, not trusted on
  first use over the network.
- **Network:** one firewall rule per lease, tcp/22 from the controller's /32, re-pinned on `status`.

See [`src/targets/gcp/README.md`](../../targets/gcp/README.md) to set it up.

## What is not proven

- No run has reached a Google Cloud host yet (2026-10-15): the plugin passes its offline tests against a scripted
  `gcloud`, and the first live run is the next step.
- Nested virtualization costs VM start time and guest I/O against bare metal; it has not been measured for
  OpenSwarm's guests.
- The `-gcp` kernel has not been reviewed for the admission policy, so every fresh VM pays one reboot until an image
  is baked.
