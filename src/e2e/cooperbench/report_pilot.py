"""Build the descriptive pilot report from audited data, without population inference."""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
from pathlib import Path

ARMS = ("solo100", "no-comm", "comm", "solo200")
LABELS = {
    "solo100": "Solo, 100 actions",
    "no-comm": "Two agents, no messages",
    "comm": "Two agents, messages",
    "solo200": "Solo, 200 actions",
}
REPOSITORIES = {
    "dspy_task": "DSPy",
    "go_chi_task": "Go Chi",
    "pallets_click_task": "Click",
    "pallets_jinja_task": "Jinja",
    "pillow_task": "Pillow",
    "react_hook_form_task": "React Hook Form",
}


def read(path):
    return json.loads(path.read_text())


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def save(path, value):
    with path.open("x") as stream:
        stream.write(json.dumps(value, indent=2) + "\n")


def table(headers, rows):
    lines = ["| " + " | ".join(headers) + " |", "| " + " | ".join("---" for _ in headers) + " |"]
    lines.extend("| " + " | ".join(map(str, row)) + " |" for row in rows)
    return "\n".join(lines)


def build(campaign, data_dir, output, template):
    if output.exists():
        raise ValueError("Preserve previous outputs; choose a fresh directory")
    direct = [data_dir / name for name in ("results.json", "results.csv", "provenance.json")]
    names = [
        "diverse-cost-followup-descriptive-readout-v1.json",
        "gpt5nano-low-qualification-closure-v1.json",
        "gpt5mini-low-qualification-closure-v1.json",
        "confirmation-feasibility-after-low-screens-v2.json",
        "campaign-spend-snapshot-v3.json",
        "low-reasoning-campaign-cleanup-v1.json",
        "pilot-trace-selection-v1.json",
        "pilot-trace-excerpts-review-v1.json",
        "pilot-trace-excerpts-working-v3/index.json",
        "content-brief-working-v1/claims.json",
    ]
    direct += [campaign / name for name in names]
    direct += [template, Path(__file__).resolve()]
    data = read(data_dir / "results.json")
    provenance = read(data_dir / "provenance.json")
    for entry in provenance["outputs"]:
        path = data_dir / Path(entry["path"]).name
        assert sha(path) == entry["sha256"]
    rows = data["rows"]
    assert len(rows) == len({row["run_id"] for row in rows}) == 24
    assert {row["model"] for row in rows} == {"gpt-5.4-nano-2026-03-17"}
    assert all(row["stage"] == "calibration" and row["runtime_valid"] for row in rows)
    summary = read(campaign / names[0])
    for row in summary["rows"]:
        exported = next(item for item in rows if item["run_id"] == row["rid"])
        assert exported["joint_correct"] == row["joint"]
        assert exported["charge_nano_usd"] == row["cost_nano_usd"]
    aggregate = {}
    for arm in ARMS:
        selected = [row for row in rows if row["arm"] == arm]
        assert len(selected) == 6
        pair = arm in {"no-comm", "comm"}
        aggregate[arm] = {
            "runs": len(selected),
            "joint_successes": sum(row["joint_correct"] for row in selected),
            "individual_feature_successes": sum(
                row["feature_1_correct"] + row["feature_2_correct"] for row in selected
            ),
            "raw_merge_conflicts": sum(row["raw_merge_conflict"] for row in selected)
            if pair
            else None,
            "both_patches_applied": sum(
                row["patch_1_application"] == row["patch_2_application"] == "applied"
                for row in selected
            )
            if pair
            else None,
            "strict_clean_merge_joint_successes": sum(
                row["strict_clean_merge_joint"] for row in selected
            )
            if pair
            else None,
            "messages": sum(row["messages_sent"] for row in selected),
            "model_responses": sum(row["model_calls"] for row in selected),
            "charge_nano_usd": sum(row["charge_nano_usd"] for row in selected),
        }
    cases = []
    for index in sorted({row["case_index"] for row in rows}):
        selected = {row["arm"]: row for row in rows if row["case_index"] == index}
        assert set(selected) == set(ARMS)
        first = selected["solo100"]
        cases.append(
            {
                "case_index": index,
                "repository": first["repository"],
                "task": first["task"],
                "features": [first["feature_1"], first["feature_2"]],
                "run_ids": {arm: row["run_id"] for arm, row in selected.items()},
                "joint_correct": {arm: row["joint_correct"] for arm, row in selected.items()},
                "solo_minus_comm": int(selected["solo100"]["joint_correct"])
                - int(selected["comm"]["joint_correct"]),
                "comm_minus_no_comm": int(selected["comm"]["joint_correct"])
                - int(selected["no-comm"]["joint_correct"]),
                "no_comm_minus_comm_conflict": int(selected["no-comm"]["raw_merge_conflict"])
                - int(selected["comm"]["raw_merge_conflict"]),
            }
        )
    paired = {
        key: sum(row[key] for row in cases) / len(cases)
        for key in ("solo_minus_comm", "comm_minus_no_comm", "no_comm_minus_comm_conflict")
    }
    classifications = [
        {
            "finding": "Solo advantage in joint correctness",
            "status": "Inconclusive",
            "reason": "Pilot direction agrees; confirmation and valid population uncertainty are absent.",
        },
        {
            "finding": "Communication reduces merge conflicts",
            "status": "Inconclusive",
            "reason": "Pilot counts are equal; six selected cases cannot establish benefit, absence of benefit or contradiction.",
        },
        {
            "finding": "Communication improves joint correctness",
            "status": "Inconclusive",
            "reason": "Both paired conditions scored zero; no equivalence conclusion is justified.",
        },
        {
            "finding": "Which task types benefit",
            "status": "Not testable with current evidence",
            "reason": "One pair per repository and no confirmation trials cannot separate task characteristics from other differences.",
        },
    ]
    feasibility = read(campaign / names[3])
    spend = read(campaign / names[4])
    assert (
        spend["total_charge_nano_usd"]
        == feasibility["accounting"]["charged_nano_usd"]
        == 9367059020
    )
    assert spend["accounted_ledger_calls"] == 4274 and len(spend["runs"]) == 103
    assert read(campaign / names[5])["passed"]
    for name in names[1:3]:
        closure = read(campaign / name)
        assert (
            closure["passed"]
            and closure["joint_successes"] == 0
            and not closure["range_screen_passed"]
        )
    uncertainty = {
        "interval": None,
        "population_inference": False,
        "reason": "Six selected calibration pairs, one trial per condition. No probability sample or repeated-trial uncertainty estimate supports population confidence intervals.",
        "unique_pairs": 6,
        "unique_repositories": 6,
        "unique_feature_pools": 6,
        "confirmation_status": "Not frozen or executed",
    }
    analysis = {
        "schema": "cooperbench-pilot-analysis/1",
        "scope": "Descriptive calibration only",
        "aggregate": aggregate,
        "cases": cases,
        "paired_differences": paired,
        "uncertainty": uncertainty,
        "classifications": classifications,
        "cost_forecast": feasibility["scenarios"],
    }
    arm_rows = []
    for arm, values in aggregate.items():
        arm_rows.append(
            [
                LABELS[arm],
                f"{values['joint_successes']}/6",
                f"{values['individual_feature_successes']}/12",
                "Not applicable"
                if values["raw_merge_conflicts"] is None
                else f"{values['raw_merge_conflicts']}/6",
                values["messages"],
                f"${values['charge_nano_usd'] / 1e9:.3f}",
            ]
        )
    case_rows = [
        [
            REPOSITORIES[row["repository"]],
            row["task"],
            ", ".join(map(str, row["features"])),
            *("Pass" if row["joint_correct"][arm] else "Fail" for arm in ARMS),
        ]
        for row in cases
    ]
    forecast = feasibility["scenarios"][0]
    report = template.read_text().format(
        arm_table=table(
            [
                "Condition",
                "Joint correctness",
                "Individual features",
                "Raw conflicts",
                "Messages",
                "Model cost",
            ],
            arm_rows,
        ),
        case_table=table(
            ["Repository", "Task", "Features", "Solo 100", "No messages", "Messages", "Solo 200"],
            case_rows,
        ),
        classification_table=table(
            ["Finding", "Classification", "Evidence limit"],
            [[row["finding"], row["status"], row["reason"]] for row in classifications],
        ),
        solo_difference=f"{100 * paired['solo_minus_comm']:.1f}",
        communication_difference=f"{100 * paired['comm_minus_no_comm']:.1f}",
        conflict_difference=f"{100 * paired['no_comm_minus_comm_conflict']:.1f}",
        pilot_cost=f"{sum(row['charge_nano_usd'] for row in rows) / 1e9:.5f}",
        accounted_runs=len(spend["runs"]),
        accounted_calls=f"{spend['accounted_ledger_calls']:,}",
        campaign_cost=f"{spend['total_charge_nano_usd'] / 1e9:.5f}",
        forecast_total=f"{forecast['forecast_total_usd']:.2f}",
        forecast_reserve=f"{forecast['forecast_total_with_headroom_usd']:.2f}",
        forecast_stress=f"{forecast['forecast_total_1_25_cost_with_headroom_usd']:.2f}",
    )
    assert all(term not in report for term in ("/Users/", "sk-proj-", "macbook"))
    selection = read(campaign / names[6])
    trace_review = read(campaign / names[7])
    index = read(campaign / names[8])
    assert trace_review["passed"] and sha(campaign / names[8]) == trace_review["index_sha256"]
    assert {row["run_id"] for row in index["examples"]} == set(selection["selected_run_ids"])
    output.mkdir(parents=True)
    save(output / "analysis.json", analysis)
    (output / "report.md").write_text(report)
    for name in ("results.json", "results.csv"):
        shutil.copyfile(data_dir / name, output / name)
    save(output / "definitions.json", provenance["definitions"])
    claims = read(campaign / names[9])
    claims["status"] = "Audited pilot claims only; confirmation claims absent"
    claims["data_file"] = "results.json"
    claims["analysis_file"] = "analysis.json"
    fields = {
        "joint": ["joint_correct"],
        "raw_merge_conflict": ["raw_merge_conflict"],
        "apply_status": ["patch_1_application", "patch_2_application"],
        "messages": ["messages_sent"],
        "cost_nano_usd": ["charge_nano_usd"],
    }
    for claim in claims["claims"]:
        claim["fields"] = [field for old in claim["fields"] for field in fields[old]]
        selected = [row for row in rows if row["arm"] in claim["arms"]]
        assert set(claim["run_ids"]) == {row["run_id"] for row in selected}
        assert all(field in row for row in selected for field in claim["fields"])
        claim["private_audit_sources"] = claim.pop("evidence")
        claim["evidence"] = [
            {"path": "results.json", "sha256": sha(output / "results.json")},
            {"path": "analysis.json", "sha256": sha(output / "analysis.json")},
        ]
        if claim["id"] == "pilot-joint":
            claim["figure"] = "figures/pilot-outcomes.png"
    save(output / "claims.json", claims)
    traces = output / "traces"
    traces.mkdir()
    for row in index["examples"]:
        source = campaign / "pilot-trace-excerpts-working-v3" / row["file"]
        assert sha(source) == row["sha256"]
        assert not any(
            value in source.read_text() for value in ("/Users/", "sk-proj-", "macbook")
        )
        direct.append(source)
        shutil.copyfile(source, traces / row["file"])
    save(
        traces / "index.json",
        {
            "scope": selection["scope"],
            "capture_rule": selection["capture_rule"],
            "examples": index["examples"],
            "arm_examples": selection["arm_examples"],
            "paired_categories": selection["paired_categories"],
        },
    )
    outputs = {
        str(path.relative_to(output)): sha(path)
        for path in sorted(output.rglob("*"))
        if path.is_file()
    }
    save(
        output / "private-provenance.json",
        {
            "inputs": {str(path.resolve()): sha(path) for path in direct},
            "outputs": outputs,
            "data_export_provenance": provenance,
            "scope": "Private source locators; exclude this file from the shareable view.",
        },
    )
    return {
        "output": str(output),
        "runs": len(rows),
        "examples": len(index["examples"]),
        "confirmation": False,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--campaign", type=Path, required=True)
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--template", type=Path, default=Path(__file__).with_name("pilot_report.md.in")
    )
    args = parser.parse_args()
    print(json.dumps(build(args.campaign, args.data, args.output, args.template)))


if __name__ == "__main__":
    main()
