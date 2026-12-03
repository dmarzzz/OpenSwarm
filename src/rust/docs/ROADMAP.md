# Roadmap

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

Each milestone ends in something that runs, with evidence. `docs/SPEC.md` is the contract; tickets live in
`.smithers/tickets/` and are built by `.smithers/workflows/build-ticket.tsx` (implement → check → review → fix).

## v0.1: first release candidate (now)

| # | Milestone | Done when |
|---|---|---|
| M0 | **Skeleton** | workspace, `just check`, CI gate, AGENTS.md, docs index; `openswarm --version` |
| M1 | **Engine** | Rust engine ports `engine.py` + `channels.py`; world protocol host; parity with a lab-recorded market game |
| M2 | **Worlds** | Python SDK, `market`, `commons`, `echo` worlds; `openswarm world test <world>` plays a scripted game locally |
| M3 | **World server + edge** | agent API, waits and wakes, MCP, observer API; per-agent sockets, identity tags, limits; `process` provider; 50 scripted agents end to end |
| M4 | **Gateway** | OpenAI Responses/Chat + Anthropic Messages passthrough, budgets, spend log, mock model |
| M5 | **Guest** | `swarm-init`, `swarm`, `swarm-run`, scripted client, nanocodex adapter, `guest/Dockerfile` (arm64 + amd64) |
| M6 | **apple provider** | VM per agent on macOS, no network, edge socket in, facts out; probes; 8 agents locally |
| M7 | **firecracker provider** | jailer, vsock only, ext4 drive by digest; E2E on a KVM host |
| M8 | **Orchestrator, records, replay, report** | `openswarm run/replay/report/doctor`; the run directory of SPEC §3.8 |
| M9 | **Hostile + bench** | hostile agent suite; `openswarm bench` → `bench.json`; `docs/BENCHMARKS.md` |
| M10 | **Release** | README, install.sh, release workflow (binaries, guest image, SBOM, attestations), SECURITY, CONTRIBUTING, CHANGELOG; tag `v0.1.0-rc.1` |

Order and parallelism: M0 first; then M1, M4 and M5 in parallel (they share only `openswarm-proto`); M2 after M1;
M3 after M1; M6 and M7 after M3 + M5; M8 alongside M6; M9 and M10 last.

## v0.2: fast
- Firecracker snapshot warm pool: restore instead of boot, VMGenID reseed, identity minted after restore.
- `apple` pre-started pool; measure and pick.
- Automated optimisation on `bench.json`: edge, world server and gateway hot paths; guest image size; spin-up.
- Codex, Claude Code and pi adapters as first-class clients.

## v0.3: many boxes
- Sequencer / replica split across processes, then boxes (the engine is already a replica of the input log).
- Edges over mTLS or WireGuard, per-game per-box credentials, namespaced identity in use.
- One swarm per box; `onBoxLoss` declared.

## v0.4: train
- Token-level capture at the gateway (OpenEnv's capture layer as the reference), ATIF trajectories.
- OpenEnv provider: `FirecrackerProvider` upstream with snapshot / restore / fork verbs proposed as an RFC.

## Later
- Proxy alternatives measured (issue #1 of the design repo): agentgateway, Bifrost, TensorZero, Envoy AI Gateway
  against our gateway on `bench.json`.
- World bundles from untrusted authors in their own microVM (the world program already talks only over stdio).
