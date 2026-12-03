"""Result selection must not promote incomplete or ambiguous cells to scores."""
import copy
import importlib.util
import json
from pathlib import Path

import pytest

spec = importlib.util.spec_from_file_location("coordination_audit", Path(__file__).with_name("audit.py"))
audit = importlib.util.module_from_spec(spec)
spec.loader.exec_module(audit)


def receipt():
    return {"passed": True, "errors": [], "result": {"error": None, "features": {
        "1": {"passed": True, "tests_passed": 3, "tests_failed": 0, "tests_total": 3},
        "2": {"passed": False, "tests_passed": 2, "tests_failed": 1, "tests_total": 3}}}}


def test_complete_mixed_outcomes_are_valid():
    assert audit.grade_errors(receipt(), [1, 2]) == []


@pytest.mark.parametrize("change", [
    lambda r: r["result"]["features"].pop("2"),
    lambda r: r["result"]["features"].update({"3": r["result"]["features"]["1"]}),
    lambda r: r["result"]["features"]["2"].update(passed="false"),
    lambda r: r["result"]["features"]["2"].update(passed=True),
    lambda r: r["result"]["features"]["1"].update(tests_passed=0, tests_total=0),
    lambda r: r["result"]["features"]["1"].update(tests_total=4),
    lambda r: r["result"]["features"]["1"].update(error="test setup failed"),
    lambda r: r.update(passed="true"),
    lambda r: r.pop("errors"),
])
def test_invalid_receipts_do_not_become_scores(change):
    record = receipt()
    change(record)
    assert audit.grade_errors(record, [1, 2])


@pytest.mark.parametrize("attempts,status", [([], "missing"), ([{"score": None, "errors": ["pending"]}], "missing"),
    ([{"score": 1, "errors": []}, {"score": 2, "errors": []}], "ambiguous")])
def test_unavailable_or_ambiguous_cell_withholds_entire_total(attempts, status):
    rows = [{"tag": "L1", "features": [1, 2], "attempts": attempts}]
    assert audit.summarize(rows)["L1"]["score"] is None
    assert rows[0]["selection"] == status


def test_failed_attempt_and_unique_valid_attempt_are_retained():
    attempts = [{"score": None, "errors": ["failed run"]}, {"score": 1, "errors": []}]
    rows = [{"tag": "L1", "features": [1, 2], "attempts": copy.deepcopy(attempts)}]
    assert audit.summarize(rows)["L1"]["score"] == 1
    assert rows[0]["attempts"] == attempts


def make_run(root):
    declaration = {"task": "fixture-17", "tag": "W2", "features": [1, 2], "arm": "solo"}
    (root / "submissions").mkdir()
    patch = root / "submissions/agent-1.patch"
    patch.write_text("the original final product")
    (root / "grade").mkdir()
    record = receipt()
    record.update(task={"task": 17, "features": [1, 2]}, patches=[{"path": str(patch), "sha256": audit.sha256(patch)}])
    (root / "grade/receipt.json").write_text(json.dumps(record))
    (root / "cell.json").write_text(json.dumps({**declaration, "agents": 1}))
    (root / "run.json").write_text(json.dumps({"state": "completed", "results": {"accepted": True, "replay_match": True}}))
    return declaration


def test_final_product_hash_is_checked(tmp_path):
    declaration = make_run(tmp_path)
    assert audit.inspect_run(tmp_path, declaration)["score"] == 1
    (tmp_path / "submissions/agent-1.patch").write_text("a substituted product")
    result = audit.inspect_run(tmp_path, declaration)
    assert result["score"] is None
    assert "graded patch does not match final product" in result["errors"]


def test_changed_model_cannot_silently_enter_comparison(tmp_path):
    declaration = make_run(tmp_path)
    path = tmp_path / "cell.json"
    cell = json.loads(path.read_text())
    cell["model"] = "a different model"
    path.write_text(json.dumps(cell))
    result = audit.inspect_run(tmp_path, declaration)
    assert result["score"] is None
    assert "declaration mismatch: model" in result["errors"]
