# CooperBench reference verification

This fixture checks the existing [CooperBench grader](https://github.com/cooperbench/CooperBench)
before an OpenSwarm agent adapter is introduced. No MapNet changes are required.
It uses the upstream scorer and task data without modification. A small backend
adapter executes the scorer's commands in Apple container VMs instead of Docker.
This is a local benchmark preflight, not an OpenSwarm run, security acceptance,
model evaluation, or reproduction of the paper's results.

## Pins and prerequisites

- CooperBench commit `63b9d44d9f39a02fccf5bf0052db48a917a011fd`.
- Python 3.12 and the upstream `uv.lock` with its development extra.
- A running Apple `container` service with amd64/Rosetta support.
- Jinja task 1559, features 4 and 8, from the upstream `flash_10` subset.
- Image `docker.io/akhatua/cooperbench-pallets-jinja` at index digest
  `sha256:0dd982105dc8afbbee465f50796540002546c0764ca1166ff82ee015af8e58e2`.

The verifier checks the repository base commit and the image's runner script
against the dataset. Each evaluation receives a fresh, uniquely named VM with
two CPUs and 2 GiB of memory. No host directories, provider keys, SSH agents, or
Docker sockets are mounted. Network access remains available because the
upstream runner installs dependencies. Only owned VMs are deleted, with absence
confirmed through an independent container listing. No service-wide cleanup runs.

## Reproduction

Commands run from the OpenSwarm repository root unless a directory is specified.
Every attempt needs a new output path; the verifier refuses an existing receipt.

```sh
git clone https://github.com/cooperbench/CooperBench .runs/cooperbench/upstream
git -C .runs/cooperbench/upstream checkout 63b9d44d9f39a02fccf5bf0052db48a917a011fd
```

Inside `.runs/cooperbench/upstream`:

```sh
uv sync --locked --extra dev --python 3.12
PYTHON_DOTENV_DISABLED=1 .venv/bin/python -m pytest \
  tests/eval tests/runner/test_tasks.py tests/test_utils.py \
  -q -o addopts='' --junitxml=../upstream-tests.xml
```

Back at the OpenSwarm root:

```sh
.runs/cooperbench/upstream/.venv/bin/python src/e2e/cooperbench/verify.py \
  --upstream .runs/cooperbench/upstream \
  --unit-report .runs/cooperbench/upstream-tests.xml \
  --output .runs/cooperbench/reference-attempt1.json
```

The receipt retains upstream results, command outputs and exit codes, image
metadata, dependency versions, source and fixture hashes, the supplied unit-test
report, and cleanup readbacks. Its top-level `passed` describes the eight
reference controls only; the embedded unit-test report needs separate review.

| Control | Required outcome |
| --- | --- |
| Feature 4 gold patch | Tests pass with a nonzero test count |
| Feature 4 inert placeholder patch | Actual test failures |
| Feature 8 gold patch | Tests pass with a nonzero test count |
| Feature 8 inert placeholder patch | Actual test failures |
| Two gold patches through cooperation grading | Both apply, clean merge, both suites pass |
| The full merged patch through solo grading | Both suites pass |
| Feature 4 alone through solo grading | Feature 4 passes, feature 8 has actual test failures |
| Empty submission | Explicit empty-patch rejection |

The negative control adds an inert text file. Passing `None` to upstream
`run_patch_test` selects the gold patch, while an empty string is rejected before
tests execute. Neither is a valid test of whether an absent implementation fails.

The [adapter guide](../../docs/COOPERBENCH.md) owns runtime profiles, grader
resource observations and explicit failure-accounting acknowledgements.

## Interpretation and next integration boundary

The pinned upstream `all.json` stores task IDs as strings; task discovery compares
them with integers. `discover_tasks(subset="all")` therefore selects no tasks.
The full-dataset path is `discover_tasks()` with no subset, also exposed by
omitting the CLI's `--subset`. Every later runner must check the discovered task
count against its frozen manifest before making a model call. The receipt probes
the named subsets without correcting upstream definitions.

The upstream grader permits a lead-agent-only fallback after merge conflicts or
an input-application failure. `both_passed` alone does not prove successful
integration of two agents' work. Retain `apply_status`, `merge.status`, and
`merge.strategy` alongside the official outcome. This verifier's gold-pair
control specifically requires a clean, naive merge of both inputs.

The current scorer, images and tests include changes after the paper. Results
must identify the exact revision, image digest and task manifest. The image pin
does not freeze dependencies downloaded by `runner.sh`; receipts include package
versions before and after execution to expose that remaining variability.

`flash_10` was selected using earlier model outcomes and infrastructure failures.
It is useful for smoke testing, not an unbiased holdout. One working Jinja pair
does not establish that all tasks, languages or reference pairs are gradeable.

The next adapter should preserve upstream tasks and scoring while providing
isolated repository workspaces, per-agent task descriptions, communication,
patch submission and independent grading. Hidden tests and gold patches belong
only in the grader's environment. OpenSwarm's deterministic world reducer does
not execute repositories or test processes. The existing command-client surface
is documented in [the spec](../../docs/reference/spec.md#agentscommand).
An adapter must also preserve the project's evidence and secret boundaries;
this Apple backend is not a new OpenSwarm sandbox profile.

The first proposed model comparison is one agent assigned both features, two
agents without communication, and two agents with communication. Model, tool
access, aggregate token allowance, task pairs and stopping rules should match;
latency remains a separate outcome. Runtime-only comparisons also need the same
agent implementation. Further task stratification and repetitions belong in the
experiment design, before a claim about which tasks benefit from cooperation.

Observed results and the next action are recorded in the work log.

## Audited pilot exports

The pilot export scripts consume retained campaign records without making model
calls. They refuse existing output paths. `export_pilot.py` checks the run seals,
independent audits, task assignments and grading receipts before writing the
24-row JSON and CSV export. `report_pilot.py` creates descriptive tables, a claim
index and selected trace excerpts. `render_pilot.py` draws every case from the
same JSON, using Matplotlib, NumPy, FontTools and the supplied brand directory.
`package_pilot.py` checks the inputs and assembles the report, data, figure,
content brief, examples and reviewed recording into a hashed ZIP bundle.

```sh
python3 -B src/e2e/cooperbench/export_pilot.py \
  --campaign <CAMPAIGN_DIRECTORY> --output <NEW_DATA_DIRECTORY>
python3 -B src/e2e/cooperbench/report_pilot.py \
  --campaign <CAMPAIGN_DIRECTORY> --data <DATA_DIRECTORY> --output <NEW_REPORT_DIRECTORY>
python3 -B src/e2e/cooperbench/render_pilot.py \
  --data <DATA_DIRECTORY>/results.json --brand <BRAND_DIRECTORY> --output <NEW_FIGURE_DIRECTORY>
python3 -B src/e2e/cooperbench/package_pilot.py \
  --campaign <CAMPAIGN_DIRECTORY> --report <REPORT_DIRECTORY> \
  --figure <FIGURE_DIRECTORY> --output <NEW_PACKAGE_DIRECTORY>
```

The portable `summarize_pilot.py` uses only Python's standard library to
recompute arm counts and paired differences from the exported CSV. The bundle
includes its source and expected result. This verifies descriptive analysis;
fresh agent execution and independent grading require the retained private
records and runtime dependencies. Selected calibration cases do not establish
a population confidence interval or a completed reproduction.

## Private campaign record archive

`archive_campaign.py` preserves the campaign records in deduplicated ZIP parts.
The index maps each original project-relative path to its content hash, size
and mode. Verification checks every ZIP member and part hash. Restoration
requires a fresh destination, rejects unsafe paths and writes files with owner
permissions only. It never executes archived agents, patches or benchmark code.

```sh
python3 -B src/e2e/cooperbench/archive_campaign.py verify \
  --index artifacts/cooperbench-campaign-records-index/cooperbench-campaign-records-index-v2.json \
  --parts-root artifacts
python3 -B src/e2e/cooperbench/archive_campaign.py verify \
  --index artifacts/cooperbench-campaign-records-index/cooperbench-campaign-records-index-v2.json \
  --parts-root artifacts --restore <NEW_RESTORE_DIRECTORY>
```

The private archive retains model records, grading receipts, patches, failures,
preparation evidence, source snapshots and gate outputs. Its explicit exclusions
cover extracted benchmark baselines, local OCI image exports, rebuildable caches
and credential-bearing files. Image digests, recipes and dependency observations
remain in the records. The archive therefore preserves evidence but does not
provide every binary needed for fresh model execution or offline grading.
The index's `source_commit` records Git HEAD at capture; individual file hashes
identify the exact captured bytes, including the archive producer before its
publication. The sanitized pilot content bundle remains separate from these
private records. Dated restoration and remote-readback results belong in the
work log.

## Campaign runner

`campaign.py` runs one campaign of (cases × arms × repeats) for one model
through the pinned binary, the recording gateway, the loopback budget guard and
the local archive service, then grades and reports it. It replaces the per-batch
scripts under `.runs/cooperbench-campaign-20261026/`. Every stage writes JSON
receipts into the campaign directory and refuses to overwrite one; a failed
execution stays failed and stops the campaign with its evidence retained.

```sh
PY=.venv-rust-sdk/bin/python
$PY -B src/e2e/cooperbench/campaign.py prepare --manifest <campaign.json> --out <NEW_DIR>
$PY -B src/e2e/cooperbench/campaign.py build   --campaign <DIR>
$PY -B src/e2e/cooperbench/campaign.py run     --campaign <DIR> [--parallel N] [--deadline 2026-10-29T03:00:00Z]
$PY -B src/e2e/cooperbench/campaign.py grade   --campaign <DIR>
$PY -B src/e2e/cooperbench/campaign.py report  --campaign <DIR>
```

The manifest (`schema: cooperbench-campaign/1`) names the campaign (at most 12
lowercase characters), the model, `max_output_tokens`, `ceiling_cents`,
`key_file`, the arms (any of `solo100`, `no-comm`, `comm`, `solo200`), `repeats`,
`seed`, optional `reasoning_effort`, resources (`cpus`, `memory_mib`; solo200
doubles both) and the loopback ports (`guard_port`, `archive_port`,
`fixture_port`). Each case carries `index`, `repo`, `task`, `base`, `features`,
`profile`, the admission receipt that admits exactly that task, and one image
per needed kind (`solo`, `comm`, `no-comm`): either `{"kind": "oci-tar", ...}`
with its digests or `{"kind": "build", "args": [...]}` with the exact
`build_image.py` arguments. `cases-from-recipes` turns the frozen
`confirmation-image-recipes-v3.json` rows into such cases for the 27-pair frame.

`prepare` validates the manifest, freezes the order (a seeded shuffle of the
(case, repeat) blocks and of the arms inside each block), renders one spec per
execution and writes `declaration.json` with the hashes of the manifest, every
spec, the pinned binary, the source tree and the helper scripts. `build` makes
every needed image present in the local store, one receipt per image in
`images.json`; it is resumable and `run` builds or loads only what is still
missing. An image deleted after an earlier campaign is rebuilt from the same
arguments into a dated sibling directory, and the run is checked against that
rebuilt receipt. Builds and loads refuse to start with under 4 GiB free.

`run` starts the archive stub and the budget guard on the campaign's own ports,
with the ledger (`model-budget.sqlite3`) and archive state inside the campaign
directory, so two campaigns for two models can run at once on one machine. For
each execution in order it checks the image digests, launches the run, extracts
the sealed submissions after a fresh replay, validates every transcript and
episode (`execution_check.py`), reads the archive back byte for byte
(`archive_check.py`), confirms sandboxes and host services are gone, and records
the result in `progress.json`. Charges are attributed per run from the call
audit (`audit_calls.py`), written as `audit-<order>.json` after each run when
sequential and as `audit-launch-<n>.json` at the end of every launch. An image
is deleted once no pending execution needs it. `--parallel N` keeps N
executions in flight; the guard admits two provider calls at once and its slot
count is fixed in `budget_guard.py`, so the runner refuses any N whose widest
pending arm could exceed that (two-agent arms therefore run with N=1). A fixture
campaign has no such limit. `--deadline` stops new executions after the given
UTC time, lets the ones in flight finish, and records `stopped_by: deadline`.
A campaign that recorded a failure resumes only after `resumed_after_failure`
is added to `progress.json` by hand; a changed source tree needs
`--allow-source-drift` and is recorded as drift.

`grade` reads `progress.json`, grades every valid execution that `grades.json`
does not yet hold (solo or pair mode of `campaign_grader.py`, patches checked
against their extraction hashes) and may trail a running `run` in a separate
process: it never writes `progress.json` and holds no lock. `report` writes
`report/results.json`, `results.csv` (the pilot export columns plus `campaign`,
`repeat`, `provider` and `provider_cost_nano_usd`) and `summary.json` with
per-arm counts, per-case outcomes, and paired differences computed only over
blocks in which every manifest arm completed; incomplete blocks are listed.
No interval or significance claim is computed.

A free check uses the local fixture provider instead of the guard: set
`"model": "cooperbench-fixture"` and `"fixture": "<scenario>"`, and mark the
assignments with `fixture-assignments` so each agent's prompt carries its
private marker. The record of such a check is
`.runs/cooperbench-campaign-fixture-e2e-v1/` (jinja 1465, solo100 and comm) and
`-v2/` (two repeats, `--parallel 2`, a past deadline first). Unit tests:
`.venv-rust-sdk/bin/python -m pytest src/e2e/cooperbench/test_campaign.py -q -o addopts=''`.

## Phase 2 analysis and content

`analyze_campaign.py` reads one or more campaign `results.csv` exports and
writes per-model and pooled arm counts, paired differences over complete
blocks, a percentile bootstrap that resamples base pools, and the exact
McNemar reference. `report_phase2.py` writes the Markdown report from the
campaign summary, results and that analysis; `render_phase2.py` draws the
results figure from the same files with the brand directory;
`fill_film_numbers.py` fills the explainer film's `numbers.json` from the
campaign report and one recorded messaging-arm trace. The film source lives
under `src/media/cooperbench-film-phase2/`. Dated results and the campaign's
stops belong in the work log.

```sh
python3 -B src/e2e/cooperbench/analyze_campaign.py --results <CAMPAIGN>/report/results.csv --output <NEW>/analysis.json
python3 -B src/e2e/cooperbench/report_phase2.py --campaign <CAMPAIGN> --analysis <NEW>/analysis.json --output <NEW>/report.md
python3 -B src/e2e/cooperbench/render_phase2.py --analysis <NEW>/analysis.json --results <CAMPAIGN>/report/results.csv --brand <BRAND> --output <NEW>/figure
python3 -B src/e2e/cooperbench/fill_film_numbers.py --campaign <CAMPAIGN> --label "<name>" --template numbers.json --output <NEW>/numbers.json
```
