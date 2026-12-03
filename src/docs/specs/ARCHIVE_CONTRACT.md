# The archive contract: `openswarm.archive/1`

Status: draft 2, 2026-10-16, after review; implemented by OpenSwarm #8 A3 on branch `claude/archive-a1-a3` (the
`[archive]` spec table, a development run's register, grant, notices and push, the host workflow's register, grant,
host push, gate and retire, `tests/archive_stub.py` as the test double). Not yet exercised against the live service
and not yet on main; [`STATUS.md`](../STATUS.md) has the whole picture. The host-side grant file the controller writes
is `archive.json`: `{schema: "openswarm.archive-grant/1", rid, sourceName, target, lease, grant}` with the service's
reply under `grant`, unchanged.

## 1. Scope

An archive service keeps sealed OpenSwarm runs from every host and serves them later. This page is everything
OpenSwarm asks of such a service: four operations over HTTPS and JSON, with which a controller registers a host,
obtains an upload grant, pushes a run's archive bundle and asks whether a host may be torn down. Any service that
implements the four operations works; nothing here names one. OpenSwarm implements the client side in two places:

- the controller (`openswarm run`, `openswarm run --on`, `openswarm down`), which holds the token;
- the host (`openswarm run` itself for a development run; the host workflow's export step for a target run), which
  holds a grant and never the token.

What the bundle contains is owned by [`LIVE_API.md`](LIVE_API.md) §3 and §3.5; what the run directory contains is
owned by [the run record](../reference/run-record.md). The service's own routes for reading runs back are its own and
are not part of this contract.

## 2. Words

| word | meaning |
|---|---|
| **target** | where a run runs, as `run --on` names it: a plugin's allowlist name (`do`), `local`, `ssh`, or `dev` for a development run on this machine without `--on` ([glossary](../reference/glossary.md#deploying)) |
| **lease** | one host held under a target: the plugin's lease id (`osw1016143000`); for `local`, `ssh` and `dev` the host's name, lowercased, `[a-z0-9.-]`, at most 63 bytes (the `HOST` of `ssh://root@HOST`, else the machine's hostname) |
| **host key** | the pair (target, lease), spelled `<target>/<lease>` in a URL path. One host key names one machine for one tenancy; a plugin never reuses a lease id |
| **rid** | a run's one id: a ULID minted when the run is planned; `imp-<digest>` for a run recorded before that ([`LIVE_API.md` §3](LIVE_API.md#3-routes)) |
| **source name** | the run directory's name (`market-8-20261013t120000z`, `r1016-143000`), kept for people and paths; never a key |
| **bundle** | `<run>/archive/bundle.tar.zst`, the one file per run the collector writes at seal |
| **digest** | `sha256:<64 lowercase hex>` over the bundle file's bytes, exactly the bytes the store receives |
| **grant** | the reply of the upload operation: a short-lived, lease-scoped set of URLs a host uses to push one run and send its notice, with no token of its own |

## 3. Turning it on

The block lives in the spec (`openswarm.toml` is the spec, [project layout](../reference/project-layout.md)), so one
project switches archiving on for every run it starts. Every key is optional; absent, it takes the default below.

```toml
[archive]
enabled = false                       # default: OpenSwarm serves live data only
url = "https://<archive>/v1"          # any service that implements this contract; the version is in its path
token_env = "OPENSWARM_ARCHIVE_TOKEN" # the environment variable holding the bearer token
gate = true                           # down waits until this host's archived runs are stored
bodies = true                         # the bundle carries the recorded call bodies (LIVE_API §9.2)
```

- `enabled = false`, or no block: nothing in this page runs. No bundle is written, no request leaves the machine,
  and `down` behaves as it does today. A test asserts this (§9).
- `enabled = true` needs `url`, and the variable named by `token_env` must be set in the controller's environment;
  `openswarm run` refuses before planning when it is not, the way a missing provider key refuses. The token is read
  from the environment only: never from a file in the project, never written to a record, a log, a plan or a host.
- A run opts out with `[archive] enabled = false` in its own spec or with `openswarm run --no-archive` (target; not
  shipped). An opted-out run is still announced (its planned notice carries `"archive": false`, §5.3) so the service
  knows it exists, but it is never pushed, and the gate lists it in neither `secured` nor `missing`.
- `gate = false` makes `down` skip §5.4 for the runs started with it. It is for a service that pulls bundles itself.
- The policy a run starts with is kept in its state record (`runs/<run>.json`: `archive: {state, url, gate,
  token_env}`, the variable's name and never its value) and is the one `down` applies to that run (§5.4). Editing or
  removing the block later changes the runs started afterwards, never an earlier run's obligation.
- `bodies = false` leaves `calls/` out of the bundle; nothing else changes.

## 4. Conventions

- **Base URL.** `{url}` is the block's `url` with no trailing slash. The service chooses its version segment
  (`/v1`); the contract's own version is `openswarm.archive/1` and changes only by adding fields or operations.
- **Auth.** Every controller request carries `Authorization: Bearer <token>`. A host request carries the headers its
  grant names, verbatim, and nothing else. `401` and `403` are not retried.
- **Bodies.** Requests and replies are `application/json` objects. A reader ignores fields it does not know; a
  writer may add fields, never remove or retype one. Errors are `application/problem+json` with at least `status`
  and `title`.
- **Times** are RFC 3339 UTC strings with a `Z` suffix (`2026-10-16T14:30:00Z`). **Sizes** are bytes, integers.
  **Digests** are `sha256:<hex>`.
- **Idempotency.** Every operation may be repeated with the same body without harm: a second register of a host
  key is `200`, a second planned notice is `202`, a second sealed notice of a stored `(rid, digest)` is `409`, a second
  PUT of the same bytes is a no-op, and a repeated upload ask returns a fresh grant (§5.2). OpenSwarm retries on that
  basis.
- **Timeouts and retries.** A JSON request gives up after 30 s. A failed register, upload ask or notice is retried
  with exponential backoff, 1, 2, 4, 8, 16 s, five attempts, then reported as failed. A PUT attempt gives up after
  10 minutes; the same five attempts apply. The gate is asked once per `down`, with one retry after 5 s.
- **Nothing blocks a run.** Every call in this page happens before the plan is written, in the background during the
  run, or after the seal. A failed call is written to the controller's log and the run's state record and never
  fails the run; §5.4 is what catches it.

## 5. Operations

### 5.1 Register a host

The controller registers a host when it has one (`run --on`, after the plugin's `up` or the first connection to a
`local` or `ssh` host; `openswarm run` for a development run, once per run), and retires it after teardown. Both
run in the background: `up` and the run never wait for them, and a failure retries (§4) while the controller lives.

`POST {url}/hosts`

```json
{"target": "do", "lease": "osw1016143000", "region": "nyc3", "size": "g-32vcpu-128gb",
 "kit": "sha256:5f1c…", "controller": "dev-mac", "started_at": "2026-10-16T14:30:00Z",
 "address": {"host": "203.0.113.7", "port": 22}}
```

| field | type | meaning |
|---|---|---|
| `target`, `lease` | string | the host key's parts (§2) |
| `region`, `size` | string or null | what the plugin's `plan` reported; null for `local`, `ssh` and `dev` |
| `kit` | string or null | the kit digest pinned in `openswarm.lock`; null before a kit exists |
| `controller` | string | the controller machine's hostname, so an operator can find who holds the host. Never a user name, address or path |
| `started_at` | time | when the host came up (the plugin's `up` reply), or the registration time for a host OpenSwarm did not create |
| `address` | object, optional | the host's SSH address as the controller knows it: `host` (a name or IP literal, string) and `port` (integer, 1 to 65535). A target run sends the plugin's `up` reply (`host`, `port`), the `HOST` of `ssh://root@HOST` with 22, or this machine's hostname with 22 for `local`; a development run sends this machine's hostname with 22. Absent when there is no SSH host to name. Only the service's pull fallback uses it (§8) |

Reply `201` on a new host key, `200` on one already registered, body `{"host_key": "do/osw1016143000"}`. A repeated
register carries the current `address`. When the controller registers a lease it registered before under another
address, it also sends `PATCH {url}/hosts/{host_key}` with `{"address": {...}}`, so a service that keeps the first
register's fields still learns the new one; the reply is `200` with the host's row, `404` when the host was never
registered.

`PATCH {url}/hosts/{host_key}` with `{"state": "gone"}` after OpenSwarm's own readback said the host is gone
([target plugins](../reference/target-plugins.md#what-openswarm-does-with-the-answers)); never after the plugin's
claim alone. Reply `200` with `{"host_key": "…", "state": "gone"}`; `404` when the host was never registered, which
the controller then registers and retires in one go.

### 5.2 Ask for an upload grant

The controller asks for one grant per run it is about to deploy, after the plan minted the rid and before the run
starts. It keeps the reply in the run's state record (`runs/<run>.json` under the project's state directory,
[target plugins](../reference/target-plugins.md#state)) for every target, because the gate's fallback (§5.4) reads
`verify` from there when the host is already dead, and hands it to the host unchanged: on a target host as
`/etc/openswarm/deployments/<run>/archive.json` (root-owned, 0600, beside `deployment.json`); a development run holds
it in memory as well. A grant that failed to arrive is asked for again at seal time, before the push. A host key the
service has not seen is registered implicitly from the request's `target` and `lease`, so the order of §5.1's
background registration and this ask never matters. A repeated ask for the same rid returns `201` with a fresh grant;
the newest one is the one kept.

`POST {url}/uploads`

```json
{"target": "do", "lease": "osw1016143000", "rid": "01K7P8Q4F3ZV8X2J9NBW6T5RCD",
 "expires_at": "2026-10-16T17:30:00Z"}
```

| field | type | meaning |
|---|---|---|
| `target`, `lease` | string | the host key's parts; the grant is scoped to this lease's inbox |
| `rid` | string | the run the grant is for; the object key is derived from it |
| `expires_at` | time | how long the controller wants the grant to live: the lease's `expires_at` plus one hour, for the push after a run that ends at the TTL; for `dev`, `local` and `ssh`, which have no lease TTL, the plan time plus 24 hours. The service may shorten it, never lengthen it |

Reply `201`:

```json
{"url": "https://<store>/inbox/do/osw1016143000/01K7P8Q4F3ZV8X2J9NBW6T5RCD.tar.zst?X-Amz-…",
 "method": "PUT",
 "headers": {"content-type": "application/zstd"},
 "expires_at": "2026-10-16T17:30:00Z",
 "store": {"kind": "s3", "bucket": "openswarm-archive",
           "key_prefix": "inbox/do/osw1016143000/",
           "key": "inbox/do/osw1016143000/01K7P8Q4F3ZV8X2J9NBW6T5RCD.tar.zst"},
 "verify": {"url": "https://<store>/inbox/do/…/01K7P8Q4F3ZV8X2J9NBW6T5RCD.tar.zst?X-Amz-…",
            "method": "HEAD", "headers": {}},
 "notice": {"url": "https://<archive>/v1/runs", "method": "POST",
            "headers": {"authorization": "Bearer <grant token>"}}}
```

| field | meaning |
|---|---|
| `url`, `method`, `headers` | where the host PUTs the bundle, as one request with the body `bundle.tar.zst` and exactly these headers plus `Content-Length`. In this version `method` is always `PUT` and the URL is presigned for one object; `parts` is absent. One PUT per bundle is a deliberate P0 choice, recorded on issue #8: bundles are megabytes, and a whole retry is cheaper than multipart bookkeeping. A resumable multipart form is a later extension that adds `parts` and keeps every field here |
| `expires_at` | when every URL in the grant stops working. A push after it fails with `401` or `403` and is reported, not retried |
| `store` | the object's home, so the gate's fallback (§5.4) can say what it checked: `kind` (`s3` for any S3-compatible store), `bucket`, the lease's `key_prefix`, and the object's `key`, which is always `inbox/<target>/<lease>/<rid>.tar.zst` |
| `verify` | a presigned `HEAD` for the same object, valid as long as `url`, for the gate's fallback. `GET` on the same URL is permitted when the service signs it so; the fallback uses it only when `HEAD` cannot decide |
| `notice` | where the host posts the sealed notice (§5.3) and the headers that authorize it. The service mints the credential in this reply; the host treats it as opaque and sends it verbatim. It authorizes `POST {url}/runs` with `state: "sealed"` for this grant's rid, target and lease only, is invalid after the grant's `expires_at`, and anything else it is used for is `403`. The controller's token never appears here |

The grant is the only credential a host holds. Everything in it expires with the lease, names one object and
authorizes one notice, so a host that is compromised after a run can at most overwrite its own bundle before the
archive verifies it.

### 5.3 Push a run

Two notices, both `POST {url}/runs` (the grant's `notice.url` is the same route), and one PUT to the store.

**Planned,** by the controller, right after `plan.json` is written and before any guest starts, in the background.
A target run sends it (and asks its grant, §5.2) just before its controller starts, after setup (the kit pin
checked, the host probed and admitted), registration and egress, so a start refused before that (`kit-mismatch`, an
admission or registration refusal) is never announced and never left `planned`; its state record says
`announced: false` and the gate does not expect it. A run that fails after the notice and before its controller
wrote a plan has no bundle: its `push.json` says `notice: "failed: no bundle: <phase>"` (the refusal's code,
`interrupted` or `stopped`), so the gate names the cause (#8 A13):

```json
{"rid": "01K7P8Q4F3ZV8X2J9NBW6T5RCD", "source_name": "r1016-143000", "target": "do", "lease": "osw1016143000",
 "state": "planned", "world": "mapnet", "agents": 20, "spec_digest": "sha256:9a0b…", "duration_secs": 1800}
```

`world` is the plan's world name, `agents` its agent count, `spec_digest` the sha256 of `spec.toml` as written in the
record. `duration_secs` (integer, optional) is the spec's `world.duration_s` rounded up to whole seconds, absent when
it is not known; only the service's pull fallback uses it (§8). Reply `202`, and `202` again for a repeat. A run that opted out (§3) sends the same notice with one more field,
`"archive": false`, and nothing else in this section: the service lists it in neither `secured` nor `missing`.

**Sealed,** by the host, after the bundle exists. The bundle is written only after the world sealed, the replay check
ran and runtime cleanup wrote its evidence, so pushing it never costs the run anything. A run that failed, was
interrupted or never sealed is pushed the same way once its controller ended, with a bundle of its approved partial
evidence: `bundle.json` says `partial: true` and names the first failure
([the run record](../reference/run-record.md#the-archive-bundle)); the notice is unchanged, and its `sealed_at` is the
pack time when the run never sealed. The host:

1. `PUT`s `bundle.tar.zst` to the grant's `url` with the grant's `headers` and `Content-Length`. Success is `200`
   or `201`; the store's `ETag` reply header, when present, is kept. A bundle over 5 GiB (the single-PUT limit of
   S3-compatible stores) is not pushed in this version: `push.json` records `notice: "failed: too-large"`, so the
   gate sees it as missing.
2. Posts the notice to the grant's `notice.url` with the grant's `notice.headers`:

```json
{"rid": "01K7P8Q4F3ZV8X2J9NBW6T5RCD", "source_name": "r1016-143000", "target": "do", "lease": "osw1016143000",
 "state": "sealed", "digest": "sha256:3c7e…", "size": 48213977,
 "object_key": "inbox/do/osw1016143000/01K7P8Q4F3ZV8X2J9NBW6T5RCD.tar.zst",
 "sealed_at": "2026-10-16T15:12:40Z"}
```

A partial bundle's notice adds two optional fields (#8 A13, additive): `"partial": true` and `"failure_kind"`, the
bundle's `failure.kind` (`unsealed`, or the seal's phase), so the service can label the run and keep it out of its
seal-to-secured lag. They are absent for a complete run.

A backfilled run's notice adds one optional field (RM-0006 AR-11, additive): `"backfill": {"source":
"<project>/runs/<id>", "host": "<machine name>"}`, sent by `openswarm archive backfill` for a run recorded before the
archive was on, so the service can label it and keep its long-past `sealed_at` out of its seal-to-secured lag.
`source` is the run directory's last three path components, never an absolute path; `host` is the name the controller
registers as `controller` (§5.1), never a user name, address or path. It is absent for a run pushed at its seal. After
the service took a backfilled run's notice (202 or 409), the backfill retires its host (`PATCH ... {"state":
"gone"}`, §5.1) only when OpenSwarm's own teardown readback for that lease is on file (the project's `target.json`
`history` entry with `reprobe.gone` and `plugin_claim.verified` both true); otherwise the host stays `up`. Repeating
the retirement is harmless, and registering a host again never changes its state.

`digest` and `size` are over the bytes that were PUT; `object_key` repeats the grant's `store.key`; `sealed_at` is
the run's seal time, the same instant every bundle member's mtime carries.

Replies: `202` when the service accepted the notice and will verify the object; `409` when it already holds that
`(rid, digest)`, which is not an error for the host; `409` with a problem body whose `digest` names the stored digest
when the rid was already verified under a different digest, which the host records as failed; `404` when the rid was
never planned and the service refuses unplanned runs, reported as failed. Any other status or a transport failure
retries (§4).

3. Writes `<run>/archive/push.json`: `{rid, object_key, size, digest, etag, pushed_at, notice: 202 | 409 |
   "failed: <why>"}`, one shape for the development run's push and the host's. The controller copies it into the
   run's state record (`runs/<run>.json`) with the export, beside the grant; the gate's fallback reads both from
   there. A push that never happened leaves no `push.json`, which the gate treats as missing.

For a development run `openswarm run` does all of this itself, in the same order, after it has sealed the run.

### 5.4 The teardown gate

`openswarm down` (and any reaper the operator runs) destroys a host only when every run on it that should be
archived is stored. "Should be archived" means: the project had `[archive] enabled = true` when the run started and
the run did not opt out. The controller reads that from each run's state record (§3), never from the current spec:
it asks every service a gated run's record names, and the current spec's when it is enabled with its gate on. A run
started with `gate = false` is not gated. A run state record that cannot be read refuses the gate, naming the file,
since the run it held may be one that should be archived; `--discard-unarchived` does not override that. A project
that never archived (no enabled block and no record with archiving on or opted out) is not gated.

`GET {url}/archive/has?target=do&lease=osw1016143000`

Reply `200`:

```json
{"secured": ["01K7P8Q4F3ZV8X2J9NBW6T5RCD"], "missing": ["01K7P8R1…"], "ok": false}
```

`secured` lists every rid of this host key whose object the service verified against its notice; `missing` every
rid it was told about (planned or sealed) and has not verified, except runs announced with `"archive": false`, which
appear in neither; `ok` is true when `missing` is empty. A host key the service has not seen answers `200` with two
empty lists and `ok: true`. The controller proceeds only when `ok` is `true` and every run it expects for this host
key is in `secured`; a run the service never heard of is missing, whatever `ok` says, and `ok: false` refuses whatever
the controller expects, naming the service's `missing` rids too. The service is asked even when the controller expects
no run on the host key. While `missing` still shrinks between
asks (the service is verifying a push that just landed), `down` keeps asking every 15 s for at most 10 minutes
(`--archive-wait`, target; not shipped) before it refuses.

**When the service is unreachable** (a transport failure, `5xx`, or no `200` after the retry), the controller checks
the store directly, per expected run, from the grant and `push.json` kept in the run's state record (`runs/<run>.json`,
§5.2 and §5.3), never from the host, which may already be gone:

1. `HEAD` the grant's `verify.url` with its headers. `200` with `Content-Length` equal to `push.json`'s `size`, and
   `ETag` equal to the `etag` the PUT returned when it returned one, counts as stored.
2. A `404` is missing. A `200` whose size or ETag differs is a differing object: the controller `GET`s the object
   through the same URL when the service signed it for `GET`, reading at most `size` bytes within 600 s, hashes it,
   and accepts only an equal `digest`.
3. An expired grant, no `push.json`, a `push.json` without a `sha256:` digest, or a `GET` that fails cannot decide,
   and the run counts as missing.

The controller prints what it checked (`archive gate: service unreachable; store: 2 stored, 0 missing`) and writes
the same to `down`'s entry in the target's host run receipt (`targets/<name>/target.json`, the `down` history the
[target plugin reference](../reference/target-plugins.md#state) describes). A gate that refuses leaves the host up and
exits non-zero naming each missing rid; the lease's TTL still ends it, which is why the service's own fallback pulls
from the host before then.

**`--discard-unarchived`** (target; not shipped) is the only override. `down` then destroys the host, prints each
run it discards with its rid, source name and whether its record carries `benchmark.json` (a scored performance
trial, which nothing ever discards automatically), and records the same list with the flag in the target's host run
receipt and in each run's state record, `runs/<run>.json` (`archive: {discarded: true, at, by:
"--discard-unarchived"}`).

## 6. Who calls what

| when | development run (`openswarm run`) | target run (`openswarm run --on`, `down`) |
|---|---|---|
| before the plan | refuse without the token (§3) | the same; register the host after `up` (§5.1, background) |
| at the plan | mint the rid; ask the grant (§5.2) and keep it in `runs/<run>.json`; planned notice (§5.3), both in the background | the same, just before the controller starts; write the grant to the host with the deployment |
| during the run | nothing | nothing |
| after the seal | the collector writes the bundle; `openswarm run` PUTs it, posts the sealed notice, writes `push.json` | the export step runs the push on the host with the grant; `push.json` comes back with the export |
| after a failed, interrupted or stopped run | the same: the run's seal step still runs, and a run with no seal is packed `partial` | the collector (`--final`) packs the partial bundle, then the push as above, before `close` |
| at `down` | not applicable | the gate (§5.4), then the plugin's `down`, the readback, then `PATCH … gone` (§5.1) |

## 7. What can go wrong, and what then

| failure | effect on the run | what OpenSwarm does |
|---|---|---|
| token variable unset with `enabled = true` | the run does not start | refuse before planning, naming `token_env` |
| register fails | none | retry in the background; log; the host is still gated by its runs |
| grant ask fails | none | retry; ask again at seal before the push |
| PUT fails or the grant expired | none | retry (§4); `push.json` says `failed`; the gate catches it |
| notice `409` | none | success: the service holds it |
| notice fails | none | retry; `push.json` says `failed`; the service's own fallback pulls `/bundle` |
| gate: service unreachable | none | store check per run (§5.4); refuse on missing, differing or undecided |
| gate: a run state record cannot be read | the host stays up | refuse, naming the file (§5.4) |
| gate refuses | the host stays up | wait while `missing` shrinks (§5.4), then exit non-zero and name the rids; `--discard-unarchived` to override, recorded |

## 8. Not in this version

- **Multipart uploads.** One presigned `PUT` per bundle, retried whole, a P0 decision recorded on issue #8. `parts` in
  the grant is reserved.
- **Pulling.** The service's scrape of `GET /v1/runs/{rid}/bundle` is its own behaviour. Its only inputs from this
  contract are the optional `address` (§5.1) and `duration_secs` (§5.3): the archiver opens an SSH tunnel to
  `address` and schedules its pull for the run's planned time (when the planned notice arrived) plus `duration_secs`
  plus 2 minutes. OpenSwarm sends both and does nothing else for the pull.
- **The service's view of a partial run.** A partial bundle travels through §5.3 unchanged; how the service lists it
  (its catalog's `partial` state) is its own. The host's `archiveIdle` in `/v1/host`
  ([`LIVE_API.md` §3.1](LIVE_API.md#31-host)) is a host fact, not an operation of this contract.
- **Listing and reading runs back** are the service's routes, outside this page.

## 9. Conformance

`tests/archive_stub.py` (Python 3, standard library only) implements the five routes above and a local-disk store:
`PUT` to the grant's `url` writes the object under a directory, `HEAD` and `GET` serve it, and the gate answers from
the notices it received. The A3 tests run OpenSwarm against it and check:

1. with no `[archive]` block, no request is made and no `archive/` directory exists after a sealed run;
2. with the block on, a development run registers (with its `address`), obtains a grant, PUTs the bundle, posts
   planned (with `duration_secs`) and sealed notices, and the gate answers `ok: true` with the rid in `secured`;
3. with the stub's API stopped and the object on its disk, `down` passes on the store check; with the object
   removed, `down` refuses and names the rid;
4. `--no-archive` makes none of the above happen for that run;
5. a run killed mid-play (no seal) packed with `collector --final` gives a bundle labelled `partial` (`unsealed`) that
   the stub stores (with the notice's `partial` and `failure_kind`) and the gate then lists in `secured`; and a target
   run refused before its controller starts sends no planned notice (#8 A13).
