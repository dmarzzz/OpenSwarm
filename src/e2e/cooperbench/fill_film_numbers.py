"""Fill the explainer film's numbers.json from campaign reports and one recorded trace.

Counts come from `report/results.json` of each campaign, restricted to complete
blocks (every manifest arm valid and graded for a case and repeat). The point of
view excerpt comes from one messaging-arm run's recorded gateway bodies: its
first bash call, first message and last visible text, word for word, with
hashes. Nothing is typed by hand; `placeholder` becomes false only when every
model has all three arms.

    python3 -B fill_film_numbers.py --campaign <DIR> [--campaign <DIR2>] \
        --label "DeepSeek flash" [--label "..."] --pov-run <run id or 'auto'> \
        --template numbers.json --output numbers.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
from collections import defaultdict
from pathlib import Path

ARMS = ("solo100", "no-comm", "comm")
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


def digest(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def complete_blocks(rows: list) -> dict:
    table = defaultdict(dict)
    for row in rows:
        if row["runtime_valid"] and row["arm"] in ARMS:
            table[(row["case_index"], row["repeat"])][row["arm"]] = row
    return {k: v for k, v in table.items() if set(v) == set(ARMS)}


def model_entry(campaign: Path, label: str) -> dict:
    results = json.loads((campaign / "report/results.json").read_text())
    rows = results["rows"]
    blocks = complete_blocks(rows)
    if not blocks:
        raise SystemExit(f"{campaign}: no complete blocks")
    keys = sorted(blocks)
    cases = []
    counts = defaultdict(int)
    for key in keys:
        b = blocks[key]
        cases.append(
            {
                "solo": bool(b["solo100"]["joint_correct"]),
                "no_comm": bool(b["no-comm"]["joint_correct"]),
                "comm": bool(b["comm"]["joint_correct"]),
                "no_comm_conflict": bool(b["no-comm"]["raw_merge_conflict"]),
                "comm_conflict": bool(b["comm"]["raw_merge_conflict"]),
            }
        )
        counts["solo_joint"] += cases[-1]["solo"]
        counts["no_comm_joint"] += cases[-1]["no_comm"]
        counts["comm_joint"] += cases[-1]["comm"]
        counts["no_comm_conflicts"] += cases[-1]["no_comm_conflict"]
        counts["comm_conflicts"] += cases[-1]["comm_conflict"]
        counts["messages"] += int(b["comm"]["messages_sent"] or 0)
    cost = sum(int(r["charge_nano_usd"] or 0) for r in rows if r["runtime_valid"]) / 1e9
    if cost == 0:
        # Per-run attribution is absent when the final call audit did not complete;
        # the campaign ledger's conservative total is the recorded spend instead.
        summary = json.loads((campaign / "report/summary.json").read_text())
        cost = summary["ledger_charged_nano_usd"] / 1e9
    repos = {blocks[k]["solo100"]["repository"] for k in keys}
    return {
        "name": results["campaign"] and rows[0]["model"],
        "label": label,
        **{k: int(v) for k, v in counts.items()},
        "cost_usd": round(cost, 4),
        "cases": cases,
        "_pairs": len(keys),
        "_repos": len(repos),
        "_blocks": keys,
    }


def pov_from_run(campaign: Path, run_id: str | None) -> dict:
    progress = json.loads((campaign / "progress.json").read_text())
    grades = {g["rid"]: g for g in json.loads((campaign / "grades.json").read_text())["results"]}
    candidates = [
        e
        for e in progress["executions"]
        if e.get("valid") and e["arm"] == "comm" and e["rid"] in grades
    ]
    if run_id and run_id != "auto":
        candidates = [e for e in candidates if e["rid"] == run_id]
    chosen = None
    for e in sorted(candidates, key=lambda e: e["order"]):
        bodies = [
            json.loads(line) for line in (Path(e["run"]) / "bodies.jsonl").read_text().splitlines()
        ]
        if any(_first_message(bodies, agent) for agent in ("local/agent-1", "local/agent-2")):
            chosen = (e, bodies)
            break
    if not chosen:
        raise SystemExit("no messaging-arm run with a recorded message")
    e, bodies = chosen
    agent = next(a for a in ("local/agent-1", "local/agent-2") if _first_message(bodies, a))
    own = [b for b in bodies if b["agent"] == agent]
    partner = [b for b in bodies if b["agent"] != agent]
    first_bash = _first_tool(own, "bash")["command"]
    first_message = _first_message(bodies, agent)
    final_text = _final_text(own)
    title = _feature_title(own)
    grade = grades[e["rid"]]["result"]
    return {
        "run_id": e["rid"],
        "model": own[0]["model"],
        "repo": REPO_NAMES.get(_repo(campaign, e["index"]), _repo(campaign, e["index"])),
        "task": _task(campaign, e["index"]),
        "feature_title": title,
        "agent": agent.split("/")[1],
        "first_bash": first_bash,
        "first_message": first_message,
        "first_message_spoken": _shorten(first_message),
        "final_text": final_text[:240] + ("…" if len(final_text) > 240 else ""),
        "own_calls": len(own),
        "partner_calls": len(partner),
        "merge_status": grade["merge"]["status"],
        "patch_application": [grade["apply_status"]["agent1"], grade["apply_status"]["agent2"]],
        "joint_correct": bool(grade["both_passed"]),
        "excerpt_sha256": {
            "first_bash": digest(first_bash),
            "first_message": digest(first_message),
            "final_text": digest(final_text)[:12],
        },
    }


def _repo(campaign, index):
    manifest = json.loads((campaign / "manifest.json").read_text())
    return next(c["repo"] for c in manifest["cases"] if c["index"] == index)


def _task(campaign, index):
    manifest = json.loads((campaign / "manifest.json").read_text())
    return next(c["task"] for c in manifest["cases"] if c["index"] == index)


def _first_tool(bodies, name):
    for b in bodies:
        for call in b["responseBody"]["choices"][0]["message"].get("tool_calls") or []:
            if call["function"]["name"] == name:
                return json.loads(call["function"]["arguments"])
    return None


def _first_message(bodies, agent):
    own = [b for b in bodies if b["agent"] == agent]
    found = _first_tool(own, "send_message")
    return found["text"] if found else None


def _final_text(own):
    for b in reversed(own):
        content = b["responseBody"]["choices"][0]["message"].get("content")
        if content and content.strip():
            return content.strip()
    return ""


def _feature_title(own):
    for m in own[0]["requestBody"]["messages"]:
        if m["role"] == "user":
            found = re.search(r"\*\*Title\*\*:\s*(.+)", m["content"])
            if found:
                return found.group(1).strip().strip("`")
    return ""


def _shorten(text: str, limit: int = 220) -> str:
    text = " ".join(text.split())
    if len(text) <= limit:
        return text
    cut = text[:limit].rsplit(". ", 1)[0]
    return cut + "." if not cut.endswith(".") else cut


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--campaign", action="append", type=Path, required=True)
    parser.add_argument("--label", action="append", required=True)
    parser.add_argument("--pov-run", default="auto")
    parser.add_argument("--template", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--url", default=None)
    args = parser.parse_args()
    if len(args.campaign) != len(args.label):
        raise SystemExit("one --label per --campaign")
    numbers = json.loads(args.template.read_text())
    entries = [model_entry(c, lab) for c, lab in zip(args.campaign, args.label)]
    pairs = {e["_pairs"] for e in entries}
    if len(pairs) != 1:
        raise SystemExit(f"campaigns have different complete-block counts: {pairs}")
    numbers["pairs"] = entries[0]["_pairs"]
    numbers["repos"] = entries[0]["_repos"]
    numbers["models"] = [{k: v for k, v in e.items() if not k.startswith("_")} for e in entries]
    numbers["pov"] = pov_from_run(args.campaign[0], args.pov_run)
    if args.url:
        numbers["url"] = args.url
    numbers["placeholder"] = False
    numbers["provenance"] = {
        "campaigns": [str(c.resolve()) for c in args.campaign],
        "blocks": [[list(k) for k in e["_blocks"]] for e in entries],
        "producer_sha256": digest(Path(__file__).read_text()),
    }
    args.output.write_text(json.dumps(numbers, indent=2, ensure_ascii=False) + "\n")
    print(
        json.dumps(
            {
                "pairs": numbers["pairs"],
                "repos": numbers["repos"],
                "models": [
                    {
                        k: m[k]
                        for k in (
                            "name",
                            "solo_joint",
                            "no_comm_joint",
                            "comm_joint",
                            "no_comm_conflicts",
                            "comm_conflicts",
                            "messages",
                            "cost_usd",
                        )
                    }
                    for m in numbers["models"]
                ],
                "pov": numbers["pov"]["run_id"],
            }
        )
    )


if __name__ == "__main__":
    main()
