# Security control reconciliation

Scope: historical Python-runtime control inventory and evidence. Its TAP,
LiteLLM/Postgres and native receipts apply to their named legacy revisions.
They do not certify the current Rust implementation. The current
[roadmap](ROADMAP.md), [migration ledger](RUST_MIGRATION.md#gate-ledger) and
handoff track Rust acceptance and the cold campaign evidence.

Audit date: 2026-10-13. This reconciles every P1 through P14 and S1 through S18 requirement in
`note.md` against implemented code and retained observations.
It is a development gate record, not approval for hostile production tenants.
The baseline includes provider emergency cleanup at `92c2ca8`, its integration
at `43f1486`, bounded model admission at `cb16157`, and the diagnostic adapter
fixtures at `5e69ea0`. Later results must state their own source revision.

**Demonstrated** means the cited bounded fixture exercised that behavior on the
named environment. **Partial** means a requirement has implemented and tested
parts but the stated gap remains. **Blocked** means the current evidence prevents
the production claim. No row asserts resistance to every possible guest exploit.

## Evidence map

These are retained local working receipts under `.runs/`, which is ignored by
Git. Their filenames are evidence identifiers, not publicly downloadable links.
The audit catalog at `.runs/security-control-audit/receipts.json` records SHA-256
hashes. A release must file its exact receipts with the release and link the
resulting governed artifact. The
third development archive
retains the later strict timer, fifty-agent, wake and failed adapter evidence.
Failed attempts remain alongside successful ones.

| ID | Receipt | What was actually exercised |
|---|---|---|
| R | `linux-runtime/attempt-04.json` | Real Linux jailed executable guest: UID 1000, eleven confinement canaries, Python/shell/native Nanocodex compatibility, fork/background/deadline/output and unsafe-file cases; eight network checks. |
| N | `linux-network/attempt-02.json` | Live TAP/nft read-back, allowed traffic, nine denied raw-packet cases with kernel counters, and four denied host egress cases. |
| W | `linux-snapshot/attempt-04.json` | Pristine executable runtime, two restored clones, fresh identities/entropy/clocks, final-profile canaries, read-only shared inode and cleanup. |
| M | `linux-capacity/metrics-snapshot-01.json` | Cold/restore phases and verified VMM/cgroup idle/working samples; RSS is not aggregate unique memory. |
| D | `linux-device-limits/runtime-01.json` | Two real restored guests: 32 MiB direct reads and 8 MiB TCP transfers under configured drive/RX/TX buckets; exact byte counts/digests and cleanup. |
| U | `linux-services/attempt-03.json` | Distinct service UIDs, no supplementary groups or active capabilities, NoNewPrivs and scoped Unix RPC denials. |
| I | `linux-onebox/disconnect-04-output.json` | Three native guest agents through Mac CLI, client interruption/reconnect to the same worker job, nine actual mock-proxy requests, independent replay and cleanup. |
| Q | `linux-capacity/native-admission-01.json` | Fifty HTTP clients, 150 native LiteLLM/Postgres mock calls, bounded admission queue, exact reconciliation, absent/rejected revoked keys and service cgroup removal. This is not fifty guests. |
| C | `linux-capacity/run-50-04-controller/result.json` | Frozen `58be238` installed Mac/Linux path: fifty real Nanocodex guests, 150 mock calls, 50 accepted actions, exact replay and complete cleanup. Predates strict PIT-helper integration. |
| T | `linux-timer-integrated/matrix-01.json`, `controller-01/result.json`, `controller50-01/result.json` | Frozen `fdf3eaa`: eleven strict timer cases, three agents plus two world guests, and fifty cold Nanocodex guests. Each identified PIT helper shares its VMM quota; exact replay and all VMM/PIT teardown checks passed. |
| B | `linux-world/mixed-04-controller/result.json` | Same frozen core: three agent guests plus distinct live/replay world guests, nine mock calls, independent recorder/scorer agreement and all five VMMs cleaned up. |
| K | `model-integration/native-revoke.json` | Native key deletion followed by hashed-key database absence and rejected authentication. |
| X | `linux-mtls/server-01.json`, `linux-mtls/client-01.json` | Two Linux hosts, pinned mTLS identity/scope denials, exact replicated log and declared box-loss closure. Trusted scripted world, no guests. |
| G | `linux-world/attempt-01.json` | Eight sequential world guests: durable recorder/replay acknowledgement and hang/oversize/forged-fact/orphan/nondeterminism refusals. Separate-role mixed swarm integration remains a later gate. |
| E | `review-host-lifecycle/emergency-native-02.json` | Real paused guest with blocked control RPC: independent host kill, empty cgroup, absent VMM and RPC drain. Guest cohort proof remained explicitly unknown. |
| F | `review-host-lifecycle/edge-fd-4096-cap.json` | Actual Linux edge accepted at most 1,024 of 1,300 incoming connections with descriptor limit 4,096; no EMFILE callbacks and bounded header expiry. |
| H | `linux-capacity/doctor-assessment.json`, `security-control-audit/kvm-timer-observation.json` | Read-only host observations, including unproven physical mitigations and KVM timer threads outside VM cgroups. |

The retained fifty-guest attempts `controller-50-01-output.json` and
`controller-50-02-output.json` failed their completion gates. Cleanup was proven,
but that does not make either a successful fifty-agent workload. Attempt 04 (C)
subsequently passed with its own terminal receipt, recording and reconciliation.
Its 273 regular evidence files were copied and checked against remote digests;
an installed Mac controller independently replayed the recording. Earlier
failures remain retained. T independently validates the strict timer provider at
`fdf3eaa`; its fifty-guest recording has 53 inputs and 321 events, and all 273
regular run files were copied and hash-verified. Independent host readback found
no VMM/PIT process, no nft table and an empty service cgroup.
All model traffic above used a deterministic mock provider with simulated cost;
there is no real provider spending or general model-behavior result here.

## Principles

| Control | Status | Implementation and evidence | Remaining scope or gate |
|---|---|---|---|
| P1: untrusted code only in guests | Partial | `sandbox/runtime.py`, trusted PID 1, guest-only adapter capsules, and `guestworld/` bundle execution; R, G, B. Host built-in worlds are pinned trusted source. | B demonstrates mixed agent/world roles on its frozen revision. No arbitrary host import is allowed. Diagnostic adapters are not production admission. |
| P2: separate guest kernels and jailed VMMs | Demonstrated | `sandbox/firecracker.py` launches only the digest-pinned jailer, distinct UID, namespaces, root-owned chroot, cgroup and default VMM seccomp; R, I. | Applies to tested x86-64 Linux/KVM configuration. Physical host mitigations are independently blocked under S15. |
| P3: default deny | Partial | `sandbox/network.py`, guest final seccomp and UID/capability limits; N, R. Each TAP reaches only its edge port; sealed host egress grants exact service UID/address/port. | Firewall is explicitly installed for an admitted run and removed after cleanup. No claim that a provisioned but unsealed worker is isolated. Final adapter profiles require rerun probes. |
| P4: secrets only where used | Partial | Guest gets a fixed noncredential placeholder; edge attaches per-agent proxy keys; fresh identity after restore; `models/`, W, K, I. | Mock-only proof. A real provider key and provider-specific redaction/spend path have not been exercised. Root deployment can read protected proxy configuration; the literal one-process-only secret claim is stronger than current provisioning. |
| P5: infrastructure identity | Partial | Source TAP address identifies single-host agents; MCP sessions bind that identity. `mtls.py`/cross-host transport pin game/box identity; N, I, X. | Two-host guest swarms and their full distributed teardown are not yet demonstrated. X is a trusted transport proof. |
| P6: no self-reported facts | Demonstrated | Root PID 1 reports process status over owned vsock; host process/cgroup read-back and independent exact replay determine facts. `evidence.py`, `replay.py`, E, G, I. | Guest stdout is retained only as untrusted bytes. World projections are untrusted until validated and replayed; they are not root attestations. |
| P7: actual checks before start | Demonstrated | `GuestRuntime` requires final UID probes, live host/device/network read-back and sealed egress before an episode. R, W; negative unit and native drift tests. | This admission establishes the tested runtime profile, not production-host suitability. Every new executable/image/profile requires fresh compatibility and adversarial checks. |
| P8: bounded resources | Partial | Guest cgroups/tmpfs/rlimits, VMM memory/CPU/PIDs, drive/network token buckets, edge/ledger/service limits, deadlines and byte caps; R, D, F, Q, C, T. | T proves VMM plus identified PIT share quota on its pinned profile. Aggregate guest-induced CPU, individual tool limits, IOPS saturation and crash-time host disk reclamation remain open. |
| P9: distinct least-privilege services | Partial | World, edge, proxy, recorder, scorer and runner use distinct UIDs; bounded root broker owns VM operations; `service_process.py`, `runtime_broker.py`, U, I, B. | Lifecycle supervisor still requires root. Host service seccomp is not claimed. B establishes mixed guest-world service separation on its frozen revision. |
| P10: prove death before collection | Demonstrated | Root guest cgroup kill and reaping precede bounded collection; scratch wipe; host cgroup/PID/TAP read-back. R, E, I. Emergency death never fabricates guest cleanup facts. | Whole-controller crash/reboot recovery and automatic stale-jail/template garbage collection are not yet demonstrated. Unsafe/missing proof fails the run. |
| P11: append-only live recording | Partial | `journal.py`, separate `recording.py`, fsync/prefix comparison, resume and replay acknowledgement; G, I. | “Everything” currently means world input/events/config/final, accounting and retained guest outcomes. Full model token trajectories and independently shipped cross-host recording are not implemented claims. |
| P12: deterministic replay | Demonstrated | Fourteen historical world fixtures, pure engine, exact ordered inputs/events/final checks; `worlds/`, `replay.py`; G, I, X. | Arbitrary world bundles can fail determinism and are refused. This does not certify all future game code. |
| P13: fail closed | Partial | Unknown peers, wrong session/scope, failed preflight, malformed records and missing terminal evidence reject. X proves declared box-loss closure; E proves emergency stop. | Distributed whole-swarm box-loss teardown and controller-crash recovery remain unproven. Worker orchestration must continue to distinguish failed run from successful cleanup. |
| P14: no silent fallback | Demonstrated | Explicit Firecracker provider refuses unsupported/missing prerequisites; `rehearsal` records unsandboxed trusted scripted execution. `control.py`, `sandbox/firecracker.py`, I. | Mac is a controller, not a native Firecracker host. No container provider is substituted. |

## Concrete controls

| Control | Status | Evidence and open boundary |
|---|---|---|
| S1: jailer for each VM | Demonstrated | R/I and actual jailer/namespace/UID/cgroup read-back. Invalid paths/IDs/digests and failed launches refuse start. |
| S2: default seccomp | Demonstrated | Pinned Firecracker default filter, live VMM thread Seccomp read-back; no `--no-seccomp`. Guest filter is separate and tested. Host service seccomp is not implied. |
| S3: own kernel/minimal boot arguments | Demonstrated | Pinned Linux image and fixed provider boot recipe, no guest credential arguments, UART disabled; R/W. No ARM runtime proof yet. |
| S4: TAP fence | Demonstrated | N exact kernel rules/address/MAC read-back and raw-packet denials, plus real UID guest checks R. Negative IPv6 connectivity alone is not evidence of an nft drop. |
| S5: host egress deny | Demonstrated | N, I and exact UID/endpoint grants. Existing SSH response traffic is retained; blanket established outbound allowance is not used. Grants must be read back after proxy engine port changes. |
| S6: provider/virtual key separation | Partial | K/Q/I use fresh native virtual keys outside guests, conservative usage and verified revocation. Real provider-key leakage/spending test remains open; see P4. |
| S7: root facts over vsock | Demonstrated | Owned VMM peer/path, fresh challenge, root-only AF_VSOCK and strict bounded frames. R/W/E. User stdout never enters the fact schema. |
| S8: confinement before step one | Demonstrated | R/W require all final-profile canaries and real network checks before episode admission. Probe-only init never admits executable agents. |
| S9: guest limits and privilege | Demonstrated | R actual UID 1000, no supplementary groups/caps, NoNewPrivs, cgroup/rlimit/tmpfs, denied userns/ptrace/dmesg/vsock; fork exhaustion and descendant reaping. |
| S10: host limits/rates/serial | Partial | VMM CPU/memory/PID read-back, D drive/RX/TX rate proof, serial redirected to `/dev/null`, service/capacity hard caps. T accounts the identified PIT helper with its VMM; other guest-induced host work and operation-rate saturation remain unproven. |
| S11: warm pool/reseed/identity | Partial | W proves pristine snapshot plus two clones, VMGenID/entropy and identity after restore. A capacity-admitted warm pool, fifty warm agents and controller-crash recovery are not demonstrated. |
| S12: kill cohort before reading | Demonstrated | R root-owned full cgroup kill/reap before collection; E host emergency death retains unknown guest proof. Canceled control cannot indefinitely block host kill. |
| S13: replay/safe reads/misbehavior zero | Partial | R safe regular-file collection with no-follow/nonblocking descriptors, hard byte caps and root-owned copies; I/G exact replay. Unsafe evidence currently fails the run; universal per-agent “misbehavior = 0” scoring semantics are not implemented. |
| S14: Unix user per service | Partial | U/I/B scoped users, groups, NoNewPrivs, zero active caps, verified process limits, including mixed guest-world roles. Root lifecycle broker remains a trusted exception. |
| S15: production host mitigations | Blocked | Doctor reports production verification false. Cloud host reports `mmio_stale_data` vulnerable/no microcode and hypervisor-dependent mitigation evidence. Physical SMT, firmware and memory hardware cannot be attested from the nested guest. T does not resolve these physical-host observations. |
| S16: immutable base/thin scratch | Demonstrated | W actual root-owned 0444 digest cache, verified links and denied VMM write/chmod; fixed read-only root drive. Scratch is bounded guest tmpfs, not a disk COW layer. Build inputs/hashes retained; published reproducible image provenance remains open. |
| S17: tool time/output caps | Partial | Root-owned episode deadline and combined output cap cover all child tools; R deadline/output/background tests. MCP has bounded request time. Per-tool execution/output contracts across every adapter are not yet demonstrated. |
| S18: MCP identity | Demonstrated | Official MCP client tests and native Nanocodex tool discovery/action path; `mcp.py`, `edge.py`, I. Session identity comes from the TAP mapping, never caller headers. Cross-host guest use remains P5's separate gate. |

## Blocking production host observation

At 11:27:17 UTC on the capacity worker, a read-only scan found fourteen
`kvm-pit/1` kernel threads in host root cgroup `0::/` and
`min_timer_period_us=200`. The namespace-local name is shared by the threads;
it cannot establish which VMM owns one. Provider code verifies and limits the
VMM tasks on that earlier revision did not attribute these kernel timer threads
to the owned VM cgroup. That baseline's `cpu.max` result therefore excludes some
guest-induced host work. No resource settings were changed during that run.

The pinned [Firecracker production-host guide](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/docs/prod-host-setup.md)
recommends accounting for this timer work and review interrupt timing,
alongside physical mitigations. A safe fix needs reliable ownership attribution
despite PID namespaces, placement and live read-back before admission, hostile
timer-load measurement, and disappearance after teardown. Moving threads solely
because their names match would be unsafe on a shared host.

The [timer ownership investigation](legacy/KVM_TIMER_ACCOUNTING.md) explains why the
pinned VMM has no configuration-only PIT removal. Subsequent FD-pinning and
lifetime work became the strict provider at `fdf3eaa`. T passed its native
eleven-case matrix, mixed-world and fifty-agent journeys with verified quota
placement and helper disappearance. This closes identified PIT attribution on
that exact profile; it does not close S15 or bound all guest-induced host work.

## Independent tests and unresolved release gates

The local raw-TCP corpus in `tests/test_http_framing.py` exercises seven ambiguous
framing cases, an oversized header and four pipelined identity forgeries against
the actual pinned aiohttp edge. Malformed framing closes the connection without
dispatching either action, and identity is checked on every pipelined request.
It uses fresh loopback-only services and does not touch the Linux worker, guest
resources, model proxy or provider credentials. It complements the existing
connection/deadline/gzip tests; it is not exhaustive HTTP parser verification.

Before an RC: close S15 and remaining host CPU attribution; complete requested
adapter gates and repeat affected native workloads after runtime changes; specify the remaining
P11/S13/S17 policy scope; prove controller crash/recovery and cross-host lifecycle;
rerun installed-package and uncached Smithers checks on the exact candidate;
obtain the supported OS/Python CI matrix; audit guest/OS artifacts; file the exact
evidence, SBOM and provenance. Hosted GitHub CI has previously been blocked by
account billing before any job starts. That is missing CI evidence, not a pass.

No predecessor performance superiority is claimed. An equivalent comparison
needs the same host, pinned agent/model fixture, world seed/action stream,
resource and rate limits, launch schedule and accounting scope, with cold/warm
and preflight timing reported separately. Historical figures from different
VM sizing and hosts do not meet this gate.

A local comparison in `.runs/predecessor-parity-01/receipt.json` materialized
the exact predecessor commit `1e29369b4a48934dd6d9d6c537dbccfbc2944ff2` and
compared both pure reducers on all fourteen historical fixtures. Complete
canonical events and finals matched for every fixture. Alternating replay
timings only establish a local reducer benchmark setup; they do not compare
VM startup, agents, transport, accounting or concurrent swarms.
