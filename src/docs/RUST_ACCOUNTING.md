# ADR: durable model-call accounting without monetary costs

Effective 2026-10-14, at the owner's direction, OpenSwarm does not calculate token
costs. The gateway has no price table, dollar estimate, financial reservation,
spend total or monetary cap. It records raw usage and request outcomes and enforces
RPM/TPM limits. This decision supersedes the earlier monetary design in this
file's Git history and the audit's F03 pricing-repair recommendation.

Simulation currencies and world scores are unrelated to model-call accounting.
Historical evidence remains immutable; its former dollar fields are historical
claims, not values the current runtime computes or aggregates.

## What is retained

The gateway alone holds provider credentials. Infrastructure-bound edge identity
still gates each request. Before attaching a credential or forwarding a call, the
gateway durably records admission and dispatch. It owns the call through provider
response, client disconnect, settlement, recovery and seal. Removing prices does
not weaken identity, storage bounds, request-policy restrictions or cleanup.

The journal records raw token reservations for rate limits, not money. Input
reservation uses the rewritten request size, framing overhead and explicit media
ceiling; output is clamped to the configured bound. Reservations enter the sliding
RPM/TPM window. Known provider usage replaces the token estimate; unknown or
uncertain outcomes retain conservative token accounting and block acceptance.
These are workload limits, not a promise about a provider invoice.

## Formats and compatibility

The active gateway journal is **format 2**. It removes monetary fields from
reserve/settle records and summaries. Opening a format-1 active journal fails;
start a new run with the new runtime. Never silently migrate, relabel, overwrite,
or reinterpret a priced journal. Source and image pins must agree for native kits.

`spend.jsonl`, `--spend`, the development `/spend` route and `proto::Spend` retain
legacy names for path/API compatibility. Their current contents are model-call
usage only: time, identity, request/call IDs, route/model, status, raw input/output/
cached tokens, duration and outcome basis. No `usd`, `nusd`, `usd_reserved`,
`heldNusd` or `spentNusd` is emitted. Reports and live views do not sum monetary
fields even when reading historical records.

`prices_file`, `agent.usd`, `total_usd`, `usd_per_agent` and `usd_total` are
unsupported configuration. Unknown fields fail rather than silently appearing to
provide a control. Model-body recording remains independently bounded and cannot
substitute for the call journal.

## Durable state and recovery

- One bounded append-only JSONL journal and one exclusive run lock. Unknown fields,
  duplicate fields, sequence gaps, invalid transitions, torn lines and unsafe paths
  refuse; invalid bytes remain available for diagnosis.
- Admission and dispatch are synced before forwarding. Mock calls have admission
  and mock settlement without provider dispatch. Every admitted call has at most
  one terminal settlement.
- A valid provider usage outcome retains raw counters. Absent/malformed usage is
  unknown; a dropped in-flight call or interrupted owner is uncertain. Those
  outcomes remain explicit failures, never successful zero usage.
- A provider failure with no usage is an `upstream_error` settlement (2026-10-17,
  after E2E-2 run B' met a 429 `insufficient_quota` on every call): an HTTP 4xx/5xx
  whose error body was read whole, or a stream that ends in `response.failed` or
  `error`. It settles at zero tokens, releases the reservation, keeps its place in
  the agent's RPM window, counts as the agent's `failed` call and does not block.
  The settle and its `spend.jsonl` line carry the provider's error type or code
  (`error`, at most 64 bytes of `[A-Za-z0-9_.-]`, else `http_<status>`), never the
  message or body. Reported usage still settles as usage. An unreadable error body,
  a stream cut short without a failure event, and a stream that forwarded output
  (any `delta` event) before failing, which may have been billed, stay unknown. The record is
  additive within format 2: earlier lines are unchanged, and a reader older than
  this outcome refuses a journal that contains one.
- Reopen validates the complete journal, immutable policy and run identity, rebuilds
  request/token windows, and resolves incomplete calls as uncertain with a block.
  It never resends a recorded dispatch.
- Write/sync/lock failure stops admission. Existing calls attempt terminal recording;
  missing durable evidence prevents completion. Bounded queues, logs and summaries
  retain their existing limits.
- Stop-admission/drain reconciles usage records against journal settlements, syncs
  them, appends the digest-bound seal, then publishes summaries. A visible seal
  without successful durable publication is insufficient.

The policy hash binds journal format, request policy, mode, upstream, model
allowlist and request/token bounds. It contains no provider key or price schedule.
Key rotation and adjustable storage limits retain their documented behavior.

## Completion contract

The existing eight-field `LedgerSummary` seam remains compatible: `complete`,
`reconciled`, `calls`, `heldReservations`, `unknownSettlements`,
`uncertainSettlements`, `budgetViolations`, `storageFailures`. Here a reservation
is an outstanding request, and settlements concern usage/outcomes. The historical
`budgetViolations` name is a compatibility field fixed at zero; no financial
budget exists. Raw token rate refusals remain observable request outcomes.

The detailed summary additionally records the seal, report reconciliation,
journal digest, blocked state, secrets profile, format, run, sequence and per-agent
`calls`/`open`. No monetary balances exist. Native completion still requires zero
open requests, no unknown/uncertain outcomes, no storage failures, unblocked state,
reconciled records and a published seal. Native archive verification can inspect
historical format-1 zero-hold evidence without performing monetary calculations;
the running gateway cannot resume it.

## Trust and validation

The seal detects damaged/stale/incomplete records under the gateway's ownership
assumptions. It is not an attestation against compromised gateway identity or root.
Externally anchored Witness work remains a separate roadmap item.

Tests must exercise actual HTTP admission/response paths, usage parsing, restart,
interruption, failed storage, token-rate recovery, report reconciliation and seal
publication. No test should replace money with a fake known zero. The release
journey runs real CLI agents through a mock provider, then report/replay/cleanup;
actual native/provider acceptance remains separately revision-bound.
