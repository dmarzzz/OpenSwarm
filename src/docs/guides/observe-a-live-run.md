# Observe a live run

A run can be watched while it plays, from the plan before any guest boots to the sealed bundle at the end, through
one read-only HTTP API on the host. Two services provide it: the collector, the only process that reads a run's
records, which merges them into one ordered event stream under `<run>/live/`; and the live API server (`openswarm
provider`), which serves what the collector wrote and nothing else. Producers never wait for either, and nothing
flows back into a run. This page starts both for a development run, points at what a host run already gives, and
names the routes a viewer or a scraper uses. The protocol, `openswarm.events/1`, is
[`LIVE_API.md`](../specs/LIVE_API.md).

## Prerequisites

- A run in progress or finished under a runs directory (`openswarm run`, or the Docker prototype launcher, which
  starts both services itself and prints the API URL).

## 1. Start the collector for a run

```sh
openswarm collector runs/<run id>
```

The collector follows the run directory's records as they are appended, folds high-rate kinds, assigns the stream
`seq`, and writes `live/stream.jsonl`, `live/row.json`, `live/snapshot.json` and `live/cursor.json`, plus two
projections: the call bodies under `live/calls/` when the gateway records them, and the performance samples under
`live/perf/`. It keeps following until the run is sealed, and resumes after a restart with every `seq` kept.
`--once` polls once and exits; `--idle-timeout` gives up on a run whose records have stopped growing without a seal
(default one hour). `--archive` writes the archive bundle at the seal whatever the plan says ([the run
record](../reference/run-record.md#the-archive-bundle)).

## 2. Serve the runs

```sh
openswarm provider --runs runs/
```

```text
ready http://127.0.0.1:8790
```

The server binds loopback TCP (`--bind 127.0.0.1:0` picks a free port; the ready line says which) or a unix socket
(`--socket PATH`, mode 0600). It reads only what collectors wrote under each run's `live/`, the runs directory's
names and an optional `host.json`, and, for a sealed run's bundle, that run's `manifest.json` and digested
`bodies.jsonl`. It never opens a record file directly and never writes.

## 3. Watch

| Route | Returns |
|---|---|
| `GET /v1/host` | the host's identity, readiness and capacity |
| `GET /v1/watch?state=planned,booting,live,sealing` | server-sent events: every run row matching the states, then each change |
| `GET /v1/runs/<rid>` | the run's row with its snapshot, the reduced state at head; reducing the stream gives exactly this |
| `GET /v1/runs/<rid>/plan` | the plan as written |
| `GET /v1/runs/<rid>/stream?snapshot=1` | server-sent events: `hello`, the snapshot, then the ordered event stream, live until the seal; `Last-Event-ID` resumes |
| `GET /v1/runs/<rid>/events?since=<seq>` | a page of events after `since`, at most 5,000 |
| `GET /v1/runs/<rid>/calls/<call>` | one model call's recorded request and reply bodies, when recording was on |
| `GET /v1/perf/metrics`, `/v1/perf/samples`, `/v1/perf/summary` | the performance catalogue, recorded samples and percentile summaries |
| `GET /v1/runs/<rid>/bundle` | the complete download once the run is sealed: the archive bundle when archiving is on, else the live data as one tar |

`<rid>` is the run's id from the row (a ULID minted at the plan); the run directory's name answers too. A viewer
watches the live rows for the overview, then streams the run in focus. Every event says which channel it
came from, so a reader can tell what a host measured from what a guest claimed; only the Witness verdict says a run
verified. A run can opt out of live watching with `[observe] live = false` in its spec, and then nothing reads its
records until it seals.

```sh
curl -N 'http://127.0.0.1:8790/v1/watch?state=live'
```

## A host run

`openswarm run --on TARGET` follows its run with one live line (agents ready and acting, actions, model calls, raw
tokens, every 10 seconds) and `openswarm logs RUN -f` follows the controller log. For the full picture,
`openswarm-host view RUN --port 8788` mirrors the run's record from the host through rsync's read-only sender as the
operator, every 2 seconds, into a local viewer, copying only what the viewer reads (receipts, the Witness, world
stats, edge access, gateway usage) and never the secrets, the drives or the kit. It can start any time after `setup`
and shows the guests starting, the world opening, every action and call, and the seal
([`DEPLOY.md`](../DEPLOY.md#viewer)). `openswarm view [RUN]` does the same from a project. The viewer is developed
in the author's separate viewer repository (`openswarm-viewer`, not published); `openswarm` carries a pinned copy
([provenance](../../viewer/PROVENANCE.md)).

## Grafana

`src/ops/grafana/` holds a dashboard that reads the live API's `/v1/perf` routes directly (start sub-phases per
guest, actions, calls, latency), with no log shipper in between ([its README](../../ops/grafana/README.md)).

## What the API is not

- Not a history server. A run's data stays on its host's disk until the host is torn down; collecting every bundle
  before teardown is the operator's rule, and indexing many hosts is a hub's job.
- Not a file browser. The bundle exposes the record's sanitized views and recorded model bodies, not the raw run
  directory; full client logs stay local record files.
- Not a control plane. No route reaches a producer; replays run in the client.

## Related

- [`LIVE_API.md`](../specs/LIVE_API.md): routes, event shapes, the three sequences, the snapshot reducer, the bundle.
- [The run record](../reference/run-record.md): the files the collector reads.
- [`src/rust/scripts/perf/README.md`](../../rust/scripts/perf/README.md): the performance metric catalogue and the
  independent extraction oracle.
