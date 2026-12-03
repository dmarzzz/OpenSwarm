# CooperBench adapter

The CooperBench adapter connects isolated coding-agent guests to independent
feature-test grading. The experiment design and current preflight instructions
live in [`src/e2e/cooperbench/`](../e2e/cooperbench/README.md). The adapter is a
documented scaffold adaptation of CooperBench, not an exact reproduction of its
OpenHands execution environment or learned merge-conflict resolver.

## Execution boundary

The `cooperbench` built-in world accepts ordered UTF-8 patch chunks and a final
SHA-256 seal. It records exact bytes as authenticated action events. Each agent
sees only its own submission metadata; observer state contains metadata for all
submissions. Patches do not appear in peer views. Every score is zero and the
world marks grading as external. A submission is transport evidence, not a
correctness result.

Repository execution and hidden tests remain outside the deterministic reducer.
Agent guests receive the clean base repository and only their assigned feature
description. The image entrypoint selects that description using the identity
supplied by the host before `swarm-init` starts any agent process. Other feature
assignments remain root-only. Gold implementations and hidden-test patches are
not image inputs. An explicit build-context allowlist prevents accidental
inclusion of the dataset or source checkout.

The initial adapter uses the supported Apple development profile. It does not
establish native security acceptance. The ordinary edge owns agent identity,
the gateway routes model calls and records bodies, and the existing lifecycle
owns readiness and teardown. Communication uses engine channels. Disabling both
the topology and public channel prevents explicit inter-agent messages; it does
not claim to remove shared timing or global-cursor observations.

The paired prompt builder retains a pinned paper-template binding policy.
Its `conditional-v1` policy renders identical feature-specific instructions
for both communication arms, conditioning message requirements on the presence
of the `send_message` tool. `--no-communication` requires this policy. The guest
system instruction is also identical across the two arms; disabling communication
removes the message tool and inbox polling, while the run spec disables engine
channels. Feature descriptions remain literal inputs. This conditional policy
is a declared ablation adaptation, not the paper's recovered ablation prompt.

## Patch protocol and grading

`append` requires exactly `a`, `index` and `text`. Indexes are consecutive;
identical retries acknowledge the existing chunk without emitting another
event. Conflicting retries, gaps, invalid UTF-8, NUL and exceeded byte/count
bounds are refused. JSON-encoded event bounds are checked before state changes.
The client additionally fits each request under the world API's action-body
limit. The typed limits and examples are generated in the
[built-in worlds reference](reference/worlds.md).

`submit` requires exactly `a` and `sha256`, matching the accumulated bytes.
Sealed submissions are immutable. An empty sealed patch remains distinguishable
from a missing submission and fails benchmark grading. Draft chunks from an
interrupted run never become an implicit submission.

The operator extractor requires a fresh successful `openswarm replay`, verifies
manifest hashes, binds accepted events to inputs and authenticated edge request
IDs, reconstructs the bytes, and checks their seal against the final state.
Only those bytes enter independent grading. Submitted correctness claims have
no role. The extractor currently accepts development records; native Witness
records need a dedicated checked reader.

Pinned upstream correctness, input-application outcomes, merge strategy and
clean-merge correctness remain separate fields. A lead-only fallback result
does not establish successful integration of both patches. Replay verifies
already recorded world events; it does not rerun model calls or hidden tests.

Admission checks require both gold patches, both negative controls and the
combined reference. `campaign_grader.py --trace-negative` adds a separate
diagnostic when a failing upstream shell runner suppresses its captured test
output. The diagnostic invokes the unchanged runner with `bash -x`; a nonzero
exit and an actual failing-test record are required. The original upstream
result stays in the receipt. Traced output never replaces a benchmark score.

The grader records the guest kernel's OOM counter after startup and before
teardown. A changed counter invalidates processing even if the test runner
returns a score. The default allocation is two CPUs and 2 GiB;
`--memory-mib 8192` selects a separately recorded larger envelope. Reference
controls and later grading must use the selected envelope consistently.
Earlier killed attempts remain in the evidence.

Guest images pin the Python runtime and test dependencies separately from the
repository export. `build_image.py --pytest-compat` filters only
`pytest.PytestRemovedIn10Warning` in guest shell commands. This compatibility
setting requires the pinned pytest 9 profile and becomes part of the image
digest. The reference grader and repository tests remain unchanged. Every
admitted environment needs a visible-baseline check before model execution.
Baseline exports default to a 256 MiB uncompressed limit. The grader operator's
explicit `--export-baseline --baseline-limit-mib 1024` admits larger tracked
repositories, records the bound, and retains the same path, link and file-type
checks. The maximum remains 1 GiB; an export-limit failure is infrastructure
evidence, not a feature-test outcome.
The `python311` profile also accepts `--python-requirements FILE` to replace the
default dependency list with exact `package==version` pins. Options, URLs,
environment markers and duplicate package names are refused. The effective
requirements file is included in the recorded image inputs.
The Python 3.11 profiles include `less`, which Click's visible pager tests use.
The `python312` profile requires explicit reference dependency pins and a
digest-pinned Python runtime. Installation, package provenance, the launch
manifest and guest boot all use Python 3.12. The `datasets` fixture checks a
writable source import and one visible logging test before a synthetic patch
submission; it does not establish hidden-test correctness or model capability.

The `pillow-python311` profile adds Pillow's native build dependencies and
compiles extensions from a separate copy of the clean baseline in the builder
guest. The first shell action copies those extensions into the writable source
tree after its baseline commit. Native source edits can be rebuilt with
`python3 setup.py build_ext --inplace`; cached extensions alone do not reflect
later C edits. No reference-image extension or gold patch enters the guest.
The `pillow` fixture probes visible ImageOps tests, and `dspy` probes visible
evaluation tests using DummyLM. These probes do not establish full-suite success.

The `tiktoken-python311` profile requires a digest-pinned `--rust-image`,
`--rust-lockfile` and exact Python build dependency pins. Its lockfile must name
the baseline root and checksum-pinned crates.io dependencies. Compilation runs
only in the builder guest. Each episode receives the baseline extension and
writable Cargo registry and target caches after committing its baseline.
`python3 setup.py build_ext --inplace` rebuilds edited Rust sources with offline
Cargo access. Public encoding data is cached through the baseline's hash-checking
loader. Cache hashes and compiler versions enter the image's package receipt.
The `tiktoken` fixture runs the visible public tests, edits a synthetic extension
attribute, rebuilds it, and imports that attribute from the writable workspace.
It does not expose hidden tests or establish feature correctness.

The `llama-python310` profile selects a pinned Python 3.10 runtime and places
the writable `llama-index-core` namespace first on `PYTHONPATH`. Explicit
`--llama-cache` inputs provide public stopwords, Punkt tables, cl100k and GPT2 tokenizer
data for offline use. Input hashes, a pinned NLTK repository revision, archive
paths and expanded sizes are validated before the builder unpacks anything.
The guest login shell restores these paths after launch clears image environment
variables. The resulting cache hashes enter the package receipt. The `llama` fixture checks
the imported source path, offline tokenizer and stopwords, then runs the visible
sentence-splitter tests. Public corpus snapshot changes remain an environment
adaptation when the reference grader's corpus version is unavailable.

The `go121` and `go122` guest profiles require `--go-image` with an immutable image digest.
Each copies only the Go runtime from that image, checks the selected minor version on Linux arm64,
and exposes `go` and `gofmt` in the command client's ordinary shell path.
The task repository still comes from the separate clean baseline export.
No reference-image repository, hidden tests or runner script enters the guest.
Baseline compilation is cached during the image build, then copied into each
agent's writable workspace on its first shell action. Source changes invalidate
Go's ordinary content-addressed build cache. This avoids charging a cold compiler
startup against the shell action deadline; test outcomes still require execution.

The `node22` profile requires a digest-pinned `--node-image`, an exact
`--pnpm-version` from major 8 or 10, and a baseline `pnpm-lock.yaml`.
Dependencies install with the frozen lockfile inside the builder guest; the
clean repository export remains unchanged. Each agent receives a writable copy
of the resulting arm64 dependency directory on its first shell action. Image
receipts include runtime versions, the lockfile hash, direct dependencies and
the complete pnpm package-directory inventory. Package-manager versions come
from the pinned reference image readback, since a Dockerfile can differ from
its published image. Cypress browser downloads are disabled; this environment
supports the benchmark's Jest tests, not Cypress browser acceptance. The `node`
fixture scenario runs the baseline's visible `handleSubmit` Jest suite through
the real guest shell before any model call is permitted for that environment.

## Spending and evidence

The coding client accepts only completed `stop` or `tool_calls` model responses.
Output cutoffs, filtered responses and missing completion reasons fail the agent
episode after sealing its existing patch. Incomplete tool calls are never
executed, and no automatic model retry is made. The recorded partial patch can
still be graded independently; a sealed submission does not imply normal model
completion.
World closure and the CLI exit code alone do not establish successful agent
execution. Operator validity checks also inspect episode failure facts and the
provider's recorded completion reasons.

Monetary accounting belongs to the experiment operator, outside OpenSwarm core.
The operator proxy reserves the full pinned model-context input cost plus the
allowed output cost in a durable transaction before each provider request.
Unknown billing keeps its reservation. Validated cached-input counts use the
pinned cached rate; missing cache detail keeps the full input rate. The explicit
legacy-policy migration retains all historical charges and the campaign cap,
records its previous settings and refuses while a request remains in flight.
An explicit `--model PIN --switch-policy REASON` transition selects another
allowlisted policy only with no requests in flight and no accounting halt.
It preserves every historical charge and the campaign cap, records both policies
and the reason, and invalidates older proxy processes even after switching back.
It never reprices earlier calls. Other policy or cap changes cannot reset an
existing ledger. A cumulative phase ceiling can reserve only a portion of the
campaign budget for calibration.
The allowlist includes pinned GPT-5, GPT-5 Mini and GPT-5.4 nano snapshots;
each policy carries its official pricing source. A listed policy establishes
accounting support, not model availability or benchmark capability. Selection
still requires a separately declared calibration and a frozen model pin.
The operator's `--max-output-tokens` selects a 4,096- or 16,384-token response
ceiling. Changing that ceiling on an existing ledger also requires an explicit
policy transition. Reservations include the selected larger allowance; the
campaign cap remains unchanged. Guest and gateway response limits must match
the separately frozen experiment configuration.
Provider keys are read by the gateway and forwarded in flight; neither keys nor
authorization headers enter proxy receipts.
Three further policies forward to OpenRouter instead of OpenAI: pinned
`deepseek/deepseek-v4.1-flash`, `qwen/qwen3.7-flash` and `xiaomi/mimo-v2.6-flash`
at their listed per-token rates, each pinned to one upstream provider with
fallbacks disabled. The reservation, request hash and audit continue to use
the gateway-visible body; only the forwarded copy is rewritten to OpenRouter's
schema and asks for the provider's own cost. A reply served by any other
provider is charged at its full reservation, marked `provider-mismatch`, and
halts the ledger. A reported provider cost is recorded in
`provider_cost_nano_usd` and can only raise the rate-based charge, never lower
it; the reservation bound, unknown-billing rule and campaign cap are unchanged.
A listed OpenRouter policy still establishes accounting support only.
Failed proxy replies retain a bounded failure category, HTTP status when
available, and allowlisted provider error codes and parameter names. Provider
messages, URLs and headers are excluded. Failure metadata never releases the
request's conservative reservation.

`audit_calls.py` binds gateway dispatches and complete request/response bodies
to authenticated edge requests, then matches their hashes and token usage to
the operator ledger. Duplicate requests require distinct ledger entries. The
strict successful-call audit refuses missing, failed or unresolved evidence;
those calls remain charged and require a separate diagnosis. It never edits
accounting and does not establish an invoiced amount.
`--known-delivery-failures FILE` acknowledges only enumerated, manifest-pinned
edge failures whose provider responses completed successfully. The file names
the run, request, manifest hash, failed edge status and provider status. Unused,
duplicate or mismatched acknowledgements fail. Accounting still checks every
authenticated identity, body hash and token count. Such a receipt sets
`delivery_complete` to false and retains the failures; accounting reconciliation
does not make those calls or their episodes valid experiment results.
`--known-provider-failures FILE` separately acknowledges a failed request with
unknown billing. Each entry pins the run, request, manifest hash, recorded
status, ledger identity, request hash and original reservation. The ledger must
still mark that exact request `unknown-charged`, retain the full reservation,
and contain no invented usage or response hash. Duplicates, unused entries and
mismatches fail. The receipt reports successful response matches separately
from failed requests accounted for, and sets `provider_usage_complete` to false.
This is conservative charge accounting, not recovered provider usage or a
valid benchmark result. The default audit continues to refuse these failures.

Working runs, failed attempts, image inputs and grader receipts remain under the
campaign evidence directory. Finished reports, datasets and content assets are
published separately from the source tree. The
[design record](../e2e/cooperbench/DESIGN.md) owns sampling, calibration,
preregistration and inference requirements. Actual results belong in the
work log and [status](STATUS.md).
