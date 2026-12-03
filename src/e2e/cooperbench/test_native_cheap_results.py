"""Public trial rows retain attempts and withhold unsupported scores and costs."""
import json
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent / "native"))
import cheap_results  # noqa: E402


def write_run(project, name="run-1", tag="a9m1", arm="no-comm", **updates):
    run = project / "runs" / name
    run.mkdir(parents=True)
    model = "gpt-5.4-mini-2026-03-17"
    cell = {"tag": tag, "arm": arm, "features": list(range(1, 25)), "jobs": "one:1;two:1;three:1",
            "model": model, "effort": "medium", "agents": 1 if arm == "solo" else 3}
    cell.update(updates)
    model = cell["model"]
    (run / "cell.json").write_text(json.dumps(cell))
    (run / "run.json").write_text(json.dumps({
        "state": "completed", "results": {"accepted": True, "replay_match": True, "calls": 1,
                                           "input_tokens": 1000, "output_tokens": 100}}))
    base = run / "export/tree/var/lib/openswarm" / name
    events = base / "public/world/events.jsonl"
    events.parent.mkdir(parents=True)
    events.write_text(json.dumps({"kind": "task.post", "data": {"type": "close", "gameSeconds": 180}}) + "\n")
    bodies = base / "gateway/bodies.jsonl"
    bodies.parent.mkdir()
    bodies.write_text(json.dumps({
        "call": 1, "route": "/v1/responses", "status": 200, "model": model,
        "truncated": {"request": False, "response": False},
        "requestBody": {"model": model, "tools": [{"type": "function"}]},
        "responseBody": {"model": model, "status": "completed", "service_tier": "default",
                         "usage": {"input_tokens": 1000, "output_tokens": 100, "total_tokens": 1100,
                                   "input_tokens_details": {"cached_tokens": 800},
                                   "output_tokens_details": {"reasoning_tokens": 60}}},
    }) + "\n")
    return run, events, bodies


def graded(_):
    return {"graded": True, "features_passed": 21, "passed": [True] * 21 + [False] * 3}


def test_valid_row_uses_real_cost_estimator_and_recorded_close(tmp_path):
    write_run(tmp_path)
    page = cheap_results.render(tmp_path, graded)
    assert '<b>21</b> / 24' in page
    assert "$0.0007" in page
    assert "3.00 min" in page
    assert "1,100 raw tokens" in page
    assert "run-1" in page and "Repeat 1" in page
    assert "exclude hosting, invoice adjustments" in page
    assert "https://developers.openai.com/api/docs/models/gpt-5.4-mini" in page


@pytest.mark.parametrize("field,value", [("state", "running"), ("accepted", False), ("replay_match", False)])
def test_unaccepted_execution_never_displays_a_score(tmp_path, field, value):
    run, _, _ = write_run(tmp_path)
    record = json.loads((run / "run.json").read_text())
    (record if field == "state" else record["results"])[field] = value
    (run / "run.json").write_text(json.dumps(record))
    page = cheap_results.render(tmp_path, graded)
    assert '<b>21</b>' not in page
    assert "Execution unavailable or not accepted" in page
    assert "3.00 min" not in page and "1,100 raw tokens" not in page


@pytest.mark.parametrize("grade", [{"graded": False, "features_passed": 0},
                                  {"graded": True, "features_passed": 25},
                                  {"graded": True, "features_passed": True},
                                  {"graded": True},
                                  {"graded": True, "features_passed": 21, "passed": [True] * 21},
                                  {"graded": True, "features_passed": 21, "passed": [True] * 24},
                                  {"graded": True, "features_passed": 21, "passed": [1] * 21 + [0] * 3}])
def test_incomplete_or_invalid_score_is_not_zero(tmp_path, grade):
    write_run(tmp_path)
    page = cheap_results.render(tmp_path, lambda _: grade)
    assert "Grading pending or incomplete" in page
    assert "<b>" not in page
    assert "$0.0007" in page  # Complete billing evidence is independent of grading.


@pytest.mark.parametrize("failure", [None, "missing_feature", "coerced_flag", "receipt_error", "result_error"])
def test_integrator_requires_complete_uncoerced_receipt(tmp_path, failure):
    run, _, _ = write_run(tmp_path, tag="a11p1", arm="comm", integrator=1, agents=9,
                          jobs=None, features=list(range(1, 9)))
    passed = [True] * 5 + [False] * 3
    receipt = {"passed": True, "errors": [], "result": {
        "features": {str(i): {"passed": value} for i, value in enumerate(passed, 1)}}}
    if failure == "missing_feature":
        del receipt["result"]["features"]["8"]
    elif failure == "coerced_flag":
        receipt["result"]["features"]["1"]["passed"] = "true"
    elif failure == "receipt_error":
        receipt["errors"] = ["grader failed"]
    elif failure == "result_error":
        receipt["result"]["error"] = "grader failed"
    (run / "grade").mkdir()
    (run / "grade/receipt.json").write_text(json.dumps(receipt))
    page = cheap_results.render(tmp_path, lambda _: {"graded": True, "features_passed": 5, "passed": passed})
    assert ("<b>5</b> / 8" in page) is (failure is None)
    assert ("Grading pending or incomplete" in page) is (failure is not None)


def test_missing_cost_capture_is_unavailable_not_free(tmp_path):
    _, _, bodies = write_run(tmp_path)
    bodies.unlink()
    page = cheap_results.render(tmp_path, graded)
    assert '<b>21</b> / 24' in page
    assert "<td>Unavailable</td>" in page
    assert "$0." not in page


def test_only_exact_task_post_close_is_a_time(tmp_path):
    _, events, _ = write_run(tmp_path)
    with events.open("a") as stream:
        stream.write(json.dumps({"kind": "other", "data": {"type": "close", "gameSeconds": 999}}) + "\n")
        stream.write(json.dumps({"kind": "task.post", "data": {"type": "message", "text": "close", "gameSeconds": 888}}) + "\n")
    page = cheap_results.render(tmp_path, graded)
    assert "3.00 min" in page and "16.65 min" not in page
    with events.open("a") as stream:
        stream.write(json.dumps({"kind": "task.post", "data": {"type": "close", "gameSeconds": 999}}) + "\n")
    assert "3.00 min" not in cheap_results.render(tmp_path, graded)


def test_all_exported_attempts_retained_and_controls_separated(tmp_path):
    write_run(tmp_path, "attempt-1")
    write_run(tmp_path, "attempt-2")
    write_run(tmp_path, "pilot", "a9p1")
    write_run(tmp_path, "high", "a9h1", "solo", effort="high")
    write_run(tmp_path, "large", "a10m1", agents=13, features=list(range(1, 83)), deadline=600)
    write_run(tmp_path, "integrator", "a11p1", "comm", agents=9, integrator=1, features=list(range(1, 9)))
    write_run(tmp_path, "unrelated", "s1")
    page = cheap_results.render(tmp_path, lambda _: {"graded": False})
    for name in ("attempt-1", "attempt-2", "pilot", "high", "large", "integrator"):
        assert name in page
    assert "unrelated" not in page
    assert "High-effort solo control" in page
    assert "unmatched exploratory pilot" in page
    assert 'href="#experiment-7"' in page
    assert "team and solo rows with the same 600-second coding allowance" in page
    assert "reference controls, not an automatically" in page
    assert page.count("<tbody>") == 5


def test_unrelated_tags_produce_no_sections_and_metadata_is_escaped(tmp_path):
    write_run(tmp_path, "unrelated", "a9m1extra")
    assert cheap_results.render(tmp_path, graded) == ""
    write_run(tmp_path, "escaped", "a9m2", model="<script>bad</script>", effort="<b>high</b>")
    page = cheap_results.render(tmp_path, graded)
    assert "<script>" not in page and "&lt;script&gt;bad&lt;/script&gt;" in page
    assert "&lt;b&gt;high&lt;/b&gt;" in page


@pytest.mark.parametrize("updates, label", [
    ({}, "16,384 tokens per response"),
    ({"output_tokens": 32768}, "32,768 tokens per response"),
    ({"output_tokens": 65536}, "65,536 tokens per response"),
    ({"output_tokens": "65536"}, "Output ceiling unavailable"),
])
def test_rows_show_recorded_output_ceiling_or_legacy_default(tmp_path, updates, label):
    write_run(tmp_path, **updates)
    page = cheap_results.render(tmp_path, graded)
    assert label in page
    assert "Medium-effort team and solo screen" in page


def test_corrected_output_families_are_separate_and_integrator_remains_pilot(tmp_path):
    write_run(tmp_path, "large-original", "a10m1", agents=13, features=list(range(1, 83)))
    write_run(tmp_path, "large-corrected", "a10o1", agents=13, features=list(range(1, 83)),
              output_tokens=65536)
    write_run(tmp_path, "integrator-original", "a11p1", "comm", agents=9, integrator=1,
              features=list(range(1, 9)))
    write_run(tmp_path, "integrator-corrected", "a11o1", "comm", agents=9, integrator=1,
              features=list(range(1, 9)), output_tokens=65536)
    page = cheap_results.render(tmp_path, lambda _: {"graded": False})
    large, integrator = page.split('<h2 id="experiment-11">', 1)
    original, corrected = large.split("<h3>Raised output ceiling</h3>", 1)
    assert "a10m1" in original and "a10o1" not in original
    assert "a10o1" in corrected and "a10m1" not in corrected
    assert "Repeat 1" in original and "Repeat 1" in corrected
    original, corrected = integrator.split("<h3>Raised pilot output ceiling</h3>", 1)
    assert "a11p1" in original and "a11o1" not in original
    assert "a11o1" in corrected and "a11p1" not in corrected
    assert "Pilot 1" in original and "Pilot 1" in corrected
    assert "Repeat 1" not in integrator
    assert page.count("<tbody>") == 4
    assert page.count("16,384 tokens per response") == 2
    assert page.count("65,536 tokens per response") == 2
    assert "resource-confounded" in page and "workspace exhaustion during coding" in page
    assert "unmatched exploratory pilot" in page
    assert "not an invoice or campaign spending budget" in page
    assert "the groups are not combined" in page


@pytest.mark.parametrize("tag, section", [("a10o3", "experiment-10"), ("a11o1", "experiment-11")])
def test_corrected_family_renders_without_an_original_export(tmp_path, tag, section):
    write_run(tmp_path, tag=tag, output_tokens=65536)
    page = cheap_results.render(tmp_path, lambda _: {"graded": False})
    assert f'id="{section}"' in page and tag in page
    assert "65,536 tokens per response" in page
    assert page.count("<tbody>") == 1


def write_a12(project, name, number=1, arm="no-comm", **updates):
    cell = {"task": "multi", "features": list(range(1, 44)), "jobs": cheap_results.A12_JOBS,
            "agents": 1 if arm == "solo" else 5,
            "model": "gpt-5.5-2026-04-23" if arm == "solo" else "gpt-5.4-mini-2026-03-17",
            "actions": 1000 if arm == "solo" else 200, "output_tokens": 65536, "deadline": 300,
            "duration": 3600, "api": "responses", "effort": "medium", "cpus": 1,
            "memory_mib": 8192, "seed": 20261111}
    cell.update(updates)
    return write_run(project, name, f"a12r{number}", arm, **cell)


def test_a12_full_pairs_keep_declared_order_without_automatic_win_claim(tmp_path):
    scores = {}
    for number in (1, 2, 3):
        for arm, score in (("no-comm", 35), ("solo", 25)):
            name = f"pair-{number}-{arm}"
            write_a12(tmp_path, name, number, arm)
            scores[name] = {"graded": True, "features_passed": score,
                            "passed": [True] * score + [False] * (43 - score)}
    page = cheap_results.render(tmp_path, scores.__getitem__)
    assert page.count("<b>35</b> / 43") == 3 and page.count("<b>25</b> / 43") == 3
    assert page.count("65,536 tokens per response") == 6
    assert page.count("300 s coding allowance") == 6
    for number in (1, 2, 3):
        assert page.count(f"Pair {number}<small>") == 2
        team, solo = page.index(f"pair-{number}-no-comm"), page.index(f"pair-{number}-solo")
        assert (team < solo) is (number != 2)
    assert "Team of 5" in page and "gpt-5.5-2026-04-23" in page
    assert "five times the aggregate" in page
    assert "mean gain of at least 8 of 43 features" in page
    assert "all six valid scores and resource audits" in page
    assert "choice plus work allocation" in page and "not an invoice budget" in page
    assert "failed retries and hosting must also be counted" in page
    assert "threshold met" not in page.lower() and "team wins" not in page.lower()


@pytest.mark.parametrize("updates", [
    {"features": list(range(1, 43))}, {"jobs": "different_project:1"},
    {"output_tokens": 16384}, {"actions": 199}, {"model": "gpt-5.5-2026-04-23"},
])
def test_a12_changed_work_or_allowances_do_not_display_comparable_score(tmp_path, updates):
    write_a12(tmp_path, "altered", **updates)
    size = len(updates.get("features", list(range(1, 44))))
    page = cheap_results.render(tmp_path, lambda _: {
        "graded": True, "features_passed": size, "passed": [True] * size})
    assert "altered" in page and "Cell differs from declared comparison" in page
    assert "<b>" not in page


def test_a12_incomplete_and_failed_attempts_are_retained_without_zero_scores(tmp_path):
    write_a12(tmp_path, "pending")
    run, _, _ = write_a12(tmp_path, "failed")
    record = json.loads((run / "run.json").read_text())
    record["state"] = "failed"
    (run / "run.json").write_text(json.dumps(record))
    page = cheap_results.render(tmp_path, lambda _: {
        "graded": True, "features_passed": 42, "passed": [True] * 42})
    assert "pending" in page and "failed" in page
    assert "Grading pending or incomplete" in page and "Execution unavailable or not accepted" in page
    assert "<b>" not in page


def test_a12_section_preserves_prior_sections_and_ignores_undeclared_repetitions(tmp_path):
    for tag in ("a9p1", "a10o1", "a11o1"):
        write_run(tmp_path, tag, tag)
    write_a12(tmp_path, "declared")
    write_a12(tmp_path, "undeclared-fourth", 4)
    page = cheap_results.render(tmp_path, lambda _: {"graded": False})
    for number in (9, 10, 11, 12):
        assert f'id="experiment-{number}"' in page
    assert page.count("<tbody>") == 4
    assert "undeclared-fourth" not in page


def write_a13(project, name, number=1, **updates):
    run, events, bodies = write_a12(project, name, number,
                                    **{"model": "gpt-5.5-2026-04-23", **updates})
    cell = json.loads((run / "cell.json").read_text())
    cell["tag"] = f"a13r{number}"
    (run / "cell.json").write_text(json.dumps(cell))
    return run, events, bodies


def test_a13_shows_all_premium_teams_with_reused_controls_without_a_win_claim(tmp_path):
    scores = {}
    for number in (1, 2, 3):
        write_a13(tmp_path, f"premium-team-{number}", number)
        write_a12(tmp_path, f"solo-control-{number}", number, "solo")
        write_a12(tmp_path, f"mini-team-{number}", number)
        for name, score in ((f"premium-team-{number}", 35),
                            (f"solo-control-{number}", 25), (f"mini-team-{number}", 30)):
            scores[name] = {"graded": True, "features_passed": score,
                            "passed": [True] * score + [False] * (43 - score)}
    page = cheap_results.render(tmp_path, scores.__getitem__)
    previous, comparison = page.split('<h2 id="experiment-13">', 1)
    assert previous.count("<b>30</b> / 43") == 3
    assert previous.count("<b>25</b> / 43") == 3
    assert comparison.count("<b>35</b> / 43") == 3
    assert comparison.count("<b>25</b> / 43") == 3
    assert "mini-team-" not in comparison
    assert comparison.count("gpt-5.5-2026-04-23") == 6
    assert comparison.count("65,536 tokens per response") == 6
    for number in (1, 2, 3):
        assert f"Pair {number} · reused solo control<small>" in comparison
        assert f"a13r{number} · premium-team-{number}" in comparison
    assert "not new independent controls" in comparison
    assert "count those runs and costs only once" in comparison
    assert "new g32 hosts" in comparison and "ran on warm hosts" in comparison
    assert "five times the aggregate" in comparison and "API spending may be higher" in comparison
    assert "mean gain of at least 8 of 43" in comparison
    assert "All six complete scores and resource audits" in comparison
    assert "Awaiting exports" not in comparison
    assert "threshold met" not in comparison.lower() and "team wins" not in comparison.lower()


def test_a13_retains_retries_and_missing_controls_without_implicit_zero_or_free_cost(tmp_path):
    write_a13(tmp_path, "first-attempt")
    failed, _, bodies = write_a13(tmp_path, "failed-retry")
    record = json.loads((failed / "run.json").read_text())
    record["state"] = "failed"
    (failed / "run.json").write_text(json.dumps(record))
    bodies.unlink()
    write_a12(tmp_path, "reused-control", arm="solo")
    write_a13(tmp_path, "undeclared-fourth", 4)
    page = cheap_results.render(tmp_path, lambda _: {"graded": False})
    comparison = page.split('<h2 id="experiment-13">', 1)[1]
    for name in ("first-attempt", "failed-retry", "reused-control"):
        assert name in comparison
    assert "undeclared-fourth" not in page
    assert "Awaiting exports: a13r2 premium team; a12r2 reused solo control; a13r3 premium team; a12r3 reused solo control" in comparison
    assert "Execution unavailable or not accepted" in comparison
    assert "Grading pending or incomplete" in comparison
    assert "<td>Unavailable</td>" in comparison and "<b>0</b>" not in comparison


@pytest.mark.parametrize("updates", [
    {"features": list(range(1, 43))}, {"jobs": "different_project:1"},
    {"model": "gpt-5.4-mini-2026-03-17"}, {"output_tokens": 16384},
    {"deadline": 600}, {"actions": 1000}, {"arm": "solo"},
])
def test_a13_changed_cell_is_visible_but_has_no_comparable_score(tmp_path, updates):
    write_a13(tmp_path, "changed", **updates)
    page = cheap_results.render(tmp_path, lambda _: {
        "graded": True, "features_passed": 43, "passed": [True] * 43})
    assert "changed" in page and "Cell differs from declared comparison" in page
    assert "<b>43</b> / 43" not in page


@pytest.mark.parametrize("updates", [
    {"grading_errors": [3]}, {"errors": ["invalid receipt"]}, {"error": "invalid receipt"},
    {"passed": [True] * 42}, {"passed": [1] * 43}, {"features_passed": 42},
])
def test_a13_incomplete_or_errored_summary_cannot_publish_score(tmp_path, updates):
    write_a13(tmp_path, "bad-grade")
    grade = {"graded": True, "features_passed": 43, "passed": [True] * 43, **updates}
    page = cheap_results.render(tmp_path, lambda _: grade)
    assert "Grading pending or incomplete" in page
    assert "<b>43</b> / 43" not in page


@pytest.mark.parametrize("failure", [None, "missing", "coerced", "receipt_error", "result_error"])
def test_a13_requires_real_complete_per_project_receipts(tmp_path, monkeypatch, failure):
    import cb

    run, _, _ = write_a13(tmp_path, "receipt-check")
    monkeypatch.setattr(cb, "P", tmp_path)
    for number, count in enumerate((12, 10, 9, 6, 6), 1):
        receipt = {"passed": True, "errors": [], "result": {
            "features": {str(feature): {"passed": True} for feature in range(1, count + 1)}}}
        if number == 5:
            if failure == "missing":
                del receipt["result"]["features"]["6"]
            elif failure == "coerced":
                receipt["result"]["features"]["6"]["passed"] = "true"
            elif failure == "receipt_error":
                receipt["errors"] = ["grader failure"]
            elif failure == "result_error":
                receipt["result"]["error"] = "grader failure"
        directory = run / f"grade-{number}"
        directory.mkdir()
        (directory / "receipt.json").write_text(json.dumps(receipt))
    page = cheap_results.render(tmp_path, cb.summary)
    assert ("<b>43</b> / 43" in page) is (failure is None)
    assert ("Grading pending or incomplete" in page) is (failure is not None)
