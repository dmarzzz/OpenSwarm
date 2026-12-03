"""Reconcile complete successful provider transcripts with the operator ledger.

The default audit refuses unresolved or failed calls. An explicitly enumerated,
manifest-pinned edge delivery failure can be reconciled for accounting while
remaining marked undelivered. A separately acknowledged provider failure may
retain its full unknown-billing reservation, bound to its manifest, request and
ledger identity. This accounts for the charge without claiming known usage.
Refusal never removes charges from the evidence.
The output is rate-based accounting, not a provider invoice.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sqlite3
from collections import defaultdict
from pathlib import Path

from submissions import checked, decode_lines, digest, read


def canonical_hash(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def reconcile(bodies, ledger_calls):
    available = defaultdict(list)
    if len({row["id"] for row in ledger_calls}) != len(ledger_calls):
        raise ValueError("duplicate ledger identity")
    for row in ledger_calls:
        if row["status"] != "settled-upper-bound":
            raise ValueError("ledger contains unresolved or failed calls; retain and diagnose")
        available[row["request_sha256"], row["response_sha256"]].append(row)
    result = []
    seen = set()
    for body in bodies:
        identity = (body["run"], body["call"])
        if identity in seen:
            raise ValueError("duplicate recorded call")
        seen.add(identity)
        if body["status"] != 200 or body["truncated"] != {"request": False, "response": False}:
            raise ValueError("failed or incomplete provider transcript")
        # The proxy explicitly requests standard service after gateway recording.
        request = {**body["requestBody"], "service_tier": "default"}
        key = canonical_hash(request), canonical_hash(body["responseBody"])
        if not available[key]:
            raise ValueError("transcript has no unused exact ledger match")
        row = available[key].pop()
        usage = body["responseBody"]["usage"]
        if (row["input_tokens"], row["output_tokens"]) != (
            usage["prompt_tokens"],
            usage["completion_tokens"],
        ):
            raise ValueError("token usage differs from matched ledger")
        result.append(
            {
                "run": body["run"],
                "call": body["call"],
                "request": body["request"],
                "agent": body["agent"],
                "ledger_id": row["id"],
                "charged_nano_usd": row["charged"],
                "input_tokens": row["input_tokens"],
                "output_tokens": row["output_tokens"],
                "cached_input_tokens": row["cached_input_tokens"],
            }
        )
    if any(available.values()):
        raise ValueError("ledger calls are missing from the supplied run transcripts")
    return result


def audit(runs, ledger, known_delivery_failures=(), known_provider_failures=()):
    allowed = {}
    for failure in known_delivery_failures:
        if (
            not isinstance(failure, dict)
            or set(failure) != {"run", "request", "manifest_sha256", "edge_status", "provider_status"}
            or not isinstance(failure["run"], str)
            or not isinstance(failure["request"], str)
            or not isinstance(failure["manifest_sha256"], str)
            or not re.fullmatch(r"[0-9a-f]{64}", failure["manifest_sha256"])
            or type(failure["edge_status"]) is not int
            or not 400 <= failure["edge_status"] <= 599
            or type(failure["provider_status"]) is not int
            or failure["provider_status"] != 200
        ):
            raise ValueError("invalid known delivery failure")
        key = failure["run"], failure["request"]
        if key in allowed:
            raise ValueError("duplicate known delivery failure")
        allowed[key] = failure
    provider_allowed = {}
    provider_ids = set()
    for failure in known_provider_failures:
        if (
            not isinstance(failure, dict)
            or set(failure) != {"run", "request", "manifest_sha256", "ledger_id", "request_sha256", "recorded_status", "reserved_nano_usd"}
            or any(not isinstance(failure.get(key), str) for key in ("run", "request", "manifest_sha256", "ledger_id", "request_sha256"))
            or not re.fullmatch(r"[0-9a-f]{64}", failure["manifest_sha256"])
            or not re.fullmatch(r"[0-9a-f]{64}", failure["request_sha256"])
            or type(failure["recorded_status"]) is not int
            or not 400 <= failure["recorded_status"] <= 599
            or type(failure["reserved_nano_usd"]) is not int
            or failure["reserved_nano_usd"] <= 0
        ):
            raise ValueError("invalid known provider failure")
        key = failure["run"], failure["request"]
        if key in provider_allowed or failure["ledger_id"] in provider_ids:
            raise ValueError("duplicate known provider failure")
        provider_allowed[key] = failure
        provider_ids.add(failure["ledger_id"])
    observed_failures, observed_provider_failures = [], []
    seen_calls = set()
    bodies, manifests = [], {}
    for run in runs:
        manifest_bytes = read(run / "manifest.json")
        manifest = json.loads(manifest_bytes)
        rows = decode_lines(checked(run, manifest, "bodies.jsonl"))
        calls = decode_lines(checked(run, manifest, "calls.jsonl"))
        dispatched = [row for row in calls if row["phase"] == "dispatched"]

        def identities(items):
            return sorted((row["call"], row["agent"], row["request"]) for row in items)

        if not rows or identities(rows) != identities(dispatched):
            raise ValueError("gateway dispatch identities differ from body coverage")
        accesses = decode_lines(checked(run, manifest, "access.jsonl"))
        for row in rows:
            identity = str(run), row["call"]
            if identity in seen_calls:
                raise ValueError("duplicate recorded call")
            seen_calls.add(identity)
            matches = [access for access in accesses if access["request"] == row["request"]]
            if len(matches) != 1 or any(
                matches[0].get(key) != value
                for key, value in {
                    "agent": row["agent"],
                    "method": "POST",
                    "path": "/v1/chat/completions",
                }.items()
            ):
                raise ValueError("model transcript is not bound to an authenticated request")
            if matches[0]["status"] != row["status"]:
                failure = allowed.pop((str(run), row["request"]), None)
                if (
                    failure is None
                    or failure["manifest_sha256"] != digest(manifest_bytes)
                    or failure["edge_status"] != matches[0]["status"]
                    or failure["provider_status"] != row["status"]
                ):
                    raise ValueError("model transcript has an unacknowledged delivery failure")
                observed_failures.append({**failure, "edge_refusal": matches[0].get("refused")})
            if row["status"] != 200:
                failure = provider_allowed.pop((str(run), row["request"]), None)
                if (
                    failure is None
                    or failure["manifest_sha256"] != digest(manifest_bytes)
                    or failure["recorded_status"] != row["status"]
                    or row["truncated"] != {"request": False, "response": False}
                    or failure["request_sha256"] != canonical_hash({**row["requestBody"], "service_tier": "default"})
                ):
                    raise ValueError("unacknowledged or mismatched provider failure")
                observed_provider_failures.append(failure)
            else:
                bodies.append({**row, "run": str(run)})
        manifests[str(run)] = digest(manifest_bytes)
    if allowed:
        raise ValueError("known delivery failure did not match supplied evidence")
    if provider_allowed:
        raise ValueError("known provider failure did not match supplied evidence")
    # Read-only connection and one snapshot; never initialize or migrate accounting here.
    with sqlite3.connect(ledger.resolve().as_uri() + "?mode=ro", uri=True) as db:
        db.row_factory = sqlite3.Row
        db.execute("BEGIN")
        ledger_calls = [dict(row) for row in db.execute("SELECT * FROM calls ORDER BY at_ns,id")]
    if len({row["id"] for row in ledger_calls}) != len(ledger_calls):
        raise ValueError("duplicate ledger identity")
    for failure in observed_provider_failures:
        entries = [row for row in ledger_calls if row["id"] == failure["ledger_id"]]
        if len(entries) != 1:
            raise ValueError("known provider failure lacks a unique ledger entry")
        entry = entries[0]
        if (
            entry["status"] != "unknown-charged"
            or entry["request_sha256"] != failure["request_sha256"]
            or entry["charged"] != failure["reserved_nano_usd"]
            or entry["reserved"] != failure["reserved_nano_usd"]
            or any(entry.get(key) is not None for key in ("input_tokens", "output_tokens", "cached_input_tokens", "response_sha256"))
        ):
            raise ValueError("known provider failure must retain its exact unknown reservation")
    matched = reconcile(bodies, [row for row in ledger_calls if row["id"] not in provider_ids])
    return {
        "schema": "cooperbench-call-ledger-audit/4",
        "scope": __doc__,
        "producer_sha256": digest(read(Path(__file__))),
        "manifests": manifests,
        "calls_matched": len(matched),
        "failed_requests_accounted": len(observed_provider_failures),
        "accounted_ledger_calls": len(matched) + len(observed_provider_failures),
        "unmatched_ledger_calls": 0,
        "charged_upper_bound_nano_usd": sum(row["charged"] for row in ledger_calls),
        "calls": matched,
        "delivery_complete": not observed_failures,
        "delivery_failures": observed_failures,
        "provider_usage_complete": not observed_provider_failures,
        "provider_failures": observed_provider_failures,
        "validity_note": "Accounting reconciliation does not make an undelivered or failed call valid. Unknown billing retains its full reservation; provider usage and actual charges remain unknown.",
        "passed": True,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", action="append", type=Path, required=True)
    parser.add_argument("--ledger", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--known-delivery-failures", type=Path)
    parser.add_argument("--known-provider-failures", type=Path)
    args = parser.parse_args()
    if args.output.exists():
        raise ValueError("retain previous audit receipts")
    failures = json.loads(read(args.known_delivery_failures, 65536)) if args.known_delivery_failures else []
    if not isinstance(failures, list):
        raise ValueError("known delivery failures must be a list")
    provider_failures = json.loads(read(args.known_provider_failures, 65536)) if args.known_provider_failures else []
    if not isinstance(provider_failures, list):
        raise ValueError("known provider failures must be a list")
    result = audit(args.run, args.ledger, failures, provider_failures)
    args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(
        json.dumps(
            {
                key: result[key]
                for key in ("passed", "calls_matched", "charged_upper_bound_nano_usd")
            }
        )
    )


if __name__ == "__main__":
    main()
