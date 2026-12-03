# 0006. Run archive: one sealed bundle per run, kept by an opt-in archive service

Status: pending approval (2026-10-18)

v2 was approved 2026-10-16; v3 records RM-0006 rounds R1 and R2 as built and one open decision (D18).

## Context
A run's data lives on the host that played it and disappears when the host is torn down. Leased hosts are short
lived, so past runs cannot be replayed, compared or audited later, and nothing tells an operator which runs exist
across machines. The live API (`src/docs/specs/LIVE_API.md`) is a live source, not a history server. The
performance work (ADR-0005) needs the same data retained, with request ids and native collection.

## Decision
- Archiving is opt-in: an `[archive]` block in `openswarm.toml`, off by default (live data only); a run can opt out.
- The collector stays the one reader of the record. With archiving on, it writes one bundle per run,
  `<run>/archive/bundle.tar.zst` (`openswarm.bundle/2`, owned by `src/docs/reference/run-record.md`), after the replay
  check and cleanup. Native hosts publish approved `public/` projections; the collector reads only those.
- A generic contract (`src/docs/specs/ARCHIVE_CONTRACT.md`): register a host, an upload grant, one presigned PUT to
  `inbox/<target>/<lease>/<rid>.tar.zst`, a sealed notice, and a teardown gate. One run id everywhere: a ULID
  minted at plan time.
- Partial runs (v3, A13): a run that fails or is interrupted after it started still seals a partial bundle carrying
  the first failure (`collector --final` when nothing sealed); `bundle.json` carries `partial` and
  `failure {kind, message, atMs}`, the notice `partial` and `failure_kind`; the archiver stores them (migration 0013) and leaves partial runs out of the lag figures. A run
  refused before admission is never announced; `push.json` says `failed: no bundle: <phase>` when nothing sealed;
  the host reports `archiveIdle`.
- The gate (v3): the store decides when the archiver is unreachable (A3-GATE); the plugin's `down` receives
  `archive_gate` and honours `passed` and `overridden`; the reaper (DV-5, built, off) retires rows on its own
  DigitalOcean readback, an accepted exception to contract §5.1; the tag sweep is the backstop (finding 12: its
  timer landed in the role on 2026-10-18, off until a read-only token, not yet deployed to archiver-01).
- The pull (v3, AR-7-FIX): the inbox object, then the host's bundle file over the read-only rsync key, then the
  provider, then salvage; the plugin reads `~/.config/openswarm-viewer/archive.env`.
- Reads (v3, decision 8): `POST /v1/archive/query` runs read-only SQL over the `archive` views through a SELECT-only
  role, and `GET /v1/archive/perf/summary`; the Parquet lake and DuckDB wait until a question needs them.
- Safety (v3): `archiver drill` rebuilds the catalog from `raw/` in a scratch schema and compares, monthly; a live
  null against a bundle value is `behind`, not a mismatch (decision 9); `archiver restore <rid>` from Spaces.
- The archive service (catalog, queue, blob store, read API, status page, host registry) and its deployment are
  private, in `openswarm-viewer` and a separate deployment repository.

## Open decision
- D18: call bodies enter the bundle and `live/calls/` unscreened on both layouts. The seal digest guards their
  integrity; the gateway's key redaction is the only guard against a leak. Options: digest only (today); the
  record's screen at seal in the bundle writer, which then ships bytes no reader can check against the seal and
  catches only `sk-` keys, key and socket paths and endpoints; screening at the archiver on ingest with `raw/` kept
  sealed. Proposed default: screen at seal, pending a decision. Until decided, bodies ship as today and `bodies = false`
  keeps them out.

## Consequences
- Archiving adds no work to a running run; probes, collection and watchers share one ≤ 2% observation budget
  measured by ADR-0005's harness. Partial bundles and the pull add work only after a run ends.
- Changes to the collector, gateway or native host change the kit source, so baked images are rebuilt per batch.
- Measured 2026-10-17 on sfo2 g-32vcpu-128gb and archiver-01 (E2E-3, 100 agents, 600 s, mock gateway, so 200
  calls and 0 actions): run C (r1017-110357) secured 42.9 s and archived 88.9 s after seal; a cross-run query over
  7 runs in 58 ms; drill 2 matched 6 of 6 with 2 behind. The real-model run D (r1018-170335) is in progress on
  2026-10-18.
- Later, when needed: the Parquet lake and DuckDB, CDN pages, 3 read servers, the reaper switched on, a `held` host
  state, AR-11 backfill. When OpenSwarm is published, the full ADR's description of the private service should move
  or be trimmed.

Full ADR, v3 of 2026-10-18 (partial runs, query, drill, gate, pull, the bodies decision; figures regenerated):
`artifacts/run-archive-adr/` (v2 of 2026-10-17 beside it), sources in `src/reports/run-archive-adr/`. Shipping plan:
`src/rust/docs/roadmap/0006-run-archive/` (RM-0006); remaining items: RM-0006 v3 section 08
(`artifacts/roadmap-0006-run-archive/roadmap-0006-run-archive-v3.html#later`).
