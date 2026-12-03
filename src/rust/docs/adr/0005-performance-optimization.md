# 0005. Measure and optimize native swarm performance from retained evidence

Status: implementation authorized (2026-10-16). Local implementation has started; archive handoffs, paid performance budgets and live acceptance remain open.

## Context

A single retained 100-agent native run reached all durable Ready facts in 19.773 s from the first agent START
(speed100c, 16 October 2026, DigitalOcean sfo2, g-32vcpu-128gb, runtime 430f5b0). This is not a repeated baseline.
The run archive plan, RM-0006, owns native publication, request identity, the performance data contract, collector
projections, retention, archive routes and the viewer. Performance work must use that path.

## Decision

1. Instrument every host service and VM, retaining local-clock startup, resource, request and evidence timings.
2. Use approved A14 diagnostics, complete scored E2E observations and bounded gateway decision evidence.
   The archive owner implements schemas, collection, bundles, partial retention and viewer projections.
3. Run a finite 100-agent, three-episode workload with live model calls. A fixed external evaluator checks
   exact work, authoritative verifier outcomes and complete measurement evidence.
4. Calibrate paired comparisons before a bounded startup search; confirm the frozen finalist on fresh pairs.
5. Keep native trust boundaries and required durability. Codec/IPC changes require a measured bottleneck.

## Consequences

- Performance owns probes, workload, supervisor, evaluator and campaigns, with explicit archive handoffs.
- Archive R1's accepted data slice precedes the complete performance baseline. Query/CDN and production
  graphs can follow independently of offline scoring.
- Optional diagnostic loss is visible; loss of scored observations or decision evidence rejects eligibility.
- Paid execution requires fixed limits and a retention policy that handles storage failure beyond workload TTL.
- Proposed overhead and improvement margins must be tested against baseline noise, not treated as results.

Full decision and interactive graphs: ADR v3.
Shipping-plan sources: RM-0005.

Coordination: implementation register. RM-0004 remains paused.
