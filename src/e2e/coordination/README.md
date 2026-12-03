# Coordination experiment review tools

`audit.py` reads single-project CooperBench declarations and collected run
records. It performs no model calls, infrastructure operations, grading or
changes to those records.

```sh
python3 src/e2e/coordination/audit.py \
  --project ~/osw-projects/cb \
  ~/osw-projects/cb/c12.txt \
  ~/osw-projects/cb/c12w.txt
```

The checker requires recorded acceptance and replay agreement, matching cell
settings, exact feature coverage, typed grading outcomes, consistent positive
test counts and a graded patch hash matching the selected final product.
An incomplete cell or multiple valid attempts with the same declaration
withhold the aggregate score. It does not independently replay the experiment
or verify cloud cleanup. Native failures that never reach the collected run
directory require a separate attempt inventory.

A code import failure can legitimately score zero without executing tests.
When the scorer reports zero test counts, the conservative checker withholds
the score and manual classification is required. Positive reported counts can
include collection errors; they do not prove that tests executed. A missing
or unfinished grading receipt is never a zero score.

## Unlaunched prompt candidates

These files are proposed treatments, not installed runner settings or evidence
of improved scores:

- `prompts/owner0.txt` adds one-writer ownership of overlapping regions to
  `lead0`. Compare it with `lead0` under identical integrator, resource and
  model settings.
- `prompts/selfscore0.txt` changes only the first scoring explanation in
  `self0`: the final combined product is graded, partial feature credit is
  possible, and conflicting private patches earn no separate grade.

The guest's higher-priority instructions also require review before another
self-organization treatment. An instruction to implement the originally
assigned feature competes with lower-priority permission to accept another
role or submit no changes. Correcting that mismatch requires a versioned
guest change, not simply appending another user-level prompt. Current campaign
prompts remain frozen.

## Film review

`film-corrections.json` proposes exact, anchored narration and caption changes
to the historical c11 segment. It records the reviewed script hash, original
text and evidence for each correction. It does not edit the owning film
checkout, add the unfinished c12 results or establish that a revised video
has been rendered. Apply only after checking the original text still matches,
then inspect the graphics and rendered narration.

`film_preview.py` prepares a separate copy of the existing film with those
corrections and three additional scenes: the new team results by task, solo
repeats with the response-limit change, and observed role behavior. It retains
the owner's task profiles and brief system overview. The owner script must
match the reviewed hash; an existing output directory is refused.

```sh
python3 src/e2e/coordination/film_preview.py \
  --source ./src/films/cooperation \
  --output .runs/coordination-20261115/film-review-v1 \
  --audit .runs/coordination-20261115/c12-audit.json \
  --historical .runs/coordination-20261115/c11-audit.json
python3 .runs/coordination-20261115/film-review-v1/preview.py
```

The preview is silent and uses estimated timings. It is not a final video.
Missing cells display `pending`; no incomplete aggregate is shown. The input
hash manifest identifies the source snapshot and voice clips needing
regeneration. Final production requires refreshing the audit, reviewing the
closing against complete results, regenerating changed narration, rebuilding
with actual voice durations, and checking the rendered film. The preparer
does not copy audio or launch recording, narration or paid experiments.

## Results write-up

`report.py` renders the per-task comparison and task profiles from the checked
audit files, with the named behavioral evidence snapshots beside the audit.
The default refuses unresolved cells and unverified cloud cleanup. `--draft` permits a working note with
explicit pending labels and withheld totals; it does not establish final
campaign completion. Task ratings are identified as a manual rubric, and
historical evidence is distinguished from newer scores.

`evidence.py --report RESULTS.md --output evidence.json` preserves a final
report and the exact text inputs named in its provenance section. Every input
hash is checked before packaging, and existing output files are refused.

```sh
python3 src/e2e/coordination/report.py \
  --audit .runs/coordination-20261115/c12-audit.json \
  --historical .runs/coordination-20261115/c11-audit.json \
  --profiles ./notes/research/task-profile-v0.1.json \
  --output notes/experiments/coordination-20261115/RESULTS_DRAFT.md --draft
```

## Focused checks

```sh
python3 -m pytest -q src/e2e/coordination/test_audit.py
ruff check src/e2e/coordination
```
