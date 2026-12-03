# Security model

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

OpenSwarm treats every agent as an attacker. These principles bind every change. [SPEC §5](SPEC.md#5-security-model)
lists the controls v0.1 implements and the probes that verify them before a world opens; when this page and the spec
disagree, the spec wins and this page is fixed. The long-form design note records how the principles
were first written, for a multi-box design with a tap network and LiteLLM; v0.1 replaced both (ADR
[0002](adr/0002-no-network-in-guests.md), [0003](adr/0003-own-gateway.md)).

- **P1 · Untrusted code runs only in guests.** Agents and their tools run in sandboxes; a world program runs as its own
  process that speaks only JSON lines on stdin/stdout (SPEC §3.4). The host runs only our code, pinned by commit.
- **P2 · Every boundary is a kernel.** With `firecracker` and `apple`, each agent gets its own guest kernel. Firecracker
  runs under the jailer: chroot, its own uid, a network namespace, a cgroup, seccomp.
- **P3 · Default deny, everywhere.** A guest has no network stack: no NIC with `firecracker`, `--network none` with
  `apple` and `docker`. Its one way out is its own edge socket. Only the gateway talks to the outside, and only to
  allowlisted provider APIs over HTTPS.
- **P4 · Secrets live only where they're used.** The provider key lives only in the gateway process (SPEC §3.7). A guest
  holds a dummy key; the per-run HMAC key that tags requests lives only in the host processes that sign or check it.
- **P5 · Identity comes from infrastructure, not claims.** An agent *is* the socket it connects through: the edge
  creates `run/sock/<agent>/edge.sock` before the sandbox starts and hands exactly that socket to exactly that sandbox
  (SPEC §3.2). Requests carry no identity; any `X-OpenSwarm-*` header from a guest is dropped. The edge tags what it
  forwards with `x-openswarm-agent` and an HMAC over (agent, request id); the world server and the gateway refuse
  anything without a valid tag.
- **P6 · No self-reports.** Scores are replays of the input log. Facts come from root's `swarm-init` over a separate
  facts socket the agent's uid cannot open (vsock port 4001 with `firecracker`). An agent's own output is never parsed
  as facts.
- **P7 · Verify, don't assume.** Probes as root and as uid `agent` run before the world opens (SPEC §5): no interface
  but `lo`, no route out, no DNS, forged identity headers ignored, the facts socket closed to the agent, NoNewPrivs and
  no capabilities. Any failure means no start, and every result is in `probes.jsonl`.
- **P8 · Everything is bounded.** Edge request limits, engine action budgets and rates, gateway limits (`rpm`,
  `tpm`, max output tokens, model allowlist), tool output caps, message budgets, and rlimits and cgroup limits on memory,
  processes and CPU. Every parser has an explicit size limit.
- **P9 · Least privilege per service.** On Linux the orchestrator starts the edge, the gateway and the world server as
  separate processes, each as its own unix user (SPEC §3.1). Until that is built, `openswarm run` runs them as one
  non-root user and refuses root, so the `firecracker` provider (which needs root) is not available to it. The world
  program is sandboxed.
- **P10 · End clean, and prove it.** `swarm-init` kills the agent's whole process tree and reports survivors (there
  must be none); the provider tears down and reads back.
- **P11 · Record everything, append-only, live.** Input log, event log, raw model usage log, probes; the manifest is checked
  before the run is reported.
- **P12 · Determinism is a security property.** The engine is pure (no clock, no I/O, randomness only from the seed),
  so a run is replayable byte for byte, auditable and scorable after the fact.
- **P13 · Fail closed.** An untagged or unknown caller is refused. A failed check means no start.
- **P14 · No silent fallback.** `sandbox.kind` is required. `docker` (shared kernel) and `process` (no isolation) run
  only with a `sandbox.reason`, and the record says so.

## Attacker inside a guest → what stops it

| The agent tries to | Stopped by |
|---|---|
| escape into the host | its own guest kernel and KVM or Virtualization.framework; Firecracker jailed and seccomp-filtered (P2) |
| reach the internet, metadata or the provider directly | no network stack in the guest; probes 1–3 prove it before the world opens (P3, P7) |
| steal the provider key or make model calls as someone else | it holds a dummy key; the gateway holds the real one and attributes usage to the edge-tagged agent (P4, P5) |
| act or speak as another agent | identity is the socket; `X-OpenSwarm-*` headers are dropped; probe 5 checks a forged header (P5) |
| reach the gateway or world server without the edge | they listen on private sockets and refuse untagged requests; probe 9 (P5, P13) |
| lie about state or timing | facts come only from root over the facts socket, which uid `agent` cannot open; probe 6 (P6) |
| forge its score | the score is a replay of the input log (P6, P12) |
| linger or tamper late | cohort kill with a survivor report, provider read-back (P10) |
| exhaust the host or starve others | edge, engine and gateway limits; rlimits and cgroups in the guest (P8) |
| attack `swarm-init` or the harness | different uid, NoNewPrivs, no capabilities, root's files unreadable; probes 7–8 (P7) |
| feed a hostile world program bad input | the engine checks every answer, bounds every frame and trusts none of it (SPEC §3.4) |

Reporting vulnerabilities: see [`SECURITY.md`](../SECURITY.md) at the repository root.
