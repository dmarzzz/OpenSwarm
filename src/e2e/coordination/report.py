"""Render the coordination result write-up from checked cells and task profiles.

Incomplete reports require --draft. The checker remains the owner of score
validation; this renderer adds no scores for missing or failed attempts.
"""

import argparse
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path

from film_preview import LABELS, TASKS, checked_score


def read(path):
    return json.loads(path.read_text())


def render(audit_path, historical_path, profiles_path, output, draft):
    audit, historical, profiles = map(read, (audit_path, historical_path, profiles_path))
    required = set(LABELS) - {"G1", "W1"}
    if set(audit["totals"]) != required:
        raise ValueError("Expected the seven declared c12 conditions")
    complete = all(
        audit["totals"][tag]["validCells"] == audit["totals"][tag]["declaredCells"] == 5
        and audit["totals"][tag]["features"] == 43
        for tag in required
    )
    if not complete and not draft:
        raise ValueError("Final report refused: declared cells remain unresolved; use --draft")
    evidence_inputs = [audit_path.parent / name for name in (
        "click-self-final.json", "role-instructions.json", "click-team-failures.json",
        "dspy-self-final.json", "grading-serialization.json", "launch-audit.json",
        "c12-failed-attempts.json", "exported-spec-audit.json",
        "delegation-leader-messages.json",
        "dirty-self-final.json",
        "c12-lease-history-audit.json",
    )]
    for path in evidence_inputs:
        read(path)
    cleanup = read(audit_path.parent / "c12-lease-history-audit.json")
    closures = cleanup["historicalClosures"]
    cleanup_complete = (
        not cleanup["active"] and not cleanup["unaccountedRunLeases"]
        and cleanup["recordedRunLeases"] > 0
        and len({row["lease"] for row in closures}) == cleanup["recordedRunLeases"]
        and all(row["nativeGone"] and row["providerVerified"] and row["readback404"]
                and row["remaining"] == [] for row in closures)
    )
    if not draft and not cleanup_complete:
        raise ValueError("Final report refused: recorded cloud leases are not all verified closed")
    rows, pending, runs, totals = [], [], [], {}
    for tag, label in LABELS.items():
        origin = historical if tag in ("G1", "W1") else audit
        scores = [checked_score(origin, tag, task) for task, _ in TASKS]
        total = str(sum(scores)) if all(s is not None for s in scores) else "pending"
        totals[tag] = total
        rows.append(f"| {label} | " + " | ".join("pending" if s is None else str(s) for s in scores) + f" | {total} |")
        for (task, _), score in zip(TASKS, scores):
            c = next(c for c in origin["cells"] if c["tag"] == tag and c["task"] == task)
            if score is None:
                pending.append(f"- {label}: {task} ({c['selection']}).")
            else:
                a = next(a for a in c["attempts"] if not a["errors"] and a["score"] is not None)
                runs.append(f"| {label} | {task} | {a['run']} | {score}/{len(c['features'])} |")
    valid = sum(v["validCells"] for v in audit["totals"].values())
    declared = sum(v["declaredCells"] for v in audit["totals"].values())
    dspy_scores = [checked_score(audit, tag, "dspy-8563") for tag in required]
    best_dspy = max((score for score in dspy_scores if score is not None), default=None)
    lines = [
        "# Leadership and task division in OpenSwarm",
        "",
        f"{'Working draft' if draft else 'Results'} · {datetime.now(timezone.utc).isoformat()} · local",
        "",
        (f"The leading integrator passed {totals['L1']}/43 features and the delegating "
         f"integrator passed {totals['M1']}/43. Each leadership condition has only one run "
         "per task, so these scores do not establish a reliable gain over plain integration. "
         "The newer solo runs use a larger response limit, "
         "so team-versus-solo totals do not isolate the effect of agent count."
         if totals["L1"] != "pending" and totals["M1"] != "pending" else
         "The leadership comparison remains incomplete. Only checked cells receive scores below."),
        "",
        "OpenSwarm runs AI agents in separate virtual machines on rented DigitalOcean servers. "
        "In these trials, agents implemented features in private copies of one software project. "
        "For example, the Click task asks for twelve additions to an editor helper. The submitted "
        "changes become one program, which is graded with hidden tests. A feature counts only when "
        "its checks pass on that combined program.",
        "",
        f"The new batch has {valid}/{declared} checked task-condition cells. A cell is one task "
        "under one setup. The feature scores below were measured in these experiments; the review "
        "checks recorded acceptance and replay agreement, exact feature coverage, and the graded "
        "patch hash. It does not independently repeat replay. A separate cleanup audit is summarized below. "
        "This write-up and the accompanying video preparation are AI-assisted.",
        "",
        "## Results by task",
        "",
        "The new trials change leadership and task-division instructions and repeat the "
        "plain integrator and solo conditions. Pending cells have no score and prevent a total.",
        "",
        "| Setup | Click /12 | Jinja /10 | Dirty-equals /9 | DSPy A /6 | DSPy B /6 | Total /43 |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
        *rows,
        "",
        "The leadership instructions have not established a reliable improvement. Completed "
        "conditions must be compared task by task, with the small number of runs kept visible. "
        "An equal total can hide different task outcomes. The first plain integrator run is "
        "historical; its two new repeats use the same integrator prompt.",
        "",
        "The solo comparison also changes a response limit. The new solo runs allow 65,536 "
        "response tokens. Most historical solo cells allowed 16,384; historical dirty-equals "
        "already used 65,536. Team runs allow 16,384. The second DSPy task moved from 0/6 in "
        "the historical solo to 6/6 in both newer solos. Repetition and the limit change are "
        "both present, so this reversal does not isolate either cause.",
        "",
        "## What the agents could do",
        "",
        "The current messaging helper sends each message to every peer. The underlying world "
        "supports directed messages, but the exposed helper is a broadcast interface. The new "
        "team conditions retain all-to-all routes; a leadership prompt is not an enforced hub.",
        "",
        "The leading integrator is told to set a shared design. The delegating integrator may "
        "assign and review work. The self-dividing team has no integrator and may redistribute "
        "features or take review-only roles. These permissions do not establish that agents "
        "actually took those roles.",
        "",
        "On Click, the self-dividing team proposed central implementation by one worker, but "
        "only that worker's patch survived the merge; the other eleven patches conflicted. "
        "A worker that announced a clean branch later implemented changes again. Across all "
        "five completed delegation trials, the leader's twelve distinct broadcasts kept "
        "the original assignments or discussed integration. No explicit redistribution "
        "appeared in those broadcasts. Final patches "
        "and later actions therefore matter more than early statements of intent.",
        "",
        "The self-dividing dirty-equals run combined all nine patches cleanly and passed "
        "6/9 features. Two feature suites failed during test collection because of errors "
        "in the produced code; another failed tests. A clean merge therefore "
        "does not establish that the combined program behaves correctly.",
        "",
        "The self-division treatment also retained higher-priority instructions to implement "
        "the assigned feature and keep changes focused on it. Those instructions compete with "
        "the lower-priority permission to change roles or hand in no changes. This batch is "
        "not a clean test of unrestricted delegation.",
        "",
        "## Task profiles",
        "",
        "The task profiles are manual descriptions supported by task definitions and run "
        "observations. They are not a validated quantitative scale or a measured requirement "
        "for a particular number of agents. Each task arrives with a feature list, touches "
        "shared code, and has hidden or partial checks. The work differs in how changes combine "
        "and how much search they appear to require.",
        "",
        "| Task | Features | Size | Division | Coupling | Combination | Check | Depth |",
        "| --- | ---: | --- | --- | --- | --- | --- | --- |",
    ]
    axis = {a["id"]: a for a in profiles["axes"]}
    for task, _ in TASKS:
        p = next(p for p in profiles["tasks"] if p["id"] == "cooperbench/" + task)
        vals = [axis[k]["levels"][p["profile"][k]] for k in ("size", "cut", "coupling", "combine", "check", "depth")]
        lines.append(f"| {p['name']} | {p['pieces']} | " + " | ".join(vals) + " |")
    lines += [
        "",
        "The profile's historical DSPy A evidence says its best score was 4/6. "
        + (f"The new checked records include {best_dspy}/6. " if best_dspy is not None else "")
        + "Its categorical profile remains the owner's provisional rubric. The "
        "five software tasks share important structural features, so these results do not "
        "establish performance on arbitrary planning, discovery or proof tasks.",
        "",
        "## Controls and limits",
        "",
        "The new trials retain the original server sizes: teams on g-32vcpu-128gb and solos "
        "on g-16vcpu-64gb in sfo2. Each agent gets one virtual CPU and 8,192 MiB of memory. "
        "The model is gpt-5.5-2026-04-23 at medium reasoning through the Responses API. "
        "These are configuration controls, not equal aggregate resource budgets across setups.",
        "",
        "Self-dividing workers have 100 actions each; integrator setups have 150 per agent "
        "and one additional agent. Solo allowances scale with feature count. The 3,600-second "
        "world setting is not a coding deadline in this runner. The native binary and guest "
        "source remain pinned to the batch's recorded versions.",
        "",
        "Credit refusals, connection failures and startup failures created unscored attempts. "
        "A failed attempt is not a zero-feature score. Those attempts must remain in any "
        "eventual end-to-end cost or time accounting. The report does not present a complete "
        "campaign cost comparison. Historical task times exclude server preparation and grading.",
        "",
        (f"A separate lifecycle audit accounts for all {cleanup['recordedRunLeases']} recorded "
         "cloud leases used by this batch and its recovery attempts. Every lease has native "
         "closure confirmation, provider verification, no remaining resources, and resource "
         "readbacks returning 404. This excludes Claude's separate experiment 13."
         if cleanup_complete else "Cloud cleanup verification remains incomplete."),
        "",
        "## Distinct follow-ups and faster trials",
        "",
        "The next clean role test would align the higher-priority worker instructions with "
        "the existing self-division permission. A separate ownership prompt could ask for "
        "one writer per overlapping code region, compared with the same leading-integrator "
        "control. A scoring clarification could explain that only the final combined program "
        "is graded. These are proposed treatments, not measured improvements.",
        "",
        "A true hub is another distinct test. The existing engine supports restricted hub "
        "routing, but the runner must declare the leader first in an explicit team and route "
        "messages only to permitted recipients. The all-to-all control needs the same team "
        "declaration. Worker-to-worker denial and worker-to-leader delivery need local checks "
        "before a paid run. No hub result is claimed here.",
        "",
        "Trial scheduling can overlap grading with the next remote coding run and reuse a "
        "compatible prepared image. Six observed lane transitions spent about 658 aggregate "
        "host-seconds grading before starting the next cell. That is potential overlap, not "
        "a measured speedup. Recovery queued before a warm lane shuts down may also avoid "
        "another cold build. Runtime verification and cleanup must remain intact.",
        "",
        "## Unresolved cells",
        "",
        *(pending or ["All declared c12 cells have a unique checked result."]),
        "",
        "## Run references",
        "",
        "The following identifiers locate the selected accepted runs in the local experiment "
        "records. The checked input files preserve receipt and patch hashes.",
        "",
        "| Setup | Task | Run | Score |",
        "| --- | --- | --- | ---: |",
        *runs,
        "",
        "## Input provenance",
        "",
    ]
    for path in (audit_path, historical_path, profiles_path, *evidence_inputs, Path(__file__).resolve()):
        lines.append(f"- `{path}`: SHA-256 `{hashlib.sha256(path.read_bytes()).hexdigest()}`.")
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text("\n".join(lines) + "\n")
    print(json.dumps({"path": str(output), "validCells": valid, "declaredCells": declared, "draft": draft}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--audit", type=Path, required=True)
    parser.add_argument("--historical", type=Path, required=True)
    parser.add_argument("--profiles", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--draft", action="store_true")
    args = parser.parse_args()
    render(args.audit.resolve(), args.historical.resolve(), args.profiles.resolve(), args.output.resolve(), args.draft)
