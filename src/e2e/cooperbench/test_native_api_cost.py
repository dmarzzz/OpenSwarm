"""Recorded usage is priced once, with incomplete evidence refused."""
import copy
import gzip
import json
import sys
from decimal import Decimal
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent / "native"))
import api_cost  # noqa: E402


@pytest.fixture
def record():
    model = "gpt-5.5-2026-04-23"
    return {
        "call": 1, "route": "/v1/responses", "status": 200, "model": model,
        "truncated": {"request": False, "response": False},
        "requestBody": {"model": model, "tools": [{"type": "function"}]},
        "responseBody": {
            "model": model, "status": "completed", "service_tier": "default",
            "usage": {"input_tokens": 1000, "output_tokens": 100, "total_tokens": 1100,
                      "input_tokens_details": {"cached_tokens": 800},
                      "output_tokens_details": {"reasoning_tokens": 60}},
        },
    }


def test_cached_input_is_subtracted_and_reasoning_not_added_twice(record):
    _, usage, cost = api_cost.usage_cost(record)
    assert usage["uncached_input_tokens"] == 200
    assert usage["reasoning_tokens_included_in_output"] == 60
    assert cost == Decimal("0.0044")  # $0.001 input + $0.0004 cache + $0.003 output
    for target in (record, record["requestBody"], record["responseBody"]):
        target["model"] = "gpt-5.4-mini-2026-03-17"
    assert api_cost.usage_cost(record)[2] == Decimal("0.00066")


@pytest.mark.parametrize("path,value", [
    (("responseBody", "usage"), None),
    (("responseBody", "usage", "input_tokens_details", "cached_tokens"), None),
    (("responseBody", "usage", "input_tokens"), -1),
    (("responseBody", "usage", "output_tokens"), True),
    (("responseBody", "usage", "output_tokens"), 1.5),
    (("responseBody", "usage", "input_tokens_details", "cached_tokens"), 1001),
    (("responseBody", "usage", "output_tokens_details", "reasoning_tokens"), 101),
    (("responseBody", "usage", "total_tokens"), 999),
    (("responseBody", "model"), "gpt-5.5"),
    (("requestBody", "model"), "gpt-5.4-mini-2026-03-17"),
    (("responseBody", "service_tier"), "priority"),
    (("responseBody", "status"), "incomplete"),
    (("responseBody", "incomplete_details"), {"reason": "max_output_tokens"}),
    (("truncated", "response"), True),
    (("truncated", "request"), None),
    (("status",), 520),
    (("requestBody", "tools"), [{"type": "web_search"}]),
    (("requestBody", "prompt_cache_options"), {"ttl": "30m"}),
    (("responseBody", "usage", "input_tokens_details", "cache_write_tokens"), 100),
    (("responseBody", "usage", "input_tokens_details", "cache_write_tokens_details"), {"ttl_30m_tokens": 1}),
])
def test_unsupported_or_missing_billing_evidence_is_refused(record, path, value):
    target = record
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    with pytest.raises(api_cost.CostEvidenceError):
        api_cost.usage_cost(record)


def test_long_context_boundary_refuses_session_premium(record):
    u = record["responseBody"]["usage"]
    u.update(input_tokens=272000, total_tokens=272100)
    api_cost.usage_cost(record)
    u.update(input_tokens=272001, total_tokens=272101)
    with pytest.raises(api_cost.CostEvidenceError, match="session premium"):
        api_cost.usage_cost(record)


def write_run(tmp_path, records, name="run-1"):
    run = tmp_path / name
    bodies = run / "export/tree/var/lib/openswarm" / name / "gateway/bodies.jsonl"
    bodies.parent.mkdir(parents=True)
    bodies.write_text("".join(json.dumps(r) + "\n" for r in records))
    (run / "run.json").write_text(json.dumps({"state": "completed", "results": {"calls": len(records)}}))
    return run, bodies


def test_run_aggregates_distinct_calls(record, tmp_path):
    second = copy.deepcopy(record)
    second["call"] = 2
    run, _ = write_run(tmp_path, [record, second])
    result = api_cost.estimate_run(run)
    assert result["calls"] == 2
    assert result["cached_input_tokens"] == 1600
    assert result["estimated_api_usd"] == "0.008800000"


def test_gzip_capture_retains_exact_cost_and_explicit_path_support(record, tmp_path):
    run, bodies = write_run(tmp_path, [record])
    strict = api_cost.estimate_run(run)
    subtotal = api_cost.estimate_captured_calls(run)
    compressed = bodies.with_name(bodies.name + ".gz")
    compressed.write_bytes(gzip.compress(bodies.read_bytes(), mtime=0))
    bodies.unlink()
    assert api_cost.estimate_run(run) == strict
    assert api_cost.estimate_captured_calls(run) == subtotal
    explicit = api_cost.estimate_captured_calls(compressed)
    assert explicit["known_estimated_api_usd"] == strict["estimated_api_usd"]
    assert explicit["capture_coverage_complete"] is True
    assert explicit["capture_path"] == str(bodies)
    assert not bodies.exists()


def test_corrupt_gzip_cannot_return_even_a_subtotal(record, tmp_path, capsys):
    run, bodies = write_run(tmp_path, [record])
    raw = gzip.compress(bodies.read_bytes(), mtime=0)
    bodies.with_name(bodies.name + ".gz").write_bytes(raw[:-8] + bytes([raw[-8] ^ 1]) + raw[-7:])
    bodies.unlink()
    with pytest.raises(api_cost.CostEvidenceError, match="corrupt gzip"):
        api_cost.estimate_run(run)
    subtotal = api_cost.estimate_captured_calls(run)
    assert subtotal["known_estimated_api_usd"] is None
    assert subtotal["capture_coverage_complete"] is False
    assert subtotal["unknown_cost_calls"] == 1
    assert api_cost.main([str(run)]) == 1
    assert json.loads(capsys.readouterr().out)["estimated_api_usd_for_supplied_attempts"] is None


def test_partial_or_duplicate_records_do_not_produce_a_partial_total(record, tmp_path, capsys):
    good, _ = write_run(tmp_path, [record], "good")
    bad, bodies = write_run(tmp_path, [record, record], "bad")
    assert api_cost.main([str(good), str(bad)]) == 1
    report = json.loads(capsys.readouterr().out)
    assert report["estimated_api_usd_for_supplied_attempts"] is None
    assert report["runs"][0]["estimable"] is True
    assert "duplicate" in report["runs"][1]["error"]
    bodies.write_text(bodies.read_text() + '{"partial":')
    with pytest.raises(api_cost.CostEvidenceError):
        api_cost.estimate_run(bad)


def test_empty_and_malformed_capture_are_not_zero_cost(tmp_path):
    run, bodies = write_run(tmp_path, [])
    with pytest.raises(api_cost.CostEvidenceError, match="no recorded calls"):
        api_cost.estimate_run(run)
    bodies.write_text('{"partial":')
    with pytest.raises(api_cost.CostEvidenceError, match="malformed JSON"):
        api_cost.estimate_run(run)


def test_duplicate_run_cli_arguments_fail_closed(record, tmp_path, capsys):
    run, _ = write_run(tmp_path, [record])
    assert api_cost.main([str(run), str(run)]) == 1
    report = json.loads(capsys.readouterr().out)
    assert report["estimated_api_usd_for_supplied_attempts"] is None
    assert report["runs"][1]["error"] == "duplicate run path"


def test_missing_whole_capture_line_is_detected(record, tmp_path):
    second = copy.deepcopy(record)
    second["call"] = 2
    run, bodies = write_run(tmp_path, [record, second])
    bodies.write_text(json.dumps(record) + "\n")
    with pytest.raises(api_cost.CostEvidenceError, match="finalized run call count"):
        api_cost.estimate_run(run)


def test_unfinalized_run_is_not_priced_as_complete(record, tmp_path):
    run, _ = write_run(tmp_path, [record])
    (run / "run.json").write_text(json.dumps({"state": "running", "results": {"calls": 1}}))
    with pytest.raises(api_cost.CostEvidenceError, match="no finalized"):
        api_cost.estimate_run(run)


def test_captured_subtotal_prices_capped_usage_without_relaxing_strict_estimate(record, tmp_path, capsys):
    record["responseBody"].update(status="incomplete", incomplete_details={"reason": "max_output_tokens"})
    run, _ = write_run(tmp_path, [record])
    with pytest.raises(api_cost.CostEvidenceError, match="incomplete"):
        api_cost.estimate_run(run)
    result = api_cost.estimate_captured_calls(run)
    assert result["known_estimated_api_usd"] == "0.004400000"
    assert result["priced_calls"] == result["incomplete_priced_calls"] == 1
    assert result["unknown_cost_calls"] == 0
    assert result["capture_coverage_complete"] is True
    assert api_cost.main(["--captured-subtotal", str(run)]) == 0
    report = json.loads(capsys.readouterr().out)
    assert report["known_estimated_api_usd_for_captured_calls"] == "0.004400000"
    assert report["estimated_api_usd_for_supplied_attempts"] is None
    assert "subtotal only" in report["scope"]


@pytest.mark.parametrize("state,results", [("failed", None), ("running", {"calls": 1})])
def test_captured_cost_survives_missing_finalized_count_with_unknown_coverage(record, tmp_path, state, results):
    run, _ = write_run(tmp_path, [record])
    (run / "run.json").write_text(json.dumps({"state": state, "results": results}))
    result = api_cost.estimate_captured_calls(run)
    assert result["known_estimated_api_usd"] == "0.004400000"
    assert result["finalized_call_count"] is None
    assert result["missing_calls"] is None
    assert result["unknown_cost_calls"] is None
    assert result["capture_coverage_complete"] is False


def test_http_error_and_uncaptured_calls_are_unknown_not_free(record, tmp_path):
    failed = copy.deepcopy(record)
    failed.update(call=2, status=520)
    run, _ = write_run(tmp_path, [record, failed])
    (run / "run.json").write_text(json.dumps({"state": "failed", "results": {"calls": 3}}))
    result = api_cost.estimate_captured_calls(run)
    assert result["known_estimated_api_usd"] == "0.004400000"
    assert result["priced_calls"] == 1
    assert result["unpriced_captured_calls"] == 1
    assert result["missing_calls"] == 1
    assert result["unknown_cost_calls"] == 2
    assert result["capture_coverage_complete"] is False


@pytest.mark.parametrize("path,value", [
    (("responseBody", "usage"), None),
    (("responseBody", "usage", "input_tokens_details", "cached_tokens"), None),
    (("responseBody", "usage", "total_tokens"), 999),
    (("responseBody", "service_tier"), "priority"),
    (("responseBody", "model"), "gpt-5.5"),
    (("responseBody", "incomplete_details"), {"reason": "content_filter"}),
    (("responseBody", "error"), {"code": "server_error"}),
    (("truncated", "response"), True),
])
def test_capped_response_still_requires_all_supported_billing_evidence(record, tmp_path, path, value):
    record["responseBody"].update(status="incomplete", incomplete_details={"reason": "max_output_tokens"})
    target = record
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    run, _ = write_run(tmp_path, [record])
    result = api_cost.estimate_captured_calls(run)
    assert result["known_estimated_api_usd"] is None
    assert result["priced_calls"] == result["incomplete_priced_calls"] == 0
    assert result["unknown_cost_calls"] == 1


def test_ambiguous_duplicate_call_is_excluded_but_other_cost_retained(record, tmp_path):
    second = copy.deepcopy(record)
    second["call"] = 2
    duplicate = copy.deepcopy(record)
    duplicate["responseBody"]["usage"]["input_tokens_details"]["cached_tokens"] = 0
    run, _ = write_run(tmp_path, [record, duplicate, second])
    (run / "run.json").write_text(json.dumps({"state": "failed", "results": {"calls": 2}}))
    result = api_cost.estimate_captured_calls(run)
    assert result["known_estimated_api_usd"] == "0.004400000"
    assert result["captured_records"] == 3
    assert result["captured_unique_calls"] == 2
    assert result["priced_calls"] == result["unknown_cost_calls"] == 1


def test_malformed_capture_preserves_subtotal_but_cannot_establish_unknown_call_count(record, tmp_path):
    run, bodies = write_run(tmp_path, [record])
    with bodies.open("a") as stream:
        stream.write('{"partial":')
    result = api_cost.estimate_captured_calls(run)
    assert result["known_estimated_api_usd"] == "0.004400000"
    assert result["unidentified_records"] == 1
    assert result["unknown_cost_calls"] is None
    assert result["capture_coverage_complete"] is False


@pytest.mark.parametrize("missing", [False, True])
def test_empty_or_missing_capture_has_no_zero_subtotal(tmp_path, missing):
    run, bodies = write_run(tmp_path, [])
    if missing:
        bodies.unlink()
    assert api_cost.estimate_captured_calls(run)["known_estimated_api_usd"] is None


def test_subtotal_cli_retains_known_cost_without_turning_unknown_runs_into_zero(record, tmp_path, capsys):
    good, _ = write_run(tmp_path, [record], "good")
    bad, _ = write_run(tmp_path, [], "bad")
    (bad / "run.json").write_text(json.dumps({"state": "failed", "results": None}))
    assert api_cost.main(["--captured-subtotal", str(good), str(bad), str(good)]) == 1
    report = json.loads(capsys.readouterr().out)
    assert report["known_estimated_api_usd_for_captured_calls"] == "0.004400000"
    assert report["estimated_api_usd_for_supplied_attempts"] is None
    assert report["unknown_cost_calls"] is None
    assert report["runs"][1]["known_estimated_api_usd"] is None
    assert report["runs"][2]["error"] == "duplicate run path"


def test_direct_failed_capture_without_run_json_reports_subtotal_and_unknown_coverage(record, tmp_path):
    record["responseBody"].update(status="incomplete", incomplete_details={"reason": "max_output_tokens"})
    run, bodies = write_run(tmp_path, [record])
    (run / "run.json").unlink()
    result = api_cost.estimate_captured_calls(bodies)
    assert result["run"] == run.name
    assert result["capture_path"] == str(bodies)
    assert result["known_estimated_api_usd"] == "0.004400000"
    assert result["incomplete_priced_calls"] == 1
    assert result["unknown_cost_calls"] is None
    assert result["capture_coverage_complete"] is False


def test_explicit_run_record_can_supply_finalized_count_for_capture(record, tmp_path, capsys):
    run, bodies = write_run(tmp_path, [record])
    metadata = tmp_path / "failed-run.json"
    (run / "run.json").rename(metadata)
    assert api_cost.main(["--captured-subtotal", "--run-record", str(metadata), str(bodies)]) == 0
    report = json.loads(capsys.readouterr().out)
    assert report["runs"][0]["run_record_path"] == str(metadata)
    assert report["runs"][0]["finalized_call_count"] == 1
    assert report["unknown_cost_calls"] == 0
    assert report["estimated_api_usd_for_supplied_attempts"] is None


def test_run_and_body_path_aliases_cannot_double_count_subtotal(record, tmp_path, capsys):
    run, bodies = write_run(tmp_path, [record])
    assert api_cost.main(["--captured-subtotal", str(run), str(bodies)]) == 1
    report = json.loads(capsys.readouterr().out)
    assert report["known_estimated_api_usd_for_captured_calls"] == "0.004400000"
    assert report["unknown_cost_calls"] is None
    assert report["runs"][1]["error"] == "duplicate run path"
