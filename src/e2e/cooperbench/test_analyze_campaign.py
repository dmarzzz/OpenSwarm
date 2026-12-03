import csv
import random

import analyze_campaign as ac


def rows_for(model, n_cases, repeats, p_solo, p_comm, p_nocomm, seed):
    rng = random.Random(seed)
    rows = []
    for case in range(n_cases):
        pool = f"repo{case % 5}@base{case % 7}"
        for repeat in range(repeats):
            for arm, p in (("solo100", p_solo), ("comm", p_comm), ("no-comm", p_nocomm)):
                joint = rng.random() < p
                rows.append(
                    {
                        "run_id": f"{model}-{case}-{repeat}-{arm}",
                        "campaign": "t",
                        "case_index": str(case),
                        "repository": pool.split("@")[0],
                        "base_commit": pool.split("@")[1],
                        "arm": arm,
                        "model": model,
                        "repeat": str(repeat),
                        "runtime_valid": "true",
                        "joint_correct": str(joint),
                        "feature_1_correct": str(joint or rng.random() < 0.3),
                        "feature_2_correct": str(joint),
                        "raw_merge_conflict": "" if arm == "solo100" else str(rng.random() < 0.4),
                        "strict_clean_merge_joint": str(joint) if arm != "solo100" else "",
                        "messages_sent": "3" if arm == "comm" else "0",
                        "model_calls": "40",
                        "charge_nano_usd": "50000000",
                    }
                )
    return rows


def test_mcnemar_exact_matches_binomial_tail():
    assert ac.mcnemar_exact(0, 0) == 1.0
    assert abs(ac.mcnemar_exact(8, 0) - 2 / 256) < 1e-12
    assert ac.mcnemar_exact(5, 5) == 1.0


def test_contrast_recovers_direction_and_blocks(tmp_path):
    rows = rows_for("m", 27, 2, 0.6, 0.2, 0.25, 1)
    for r in rows:
        r["_pool"] = f"{r['repository']}@{r['base_commit']}"
        r["_block"] = (r["model"], r["case_index"], r["repeat"])
    c = ac.contrast(rows, "joint", "solo100", "comm", 500, 1)
    assert c["blocks"] == 54
    assert c["mean_difference_points"] > 15
    assert c["cluster_bootstrap_95"]["low"] > 0
    assert c["cluster_bootstrap_95"]["clusters"] <= 27
    assert c["mcnemar_exact_p_independent_blocks"] < 0.05


def test_incomplete_blocks_are_excluded_and_duplicates_refused():
    rows = rows_for("m", 3, 1, 0.5, 0.5, 0.5, 2)
    for r in rows:
        r["_pool"] = "p@b"
        r["_block"] = (r["model"], r["case_index"], r["repeat"])
    rows = [r for r in rows if not (r["case_index"] == "2" and r["arm"] == "comm")]
    assert ac.contrast(rows, "joint", "solo100", "comm", 50, 1)["blocks"] == 2
    rows.append(dict(rows[0]))
    try:
        ac.contrast(rows, "joint", "solo100", "comm", 50, 1)
    except ValueError as error:
        assert "duplicate" in str(error)
    else:
        raise AssertionError("duplicate execution accepted")


def test_end_to_end_csv_and_pooled_table(tmp_path):
    for model, seed in (("a", 3), ("b", 4)):
        path = tmp_path / f"{model}.csv"
        rows = rows_for(model, 10, 1, 0.5, 0.2, 0.2, seed)
        with path.open("w", newline="") as handle:
            writer = csv.DictWriter(handle, fieldnames=list(rows[0]))
            writer.writeheader()
            writer.writerows(rows)
    loaded = ac.load([tmp_path / "a.csv", tmp_path / "b.csv"])
    result = ac.analyze(loaded, reps=200)
    assert set(result["models"]) == {"a", "b"}
    assert result["pooled"]["arms"]["solo100"]["runs"] == 20
    text = ac.table(result)
    assert "## pooled" in text and "solo100 − comm" in text
