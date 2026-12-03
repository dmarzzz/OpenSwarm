# PERF_DATA conformance fixtures

Examples of every record type of [`PERF_DATA.md`](../PERF_DATA.md) (`openswarm.perf/2`) and the checker that
holds them to the page's mechanical rules. A producer or reader is conformant on these rules when `check.py`
accepts its valid output and rejects the invalid cases the same way. The semantics the page leaves to the
performance work (the operation list, trace completeness, coverage reconciliation) are not checked here.

```sh
python3 -I src/docs/specs/perf-data-fixtures/check.py
python3 -I src/docs/specs/perf-data-fixtures/check.py path/to/diag-edge.jsonl path/to/spans.jsonl
```

| path | holds |
|---|---|
| `index.json` | the fixture list: `valid` must produce no finding; `invalid` maps each file to the rule it must trip |
| `valid/diag-edge.jsonl` | a diagnostic segment: header, `span`, `obs` (`host-edge`), `sample`, a `drop` with its loss interval, a host re-anchor `clock`, `close` (§3.1, §3.2) |
| `valid/diag-lifecycle.jsonl` | a segment that relays a guest: VM and relay `entity` lines with local markers, a guest `clock` anchor with `method: "none"`, a relayed `guest-caller` `obs` with `recv_mono_ns` (§3.3) |
| `valid/samples.jsonl` | three v2 rows, one with `missing` (§4) |
| `valid/observations.jsonl` | `obs` rows in all three scopes, a pre-admission refusal, an `ms` row, an `unsent` row with `phase: "unknown"`, a window and a final `counts` line (§5) |
| `valid/observations-counts.jsonl` | `counts` across windows: a completion in the window after its offer, a connect timeout and a partial write (offered, terminal, not sent), an in-flight operation and a never-offered one, with the final line that reconciles (§5) |
| `valid/entities.json` | host, lifecycle, a VM leaf outside the helper slice, a relay task and a forwarder thread sharing accounting, an episode; markers as local `{clock, mono_ns, src, t_host, uncertainty_ms}` (§6) |
| `valid/spans.jsonl` | a two-span request trace with a connection link and a partial error trace (`trace_sampled: false`) (§7) |
| `valid/coverage.json` | segments with a truncated earlier incarnation and an unlocalized drop, scopes, clock mapping histories scoped to a source file and incarnation (a host re-anchor, a guest restart, a later `exchange` alignment), a guest domain with `method: "none"` (§8) |
| `valid/decisions.jsonl` | header, an invalid and a valid attempt of the same logical decision (retry 0 and 1), a refusal and a no-body attempt with `served_model: null`, an interrupted attempt (`capture: "interrupted"`, `why: "transport"`, the prefix's hash and count) (§9) |
| `valid/decisions-echo.jsonl` | the same rows under a pinned Echo profile (§9.2): an invalid permutation with a matching profile and its valid retry, a refusal before admission (recipe and profile unavailable), no body and an interrupted transport (profile unavailable), two completed content refusals (default and zero matches, priority and zero does not), a mutated request, a missing count and an invalid effort, invalid claims on a second upstream attempt |
| `valid/benchmark.json` | the envelope around an opaque `execution` document, with an `admitted` block and `pins` (§10); illustrative values, not an admitted trial |
| `valid/benchmark-echo.json` | the same envelope pinning `openswarm.echo-model-profile/1` with the performance work's canonical `swarm benchmark --describe` descriptor (`src/e2e/performance/contract/fixtures/echo-describe.json`) and its digest, `sha256:0566ee35...` (§9.2) |
| the decoder corpus | `index.json` points at the performance work's `src/e2e/performance/contract/responses_decoder.py` and `responses-corpus.jsonl` (169 raw-byte cases); the checker imports the module by path and replays the corpus, so this directory carries no decoder examples of its own (§9.1) |
| `invalid/` | one file per rule: `key` (missing field, duplicate sample, duplicate host-edge observation, missing retry), `src`, `incarnation`, `string-64`, `marker`, `seq-collision`, `line-max` (a line and a header), `clock`, `enum` (an unmeasured alignment), `scope` (unknown scope, host-edge on a guest clock), `duration` (end before start, duration against endpoints), `counts` (an unbalanced final line), `hex-id`, `decoder` (a non-permutation marked valid), `claimed`, `capture` (an interrupted attempt presented as complete), `mapping` (overlapping, reversed, negative uncertainty, `none` without its null offset, a nonfinite measured offset on an `exchange` and an `anchor` mapping), `schema`; under `enum` also a `clock` line with a `NaN` and an `Infinity` measured offset; `profile` (an unavailable profile with a value, missing carrying zero, a float and a boolean count, an unknown tier, priority marked as a match, an interrupted attempt with a profile, one row without the pair), `json` (a negative-zero count), `recipe` (a refusal before admission marked as a match, free text in `why`, a descriptor digest that does not reproduce, a profile pinned without its descriptor) |

The checker takes the record type from the file name (`diag-*`, `samples*`, `observations*`, `entities*`,
`spans*`, `coverage*`, `decisions*`, `benchmark*`) and runs under `python3 -I` with the standard library alone.
Findings are `<file>:<line>: <rule>: <detail>`. The values are illustrative (one rid, one host, times around
2026-10-17); the trace ids are the derivation of §7 over that rid and request.
