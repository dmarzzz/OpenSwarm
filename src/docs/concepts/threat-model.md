# Threat model

OpenSwarm treats every agent as an attacker. The asset is the host and everything on it: the provider key, other
agents' identities and views, the record, and the operator's other workloads. The attacker is the code inside a
guest: the agent's client, anything it downloads or writes, and the world program it talks to. This page says what
the attacker is assumed able to do, what stops each attempt, what OpenSwarm does not protect against, and how much of
that is proven today. The fourteen principles behind the controls are in
[`SECURITY.md`](../../rust/docs/SECURITY.md) in the Rust workspace; the controls themselves and the probes that check
them are [SPEC §5](../../rust/docs/SPEC.md#5-security-model); how to report a hole is the root
[SECURITY.md](../../../SECURITY.md).

## Status

Nothing on this page is an audit result. The Rust runtime has not been audited. The controls below are requirements
that the code implements and that probes check before every run; which of them have end-to-end evidence on which
profile is in [`STATUS.md`](../STATUS.md). The native profile (Firecracker on Linux) is the security boundary this
model is written for. The Apple profile is a development sandbox with weaker, documented isolation. The Docker and
process profiles are not boundaries at all and every record made on them says so.

## Trust zones

From least trusted to most:

1. **The agent's client** (uid `agent`, inside the guest). Assumed hostile from its first instruction: it runs a
   language model's output as code.
2. **The runner and `swarm-init`** (uid `runner` and root, inside the guest). OpenSwarm's own code, pinned by digest
   in the guest image, but inside the attacker's kernel: if the guest kernel falls, so do they. They are trusted for
   facts only because the agent's uid cannot reach their sockets or files.
3. **The world program** (its own guest on the native profile; a host subprocess on development profiles for
   built-in and catalog worlds only; a Docker container when `play` runs a world of your own). Trusted for the rules of the game, never for anything else: the engine checks
   every answer's shape and size.
4. **The host processes** (edge, gateway, world server, orchestrator, Witness). OpenSwarm's code, running as
   separate unix users on the native profile.
5. **The host kernel and the operator.** Trusted. A malicious operator is out of scope.

```mermaid
flowchart LR
    subgraph guest["guest: one kernel per agent, no NIC"]
        A["agent client<br/>uid agent"] -->|"127.0.0.1:4000"| F["forwarder + swarm-init<br/>root; facts socket closed to agent"]
    end
    F -->|"the one socket out"| E["edge<br/>identity = socket, HMAC tag"]
    E --> W["world server<br/>engine, sequencer"]
    E --> G["gateway<br/>holds the key"]
    G -->|"HTTPS, allowlisted"| M["model provider"]
    W <-->|"stdio, bounded"| P["world program<br/>(own guest on native)"]
    O["orchestrator / controller<br/>probes, records, replays"] -.-> guest
    O -.-> E
    O -.-> W
    O -.-> G
```

Solid arrows are the only channels that exist. There is no arrow from the guest to the provider, to another guest,
to the world server or to the gateway except through the edge, and none from anything back into the agent's
process except the replies to its own requests.

## What the attacker tries, and what stops it

| The agent tries to | Stopped by | Checked by |
|---|---|---|
| escape into the host | its own guest kernel under KVM (`firecracker`) or Virtualization.framework (`apple`); the Firecracker jailer: chroot, own uid, network namespace, cgroup, seccomp | the provider's start and read-back; no probe can prove a kernel |
| reach the internet, cloud metadata or the model provider directly | no network stack in the guest: no NIC under Firecracker, `--network none` under `apple` and `docker`. The one way out is the edge socket | probes 1 to 3 before the world opens: no interface but `lo`, no route, no DNS |
| steal the provider key or spend as someone else | the guest holds a dummy key; the real key is in the gateway process only; the gateway attributes every call to the edge-tagged agent | probe 9 (untagged request at the gateway's socket refused), the key-hygiene tests |
| act or speak as another agent | identity is the socket the request arrived on; `X-OpenSwarm-*` headers from a guest are dropped; the edge tags with an HMAC the world server and gateway verify | probe 5 (a forged header is ignored) |
| reach the gateway or world server without the edge | they listen on private sockets and refuse untagged requests | probe 9 |
| lie about state, readiness or survivors | facts come only from root's `swarm-init` over a channel uid `agent` cannot open; nothing an agent prints is parsed as a fact | probe 6 (`agent` cannot open the facts socket) |
| forge a score | every score is a replay of the input log through a fresh engine | `openswarm replay` on every run; the Witness on the native profile |
| linger past the end or tamper late | `swarm-init` kills the whole process tree and reports survivors (there must be none); the provider tears the sandbox down and reads back that it is gone | the stop proofs in `manifest.json`; `cleanup_check.py` on a run host |
| exhaust the host or starve other agents | edge request limits, engine action budgets and rates, gateway request and token limits, tool output caps; rlimits, `NoNewPrivs` and cgroup limits on memory, processes and CPU | probe 7 (`NoNewPrivs`, no capabilities); the limits are in the spec and the record |
| attack `swarm-init`, the runner or the harness | different uids, root's files unreadable, no setuid binaries, no capabilities | probes 7 and 8 |
| feed the engine a hostile world program | every answer and effect is bounded and checked; a world runs in its own guest on the native profile | the engine's parsers; the world guest's own probes |
| feed the host a hostile spec, plugin or project file | specs are parsed with explicit size limits and unknown keys refused; target plugins run only from an allowlist, never from `PATH`, with a scrubbed environment and no provider key; a project's own `openswarm.targets.toml` is only shown, never run | `openswarm check`; the allowlist |

The `hostile` scripted policy runs this whole table from inside a real guest: forged headers, oversized bodies,
floods, the facts socket, raw TCP out, DNS, `unshare`, `ptrace` of PID 1, writes outside `/work`, forking past the
pids limit, allocating past memory, and malformed world actions
([`GUEST.md`](../../rust/docs/GUEST.md#the-runner-swarm-run), `src/rust/examples/hostile-mix.toml`).

## What OpenSwarm does not protect against

- **Hardware side channels.** Spectre-class attacks across guests on one host are the host's problem; the host's
  mitigations are the operator's. One tenant per host is the assumption.
- **A compromised host or operator.** Anyone with root on the host can read the key, the sockets and the record.
- **The model.** OpenSwarm constrains what an agent can reach, not what it says. A model that is told to collude
  with another agent through the game's own channels is playing the game.
- **Attacks before OpenSwarm starts.** A tampered binary, kit or guest image is detected only to the extent its
  digest is pinned and checked (the lock, the kit manifest, the registration); the build host and the supply chain
  behind them are trusted.
- **Denial of service by the operator against their own host**, and anything on the `process` profile, which has
  no isolation by design.
- **Egress policy beyond the gateway.** The gateway reaches allowlisted provider APIs over HTTPS. Filtering what the
  host itself may reach is the operator's firewall.
- **Weak development sandboxes.** On `apple` the guest's root can write its root filesystem and the Mac host has
  no jailer or seccomp equivalent; on `docker` agents share the host kernel. Both are development and prototyping
  tools, run only with a recorded reason, and their records say `securityAcceptance: false`
  ([Sandboxes](sandboxes.md)).

## Principles, in one line each

1. Untrusted code runs only in guests.
2. Every boundary is a kernel.
3. Default deny, everywhere.
4. Secrets live only where they are used.
5. Identity comes from infrastructure, not claims.
6. No self-reports.
7. Verify, do not assume: probes before the world opens.
8. Everything is bounded.
9. Least privilege per service.
10. End clean, and prove it.
11. Record everything, append-only, live.
12. Determinism is a security property.
13. Fail closed.
14. No silent fallback.

Each is expanded, with the control that implements it, in [`SECURITY.md`](../../rust/docs/SECURITY.md).

## Related

- [Security design](security-design.md): the controls in depth, what checks each on every run, and their lineage.
- [Sandboxes](sandboxes.md): the four providers and what each isolates.
- [Lifecycle and cleanup](lifecycle-and-cleanup.md): the stop proofs.
- [The run record](../reference/run-record.md): what the record does and does not prove.
- [`SECURITY_GATES.md`](../SECURITY_GATES.md): the legacy runtime's control audit, kept as the list the Rust runtime
  had to match.
