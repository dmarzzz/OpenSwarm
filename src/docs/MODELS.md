# Model access and raw usage

The working product is the [Rust gateway](../rust/docs/GATEWAY.md). It holds
provider credentials, enforces request/token limits and records raw usage without
calculating monetary costs. Its durable contract is described in
[RUST_ACCOUNTING.md](RUST_ACCOUNTING.md).

The Python broker below is a **compatibility and security-control reference**.
Its bundled LiteLLM runtime is retired: pinned LiteLLM 1.105.0 calculates costs
internally even when custom prices and budget reservations are removed. Its
native usage-log callback depends on that calculation. No verified supported
setting disables both. OpenSwarm no longer provides a runnable LiteLLM image or
mock deployment configuration, and `src/runtime/litellm/native.py` refuses before
provisioning. Old native recipes do not satisfy the current requirement to remove
cost calculation. Existing deployments are not stopped or migrated automatically;
key-revocation cleanup remains available.

The reference broker retains real HTTP/PostgreSQL tests with a synthetic proxy
usage table. They establish its local contracts, not current LiteLLM deployment,
Linux identity/permission enforcement, guest compatibility or native acceptance.

## Identity and request boundary

The edge supplies a verified `box/agent` identity to `ModelService.responses`.
Guest headers and JSON never supply identity. A client may use the literal SDK
placeholder `openswarm-no-credential`; the model route ignores it as identity and
rejects other guest credentials. World routes retain their stricter policy.

Only `POST /v1/responses` crosses this boundary. The service constructs fresh
upstream headers, forces an operator-selected model alias, uses a separate
per-agent virtual key and mints every call ID. Management, file, stored-response,
background, batch, hosted-tool and arbitrary proxy routes are not guest-accessible.
The trusted `ProxyControl` provisioning plane must not remain in the guest edge.
Its reference protocol provisions identity/model/RPM/TPM/concurrency controls;
it does not send monetary virtual-key limits.

The body contract accepts bounded inline text, messages, function/custom tools,
one namespace level, encrypted reasoning items, client-executed tool discovery
and the selected low reasoning effort. Tool discovery never executes on the
host; discovered definitions pass the same allowlist. Custom formats are bounded
inline Lark/regex grammars, also never executed on the host. Client identity and
cache annotations are discarded; the service assigns a run/agent-scoped cache
key. Hosted actions, remote input URLs, file references, routing overrides,
provider credentials, premium service tiers and unapproved models are refused.

`ModelPolicy` bounds input bytes, input tokens, output tokens and response bytes.
Defaults are 64 KiB of JSON and a 131,072-token input limit, following the captured
35,070-byte native request. These are policy bounds, not a claim about arbitrary
provider context sizes. The configured proxy must enforce the same model/output
bound. No OpenSwarm price table, token-to-dollar calculation or monetary balance
exists in this broker.

## Durable ownership and completion

The evidence contract is `openswarm.model-usage.v2`, in the PostgreSQL schema
`openswarm_usage_v2`. It records ownership, outcomes, raw tokens and matching
native usage. A fresh model database is required. Installation and open refuse
any database containing historical model-ledger tables; they never restart an
unresolved old run as new, read old amounts or mutate historical records.

1. Commit `model.admit` and enforce durable run/per-agent attempt caps in one
   transaction. A session advisory lock permits one service owner per run.
2. Commit `model.attempt` before transport dispatch. A crash in the window before
   the actual send still leaves a possibly dispatched attempt to reconcile.
3. Record `model.response` with status, bounded raw usage and completion facts.
   No prompts, provider keys or complete response bodies enter this ledger.
4. Join the `LiteLLM_SpendLogs` compatibility table by host-minted call ID **and**
   key hash. Read only model, status and token counts; never prices/spend. Exactly
   one successful record must match the complete, bounded response's served model
   and typed input/output counts. Missing, duplicate, malformed or contradictory
   usage is unknown and blocks the run.
5. Commit one terminal `model.call`. Exact duplicate settlement is idempotent;
   conflicting settlement fails. Never-dispatched work is cancelled. Possibly
   dispatched work without verified usage stays unknown.

The service owns response draining independently of the guest HTTP handler.
Consumer cancellation/disconnection stops delivery but continues bounded upstream
work and reconciliation. A stalled consumer has an eight-chunk queue and is
removed after one second of backpressure. Response, SSE event and line bytes are
bounded. Unknown usage after a timeout blocks the run.

Admission retains at most 128 waiting calls and one waiter per agent before
recording an attempt or contacting the proxy. Waiting has a fixed deadline;
cancellation removes the waiter without dispatch. Active calls retain global and
per-agent slots through settlement. Shutdown closes admission and drains owned
calls even when its caller is cancelled. Database transactions have a six-second
application deadline, including the shared connection queue, plus statement and
lock deadlines.

Losing the database connection poisons the owner and prevents new admission.
A new owner recovers interrupted work under the exclusive lock: never-dispatched
attempts become cancelled; possibly dispatched attempts become unknown and block
the run. Shutdown cannot erase that uncertainty or retry a dispatched call.

`await service.close()` returns evidence. `reconciled: true` requires no pending
attempts and no blocked run. The orchestrator must check this independently of
world replay and guest exit, then close the ledger and revoke virtual keys. A
database outage is unavailable evidence, never empty success.

## Reference integration and cleanup

Install the optional driver with `uv sync --extra models`. Tests use isolated
administrative credentials to call `PostgresLedger.install_schema(dsn)`. Runtime
`open()` never installs tables:

```python
ledger = await PostgresLedger.open(
    dsn, run_id, {"box/a": 1000}, policy_hash=policy.digest, max_attempts=1000
)
service = ModelService(ledger, policy, private_proxy_origin, agent_virtual_keys)
```

A deployment would require an administrator-owned usage schema, limited edge
DML privileges and only the selected read-only raw-usage columns of the proxy
table. The native scripts describe that proposed v2 role split; it has not been
accepted against a fresh native proxy. The retired LiteLLM recipe is not a way
to satisfy this requirement. Use the supported Rust gateway for new runs.

The edge awaits `service.responses(agent, body)` and consumes the response's
status, content type, attempt ID and byte iterator. Call `await response.aclose()`
in a `finally` block on downstream disconnect. Do not cancel service-owned tasks
or close the transport before `service.close()` drains them.

`ProxyControl.revoke()` retains key ownership until two bounded readbacks pass:
admin `GET /key/info` reports the hashed key absent/deleted, and the same route
rejects that virtual key with `401 token_not_found_in_db`. An echoed delete list
or database absence alone is insufficient. Raw keys remain in bodies or auth
headers, never URLs or receipts. Up to eight readbacks run concurrently with a
20-second aggregate deadline after the 10-second delete. Lost replies can be
reconciled; cancellation/readback failure retains unresolved ownership. This
contract targets the formerly pinned single-worker proxy; it does not prove all
caches of an arbitrary multi-worker deployment reject a key.

## Verification and historical evidence

Set `OPENSWARM_TEST_POSTGRES_DSN` to an owned disposable PostgreSQL instance and
run `uv run --extra models pytest tests/test_model_accounting.py`. The fixture
creates/drops isolated databases and a synthetic usage-log table. It checks
transactions, concurrent admission, owner exclusion, restart, exact usage joins,
consumer cancellation, legacy-schema refusal and HTTP edge-to-ledger journeys.
`tests/test_model_edge.py`, `test_model_policy.py` and `test_proxy_control.py`
cover identity, parser/request limits and key lifecycle separately.

The October 13–14 v1 campaigns remain historical evidence, including native
role checks, Nanocodex wire compatibility and transport-retry investigations.
Their monetary reports are not recomputed or rewritten and do not accept v2.
The former recipe and detailed campaign account remain in Git history at
`4e98217` (`src/docs/MODELS.md` and `src/runtime/litellm/`). Pinned fixtures and
mock tool scenarios remain regression inputs; guest output is never score
proof. Current deployment acceptance must use exact current source/image pins,
actual host readback, model request completion, replay and independent cleanup.
