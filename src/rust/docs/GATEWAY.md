# The gateway

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

`openswarm gateway` is the model proxy (SPEC §3.7, ADR 0003, `src/docs/RUST_ACCOUNTING.md`). It is the only process
that holds the provider key. It serves edge-tagged requests on a private unix socket, enforces per-agent request/token limits through
a durable per-run journal, writes `spend.jsonl` as the report of every call, streams replies through as they arrive,
answers status and stop-admission on a separate admin socket, and has a mock model so whole agent loops run with no
provider calls. It does not calculate money. Code: `crates/openswarm-gateway`.

```
openswarm gateway --socket <path> --config <gateway.json> --spend <run>/spend.jsonl --edge-secret-file <path>
                  [--admin-socket <path>] [--run <id>]
```

- Both sockets are created with mode 0600. A stale socket at a path is replaced; any other file there is an error.
  `--admin-socket` defaults to the model socket's path with `-admin` before its extension.
- `--spend` names the run directory: `ledger.jsonl` (the journal), `ledger.lock`, `ledger.json` (the summary) and
  `spend.jsonl` live beside it. `--run` is the id the journal is bound to; default: the run directory's name.
- The edge secret and the provider key are read under the `secrets` policy (below): `dev` is own-uid `0600`, `native`
  is root-owned `0440` with the gateway's service group. The edge secret is ≥ 16 bytes; the key ≥ 8.
- Logs go to stderr; `RUST_LOG` overrides the default `warn,openswarm_gateway=info`. On SIGTERM or Ctrl-C the gateway
  stops admitting, lets in-flight calls settle (≤ 60 s), writes `ledger.json` and closes the journal.

## Config (`gateway.json`)

```json
{
  "mode": "openai",
  "key_file": "/run/secrets/openai.key",
  "upstream": "https://api.openai.com",
  "models": ["gpt-5-mini"],
  "agent": {"rpm": 30, "tpm": 200000, "max_output_tokens": 4096,
            "request_overhead_tokens": 512, "media_ceiling_tokens": null},
  "mock_script": null,
  "drain_s": 30,
  "timeout_s": 600,
  "connect_timeout_s": 10,
  "ledger": {"max_calls": 100000, "max_bytes": 201326592, "max_spend_bytes": 50331648,
             "max_record_bytes": 4096,
             "filesystems": ["ext4", "xfs", "btrfs", "apfs", "overlay"]},
  "secrets": {"policy": "dev"},
  "peers": {"profile": "dev"}
}
```

| Field | Meaning | Default |
|---|---|---|
| `mode` | `mock` (scripted replies, no upstream), `openai`, `anthropic`, `upstream` (an OpenAI-compatible proxy such as LiteLLM) | required |
| `key_file` | the provider key; read once at start under `secrets`, whitespace trimmed; the path is not kept and the key is never logged | required for `openai` / `anthropic` |
| `upstream` | `https://host[:port][/prefix]`; the route path is appended. `http://` only to a loopback IP literal (`127.0.0.0/8`, `[::1]`: a local proxy or a test's fake), since the key travels with every call; `localhost` and every other host must be `https://` | `https://api.openai.com` / `https://api.anthropic.com`; required for `upstream` |
| `models` | the allowlist; a request for any other model is 403 | required (non-empty) except in `mock`, where empty allows any |
| `agent.rpm` / `agent.tpm` | per-agent requests / tokens per sliding minute (rebuilt from the journal on restart) | none |
| `agent.max_output_tokens` | every request's output bound is clamped to this, and set to it when absent | 4096 |
| `agent.request_overhead_tokens` | added to the encoded body bytes for the reserved input (provider framing) | 512 |
| `agent.media_ceiling_tokens` | reserved per media part (image, file, audio, document); without it a request carrying media is refused `400 unbounded_input` | none |
| `mock_script` | the mock script (below) | the built-in script |
| `drain_s` | after a client hang-up, how long to keep reading the upstream for usage | 30 |
| `timeout_s` | bound on one upstream call, headers to last byte | 600 |
| `connect_timeout_s` | upstream TCP connect bound | 10 |
| `ledger.max_calls` / `ledger.max_bytes` | the journal's bounds; they gate new reservations (`503 ledger_full`), with a margin for every open call's remaining records, and are not part of the policy hash, so a run can reopen with a raised limit. `max_bytes` is also absolute: every record (open, recovery, seal) is checked before it is written, and a journal over it refuses at open | 100 000 / 192 MiB |
| `ledger.max_spend_bytes` | `spend.jsonl`'s bound, refusal lines included (min 64 KiB); a line that would pass it is not written and the ledger fails (a storage failure: admission stops, the run cannot complete); a report over it refuses at open. `ledger.json` and `ledger-detail.json` are each bounded at 8 MiB before they are truncated, so journal + report + summaries fit 256 MiB | 48 MiB |
| `ledger.max_record_bytes` | one journal line's bound | 4096 |
| `ledger.filesystems` | filesystem types the run directory may be on (`fstatfs`); anything else refuses at start (`tmpfs`, network and FUSE filesystems included) | `ext4, xfs, btrfs, apfs, overlay` |
| `secrets.policy` | `dev`: key and edge secret are own-uid files, `0600` or stricter, under ancestors owned by root or the gateway; `native` (with `gid`): root-owned `0440` with that group under root-owned ancestors. Both: a no-follow `openat` walk, checks on the opened descriptor (regular file, link count 1, owner, group, mode, ≤ 4096 bytes), never the content in a message | `dev` |
| `peers.profile` | `dev`: both sockets accept the gateway's own uid; `native` (with `edge_uid`, `coordinator_uid`, `witness_uid`): the model socket accepts the edge's uid, the admin socket the coordinator's and the Witness's. Checked with kernel peer credentials before any byte is read; a refused peer is dropped without a response and counted | `dev` |

Unknown fields are an error. The key header sent upstream: `Authorization: Bearer <key>` (`openai`, `upstream`) or
`x-api-key: <key>` plus `anthropic-version` (`anthropic`). In `upstream` mode the key is optional.

### Usage without monetary costs

There is no price schedule or token-to-dollar calculation. `prices_file`,
`agent.usd` and `total_usd` are rejected as unknown configuration. The historical
`spend.jsonl`, `--spend` and `/spend` names now carry only raw usage, call outcomes
and request counts. Journal format 2 cannot resume a priced format-1 run; keep
that evidence and start a new run. See [the current contract](../../docs/RUST_ACCOUNTING.md).

## Routes

Every request must carry `x-openswarm-agent`, `x-openswarm-request` and `x-openswarm-tag` = hex
HMAC-SHA256(edge secret, `"{agent}\n{request}"`), compared in constant time. Agent and request ids are ≤ 128 bytes of
`[A-Za-z0-9._:/-]`. Anything else is **401**, booked as `refused` with an empty agent (nothing a caller claimed
without a valid tag is recorded). Before any of that, the connection's peer uid must be the edge's (`peers`).

| Route | Modes | |
|---|---|---|
| `POST /v1/responses` | `openai`, `upstream`, `mock` | OpenAI Responses |
| `POST /v1/chat/completions` | `openai`, `upstream`, `mock` | OpenAI Chat Completions |
| `POST /v1/messages` | `anthropic`, `upstream`, `mock` | Anthropic Messages |
| `GET /v1/models` | all | the allowlist, OpenAI list format |
| `GET /spend` | all, `peers.profile = dev` only | the totals (the admin socket's `/status` `totals`); in the native profile spend and status live on the admin socket only |

Anything else is **404**. On a model route the gateway:

1. refuses a body over 4 MiB (**413**) and anything that is not a JSON object with a string `model` (**400**);
2. refuses a model not on the allowlist (**403**);
3. refuses anything the request policy (below) does not allow (**400**, `not_allowed`), and sets `store: false` on the
   OpenAI routes;
4. clamps the output bound (`max_output_tokens`; `max_completion_tokens` / `max_tokens`; `max_tokens`) to
   `agent.max_output_tokens`, writing the field when absent, and on a streamed chat call forces
   `stream_options.include_usage = true`;
5. refuses media input without a configured ceiling (**400**, `unbounded_input`);
6. reserves tokens: rewritten body bytes + `request_overhead_tokens` + media parts ×
   `media_ceiling_tokens`, plus the output bound. Requests exceeding the per-agent
   sliding RPM/TPM window are refused with **429** (`rpm_exceeded`, `tpm_exceeded`).
   The ledger also refuses **409** `run_blocked` after an uncertain outcome or **503**
   `ledger_full`, `ledger_unavailable`, `admission_stopped`;
7. writes `reserve` and `dispatch` to the journal and syncs them, **before** the key is attached to anything;
8. forwards with only `content-type`, `accept`, the key header and (Anthropic) `anthropic-version` and
   `anthropic-beta` when every flag in it starts with `interleaved-thinking-`, `fine-grained-tool-streaming-` or
   `token-efficient-tools-` (any other flag drops the header). No `x-openswarm-*` header and not the guest's
   `authorization` ever reach the upstream. The upstream client never retries a request on a pooled connection, so
   one durable dispatch is sent at most once;
9. streams the reply back chunk by chunk (no buffering) with only `content-type`, `x-request-id`, `request-id` and
   `retry-after` from the upstream's headers. An upstream error body (status ≥ 400, ≤ 1 MiB) is read whole and any
   occurrence of the key is replaced by `[redacted]` before the guest sees it;
10. settles the call in the journal, then writes its `spend.jsonl` line.

The whole call runs in a task the gateway owns: a guest that hangs up cannot cancel admission, forwarding or
settlement, and a call dropped unsettled is recorded as uncertain by a backstop, retaining its conservative token reservation.

### Request policy

A guest has no network, and the provider must not become one; nor may a request bill input the reservation cannot
see. So the gateway forwards only client-executed tools and inline content (`crates/openswarm-gateway/src/policy.rs`).
Anything else is refused, never silently dropped, so the client sees why.

| | Responses | Chat Completions | Messages |
|---|---|---|---|
| top-level fields | `model input instructions tools tool_choice parallel_tool_calls stream stream_options max_output_tokens temperature top_p top_logprobs reasoning text include store metadata client_metadata prompt_cache_key safety_identifier user truncation service_tier` | `model messages tools tool_choice parallel_tool_calls stream stream_options max_tokens max_completion_tokens n (= 1) temperature top_p stop presence_penalty frequency_penalty logit_bias logprobs top_logprobs response_format seed user reasoning_effort verbosity metadata store prompt_cache_key safety_identifier service_tier` | `model messages system max_tokens stream temperature top_p top_k stop_sequences tools tool_choice metadata thinking` |
| tools (also in `additional_tools` items) | `function`, `custom` | `function`, `custom` | client tools (no `type`, or `custom`) |
| `tool_choice` | `auto none required`, `function`, `custom`, `allowed_tools` of those | the same | `auto any tool none` |
| items / messages | `message`, `function_call(_output)`, `custom_tool_call(_output)`, `reasoning`, `additional_tools` | roles `system developer user assistant tool` | roles `user assistant` |
| content | text parts; `input_image` with a `data:` URL; `input_file` with `file_data` | `text`, `refusal`, `input_audio`; `image_url` with a `data:` URL; `file` with `file_data` | `text`, `tool_use`, `tool_result`, `thinking`, `redacted_thinking`; `image` / `document` with a `base64`, `text` or `content` source |
| `include` | `reasoning.encrypted_content`, `message.output_text.logprobs` | | |

Refused, for example: hosted tools (`web_search*`, `file_search`, `code_interpreter`, `computer_use*`, `mcp`,
`image_generation`, Anthropic `web_search_*`, `web_fetch_*`, `code_execution_*`, `bash_*`, `text_editor_*`), `mcp_servers`,
`container`, content by reference (`file_id`, `file_url`, an `http(s)` image URL, Anthropic `url` / `file` sources,
`container_upload`), stored state (`previous_response_id`, `conversation`, `prompt`, `item_reference`, `background`),
and output multipliers (`n` > 1, `audio`, `modalities`, `prediction`). Inline media (`data:` images, `file_data`,
`input_audio`, base64 documents) passes only with `agent.media_ceiling_tokens` set, and is reserved at that ceiling.

`service_tier` is accepted and rewritten to `default` as an explicit request policy.
No monetary estimate is derived from it. The policy version is bound into the
journal's policy hash; changing policy during an active run refuses a reopen.

Gateway errors are `{"error": {"type": "openswarm_gateway", "code": ..., "message": ...}}`.

## The ledger (`ledger.jsonl`)

The journal is the accounting of record (`src/docs/RUST_ACCOUNTING.md` is the contract; this is the shape). One JSON
object per line, `seq` contiguous from 0, parsed strictly (unknown or duplicate fields, a non-object, trailing data all
refuse), every line ≤ `ledger.max_record_bytes`, raw usage counters are integers; monetary fields are absent.

```
{"kind":"header","seq":0,"format":2,"binary":"<commit>","run":"r-7","policy":"<sha256>","secrets":"dev","fstype":"apfs","caps":{...},"at_ms":..,"owner":{"pid":..,"uid":..,"host":".."}}
{"kind":"open","seq":1,"at_ms":..,"binary":"<commit>","owner":{...},"recovered":{"uncertain":0}}
{"kind":"reserve","seq":2,"call":2,"agent":"local/agent-1","request":"r-1","route":"/v1/responses","model":"gpt-5","tokens":..,"est_in":..,"max_out":..,"at_ms":..}
{"kind":"dispatch","seq":3,"call":2,"at_ms":..}
{"kind":"response","seq":4,"call":2,"status":200,"at_ms":..}
{"kind":"settle","seq":5,"call":2,"outcome":"usage","input":..,"output":..,"cached":..,"status":200,"ms":..}
{"kind":"block","seq":6,"why":"unknown","call":9,"at_ms":..}
```

- **`reserve` + `dispatch`** are one synced batch before anything is forwarded; in mock mode `reserve` + `settle`
  (outcome `mock`, 0) with no dispatch. The reply to the guest, and the key leaving the host, wait for that sync.
- **`settle`** is one terminal record per call: known `usage`, `mock`,
  `reservation` (unknown/invalid usage), or `uncertain` (interrupted outcome).
  An unknown outcome (`reservation`: a reply that carried no usage) is charged at the
  call's reservation, counted in `unknownSettlements`, and the run goes on (since
  2026-11-14; before that it blocked the run, and a journal from then carries a
  `block` after such a settle, which replay still accepts). An uncertain outcome
  produces a **`block`** in the same durable batch; subsequent requests refuse with
  `409 run_blocked`, and the run cannot complete.
  Reported raw usage is never clipped to the estimate.
- **Restart** validates the journal, policy and run identity; reconstructs call
  state and RPM/TPM windows; and resolves outstanding calls as uncertain. It never
  retries a recorded dispatch. A second owner cannot take the active run lock.
- **Storage failure** stops admission. Already dispatched calls attempt terminal
  recording; missing durable evidence prevents completion. The journal is never
  silently rotated, compacted or migrated.
- The policy hash binds format, request policy, mode, upstream, models and token
  bounds. No price schedule or monetary caps remain. Key rotation and storage
  limits retain their documented behavior.

`spend.jsonl` is the usage report derived from the journal: exactly one
`proto::Spend` line per model-route request, containing
`{at_ms, agent, request, route, model, status, input_tokens, output_tokens,
cached_tokens, basis, ms, call, ns}`. `request` is the edge's id in its one spelling
(`agent-N-K`, SPEC §3.2) and `ns` the agent's box (`local`), absent for an agent
without one; the `dispatched` lines of `calls.jsonl` carry the same two fields. The
ledger writes it after durable settlement,
validates it against journal records on open, and backfills missing settled rows.
The seal binds its line count and digest. `basis` is `usage`, `reservation`,
`uncertain`, `mock`, or `refused`; a refusal carries no call ID. Model listing,
status and administration requests are not model calls. No dollar values are
calculated, recorded or aggregated.

### Finalization: the seal, `ledger.json`, and the `LedgerSource` seam

A run has a closure only when its journal ends with a **`seal`** record and that seal was published. At shutdown
(SIGTERM / Ctrl-C), or after `POST /stop-admission` once every in-flight call has settled, the ledger actor: syncs
`spend.jsonl`; reconciles it line by line against the journal (every settled call has exactly one line with its
raw usage and outcome, refusals carry no call; a corrupted or disagreeing report is a typed error, never
skipped); appends `{"kind":"seal","seq":N,"last_seq":N-1,"digest":<sha256 of every journal byte before this line>,
"spend_lines":M,"spend_digest":<sha256 of spend.jsonl>,"storage_failures":k,"at_ms":..}` and syncs it; and only then
writes `ledger.json` and `ledger-detail.json` (each whole, synced). Only an `open` may follow a seal (a restart
reopens the run; it is sealed again at its next close). `Gateway::shutdown` returns `Result<Summary, LedgerError>`
(`Drain { in_flight }` after 60 s, the seal's or the publication's `Io`, `ReportMismatch`, `InvalidReport`) and
`openswarm gateway` exits non-zero on it: a run without a seal has no closure.

`ledger.json` is the completion check's wire view (`docs/RUST_RECORDING.md` §7; `openswarm_gateway::LedgerSummary`,
camelCase, `deny_unknown_fields`, exactly these eight fields; `budgetViolations`
is retained as a zero-valued compatibility field, not a financial control):

```json
{"complete": true, "reconciled": true, "calls": 12, "heldReservations": 0,
 "unknownSettlements": 0, "uncertainSettlements": 0, "budgetViolations": 0, "storageFailures": 0}
```

`ledger-detail.json` is the full `openswarm_gateway::Summary` (the same eight plus `sealed`, `spendReconciled`,
`journalDigest`, `blocked`, `secretsProfile`, `formatVersion`, `run`, `lastSeq`, `agents`).
`reconciled` ⇔ `unknownSettlements == 0 ∧ uncertainSettlements == 0 ∧ budgetViolations == 0`; `complete` ⇔ `uncertainSettlements == 0 ∧ heldReservations == 0 ∧ !blocked ∧
storageFailures == 0 ∧ sealed ∧ spendReconciled`. A seal whose sync failed may leave its bytes visible but has no
publication: the verifier counts a seal only with a `ledger-detail.json` carrying its digest.

**What the seal is, and is not.** The seal is crash, torn-write and stale-state integrity: a verifier can tell a
closed run from one whose owner died, whose journal was cut short, or whose report drifted. It trusts the gateway's
uid and root for the accounting. It is not cryptographic attestation against a malicious gateway uid or root: whoever
can write as the gateway can write a consistent journal, seal included, and an HMAC held by the gateway would not move
that boundary (the same principal holds the key). So native completion obtains the sealed typed summary from the
authenticated, registered gateway admin endpoint (`/status` under its peer-uid role check: the coordinator's and the
Witness's uids only), never from coordinator-authored JSON. The development file adapter (`run`'s
`ledger::finalized(run_dir, Owner::RootOrUid(current_uid()))`) is explicitly same-uid and unsandboxed: it reads files
the same user wrote, and is never evidence of independent isolation.

The **`LedgerSource` seam** (two functions, both typed refusals rather than summaries when the closure is missing):

| | |
|---|---|
| `openswarm_gateway::finalized(run_dir, owner) -> Result<Summary, LedgerError>` | reads `ledger.jsonl`, `spend.jsonl` and `ledger-detail.json` through the descriptor-safe path (a no-follow `openat` walk from `/`, `O_NOFOLLOW\|O_NONBLOCK`, regular file / link count 1 / owner / bound checked on the descriptor), replays and validates the journal, reconciles the report, and refuses with `NotSealed { last_seq }`, `ReportMismatch`, `InvalidReport`, `InvalidJournal` or `UnsafePath`. `owner` is who may own the files: `Owner::RootOrUid(gateway_uid)`; `Summary::wire()` is the eight-field struct. For `run` in the development profile: `finalized(&run_dir, Owner::RootOrUid(current_uid()))` after the gateway exited. |
| `openswarm_gateway::from_status(&status_json) -> Result<LedgerSummary, LedgerError>` | the same from a live gateway's admin `GET /status` body (`summary` + `detail`): `NotSealed` until the finalizer has sealed, `ReportMismatch` if the two views disagree. For the Witness or `run` while the gateway is up. |

`openswarm_gateway::verify_run(dir, owner)` / `verify(path)` return the `Summary` of an unsealed journal too
(`complete: false`), for diagnostics; they are not a `LedgerSource`.

## Admin socket

A separate unix socket (`--admin-socket`), mode 0600, accepting only the coordinator's and the Witness's uids
(`peers.native`) or the gateway's own uid (`peers.dev`), checked before any byte is read. HTTP/1.1, no authentication
headers, no model forwarding. Request/response shapes, for the controller lane to code against:

| Request | Response |
|---|---|
| `GET /status` | `200` `{"summary": <LedgerSummary (8 fields)>, "detail": <Summary>, "totals": {"calls", "open", "agents": {id: {"calls", "open", "refused", "input_tokens", "output_tokens", "cached_tokens"}}, "ledger": {"state": "serving|blocked|stopped|sealed|failed", "failure": null or reason, "run", "last_seq", "blocked", "sealed", "admission": "open|stopped", "finalized": null | "sealed" | "failed: <reason>"}, "refused_peers": n, "in_flight": n}}` |
| `POST /stop-admission` | `200` `{"admission": "stopped", "summary": <LedgerSummary>, "detail": <Summary>, "finalizing": bool}`; idempotent and final for the process: every later model admission is `503 admission_stopped`; a finalizer waits for the in-flight calls (≤ 60 s), seals and publishes; its result shows in `/status` (`ledger.finalized`, `detail.sealed`) |
| anything else | `404` |

There is no reconcile route: a blocked run stays blocked until a later design produces a `reconcile` record.
A complete ledger with `unknownSettlements > 0` has `reconciled: false`: the run is accepted and the count is
its flag (also `ledger_unknown_usage_calls` in the export's `acceptance.json`).

## Mock mode

The mock keeps no state. The step is the number of tool results already in the request (Responses `*_call_output`
items, Chat `role: "tool"` messages, Anthropic `tool_result` blocks). Each step replies with its text (if any) and one
call of a tool the request offers; after the last step it replies with the final text and no tool call, which ends the
agent's loop. Replies are valid in every format, streamed and not, with ids derived from the edge's request id.

The call goes to the first of the script's `tools` whose type and name match a tool the request offers (in `tools`, or
for Responses in an `additional_tools` input item, which is where nanocodex lists its tools), in that tool's wire shape:

| script tool | Responses | Chat | Messages |
|---|---|---|---|
| `function` | `function_call` with JSON `arguments` | `tool_calls[].function` | `tool_use` with `input` |
| `custom` | `custom_tool_call` with free-form `input` (streamed as `response.custom_tool_call_input.delta`) | `tool_calls[].custom` | never matches |

When no script tool is offered, the mock says so and stops (no call).

The built-in script: step 0 runs `swarm view`; step 1 runs `swarm act '<stubMove>'`, where `<stubMove>` is the
compact JSON of the first non-null `stubMove` in the last tool result (plain JSON, JSON inside a wrapper's `output`
string, or JSON after other text), quoted for a single-quoted shell string. With no `stubMove` the mock says so and
stops. Its tools, in order: nanocodex's custom `exec`, then `exec_command`, `bash` and codex's `shell` functions. A
script file:

```json
{
  "tools": [
    {"type": "custom", "name": "exec",
     "input": "const r = await tools.exec_command({cmd: {command_json}});\ntext(r.output);"},
    {"type": "function", "name": "exec_command", "arguments": {"cmd": "{command}"}},
    {"type": "function", "name": "bash", "arguments": {"command": "{command}"}},
    {"type": "function", "name": "shell", "arguments": {"command": ["bash", "-lc", "{command}"]}}
  ],
  "steps": [
    {"text": "First, look at the world.", "command": "swarm view"},
    {"text": "Now play the suggested move.", "command": "swarm act '{stubMove}'"}
  ],
  "final_text": "I looked at the world and played my move.",
  "usage": {"input_tokens": 100, "output_tokens": 20}
}
```

A `function` tool has an `arguments` object in which every string has `{command}` replaced by the step's command; a
`custom` tool has an `input` string in which `{command}` is replaced by the command and `{command_json}` by the command
as a JSON string literal. `tools` is optional (the list above). `usage` is optional: without it, input = request bytes
/ 4 and output = reply bytes / 4. Mock calls still pass auth, the allowlist, the request policy, rpm/tpm and the ledger.

## Tests and numbers

- `cargo test -p openswarm-gateway`: each format streamed and not against a fake upstream (usage booked exactly),
  hang-up mid-stream, unknown usage, 429s, 401, 403, 413, mock mode, key hygiene (`tests/key_hygiene.rs`), the
  restart, and `tests/ledger.rs`: the accounting ADR's test plan (T1–T24 as far as one machine runs them: in-process
  crashes after each synced transition, lost replies and stalls, 50-way exhaustion under a delayed sync, retries,
  invalid and over-reservation usage, write/sync/queue faults, ownership and policy binding, windows across a restart,
  unsafe files and filesystems, a clean stop and the backstop, a full journal, a removed lock, writer death, a bare
  reserve, the input ceiling, media and the admin socket). The native secrets policy row is `#[ignore]` outside the
  Linux native campaign. Test run directories are under `.runs/gateway-tests` (a real filesystem), never `/tmp`.
- `cargo test -p openswarm --test gateway_cli`: the real binary in mock mode.
- `cargo test -p openswarm --test nanocodex_loop -- --nocapture`: the real binary in mock mode drives a real nanocodex
  (`NANOCODEX_BIN` or `PATH`; skipped with a note when absent) through a tagging bridge: `swarm view`, `swarm act` with
  the stubMove, final text. `tests/gateway.rs` has the same loop on the wire without the binary, the hostile-request
  refusals, and the restart.
- `cargo test --release -p openswarm-gateway --test latency -- --ignored --nocapture`: added latency over 1,000
  streamed calls (22 SSE events each) against the fake upstream, direct vs. through the gateway. Before the journal, on
  the dev Mac (2026-10-13): first byte +44 µs p50 / +88 µs p99; whole stream +57 µs p50 / +133 µs p99. With the
  journal every call pays two synced batches (`F_FULLFSYNC` on macOS); the measurement after the change is a follow-up
  for the release ledger.
