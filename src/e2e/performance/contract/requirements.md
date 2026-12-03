# A14 consumer requirements

Status: PF-01 review input, 2026-10-16; not an accepted schema. The archive owner
defines A14 in `src/docs/specs/PERF_DATA.md`. The
coordination register
records joint acceptance. The full design is
[ADR-0005](../../../rust/docs/adr/0005-performance-optimization.md).

## Expected sources

| Source | Required evidence and boundary |
| --- | --- |
| External supervisor | Launch, phase deadlines, all-agent Ready cohort, first useful work and exact-work completion on one supervisor monotonic clock; every attempt retained. |
| Native controller and lifecycle helper | Admission, preparation, start, Ready and stop facts, root receipt timing, resource ownership and cleanup readback. |
| Every agent guest and episode | Guest identity/incarnation, init, forwarder and client startup; actual episode boundaries; delivered model/action latency and per-guest CPU/memory coverage. |
| Live and replay environment guests | Distinct identities; requested/running/ready markers, RPC and computation timing, resource limits and local clock domains. |
| Host services and relays | Edge, world, Witness, gateway, collector, provider and every root relay instance inventoried with ownership, readiness and measured intervals. Process/cgroup CPU and memory are attributed to the actual owners. Relay byte flow remains unchanged. |
| Edge, world queue and world transport | Authenticated request joins, input/event/RPC identity links, queue, decode/encode, compute and return timing; completions and all terminal failures. |
| Gateway | Logical calls and upstream attempts remain distinct; complete bounded validated decision projection, usage/accounting and provider status; upstream and caller E2E observations. |
| Required evidence writers | Journal, ledger and lifecycle receipt write/fsync durations; counts/bytes, backlog and recording failures. Required durability stays enabled. |
| Collector/provider and readers | Lag, processing, writes, reads, SSE backpressure/reconnects, CPU and I/O; four controlled reader identities in the baseline. |
| Entire benchmark host | CPU, memory, pressure, disk and external TX/RX; reconcile cgroup parent/child accounting and avoid summing the same traffic twice. |
| Post-run archive path | Packing, compression, upload, fallback, retries, gate and idle generation; remote archiver costs attributed to its own machine. |

Every expected entity is enumerated from the rendered kit and admitted cohort,
including per-agent relays and guest processes. Roles in this table are requirements,
not a claim that a fixed number of Linux processes has been confirmed. Incarnations
prevent restart histories from being merged. Shared cgroup membership and guest
versus host measurements remain distinguishable.

In the current native implementation, the
[root relays](../../../rust/crates/openswarm-sandbox/src/firecracker.rs) are Tokio
tasks in the helper process. The
[guest forwarder](../../../rust/guest/swarm-init/src/forward.rs) uses threads in
`swarm-init`. They need component startup, connection, byte and duration evidence,
but neither has an independent process RSS. Report shared process/cgroup memory
once, and label component-level attribution separately. Guest totals are contained
within the host VMM measurements; adding both would double-count resource use.

## Acceptance questions

- Durations have explicit units and local clock domains. Cross-machine timestamps
  are not subtracted without an alignment estimate and uncertainty bound.
- Request, call, attempt, source record and world input/event/RPC joins survive
  concurrency and retries. A11 owns their propagation; probes consume that identity.
- Scored observations and gateway decisions are complete within a finite admitted
  workload. "Uncapped" means no silent score truncation, not unbounded memory or disk.
- Producers use bounded nonblocking buffers. Dropped intervals and terminal capture
  failures remain visible; missing scored evidence rejects eligibility.
- Bounded interior spans have a declared sampling policy. Missing optional spans can
  limit attribution, but cannot become zero latency or an invented successful result.
- Offered, admitted, completed, failed, cancelled, timed-out and unsent work reconcile.
  Retries remain separate attempts; duplicate successful work is an error.
- Normalized live outputs and final bundle members have verifiable byte/hash parity.
  Partial trials retain approved diagnostics, first failure and ineligible status.
- Required journals, ledger, root receipts and authoritative verifier results remain
  acceptance evidence. Guest output and approved projections alone cannot prove it.
- Archive idle covers packing, uploads, fallback pulls and retry queues for the named
  host/lease generation. A stale true value cannot authorize reuse after new work.
- Adapters pin schema and fixture hashes. Unknown versions and missing required fields
  fail explicitly instead of being coerced into a successful performance result.

The counter/routing fixtures in this folder can be consumed immediately. A14 wire
fixtures, exact resource inventory, budget admission and authoritative evaluator
adapters remain open until their owners publish concrete handoffs.
