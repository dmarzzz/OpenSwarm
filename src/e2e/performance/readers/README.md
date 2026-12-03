# Controlled Data API readers

PF-07 supplies four external readers: two continuous readers, one periodically
reconnecting reader, and one slow consumer. They exercise the existing provider
through an existing loopback HTTP tunnel. This measures transport load; it does
not score a run, prove native acceptance or establish the logging overhead gate.

## Invocation and readiness

From the repository root, with the output parent already present:

```sh
python3 -I src/e2e/performance/readers/__main__.py \
  --url http://127.0.0.1:8787 --rid CANONICAL_RUN_ID \
  --out .runs/readers-01 --duration-s 30
```

The endpoint must be a literal loopback IP with a port. DNS, remote addresses,
credentials, redirects and URL parameters are refused. The run ID is the
canonical row ID, not a directory alias. The driver accepts letters, digits,
underscores and hyphens, up to 128 characters. No response bodies, headers,
provider error text or model content enter its receipts.

The in-process API exposes a one-shot readiness event:

```python
ready = asyncio.Event()
load = asyncio.create_task(run_readers(url, rid, new_directory, settings, ready=ready))
# Race readiness against load termination and the caller's deadline. Readiness
# can precede a later failure; load termination must remain monitored too.
ready_wait = asyncio.create_task(ready.wait())
done, _ = await asyncio.wait((load, ready_wait), timeout=5,
                            return_when=asyncio.FIRST_COMPLETED)
if ready_wait not in done or load.done():
    ready_wait.cancel()
    load.cancel()
    await asyncio.gather(ready_wait, load, return_exceptions=True)
    raise RuntimeError("reader startup incomplete")
# The workload can now start under its own independent deadline. Its owner must
# retain both attempts and await/cancel load when the fixed workload ends.
```

Readiness requires all four connections to have validated a hello concurrently.
A closing connection stops counting before its bounded close wait. The durable
`readers_established` receipt precedes the event; first-hello and combined-ready
timestamps expose startup overlap. The event records a past establishment, not a
continuously healthy lease. Reconnect gaps and the slow reader's lag are
intentional. Native paired execution must coordinate reader startup and total
lifetime with the workload; this unit does not claim four watchers throughout a
scored interval. A standalone CLI consumer can observe `readers_established` in
`requests.jsonl` and must also monitor process termination and its own deadline.

## Bounds and accounting

Defaults are 30 seconds total, 30 seconds per connection, 20 seconds idle,
128 admitted requests, 64 MiB total body payload, 16 MiB per response and 1 MiB
per SSE frame. Reconnect cuts occur two seconds after hello; the slow reader
waits 100 ms before each read of at most 4 KiB. Every setting has a hard upper
bound and appears in a canonical, SHA-256-pinned settings record. Endpoint and
run identity are retained separately so equivalent paired settings share a hash.

All four readers share atomic request admission and payload reservations in one
event loop. Reconnect requests consume the same budget. Hello, gap, snapshot,
comment and event payloads all consume body limits. Header reads are bounded to
16 KiB; chunk lines and socket prefetch are independently bounded by the stream
buffer. Byte reservations may conservatively exhaust a shared cap while another
reader's bounded read remains outstanding; that attempt is incomplete.

`body_bytes` counts consumed, transfer-decoded SSE payload. It excludes HTTP
headers, chunk framing, TCP overhead and unconsumed prefetch. Validated header
bytes are separate. Neither counter measures the machine's total network
bandwidth; that requires the selected host NIC counters. Slow consumption happens
before socket-buffer reads, allowing StreamReader's bounded buffer to apply
backpressure. Requested and actual receive-buffer sizes are retained. The flood
fixture verifies a blocked server write; it supplies no native bandwidth result.

The global deadline is checked before dispatch, after connection, after pacing
and after body reads. A late returned body remains charged but cannot advance
an in-window cursor. Every offered request is either admitted or refused; every
admitted request gets a terminal receipt, including unsent attempts and failures.
`dispatched` means GET bytes were queued locally, not acknowledged by the server.
`reconnects` counts completed planned cuts, including a final cut whose successor
cannot be admitted before the deadline. Connection peaks count established local
socket handles; `peak_inflight_requests` also includes connecting attempts.

The exclusive output directory contains mode-0600 settings, a bounded fsynced
request ledger and a final result. Receipts include cursor, event, gap, skipped
sequence, payload, timeout, refusal and terminal counts. Partial frames discarded
at a planned cut or duration boundary are explicit. A valid early EOF is still an
incomplete fixed-duration live load. There are no retries after transport or
protocol errors. The first failure survives cancellation and close failures.
Cancellation awaits bounded connection cleanup before retaining the result and
re-raising. A missing final result, a failed durable write or unknown cleanup is
incomplete, never a successful lighter load.

These asynchronous bounds cover networking and local connection ownership. Disk
stalls and process death still require the [external guardian](../supervisor/README.md).
No local socket receipt releases a benchmark host claim or substitutes for native
cleanup, archive fencing or authoritative run evidence. The reader settings and
result schemas are local harness records, not A14 wire types.

## Provider contract and local proof

The contract owner is [LIVE_API](../../../docs/specs/LIVE_API.md); implementation
is [stream.rs](../../../rust/crates/openswarm-provider/src/stream.rs). This client
implements that provider's HTTP/1 SSE response, not general HTTP compatibility.
Every initial request sends `Last-Event-ID: 0`. Hello pins the canonical run,
current schema and retained range. Data IDs must be contiguous and agree with
envelope sequence and kind. A gap must be followed by the corresponding snapshot;
skipped sequences remain missing and are never counted as received events.
Unexpected snapshots, server cursor resets, duplicate IDs, malformed JSON,
compression, trailers and ambiguous framing fail closed.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -I -m unittest discover \
  -s src/e2e/performance/readers -p 'test_*.py'
python3 -I src/e2e/performance/readers/fixture.py \
  --out .runs/readers-fixture-01 --case flood
python3 -I src/e2e/performance/readers/provider_journey.py \
  --binary /absolute/path/to/openswarm --source-revision COMMIT_SHA \
  --out .runs/readers-provider-01
```

The HTTP fixture checks reconnects, gaps, caps, socket backpressure, late deadline
continuations and cancellation during close. The real-binary journey runs the
collector on its checked-in fixture, pins a canonical ULID distinct from the run
directory, then runs the actual provider. It explicitly changes only the owned
fixture row's `state` and `live` fields to keep SSE open for the fixed duration.
It records that change, binary hashes before/after, cursors and finite provider
exit/port readback. This is protocol integration proof on a local fixture.
