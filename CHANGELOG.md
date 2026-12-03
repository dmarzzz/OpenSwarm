# Changelog

The Rust runtime's changes since its import from `openswarm-prototype` (2026-10-13), newest first, summarized
from the development history; the donor's own history is in
[`src/rust/CHANGELOG.md`](src/rust/CHANGELOG.md). The legacy Python runtime's entries follow under "Unreleased
(legacy)". There is no release.

## 2026-10-15

- Documentation reorganized around one index (`src/docs/README.md`): getting-started pages with recorded output,
  concept pages (architecture, threat model, sandboxes, determinism and replay, lifecycle), references generated
  or written from the code (CLI, spec, run record, project files, host requirements, clients, target plugins,
  environment, glossary, FAQ), a status page, a style guide, a link and reachability checker, and the legacy
  Python pages moved under `src/docs/legacy/`.
- `run --on` adopts a prebuilt kit the target names or the run host keeps by kit source; the plan folds the plugin's
  kit reply into its kit line; `run --on` waits for SSH on a fresh host before looking a kit up.
- `openswarm-host view`: a live viewer for a remote run, mirrored read-only from the host.
- An installed `openswarm` needs no checkout: the binary carries the catalog, the SDK, the host workflow and a bundle
  of its source; `compare` reads `run --on` exports; `sweep --on` runs arms on one lease; the DigitalOcean plugin
  re-pins its firewall to the controller's current address. Newcomer journey: 18 of 18 non-timing steps pass on a
  fresh droplet with the installed binary only.

## 2026-10-14

- `run --on TARGET` (`local`, `ssh://root@HOST`, allowlisted target plugins), `ps`, `logs`, `stop`, `down`,
  `key set`; the `openswarm.target/1` plugin protocol; the DigitalOcean example plugin and Tofu template.
- Per-run world drives: one kit runs any world; `openswarm world drive`; the kit carries no world.
- Projects: `new --from | --from-lab | --blank`, `init`, `openswarm.lock`, typed `params`, one-screen `check`,
  `play` with a determinism verdict under two hash seeds and a replay verdict; `sweep` with validated arms and
  matched seeds, `compare` with lab-equivalent and derived labels, `repeat` by digest, code mods and `build`.
- Lab worlds run end to end on leased hosts with real `gpt-6-luna` agents: 50 mapnet agents, 3,039 model calls,
  zero edge refusals after the vsock half-close and 429 retry fixes; guest lifetimes default to 24 hours; the
  ledger seals after the last call may finish; the world manifest travels as JSON; serial lab starts.
- Nix guest images (reproducible across rebuilds and fresh hosts), the host deploy workflow (`openswarm-host`
  with step receipts), the lab worlds catalog (mapnet, allocator, spinup, pixels ported; recall and market specs)
  and the WORLD_UX design.
- Newcomer end-to-end test: the scripted contract journey with a scorecard and a simulated first-time user with a
  friction report; monetary totals removed from it.
- The Docker prototype: a constrained Docker runtime on Docker Desktop and rootless Linux, the collector as the
  one reader of a run's records, the live API's `/v1/perf` routes with start sub-phase metrics, Grafana reading the
  live API directly; the Docker prototype acceptance campaign filed.
- Typed validation: experiments resolve before any launch side effect; the shared resolver across CLI, host, kits
  and sweeps (S3).
- Monetary accounting removed everywhere: no token pricing, no spend caps, no dollar fields; the bundled LiteLLM
  runtime retired (S0a, S0b). The gateway records raw usage and outcomes and every model call's exact bodies.
- The host workflow preserves diagnostics and performs cleanup after a failed execution (S1a).
- The product audit and the product roadmap S0 to S11.

## 2026-10-13

- The Rust workspace imported from `openswarm-prototype` at `146fd68` with immutable provenance
  (`src/docs/imports/claude.json`), the migration roadmap M0 to M8, Reth-derived standards, Smithers targets.
- The cold 50-agent native campaign on a Linux/KVM development host: 100 clean episodes, 300 accepted actions,
  exact independent replay, a bound Witness verdict, reconciled accounting, verified cleanup of 52 guests.

## Unreleased (legacy)

- Port the fourteen deterministic worlds and their historical replay fixtures.
- Add a durable input sequencer, strict replay, bounded HTTP edge, Python client
  and concurrent no-spend CLI rehearsal.
- Add a jailed Firecracker provider with pinned images, guest confinement and
  network probes, cold and warm lifecycle checks, bounded device rates and
  verified cohort teardown. Production-host security gates remain open.
- Add native LiteLLM/Postgres integration with per-agent virtual keys, bounded
  admission queues, durable reservations and conservative unknown-usage charges.
- Add a Mac CLI for persistent Linux worker jobs and reconciliation after a
  controller disconnect.
- Add packaged guest worlds, distinct world/recorder/scorer service users and
  fresh guest replay before accepting a final score.
- Add pinned Nanocodex, Codex, Claude Code and pi launch contracts with explicit
  per-adapter integration status, plus MCP, OpenEnv observer and ATIF export checks.
- Add authenticated replication fixtures, independent live recording, lab
  evidence export and pinned Smithers targets with source-bound receipts.

No release candidate has been published.
