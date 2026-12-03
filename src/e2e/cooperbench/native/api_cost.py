#!/usr/bin/env python3
"""Estimate standard API cost from local Responses usage records.

No API calls are made. Estimates cover only the explicitly supplied run attempts,
not invoices, hosting, missing attempts or unrecorded provider charges.
The default requires complete run evidence; --captured-subtotal reports known
captured usage separately while preserving unknown cost coverage.
"""
from __future__ import annotations

import argparse
import contextlib
import json
from collections import Counter
from decimal import Decimal
from pathlib import Path

from evidence_io import EvidenceError, open_text

PRICING_DATE = "2026-11-14"
RATES = {
    "gpt-5.5-2026-04-23": (Decimal("5"), Decimal("0.50"), Decimal("30")),
    "gpt-5.4-mini-2026-03-17": (Decimal("0.75"), Decimal("0.075"), Decimal("4.50")),
}
SOURCES = [
    "https://developers.openai.com/api/docs/models/gpt-5.5",
    "https://developers.openai.com/api/docs/models/gpt-5.4-mini",
]
INCOMPLETE_USAGE_SOURCE = "https://developers.openai.com/api/docs/guides/reasoning"
LIMITATIONS = [
    "Published standard global-endpoint prices applied to recorded usage, not verified invoice charges.",
    "Only explicitly supplied attempts are included; supply failed and retried attempts too. Missing or unsupported usage prevents a complete total.",
    "No hosting costs, account discounts, taxes, regional uplifts or unrecorded provider charges are included.",
    "No monetary cap is enforced. Reasoning tokens are already part of output tokens and are charged once.",
]


class CostEvidenceError(ValueError):
    """A complete cost estimate is unsupported by the recorded evidence."""


@contextlib.contextmanager
def cost_bodies(path):
    """Keep storage failures within the estimator's public evidence-error contract."""
    try:
        with open_text(path, allow_gzip=True) as stream:
            yield stream
    except EvidenceError as error:
        raise CostEvidenceError(str(error)) from error


def counter(value, label):
    if type(value) is not int or value < 0:
        raise CostEvidenceError(f"{label} must be a recorded nonnegative integer")
    return value


def mapping(value, label):
    if not isinstance(value, dict):
        raise CostEvidenceError(f"{label} must be a recorded object")
    return value


def usage_cost(record, *, allow_capped=False):
    """Return model, token counters and exact USD cost for one settled call."""
    record = mapping(record, "gateway record")
    if record.get("route") != "/v1/responses" or record.get("status") != 200:
        raise CostEvidenceError("only successful Responses calls have supported pricing evidence")
    truncation = mapping(record.get("truncated"), "truncated")
    if truncation.get("request") is not False or truncation.get("response") is not False:
        raise CostEvidenceError("missing or truncated request/response bodies")
    request = mapping(record.get("requestBody"), "requestBody")
    response = mapping(record.get("responseBody"), "responseBody")
    model = response.get("model")
    if not isinstance(model, str) or model not in RATES:
        raise CostEvidenceError("unknown or unpinned served model")
    if record.get("model") != model or request.get("model") != model:
        raise CostEvidenceError("requested and served model pins differ")
    if response.get("service_tier") != "default":
        raise CostEvidenceError("unknown or non-default served service tier")
    capped = (allow_capped and response.get("status") == "incomplete"
              and isinstance(response.get("incomplete_details"), dict)
              and response["incomplete_details"].get("reason") == "max_output_tokens")
    completed = response.get("status") == "completed" and not response.get("incomplete_details")
    if not (completed or capped) or response.get("error"):
        raise CostEvidenceError("incomplete or failed model response")
    tools = request.get("tools", [])
    if not isinstance(tools, list) or any(not isinstance(t, dict) or t.get("type") != "function" for t in tools):
        raise CostEvidenceError("hosted-tool charges are not supported")
    if request.get("prompt_cache_options"):
        raise CostEvidenceError("explicit cache-write pricing is not supported")
    usage = mapping(response.get("usage"), "usage")
    details = mapping(usage.get("input_tokens_details"), "input_tokens_details")
    output_details = mapping(usage.get("output_tokens_details"), "output_tokens_details")
    input_tokens = counter(usage.get("input_tokens"), "input_tokens")
    cached = counter(details.get("cached_tokens"), "cached_tokens")
    output = counter(usage.get("output_tokens"), "output_tokens")
    reasoning = counter(output_details.get("reasoning_tokens"), "reasoning_tokens")
    total = counter(usage.get("total_tokens"), "total_tokens")
    if cached > input_tokens or reasoning > output or total != input_tokens + output:
        raise CostEvidenceError("inconsistent token counters")
    if model == "gpt-5.5-2026-04-23" and input_tokens > 272_000:
        raise CostEvidenceError("GPT-5.5 context exceeds 272K; session premium requires separate billing evidence")
    # Older Responses records can omit cache-write fields. Any recorded writes,
    # or an explicit write option above, require a separate fee calculation.
    writes = counter(details.get("cache_write_tokens", 0), "cache_write_tokens")
    write_details = mapping(details.get("cache_write_tokens_details", {}), "cache_write_tokens_details")
    if writes or any(counter(v, "cache_write_tokens_details counter") for v in write_details.values()):
        raise CostEvidenceError("cache-write fees are not supported")
    if any(counter(details.get(k, 0), k) for k in ("audio_tokens",)) or counter(output_details.get("audio_tokens", 0), "output audio_tokens"):
        raise CostEvidenceError("audio token pricing is not supported")
    uncached = input_tokens - cached
    rates = RATES[model]
    cost = (uncached * rates[0] + cached * rates[1] + output * rates[2]) / Decimal(1_000_000)
    return model, {
        "input_tokens": input_tokens,
        "uncached_input_tokens": uncached,
        "cached_input_tokens": cached,
        "output_tokens": output,
        "reasoning_tokens_included_in_output": reasoning,
    }, cost


def estimate_run(run_path):
    """Read an exported run directory; refuse partial or ambiguous evidence."""
    run = Path(run_path).resolve()
    try:
        record = mapping(json.loads((run / "run.json").read_text()), "run record")
    except (json.JSONDecodeError, UnicodeError) as error:
        raise CostEvidenceError("malformed run record") from error
    if record.get("state") not in {"completed", "failed"}:
        raise CostEvidenceError("run has no finalized call-count evidence")
    expected_calls = counter(mapping(record.get("results"), "run results").get("calls"), "run results.calls")
    bodies = run / "export/tree/var/lib/openswarm" / run.name / "gateway/bodies.jsonl"
    totals, models, seen = Counter(), Counter(), set()
    cost = Decimal(0)
    max_input = 0
    with cost_bodies(bodies) as stream:
        for number, line in enumerate(stream, 1):
            try:
                record = json.loads(line)
                mapping(record, "gateway record")
                call = counter(record.get("call"), "call")
                if call in seen:
                    raise CostEvidenceError("duplicate gateway call identifier")
                seen.add(call)
                model, usage, amount = usage_cost(record)
            except (json.JSONDecodeError, CostEvidenceError) as error:
                detail = "malformed JSON" if isinstance(error, json.JSONDecodeError) else str(error)
                raise CostEvidenceError(f"line {number}: {detail}") from error
            totals.update(usage)
            models[model] += 1
            max_input = max(max_input, usage["input_tokens"])
            cost += amount
    if not seen:
        raise CostEvidenceError("no recorded calls; a zero-cost run is not established")
    if len(seen) != expected_calls:
        raise CostEvidenceError("body-record count differs from finalized run call count")
    return {
        "run": run.name, "path": str(run), "estimable": True,
        "calls": len(seen), "models": dict(models), **totals,
        "max_request_input_tokens": max_input,
        "estimated_api_usd": format(cost, ".9f"),
    }


def estimate_captured_calls(run_path, *, run_record_path=None):
    """Price supported captures only; unknown calls never become zero-cost calls.

    Unlike estimate_run, this includes usage-complete output-capped responses.
    OpenAI documents that these can incur input and reasoning-token charges.
    Accept either a run directory or a bodies.jsonl capture. A run record can be
    supplied explicitly; otherwise only the canonical adjacent run.json is used.
    Missing finalized counts leave the unknown-call count as None. Duplicate
    call identifiers are excluded entirely rather than counted twice.
    """
    source = Path(run_path).resolve()
    if source.name in {"bodies.jsonl", "bodies.jsonl.gz"}:
        bodies = source.with_suffix("") if source.suffix == ".gz" else source
        run_name = bodies.parent.parent.name if bodies.parent.name == "gateway" else None
        run = bodies.parents[7] if len(bodies.parents) > 7 else None
        if run is not None and run / "export/tree/var/lib/openswarm" / str(run_name) / "gateway/bodies.jsonl" != bodies:
            run = None
    else:
        run, run_name = source, source.name
        bodies = run / "export/tree/var/lib/openswarm" / run_name / "gateway/bodies.jsonl"
    record_path = Path(run_record_path).resolve() if run_record_path else run / "run.json" if run else None
    issues, expected = [], None
    try:
        if record_path is None:
            raise CostEvidenceError("no adjacent or supplied run record")
        record = mapping(json.loads(record_path.read_text()), "run record")
        if record.get("state") not in ("completed", "failed"):
            raise CostEvidenceError("run has no finalized call-count evidence")
        expected = counter(mapping(record.get("results"), "run results").get("calls"), "run results.calls")
    except (OSError, UnicodeError, ValueError) as error:
        issues.append({"source": "run.json", "error": str(error)})

    calls, duplicates = {}, set()
    captured, unidentified, read_complete = 0, 0, True
    try:
        with open_text(bodies, allow_gzip=True) as stream:
            for number, line in enumerate(stream, 1):
                captured += 1
                try:
                    record = mapping(json.loads(line), "gateway record")
                    call = counter(record.get("call"), "call")
                except (json.JSONDecodeError, CostEvidenceError) as error:
                    unidentified += 1
                    issues.append({"line": number, "error": str(error)})
                    continue
                if call in calls:
                    duplicates.add(call)
                    issues.append({"line": number, "call": call, "error": "duplicate gateway call identifier; excluded"})
                else:
                    # Keep only counters and cost; captured prompt bodies can be large.
                    try:
                        model, usage, amount = usage_cost(record, allow_capped=True)
                        calls[call] = (model, usage, amount, record["responseBody"]["status"] == "incomplete")
                    except CostEvidenceError as error:
                        calls[call] = None
                        issues.append({"line": number, "call": call, "error": str(error)})
    except EvidenceError as error:
        # A bad gzip checksum invalidates even rows decoded before the trailer.
        # Do not publish a subtotal from corrupt or ambiguous storage.
        calls.clear()
        duplicates.clear()
        read_complete = False
        issues.append({"source": "bodies.jsonl", "error": str(error)})
    except (OSError, UnicodeError) as error:
        read_complete = False
        issues.append({"source": "bodies.jsonl", "error": str(error)})

    totals, models = Counter(), Counter()
    cost, priced, incomplete = Decimal(0), 0, 0
    for call, priced_usage in calls.items():
        if call in duplicates or priced_usage is None:
            continue
        model, usage, amount, capped = priced_usage
        totals.update(usage)
        models[model] += 1
        cost += amount
        priced += 1
        incomplete += capped

    consistent = expected is not None and expected >= len(calls) and unidentified == 0
    if expected is not None and expected < len(calls):
        issues.append({"source": "run.json", "error": "captured call count exceeds finalized call count"})
    unknown = expected - priced if consistent else None
    return {
        "run": run_name, "path": str(source), "capture_path": str(bodies),
        "run_record_path": str(record_path) if record_path else None,
        "scope": "captured-call subtotal only",
        "known_estimated_api_usd": format(cost, ".9f") if priced else None,
        "priced_calls": priced, "incomplete_priced_calls": incomplete,
        "captured_records": captured, "captured_unique_calls": len(calls),
        "unpriced_captured_calls": len(calls) - priced, "unidentified_records": unidentified,
        "finalized_call_count": expected,
        "missing_calls": expected - len(calls) if consistent else None,
        "unknown_cost_calls": unknown,
        "capture_coverage_complete": bool(consistent and read_complete and expected == len(calls)),
        "models": dict(models), "priced_usage": dict(totals), "issues": issues,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--captured-subtotal", action="store_true", help=(
        "Report supported captured-call costs, including usage-complete capped responses. "
        "Accept run directories or bodies.jsonl paths. Never a complete run total; "
        "exit 1 when cost coverage is unknown or incomplete."))
    parser.add_argument("--run-record", type=Path, help="Explicit finalized run record for one --captured-subtotal input.")
    parser.add_argument("runs", nargs="+", type=Path)
    args = parser.parse_args(argv)
    if args.run_record and (not args.captured_subtotal or len(args.runs) != 1):
        parser.error("--run-record requires --captured-subtotal with exactly one input")
    rows, seen = [], set()
    for run in args.runs:
        path = run.resolve()
        try:
            if args.captured_subtotal:
                row = estimate_captured_calls(path, run_record_path=args.run_record)
                identity = row["capture_path"]
                if identity in seen:
                    raise CostEvidenceError("duplicate run path")
                seen.add(identity)
            else:
                if path in seen:
                    raise CostEvidenceError("duplicate run path")
                seen.add(path)
                row = estimate_run(path)
            rows.append(row)
        except (OSError, UnicodeError, CostEvidenceError, EvidenceError) as error:
            row = {"run": path.name, "path": str(path), "estimable": False, "error": str(error)}
            if args.captured_subtotal:
                row.update(known_estimated_api_usd=None, unknown_cost_calls=None)
            rows.append(row)
    valid = not args.captured_subtotal and all(row["estimable"] for row in rows)
    report = {
        "schema": "cooperbench-api-cost/1", "pricing_date": PRICING_DATE,
        "pricing_sources": SOURCES, "rates_usd_per_million": {
            model: dict(zip(("uncached_input", "cached_input", "output"), map(str, rates)))
            for model, rates in RATES.items()
        }, "limitations": LIMITATIONS, "runs": rows,
        "estimated_api_usd_for_supplied_attempts": format(sum((Decimal(r["estimated_api_usd"]) for r in rows), Decimal(0)), ".9f") if valid else None,
    }
    if args.captured_subtotal:
        known = [Decimal(row["known_estimated_api_usd"]) for row in rows if row["known_estimated_api_usd"] is not None]
        unknown = [row["unknown_cost_calls"] for row in rows]
        report.update(
            schema="cooperbench-api-captured-cost/1",
            scope="captured-call subtotal only; no complete run or invoice total",
            incomplete_usage_source=INCOMPLETE_USAGE_SOURCE,
            known_estimated_api_usd_for_captured_calls=format(sum(known, Decimal(0)), ".9f") if known else None,
            unknown_cost_calls=sum(unknown) if all(value is not None for value in unknown) else None,
        )
        valid = all(row.get("capture_coverage_complete") is True and row["unknown_cost_calls"] == 0
                    and row["known_estimated_api_usd"] is not None for row in rows)
    print(json.dumps(report, indent=2))
    return 0 if valid else 1


if __name__ == "__main__":
    raise SystemExit(main())
