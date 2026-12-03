"""Reject missing, duplicated and mismatched evidence in call reconciliation."""

import copy
import hashlib
import json
import sqlite3

import pytest
from audit_calls import audit, canonical_hash, reconcile


def fixture():
    request = {"model": "fixture", "messages": [{"role": "user", "content": "work"}]}
    response = {"usage": {"prompt_tokens": 10, "completion_tokens": 2}}
    body = {
        "run": "run1",
        "call": 1,
        "request": "agent-1-9",
        "agent": "local/agent-1",
        "status": 200,
        "truncated": {"request": False, "response": False},
        "requestBody": request,
        "responseBody": response,
    }
    ledger = {
        "id": "provider-call-1",
        "status": "settled-upper-bound",
        "charged": 100,
        "request_sha256": canonical_hash({**request, "service_tier": "default"}),
        "response_sha256": canonical_hash(response),
        "input_tokens": 10,
        "output_tokens": 2,
        "cached_input_tokens": 0,
    }
    return body, ledger


def test_duplicate_requests_need_distinct_ledger_entries():
    body, ledger = fixture()
    second = {**body, "call": 2, "request": "agent-1-10"}
    with pytest.raises(ValueError, match="unused exact ledger"):
        reconcile([body, second], [ledger])
    matched = reconcile([body, second], [ledger, {**ledger, "id": "provider-call-2"}])
    assert {row["ledger_id"] for row in matched} == {"provider-call-1", "provider-call-2"}


@pytest.mark.parametrize("fault", ["response", "truncated", "unknown", "missing", "usage"])
def test_incomplete_or_changed_evidence_fails(fault):
    body, ledger = copy.deepcopy(fixture())
    if fault == "response":
        body["responseBody"]["changed"] = True
    elif fault == "truncated":
        body["truncated"]["request"] = True
    elif fault == "unknown":
        ledger["status"] = "unknown-charged"
    elif fault == "usage":
        ledger["input_tokens"] = 20
    with pytest.raises(ValueError):
        reconcile([] if fault == "missing" else [body], [ledger])


def recorded_failure(tmp_path):
    body, ledger = fixture()
    run = tmp_path / "run"
    run.mkdir()
    access = {"request": body["request"], "agent": body["agent"], "method": "POST",
              "path": "/v1/chat/completions", "status": 504, "refused": "upstream timed out"}
    files = {}
    for name, row in [("bodies.jsonl", body), ("calls.jsonl", {**body, "phase": "dispatched"}), ("access.jsonl", access)]:
        data = (json.dumps(row) + "\n").encode()
        (run / name).write_bytes(data)
        files[name] = "sha256:" + hashlib.sha256(data).hexdigest()
    manifest = json.dumps({"files": files}).encode()
    (run / "manifest.json").write_bytes(manifest)
    database = tmp_path / "ledger.db"
    ledger["at_ns"] = 1
    with sqlite3.connect(database) as db:
        db.execute("CREATE TABLE calls (" + ",".join(ledger) + ")")
        db.execute("INSERT INTO calls VALUES (" + ",".join("?" for _ in ledger) + ")", list(ledger.values()))
    failure = {"run": str(run), "request": body["request"], "manifest_sha256": hashlib.sha256(manifest).hexdigest(),
               "edge_status": 504, "provider_status": 200}
    return run, database, failure


def test_late_provider_reply_remains_charged_and_undelivered(tmp_path):
    run, database, failure = recorded_failure(tmp_path)
    with pytest.raises(ValueError, match="unacknowledged delivery failure"):
        audit([run], database)
    result = audit([run], database, [failure])
    assert result["passed"] and result["calls_matched"] == 1
    assert result["charged_upper_bound_nano_usd"] == 100
    assert not result["delivery_complete"]
    assert result["delivery_failures"] == [{**failure, "edge_refusal": "upstream timed out"}]


@pytest.mark.parametrize("fault", ["manifest", "status", "request", "duplicate", "extra"])
def test_delivery_failure_acknowledgement_must_match_exact_record(tmp_path, fault):
    run, database, failure = recorded_failure(tmp_path)
    failures = [failure]
    if fault == "manifest":
        failure["manifest_sha256"] = "a" * 64
    elif fault == "status":
        failure["edge_status"] = 502
    elif fault == "request":
        failure["request"] = "another"
    elif fault == "duplicate":
        failures.append(dict(failure))
    else:
        failures.append({**failure, "request": "another"})
    with pytest.raises(ValueError):
        audit([run], database, failures)


def recorded_unknown(tmp_path):
    body, ledger = fixture()
    body.update(status=502, responseBody={"error": "unknown provider failure"})
    ledger.update(status="unknown-charged", reserved=777, charged=777,
                  response_sha256=None, input_tokens=None, output_tokens=None,
                  cached_input_tokens=None, at_ns=1)
    run = tmp_path / "run"
    run.mkdir()
    access = {"request": body["request"], "agent": body["agent"], "method": "POST",
              "path": "/v1/chat/completions", "status": 502}
    files = {}
    for name, row in [("bodies.jsonl", body), ("calls.jsonl", {**body, "phase": "dispatched"}), ("access.jsonl", access)]:
        data = (json.dumps(row) + "\n").encode()
        (run / name).write_bytes(data)
        files[name] = "sha256:" + hashlib.sha256(data).hexdigest()
    manifest = json.dumps({"files": files}).encode()
    (run / "manifest.json").write_bytes(manifest)
    database = tmp_path / "ledger.db"
    with sqlite3.connect(database) as db:
        db.execute("CREATE TABLE calls (" + ",".join(ledger) + ")")
        db.execute("INSERT INTO calls VALUES (" + ",".join("?" for _ in ledger) + ")", list(ledger.values()))
    failure = {"run": str(run), "request": body["request"], "manifest_sha256": hashlib.sha256(manifest).hexdigest(),
               "ledger_id": ledger["id"], "request_sha256": ledger["request_sha256"], "recorded_status": 502, "reserved_nano_usd": 777}
    return run, database, failure


def test_explicit_unknown_billing_is_accounted_without_refund_or_usage_claim(tmp_path):
    run, database, failure = recorded_unknown(tmp_path)
    before = database.read_bytes()
    with pytest.raises(ValueError, match="provider failure"):
        audit([run], database)
    result = audit([run], database, known_provider_failures=[failure])
    assert result["passed"] and result["calls_matched"] == 0
    assert result["failed_requests_accounted"] == result["accounted_ledger_calls"] == 1
    assert result["charged_upper_bound_nano_usd"] == 777
    assert not result["provider_usage_complete"]
    assert result["provider_failures"] == [failure]
    assert database.read_bytes() == before


@pytest.mark.parametrize("fault", ["manifest", "status", "request_hash", "request", "ledger", "reservation", "duplicate", "extra", "duplicated_run"])
def test_unknown_failure_acknowledgement_is_exact_and_single_use(tmp_path, fault):
    run, database, failure = recorded_unknown(tmp_path)
    failures, runs = [failure], [run]
    if fault == "manifest":
        failure["manifest_sha256"] = "a" * 64
    elif fault == "status":
        failure["recorded_status"] = 503
    elif fault == "request_hash":
        failure["request_sha256"] = "a" * 64
    elif fault == "request":
        failure["request"] = "another"
    elif fault == "ledger":
        failure["ledger_id"] = "another"
    elif fault == "reservation":
        failure["reserved_nano_usd"] = 778
    elif fault == "duplicate":
        failures.append(dict(failure))
    elif fault == "extra":
        failures.append({**failure, "request": "another", "ledger_id": "another"})
    else:
        runs.append(run)
    with pytest.raises(ValueError):
        audit(runs, database, known_provider_failures=failures)


@pytest.mark.parametrize("column,value", [("charged", 0), ("reserved", 778), ("status", "reserved"), ("input_tokens", 1), ("response_sha256", "a" * 64)])
def test_acknowledgement_cannot_hide_mutated_charge_or_invented_usage(tmp_path, column, value):
    run, database, failure = recorded_unknown(tmp_path)
    with sqlite3.connect(database) as db:
        db.execute(f"UPDATE calls SET {column}=?", (value,))
    with pytest.raises(ValueError, match="exact unknown reservation"):
        audit([run], database, known_provider_failures=[failure])
