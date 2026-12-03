# CooperBench reproduction: design record

Campaign: `cooperbench-openswarm-20261026`, preparation revision 1. The campaign
is undergoing calibration and has not been preregistered for confirmation.
Paid execution follows the free checks below. This file records design
decisions; dated results belong in the work log.

Required because this is a new research question and task adapter. The
`lab-experiment-design` headless written-brief route applies. The owner's brief
delegates design, model selection, predictions and routine implementation to
the executing agent. Predictions below are the agent's, never attributed to
the owner. The subsequent instruction sets a maximum of USD 50 for model spend.
The conservative operational limit is USD 50 for the entire campaign, including
failed requests, retries, grading and infrastructure. Free preparation had no
model or infrastructure charges; calibration charges remain in the cumulative
operator ledger.

## Written-brief stages

| Step | Design decision or current gate | Owner's words | Confirmation |
| --- | --- | --- | --- |
| 1 question | Does solo outperform two-agent cooperation in joint feature correctness, and does communication reduce merge conflicts without a correspondingly useful correctness gain? Results guide which coordination mechanisms deserve a subsequent experiment. | "The success-rate gap between one agent implementing both features and two agents cooperating." | from the brief |
| 2 base | Pinned CooperBench tasks and independent grader, with an OpenSwarm guest adapter. Existing MapNet games do not measure coding integration. | "I like trying to use and verify cooperbench first as a starting point" | from the brief |
| 3 arms | Solo, pair without messaging, pair with messaging; resource-matched sensitivity comparison separate from original per-agent limits. | "Use three arms: solo with both features; two agents without communication; two agents with communication." | from the brief |
| 4 measures | Joint correctness, clean merge, application status, individual feature results, runtime validity, latency, token usage and communication. Paired differences with cluster-aware uncertainty. Numeric decision thresholds and precision gate remain to be frozen before confirmation. | "Report paired effect sizes and uncertainty, denominators, failures and sensitivity to scoring choices." | from the brief |
| 5 free check | Passed for the Jinja calibration pair: guest coding, disabled channels, grader controls including the combined reference, interruption, replay, local archive readback and teardown. Every additional pair still needs admission controls. | "Verify submission capture, grading, interruption, archive completeness and teardown before paid runs." | from the brief |
| 6 calibration | In progress. The first solo attempt motivated matching the reference Python environment and making installed edit commands explicit. The entire Jinja 1559/base-commit pool stays out of confirmation. | "Use free checks first, then a small paid calibration." | from the brief |
| 7 prediction | Not frozen. Agent expects solo correctness to exceed pair correctness and messaging to reduce clean-merge failures; magnitude and useful-effect criteria require calibration. | "Clearly label your predictions and design choices as yours" | from the brief |
| 8 declare/run | Not started. Freeze a hashed campaign manifest after calibration, before confirmation. | "Before confirmation, freeze the task manifest, model and image pins, prompts, configurations, repeats, execution order, primary outcomes, meaningful effect thresholds, uncertainty method, exclusion/retry policy and stopping rule." | from the brief |
| 9 report | Not started. Findings can be inconclusive; unfinished evidence cannot count as completion. | "A scientifically inconclusive result can be valid; an unfinished or inadequately powered campaign cannot be relabeled complete." | from the brief |

## Claim to experiment mapping

Primary source: [CooperBench v2](https://arxiv.org/html/2601.13295v2),
26 January 2026, sections 2 through 5 and appendices B and E. The paper describes
652 pairs across 12 repositories, five model families and OpenHands 0.54.
Per-agent action allowance is 100. Solo receives both features; each cooperating
agent initially receives only its own feature in an isolated workspace.

| Target | Reported finding | Proposed comparison and limits |
| --- | --- | --- |
| Solo versus cooperation | Cooperative success falls below solo, with gaps approaching 50% relative for leading models. Figure 3 uses Wilson intervals over task sets. | Paired joint-correctness difference on identical frozen pairs and repeats. OpenSwarm scaffold and a smaller sample make this a documented adaptation. Model choice is pending credential and cost checks. |
| Messaging and integration | Messaging reduces naive merge conflicts for four models; its joint-success difference is not statistically significant. | Pair with/without messaging; report clean-merge rate and joint correctness separately. Nonsignificance never establishes equivalence. A useful-effect margin must be declared before confirmation. |
| Task characteristics | Coordination difficulty need not equal individual task difficulty. | Predefine repository, feature-pool identity, patch overlap and description lengths without reading confirmation outcomes. Subgroup associations and trace explanations are exploratory. |

The pinned upstream revision is `63b9d44d9f39a02fccf5bf0052db48a917a011fd`.
Its default task discovery returns 652 pairs in 30 task directories; the named
`all` subset returns zero because of string/integer task-ID mismatch. Counts
must be asserted before execution. `flash_10` is outcome-curated smoke data.

Paper grading uses `git merge-file`, then a trained small conflict resolver;
unresolved conflicts fail both features. Current upstream grading uses a Git
branch merge and permits lead-only fallback. Preserve the pinned upstream
outcome with merge strategy and both application outcomes. Also report strict
clean-merge joint correctness. Neither is an exact reproduction of the paper's
resolver. A missing resolver/model/scaffold must remain an explicit adaptation,
not an implied recovery of original numerical results.

The inspected paper-era OpenHands configuration initializes reasoning effort
as `None`, then changes it to `high` for non-Gemini models in `model_post_init`.
Its output allowance resolves from LiteLLM metadata. That source path does not
establish the actual paper run configuration. Explicit OpenSwarm reasoning
levels and response ceilings remain documented adaptations, including when a
larger allowance repairs calibration cutoffs.

## Integration and validity

The `cooperbench` built-in world records bounded, privately submitted UTF-8
patch chunks and seals their SHA-256 digest. Scores stay zero. It neither runs
repository code nor grades correctness. Only replay-verified, authenticated
events determine the bytes passed to the independent scorer. Agent assertions
about tests or success do not affect outcomes.

Development starts on the supported Apple guest profile with no infrastructure
charge. This is not a native security acceptance result. Every agent uses an
isolated repository and the normal OpenSwarm edge, model gateway, communication,
lifecycle and evidence paths. Gold patches and hidden tests exist only in the
grader environment. Feature assignments cannot enter public world parameters.
Only the assigned description becomes readable inside each agent's guest.

The no-messaging arm must reject every engine message destination and expose no
peer patches, descriptions or shared writable files. The normal engine cursor
and elapsed clock are not secret or proof against covert timing channels; the
scientific intervention concerns the explicit communication tools.

The external operator, not OpenSwarm core, enforces a durable monetary budget.
Each request reserves a conservative upper bound before transmission. Missing
usage keeps that reservation charged. Concurrent requests cannot overcommit;
restarts preserve the ledger. No automatic paid retries bypass the reservation.
Model/API rates and limits must be verified and pinned before calibration.

The next calibration version uses the `conditional-v1` paired prompt policy.
Both paired arms receive identical system and feature-specific text. Message
requirements are conditional on the available tool; the no-message arm removes
that tool and inbox polling and disables all explicit engine channels. This is
an explicit OpenSwarm ablation adaptation because the paper's exact no-message
prompt has not been recovered. It cannot be pooled with earlier prompt versions.

The separate solo-200 arm matches the pair's total allowance of 200 tool actions.
This matches action opportunities, not observed token usage, model cost or CPU
time. Each agent can make a final response after its last tool action, giving
201 versus 202 maximum model responses for solo-200 and the pair respectively.
Actual usage and cost remain separate outcomes. The original solo-100 comparison
remains unchanged; the action-matched arm must never replace it silently.

## Sampling and analysis gates

`paired_intervals.py` evaluates conservative candidates for independent paired
draws. Its conditional method assigns exact binomial intervals to the discordance
probability and the direction probability conditional on discordance. The
default splits the per-contrast error rate equally; `--q-error-fraction` permits
a fixed unequal allocation whose two error rates still sum to that rate.
The allocation must be frozen before confirmation, never chosen from its
outcomes. Their rectangle projects to an interval for
the mean paired difference, with joint coverage justified by the union bound.
The marginal reference method instead subtracts intervals for the two discordance
directions. Three primary contrasts use a per-contrast error rate of 0.05/3.
Both methods retain uncertainty when no discordance is observed. The power
calculation enumerates the selected interval's rejection rule, rather than
substituting a different test.

This candidate requires an independently sampled fixed frame, such as draws
with replacement and fresh independent model executions. It does not justify
binomial inference on an arbitrary fixed or clustered task list. Known frame
membership, provider-drift sensitivity, actual cost, baseline range and useful
precision remain prerequisites before selection as the confirmation method.
The [NIST binomial inversion reference](https://www.itl.nist.gov/div898/handbook/prc/section2/prc241.htm)
supports the component intervals; their paired projection is an agent derivation.

Admission requires both individual gold controls, actual negative-test failures,
and a combined reference that passes both feature suites. Preserve exclusions
and all failed attempts. A conflict between the two individual gold patches is
not an exclusion: the supplied combined reference can establish compatibility.
Requiring a naive gold merge would preferentially remove the conflict-prone
tasks central to the communication question. Disjoint feature pools separate calibration and
confirmation where feasible. Choose repository-diverse pairs with fixed random
selection and order. Do not select based on agents' confirmation performance.

Calibration determines affordable repeats and the precision possible under the
cap. Independent information is bounded by feature pools and repositories, not
the raw number of repeated calls. Analyze paired differences with repository or
feature-pool clustering and report the cluster count. Preregister practical
effect margins, failure denominators and sensitivity rules before paid
confirmation. Insufficient precision triggers a scoped limitation, not a claim
of no difference or completion of the full reproduction objective.

`planning.py` computes exact two-sided McNemar power for independent paired
binary outcomes. It varies discordance and significance thresholds rather than
estimating them from a single calibration pair. The result is an optimistic
reference: repository and shared-feature dependence require a separate design.
Repeated execution of one pair cannot substitute for independent task sampling.
The repeat and power requirements also follow the recommendations in
[On Randomness in Agentic Evals, v3](https://arxiv.org/abs/2602.07150v3).
An equivalence claim about communication needs its own margin and precision
criterion; a directional test's failure to reject cannot supply that claim.

## Pipeline ownership

OpenSwarm's Smithers gates, installed CLI, replay and archive are the execution
and evidence pipeline. The lab registry was inspected read-only: its listed
templates do not provide an OpenSwarm coding-agent executor. No lab experiment
has been declared or represented as run. A registry adapter, if used, must run
the real OpenSwarm path; `experiment.json` may only be created through `lab`.

Working evidence belongs under `.runs/cooperbench-campaign-20261026/`.
Finished deliverables are published with the brief,
sources and producing scripts as ingredients. Historical artifacts and lock
entries remain unchanged. Reports distinguish fresh model/test execution from
deterministic replay of already recorded events.

## Phase 2: OpenRouter screens and a repeated-trial reproduction (2026-10-28)

The owner's direction after the pilot: run a few more models through OpenRouter,
then produce a reproduction of the paper's two headline comparisons that is
sound enough to publish as a thread, and later move the open-weights arm to a
rented GPU. These are the agent's design decisions under that brief.

Cost analysis of the pilot changed the plan. Cached input, not the headline
price, dominated spend: 28.4M of the 30.7M pilot input tokens were cache hits,
over about 265 calls per four-arm block. A model therefore needs cheap cache
reads and automatic prefix caching through OpenRouter. Projected cost per
four-arm block at the pilot's token profile: gpt-5.4-nano $0.22,
deepseek/deepseek-v4.1-flash $0.09, qwen/qwen3.7-flash $0.045,
xiaomi/mimo-v2.6-flash $0.08. OpenRouter requests pin one provider with
fallbacks disabled and request usage cost; the operator guard keeps the
pinned-rate reservation and charges the larger of the pinned amount and the
reported cost. A reply from any other provider halts the ledger.

Sample size moved from 280 blocks to a 30-point target. The paper reports gaps
near 50% relative for leading models; the project's exact paired power function
gives 46 to 64 independent blocks for a 30-point difference on one primary
contrast at 80% power, and 59 to 84 for three contrasts. The supported frame has
27 admitted pairs in 14 base pools across 10 repositories; repeats within a pair
are not independent draws, so the analysis clusters by base pool and reports the
cluster count. Six reference-control candidates stay excluded for runtime
reasons only.

| Step | Decision |
| --- | --- |
| Screen | Six solo-100 runs per candidate on the six calibration pairs, same 2 through 4 joint-success gate as before, about $0.25 per model. Candidates: deepseek-v4.1-flash, qwen3.7-flash, mimo-v2.6-flash. Admission is by the gate, not by preference. |
| Confirmation frame | The 27 supported pairs, three arms (solo-100, pair without messages, pair with messages), a fixed number of repeats per cell, the two cheapest admitted models. solo-200 is dropped from the headline and stays optional. |
| Primary contrast | Joint correctness, solo-100 minus communicating pair, paired within (pair, repeat), clustered by base pool. |
| Secondary contrasts | Communicating minus silent pair on joint correctness and on raw merge conflicts; strict clean-merge joint correctness alongside the pinned upstream outcome. |
| Execution | The reusable campaign runner (`campaign.py`) freezes order, builds images from the retained recipes, runs through the pinned binary, guard and archive stub, grades with the pinned upstream grader, and audits the ledger. Repeats are fresh model executions, never replays. |
| Stopping | Complete the frozen cells or stop on the first validity failure with evidence retained; no outcome-dependent replacement. |
| Report | Per-arm counts, per-pair table, paired differences with cluster-aware uncertainty, costs, call counts, and the explicit adaptations (scaffold, models, prompt policy, grader revision). |

Predictions (the agent's, not the owner's): solo-100 joint correctness exceeds
the communicating pair by at least 20 points for any model that passes the
screen; communication reduces raw merge conflicts relative to the silent pair;
its effect on joint correctness is small relative to the solo gap. The
no-messaging arm remains the declared ablation adaptation.

Outcome (2026-10-28): the DeepSeek flash campaign completed 22 of 26 pairs with
all three arms; the dated results, exclusions and stops are in the work log. The
solo-minus-messaging-pair prediction (at least 20 points) was not met at the
point estimate (+18.2, interval [0.0, +34.8]); the conflict prediction held
(-50 points, interval excludes zero); the correctness effect of messaging was
positive but its interval reaches zero. Qwen and MiMo were not admitted.

