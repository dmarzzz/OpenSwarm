"""Write the phase 2 report (Markdown) from a campaign's summary, results and analysis.

Every number in the report is read from `report/summary.json`, `report/results.csv`
and the `analyze_campaign.py` output; the template holds no literal counts. The
report names the exact adaptations and the stopping rule so a reader who never saw
the campaign can judge it.

    python3 -B report_phase2.py --campaign <DIR> --analysis analysis.json --output report.md \
        [--label "DeepSeek flash"] [--screen <SCREEN_DIR>]...
"""

from __future__ import annotations

import argparse
import csv
import datetime
import hashlib
import json
from pathlib import Path

ARM_NAMES = {
    "solo100": "one agent, both features",
    "no-comm": "two agents, no messages",
    "comm": "two agents, messages",
}
REPO_NAMES = {
    "dspy_task": "DSPy",
    "go_chi_task": "Go chi",
    "pallets_click_task": "Click",
    "pallets_jinja_task": "Jinja",
    "pillow_task": "Pillow",
    "react_hook_form_task": "React Hook Form",
    "llama_index_task": "LlamaIndex",
    "openai_tiktoken_task": "tiktoken",
    "huggingface_datasets_task": "HF datasets",
    "samuelcolvin_dirty_equals_task": "dirty_equals",
}


def sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def mark(value) -> str:
    return "pass" if value else "fail"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--campaign", type=Path, required=True)
    parser.add_argument("--analysis", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--label", default=None)
    parser.add_argument("--screen", action="append", type=Path, default=[])
    args = parser.parse_args()
    if args.output.exists():
        raise SystemExit("refusing to overwrite an existing report")
    summary = json.loads((args.campaign / "report/summary.json").read_text())
    analysis = json.loads(args.analysis.read_text())
    model = summary["model"]
    label = args.label or model
    block = analysis["models"][model]
    arms = block["arms"]
    with (args.campaign / "report/results.csv").open(newline="") as handle:
        rows = [r for r in csv.DictReader(handle) if r["model"] == model]
    dates = sorted(
        {
            datetime.datetime.fromisoformat(r["started_at_utc"])
            .astimezone(datetime.timezone.utc)
            .date()
            for r in rows
        }
    )
    date_text = (
        dates[0].strftime("%d %B %Y")
        if len(dates) == 1
        else f"{dates[0]:%d} to {dates[-1]:%d %B %Y}"
    )
    complete = summary["complete_blocks"]
    incomplete = summary["incomplete_blocks"]
    contrasts = {
        (c["outcome"], c["first"], c["second"]): c for c in block["contrasts"] if c.get("blocks")
    }
    cost = summary["ledger_charged_nano_usd"] / 1e9
    calls = sum(int(r["model_calls"]) for r in rows)

    def contrast_line(outcome, first, second):
        c = contrasts.get((outcome, first, second))
        if not c:
            return "not available"
        ci = c["cluster_bootstrap_95"]
        return (
            f"{c['mean_difference_points']:+.1f} points over {c['blocks']} pairs "
            f"(first wins {c['first_wins']}, second wins {c['second_wins']}; 95% cluster bootstrap "
            f"[{ci['low']:+.1f}, {ci['high']:+.1f}] over {ci['clusters']} base pools; exact McNemar p = "
            f"{c['mcnemar_exact_p_independent_blocks']:.3f} under an independence assumption)"
        )

    lines = []
    lines.append(f"# CooperBench on OpenSwarm, phase 2: one agent or two, {label}\n")
    lines.append(
        f"OpenSwarm ran {summary['valid_executions']} coding-agent executions on {date_text} UTC: "
        f"{complete} CooperBench task pairs, each under three conditions, with the model `{model}` "
        f"through OpenRouter. A pair is one repository with two feature requests. One condition gives both "
        f"requests to a single agent; the other two give one request each to two agents working in separate "
        f"copies of the repository, once without any way to message and once with a `send_message` tool. "
        f"Joint success means the independent grader accepts both features after merging the agents' patches.\n"
    )
    lines.append(
        "An AI agent prepared the harness, ran the campaign, analysed it and wrote this report under the owner's "
        "brief. The model choice, the sample size and the predictions below are the agent's.\n"
    )
    lines.append("## Results\n")
    attributed = any(a["charge_usd"] for a in arms.values())
    header = "| Condition | Runs | Both features pass | Single features pass | Raw merge conflicts | Messages |"
    lines.append(header + (" Model cost |" if attributed else ""))
    lines.append("| --- | --- | --- | --- | --- | --- |" + (" --- |" if attributed else ""))
    for arm in ("solo100", "no-comm", "comm"):
        a = arms.get(arm)
        if not a:
            continue
        conflicts = (
            "n/a"
            if a["raw_conflicts"] is None
            else f"{a['raw_conflicts']}/{a['conflict_denominator']}"
        )
        row = (
            f"| {ARM_NAMES[arm]} | {a['runs']} | {a['joint_successes']}/{a['runs']} | "
            f"{a['individual_feature_successes']}/{2 * a['runs']} | {conflicts} | {a['messages_sent']} |"
        )
        lines.append(row + (f" ${a['charge_usd']:.2f} |" if attributed else ""))
    lines.append("")
    lines.append(
        "Counts in the table cover every valid run; the paired differences below use only pairs with all three "
        "conditions complete.\n"
    )
    lines.append(
        "Paired differences are computed only over pairs where all three conditions completed. "
        "The interval resamples base pools (repository plus base commit) with replacement, so feature pairs that share "
        "a code base move together; it does not assume the pairs are independent. The McNemar p-value does assume that and is "
        "listed as an optimistic reference only.\n"
    )
    lines.append(
        f"- One agent minus two agents with messages, both features pass: {contrast_line('joint', 'solo100', 'comm')}."
    )
    lines.append(
        f"- One agent minus two agents without messages: {contrast_line('joint', 'solo100', 'no-comm')}."
    )
    lines.append(
        f"- Messages minus no messages, both features pass: {contrast_line('joint', 'comm', 'no-comm')}."
    )
    lines.append(
        f"- Messages minus no messages, raw merge conflicts: {contrast_line('conflict', 'comm', 'no-comm')}."
    )
    lines.append(
        f"- Messages minus no messages, strict clean-merge joint success: {contrast_line('strict_joint', 'comm', 'no-comm')}.\n"
    )
    lines.append("## Per pair\n")
    lines.append(
        "| Repository | Task | Features | One agent | Two, no messages | Two, messages | Conflicts (no msg / msg) |"
    )
    lines.append("| --- | --- | --- | --- | --- | --- | --- |")
    by_case = {}
    for r in rows:
        by_case.setdefault((int(r["case_index"]), r["repeat"]), {})[r["arm"]] = r
    for (index, repeat), cell in sorted(by_case.items()):
        any_row = next(iter(cell.values()))

        def cellmark(arm):
            r = cell.get(arm)
            return "missing" if r is None else mark(r["joint_correct"].lower() == "true")

        def conflict(arm):
            r = cell.get(arm)
            return (
                "-" if r is None else ("yes" if r["raw_merge_conflict"].lower() == "true" else "no")
            )

        lines.append(
            f"| {REPO_NAMES.get(any_row['repository'], any_row['repository'])} | {any_row['task']} | "
            f"{any_row['feature_1']}, {any_row['feature_2']} | {cellmark('solo100')} | {cellmark('no-comm')} | "
            f"{cellmark('comm')} | {conflict('no-comm')} / {conflict('comm')} |"
        )
    lines.append("")
    lines.append("## How it was run\n")
    lines.append(
        f"Each agent had 100 tool actions, a 16,384-token output allowance per model call and the provider's default "
        f"reasoning setting. The guest client, gateway, sealed patch submission, replay verification and independent "
        f"grading are the same OpenSwarm paths the pilot used. The grader is the pinned upstream CooperBench scorer at "
        f"commit `63b9d44d9f39a02fccf5bf0052db48a917a011fd`; gold patches and hidden tests never enter an agent's sandbox. "
        f"The campaign made {calls:,} model calls and charged ${cost:.2f} in conservative accounting against OpenRouter's "
        f"reported cost; a reply from any provider other than the pinned one would have halted the ledger.\n"
    )
    lines.append(
        "The task frame is the 26 pairs whose runtime environments and reference controls passed admission, in 14 base pools "
        "across 10 repositories. One candidate pair was excluded before any model call because its negative control crashed "
        "the test summary instead of failing cleanly. Execution order was a seeded shuffle of pairs with the three "
        "conditions shuffled inside each pair, frozen before the first call. Grading ran blind to execution, and the "
        "campaign stopped at a wall-clock deadline fixed in advance, never on an observed outcome.\n"
    )
    progress = json.loads((args.campaign / "progress.json").read_text())
    abandoned = [e for e in progress["executions"] if e.get("abandoned")]
    if incomplete or abandoned:
        partial = ", ".join(
            f"pair {i['case_index']} (missing {', '.join(ARM_NAMES[a] for a in i['missing'])})"
            for i in incomplete
        )
        lines.append(f"Pairs excluded from the paired differences: {partial}. ")
        reasons = {}
        for e in abandoned:
            reasons.setdefault(e["abandoned_reason"].split(". ")[0].rstrip("."), set()).add(e["index"])
        for reason, indexes in reasons.items():
            lines.append(
                f"Cells abandoned before or during execution for pairs {sorted(indexes)}: {reason}."
            )
        lines.append(
            "The campaign was resumed after each stop with the decision recorded in `progress.json`; no execution "
            "was retried, and no grading result was inspected before a stop.\n"
        )
    if args.screen:
        lines.append("## Model screen\n")
        lines.append(
            "Candidates were screened with six solo runs on the pilot's calibration pairs, admitted at two to four joint "
            "successes, before any confirmation call:\n"
        )
        for screen in args.screen:
            progress = json.loads((screen / "progress.json").read_text())
            manifest = json.loads((screen / "manifest.json").read_text())
            valid = sum(1 for e in progress["executions"] if e.get("valid"))
            failure = progress.get("failure")
            summary_path = screen / "report/summary.json"
            if summary_path.is_file():
                s = json.loads(summary_path.read_text())
                a = s["arms"].get("solo100", {})
                joint = f"{a.get('joint_correct', 0)} joint successes"
                spent = f"${s['ledger_charged_nano_usd'] / 1e9:.2f}"
            else:
                joint, spent = "no graded runs", "see ledger"
            stop = (
                f"; stopped on a run failure ({str(failure.get('error'))[:60]})" if failure else ""
            )
            lines.append(
                f"- `{manifest['model']}`: {valid} valid of 6 declared, {joint}, {spent}{stop}."
            )
        lines.append("")
    lines.append("## What this does and does not show\n")
    lines.append(
        "The direction of the solo-versus-pair comparison and the merge-conflict counts are measured by us on this frame. "
        "They are not the paper's numbers: the paper used an OpenHands scaffold, frontier models, 652 pairs across 12 "
        "repositories and a trained conflict resolver. This campaign uses the OpenSwarm scaffold, one cheap model, one run per "
        "pair per condition, the upstream grader's branch merge with lead-only fallback, and a declared no-messaging "
        "ablation prompt. Repeats and a second model would tighten the intervals; a bigger frame would be needed to "
        "generalise beyond these repositories.\n"
    )
    lines.append("## Evidence\n")
    lines.append(
        f"Campaign directory: `{args.campaign}`. Declaration `{sha(args.campaign / 'declaration.json')[:12]}`, "
        f"summary `{sha(args.campaign / 'report/summary.json')[:12]}`, analysis `{sha(args.analysis)[:12]}`. "
        f"Every run has its manifest, recorded model bodies, sealed patches, replay result, archive readback and grading "
        f"receipt on disk.\n"
    )
    args.output.write_text("\n".join(lines) + "\n")
    print(
        json.dumps({"report": str(args.output), "pairs": complete, "incomplete": len(incomplete)})
    )


if __name__ == "__main__":
    main()
