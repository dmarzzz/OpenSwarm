"""Operator-side, durable spending guard for one pinned model and API endpoint.

A policy forwards either to OpenAI or, pinned to one upstream provider, to
OpenRouter; the proxy never retries, falls back or follows redirects.
No pricing enters OpenSwarm core. The gateway retains provider-key ownership;
this loopback proxy forwards that authorization without recording it. Every
request reserves the full model-context cost plus its output ceiling. Unknown
billing remains charged at the reservation. Verified cached-input counts use
the pinned discount; missing cache detail is charged at the full input rate.
"""

from __future__ import annotations

import argparse
import hashlib
import http.server
import json
import math
import sqlite3
import threading
import time
import urllib.error
import urllib.request
import uuid
from contextlib import contextmanager
from pathlib import Path

CAP_NANO_USD = 50_000_000_000
LEGACY_POLICY = {
    "model": "gpt-5-2025-08-07",
    "context_tokens": 400_000,
    "max_output_tokens": 4096,
    "input_nano_usd_per_token": 1250,
    "output_nano_usd_per_token": 10000,
    "source": "https://developers.openai.com/api/docs/models/gpt-5",
    "checked_date": "2026-10-26",
}
POLICY = {**LEGACY_POLICY, "cached_input_nano_usd_per_token": 125}
MINI_POLICY = {
    **POLICY,
    "model": "gpt-5-mini-2025-08-07",
    "input_nano_usd_per_token": 250,
    "cached_input_nano_usd_per_token": 25,
    "output_nano_usd_per_token": 2000,
    "source": "https://developers.openai.com/api/docs/models/gpt-5-mini",
}
NANO_POLICY = {
    **POLICY,
    "model": "gpt-5.4-nano-2026-03-17",
    "input_nano_usd_per_token": 200,
    "cached_input_nano_usd_per_token": 20,
    "output_nano_usd_per_token": 1250,
    "source": "https://developers.openai.com/api/docs/models/gpt-5.4-nano",
}
GPT5_NANO_POLICY = {
    **POLICY,
    "model": "gpt-5-nano-2025-08-07",
    "input_nano_usd_per_token": 50,
    "cached_input_nano_usd_per_token": 5,
    "output_nano_usd_per_token": 400,
    "source": "https://developers.openai.com/api/docs/models/gpt-5-nano",
    "checked_date": "2026-10-27",
}
GPT55_POLICY = {
    **POLICY,
    "model": "gpt-5.5-2026-04-23",
    "input_nano_usd_per_token": 5000,
    "cached_input_nano_usd_per_token": 500,
    "output_nano_usd_per_token": 30000,
    "source": "https://developers.openai.com/api/docs/models/gpt-5.5",
    "checked_date": "2026-11-11",
}
# Endpoint membership lives beside the four OpenAI policies rather than inside
# them: their serialized bytes are the settings row of existing campaign ledgers.
OPENAI_ENDPOINT = "https://api.openai.com/v1/chat/completions"
OPENROUTER_ENDPOINT = "https://openrouter.ai/api/v1/chat/completions"
OPENROUTER_SOURCE = "https://openrouter.ai/api/v1/models"
# OpenRouter policies pin one upstream provider; the proxy refuses fallbacks and
# halts on a reply served by anyone else. Prices are the listed per-token rates in
# nano-USD, rounded up where fractional; provider-reported cost can only raise a charge.
DEEPSEEK_FLASH_POLICY = {
    **POLICY,
    "model": "deepseek/deepseek-v4.1-flash",
    "context_tokens": 1_048_576,
    "input_nano_usd_per_token": 140,
    "cached_input_nano_usd_per_token": 5,
    "output_nano_usd_per_token": 420,
    "source": OPENROUTER_SOURCE,
    "checked_date": "2026-10-28",
    "endpoint": OPENROUTER_ENDPOINT,
    "provider": "DeepInfra",
}
QWEN_FLASH_POLICY = {
    **DEEPSEEK_FLASH_POLICY,
    "model": "qwen/qwen3.7-flash",
    "context_tokens": 1_000_000,
    "input_nano_usd_per_token": 30,
    "cached_input_nano_usd_per_token": 6,
    "output_nano_usd_per_token": 130,
    "provider": "Alibaba",
}
MIMO_FLASH_POLICY = {
    **DEEPSEEK_FLASH_POLICY,
    "model": "xiaomi/mimo-v2.6-flash",
    "input_nano_usd_per_token": 140,
    "cached_input_nano_usd_per_token": 3,
    "output_nano_usd_per_token": 280,
    "provider": "Xiaomi",
}
POLICIES = {
    policy["model"]: policy
    for policy in (
        POLICY,
        MINI_POLICY,
        NANO_POLICY,
        GPT5_NANO_POLICY,
        GPT55_POLICY,
        DEEPSEEK_FLASH_POLICY,
        QWEN_FLASH_POLICY,
        MIMO_FLASH_POLICY,
    )
}


def endpoint_for(policy) -> str:
    """The one fixed provider URL a policy forwards to."""
    return policy.get("endpoint", OPENAI_ENDPOINT)


def pinned_provider(policy):
    """The OpenRouter upstream provider a policy pins, or None for a direct endpoint."""
    return policy.get("provider")


def outbound_body(policy, body):
    """The body sent to the endpoint. Reservation and audit hashes use the gateway-visible
    body; only an OpenRouter policy rewrites a copy for the OpenRouter request schema."""
    if pinned_provider(policy) is None:
        return body
    sent = dict(body)
    sent["max_tokens"] = sent.pop("max_completion_tokens")
    sent.pop("service_tier", None)
    sent.pop("store", None)
    sent["provider"] = {"order": [pinned_provider(policy)], "allow_fallbacks": False}
    sent["usage"] = {"include": True}
    return sent
OUTPUT_LIMITS = (4096, 16384)
MAX_BODY = 2 << 20
MAX_REPLY = 8 << 20


class BudgetRefused(ValueError):
    pass


def policy_for(model: str, max_output_tokens: int = 4096):
    """Select a bounded response allowance without changing model prices or cap."""
    if (
        model not in POLICIES
        or type(max_output_tokens) is not int
        or max_output_tokens not in OUTPUT_LIMITS
    ):
        raise ValueError("pinned model and supported output ceiling required")
    return {**POLICIES[model], "max_output_tokens": max_output_tokens}


def switch_policy(path: Path, model: str, reason: str, max_output_tokens: int = 4096):
    """Switch a quiescent ledger explicitly, preserving charges, cap and history.

    The generation also invalidates old Ledger objects if the model later
    switches back. An accounting halt cannot be cleared by a model switch.
    """
    if not path.is_file() or model not in POLICIES or not reason.strip():
        raise ValueError("existing ledger, pinned model and nonempty reason required")
    selected = policy_for(model, max_output_tokens)
    recognized = [policy_for(m, n) for m in POLICIES for n in OUTPUT_LIMITS]
    with sqlite3.connect(path, timeout=30, isolation_level=None) as db:
        db.execute("PRAGMA synchronous=FULL")
        db.execute("BEGIN IMMEDIATE")
        row = db.execute("SELECT value FROM metadata WHERE key='settings'").fetchone()
        previous = json.loads(row[0]) if row else {}
        if (
            previous.get("policy") not in recognized
            or type(previous.get("cap")) is not int
            or not 0 < previous["cap"] <= CAP_NANO_USD
        ):
            raise ValueError("ledger does not have a recognized policy and campaign cap")
        if previous["policy"] == selected:
            raise ValueError("requested policy is already active")
        if db.execute("SELECT COUNT(*) FROM calls WHERE status='reserved'").fetchone()[0]:
            raise ValueError("cannot switch policy while requests are in flight")
        if db.execute("SELECT value FROM metadata WHERE key='halted'").fetchone():
            raise ValueError("cannot switch a halted ledger")
        generation = db.execute(
            "SELECT value FROM metadata WHERE key='policy_generation'"
        ).fetchone()
        generation = int(generation[0]) + 1 if generation else 1
        current = {**previous, "policy": selected}
        count, charge = db.execute(
            "SELECT COUNT(*), COALESCE(SUM(charged),0) FROM calls"
        ).fetchone()
        history = {
            "at_ns": time.time_ns(),
            "generation": generation,
            "previous_settings": previous,
            "new_settings": current,
            "prior_calls": count,
            "prior_charged_nano_usd": charge,
            "reason": reason,
        }
        db.execute(
            "INSERT INTO metadata VALUES (?,?)",
            (f"policy_switch:{generation}", json.dumps(history, sort_keys=True)),
        )
        db.execute(
            "INSERT OR REPLACE INTO metadata VALUES ('policy_generation',?)", (str(generation),)
        )
        db.execute(
            "UPDATE metadata SET value=? WHERE key='settings'",
            (json.dumps(current, sort_keys=True),),
        )
        db.commit()
        return history


def enable_cache_accounting(path: Path):
    """Explicit one-way policy migration; retain all prior charges and the cap."""
    if not path.is_file():
        raise ValueError("existing campaign ledger required for policy migration")
    with sqlite3.connect(path, timeout=30, isolation_level=None) as db:
        db.execute("PRAGMA synchronous=FULL")
        db.execute("BEGIN IMMEDIATE")
        previous = db.execute("SELECT value FROM metadata WHERE key='settings'").fetchone()
        settings = json.loads(previous[0]) if previous else {}
        if (
            settings.get("policy") != LEGACY_POLICY
            or not 0 < settings.get("cap", 0) <= CAP_NANO_USD
        ):
            raise ValueError("migration requires the unchanged legacy policy and campaign cap")
        if db.execute("SELECT COUNT(*) FROM calls WHERE status='reserved'").fetchone()[0]:
            raise ValueError("cannot change accounting while requests are in flight")
        history = {
            "at_ns": time.time_ns(),
            "previous_settings": settings,
            "previous_charged_nano_usd": db.execute(
                "SELECT COALESCE(SUM(charged),0) FROM calls"
            ).fetchone()[0],
            "reason": "use verified cached-input counts for future calls; retain every historical charge",
        }
        db.execute(
            "INSERT INTO metadata VALUES ('cache_accounting_migration',?)",
            (json.dumps(history, sort_keys=True),),
        )
        settings["policy"] = POLICY
        db.execute(
            "UPDATE metadata SET value=? WHERE key='settings'",
            (json.dumps(settings, sort_keys=True),),
        )
        db.commit()


class Ledger:
    def __init__(self, path: Path, cap=CAP_NANO_USD, policy=None):
        self.path, self.cap, self.policy = path, cap, dict(POLICY if policy is None else policy)
        if type(cap) is not int or not 0 < cap <= CAP_NANO_USD:
            raise ValueError("cap must be a positive integer no greater than USD 50")
        path.parent.mkdir(parents=True, exist_ok=True)
        with self.transaction() as db:
            db.execute(
                "CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL)"
            )
            db.execute("""CREATE TABLE IF NOT EXISTS calls (
                id TEXT PRIMARY KEY, at_ns INTEGER NOT NULL, request_sha256 TEXT NOT NULL,
                reserved INTEGER NOT NULL, charged INTEGER NOT NULL, status TEXT NOT NULL,
                input_tokens INTEGER, output_tokens INTEGER, response_sha256 TEXT,
                cached_input_tokens INTEGER)""")
            columns = {r[1] for r in db.execute("PRAGMA table_info(calls)")}
            if "cached_input_tokens" not in columns:
                db.execute("ALTER TABLE calls ADD COLUMN cached_input_tokens INTEGER")
            if "provider_cost_nano_usd" not in columns:
                db.execute("ALTER TABLE calls ADD COLUMN provider_cost_nano_usd INTEGER")
            settings = json.dumps({"cap": cap, "policy": self.policy}, sort_keys=True)
            previous = db.execute("SELECT value FROM metadata WHERE key='settings'").fetchone()
            if previous and previous[0] != settings:
                raise ValueError(
                    "existing ledger cap or policy differs; cannot reset campaign spending"
                )
            db.execute("INSERT OR IGNORE INTO metadata VALUES ('settings', ?)", (settings,))
            db.execute("INSERT OR IGNORE INTO metadata VALUES ('policy_generation','0')")
            self.generation = int(
                db.execute("SELECT value FROM metadata WHERE key='policy_generation'").fetchone()[0]
            )

    def require_current_policy(self, db):
        settings = db.execute("SELECT value FROM metadata WHERE key='settings'").fetchone()
        generation = db.execute(
            "SELECT value FROM metadata WHERE key='policy_generation'"
        ).fetchone()
        if (
            not settings
            or json.loads(settings[0]) != {"cap": self.cap, "policy": self.policy}
            or not generation
            or int(generation[0]) != self.generation
        ):
            raise BudgetRefused("stale budget proxy: ledger policy or generation changed")

    @contextmanager
    def transaction(self):
        db = sqlite3.connect(self.path, timeout=30, isolation_level=None)
        try:
            db.execute("PRAGMA synchronous=FULL")
            db.execute("BEGIN IMMEDIATE")
            yield db
            db.commit()
        except BaseException:
            db.rollback()
            raise
        finally:
            db.close()

    def validate(self, body):
        allowed = {
            "model",
            "messages",
            "tools",
            "parallel_tool_calls",
            "max_completion_tokens",
            "reasoning_effort",
            "stream",
            "service_tier",
            "store",
        }
        if set(body) - allowed or body.get("model") != self.policy["model"]:
            raise BudgetRefused("request fields or model are outside the frozen policy")
        limit = body.get("max_completion_tokens")
        if type(limit) is not int or not 0 < limit <= self.policy["max_output_tokens"]:
            raise BudgetRefused("invalid output ceiling")
        if (
            body.get("stream", False) is not False
            or body.get("service_tier", "default") != "default"
        ):
            raise BudgetRefused("only non-streamed standard-tier requests are allowed")
        if body.get("store", False) is not False:
            raise BudgetRefused("provider-side storage must be disabled")
        if any(tool.get("type") != "function" for tool in body.get("tools", [])):
            raise BudgetRefused("only local function tools are allowed")
        if not isinstance(body.get("messages"), list) or not body["messages"]:
            raise BudgetRefused("messages must be a nonempty list")
        # Text-only messages exclude separately billed modalities and remote image fetches.
        for message in body["messages"]:
            if message.get("content") is not None and not isinstance(message["content"], str):
                raise BudgetRefused("only text messages are allowed")
        return limit

    def reserve(self, body, ceiling=None):
        if ceiling is None:
            ceiling = self.cap
        if type(ceiling) is not int or not 0 < ceiling <= self.cap:
            raise BudgetRefused("phase ceiling must fit inside campaign cap")
        limit = self.validate(body)
        reserve = (
            self.policy["context_tokens"] * self.policy["input_nano_usd_per_token"]
            + limit * self.policy["output_nano_usd_per_token"]
        )
        request_hash = hashlib.sha256(json.dumps(body, sort_keys=True).encode()).hexdigest()
        ident = uuid.uuid4().hex
        with self.transaction() as db:
            self.require_current_policy(db)
            used = db.execute("SELECT COALESCE(SUM(charged),0) FROM calls").fetchone()[0]
            halted = db.execute("SELECT value FROM metadata WHERE key='halted'").fetchone()
            if halted or used + reserve > ceiling:
                raise BudgetRefused("campaign spending cap or accounting halt prevents this call")
            db.execute(
                "INSERT INTO calls (id,at_ns,request_sha256,reserved,charged,status,input_tokens,output_tokens,response_sha256) VALUES (?,?,?,?,?,'reserved',NULL,NULL,NULL)",
                (ident, time.time_ns(), request_hash, reserve, reserve),
            )
        return ident

    def settle(self, ident, response):
        response_hash = hashlib.sha256(json.dumps(response, sort_keys=True).encode()).hexdigest()
        usage = response.get("usage", {})
        prompt, completion = usage.get("prompt_tokens"), usage.get("completion_tokens")
        detail = usage.get("prompt_tokens_details")
        cached = detail.get("cached_tokens", 0) if isinstance(detail, dict) else 0
        valid = (
            type(prompt) is int
            and type(completion) is int
            and prompt >= 0
            and completion >= 0
            and type(cached) is int
            and 0 <= cached <= prompt
            and response.get("model") == self.policy["model"]
            and response.get("service_tier", "default") in (None, "default")
        )
        provider = pinned_provider(self.policy)
        provider_ok = provider is None or response.get("provider") == provider
        cost = usage.get("cost") if provider is not None and isinstance(usage, dict) else None
        provider_cost = (
            math.ceil(cost * 1_000_000_000)
            if type(cost) in (int, float) and cost >= 0 and math.isfinite(cost)
            else None
        )
        valid = valid and provider_ok
        with self.transaction() as db:
            self.require_current_policy(db)
            row = db.execute("SELECT reserved,status FROM calls WHERE id=?", (ident,)).fetchone()
            if not row or row[1] != "reserved":
                raise ValueError("request is not an unsettled reservation")
            amount = (
                (
                    (prompt - cached) * self.policy["input_nano_usd_per_token"]
                    + cached
                    * self.policy.get(
                        "cached_input_nano_usd_per_token", self.policy["input_nano_usd_per_token"]
                    )
                    + completion * self.policy["output_nano_usd_per_token"]
                )
                if valid
                else row[0]
            )
            if valid and provider_cost is not None:
                amount = max(amount, provider_cost)
            if not provider_ok:
                db.execute(
                    "INSERT OR REPLACE INTO metadata VALUES ('halted','reply served outside the pinned provider')"
                )
                status = "provider-mismatch"
            elif valid and (
                amount > row[0]
                or prompt > self.policy["context_tokens"]
                or completion > self.policy["max_output_tokens"]
            ):
                db.execute(
                    "INSERT OR REPLACE INTO metadata VALUES ('halted','usage exceeds reserved bound')"
                )
                status = "bound-violation"
            else:
                status = "settled-upper-bound" if valid else "unknown-charged"
            db.execute(
                "UPDATE calls SET charged=?,status=?,input_tokens=?,output_tokens=?,response_sha256=?,cached_input_tokens=?,provider_cost_nano_usd=? WHERE id=?",
                (
                    amount,
                    status,
                    prompt if valid else None,
                    completion if valid else None,
                    response_hash,
                    cached if valid else None,
                    provider_cost,
                    ident,
                ),
            )

    def unknown(self, ident):
        with self.transaction() as db:
            db.execute(
                "UPDATE calls SET status='unknown-charged' WHERE id=? AND status='reserved'",
                (ident,),
            )

    def summary(self):
        with self.transaction() as db:
            self.require_current_policy(db)
            db.row_factory = sqlite3.Row
            calls = [dict(row) for row in db.execute("SELECT * FROM calls ORDER BY at_ns,id")]
            history = [
                json.loads(row[0])
                for row in db.execute("SELECT value FROM metadata WHERE key LIKE 'policy_switch:%'")
            ]
        charged = sum(row["charged"] for row in calls)
        return {
            "schema": "cooperbench-budget/1",
            "cap_nano_usd": self.cap,
            "charged_upper_bound_nano_usd": charged,
            "remaining_nano_usd": self.cap - charged,
            "policy": self.policy,
            "policy_generation": self.generation,
            "policy_history": sorted(history, key=lambda row: row["generation"]),
            "calls": calls,
        }


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise urllib.error.HTTPError(req.full_url, code, "redirect refused", headers, fp)


def failure_metadata(error):
    """Retain safe failure categories, never provider messages, URLs or headers."""
    if isinstance(error, urllib.error.HTTPError):
        result = {"kind": "provider_http", "status": error.code}
        try:
            raw = error.read(16385)
            if len(raw) > 16384:
                return result
            body = json.loads(raw)
            detail = body.get("error") if isinstance(body, dict) else None
            if not isinstance(detail, dict):
                return result
            codes = {
                "invalid_api_key", "model_not_found", "unsupported_value",
                "unsupported_parameter", "rate_limit_exceeded", "insufficient_quota",
                "context_length_exceeded", "server_error", "invalid_request_error",
                "authentication_error", "permission_error", "invalid_value",
            }
            parameters = {
                "model", "reasoning_effort", "max_completion_tokens", "store",
                "parallel_tool_calls", "tools", "tool_choice", "service_tier",
                "messages", "temperature", "max_tokens",
            }
            for key in ("code", "type"):
                if isinstance(detail.get(key), str) and detail[key] in codes:
                    result[key] = detail[key]
            # OpenRouter reports a numeric routing/provider code; messages and metadata stay out.
            if type(detail.get("code")) is int:
                result["provider_code"] = detail["code"]
            if isinstance(detail.get("param"), str) and detail["param"] in parameters:
                result["param"] = detail["param"]
        except Exception:
            pass  # The HTTP status is useful even when an error body cannot be read.
        return result
    if isinstance(error, TimeoutError) or (
        isinstance(error, urllib.error.URLError) and isinstance(error.reason, TimeoutError)
    ):
        return {"kind": "timeout"}
    if isinstance(error, urllib.error.URLError):
        return {"kind": "transport"}
    return {"kind": "response_or_accounting"}


def handler(ledger, slots, ceiling=None):
    class Guard(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass  # Never log request headers or provider error bodies.

        def send(self, code, body):
            data = json.dumps(body).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_POST(self):
            ident = None
            if self.path != "/v1/chat/completions":
                return self.send(404, {"error": "unsupported API"})
            auth = self.headers.get("Authorization", "")
            if not auth.startswith("Bearer ") or not 8 < len(auth) <= 2048:
                return self.send(401, {"error": "authentication failed"})
            if not slots.acquire(blocking=False):
                return self.send(429, {"error": "campaign concurrency limit"})
            try:
                self.connection.settimeout(30)
                size = int(self.headers.get("Content-Length", "0"))
                if not 0 < size <= MAX_BODY or self.headers.get("Transfer-Encoding"):
                    return self.send(400, {"error": "invalid request framing"})
                raw = self.rfile.read(size)
                if len(raw) != size:
                    return self.send(400, {"error": "incomplete request"})
                body = json.loads(raw)
                ledger.validate(body)
                body["service_tier"] = "default"
                ident = ledger.reserve(body, ceiling)
                req = urllib.request.Request(
                    endpoint_for(ledger.policy),
                    data=json.dumps(outbound_body(ledger.policy, body)).encode(),
                    headers={"Content-Type": "application/json", "Authorization": auth},
                )
                # No retry, redirects, alternate providers or fallback endpoints.
                with urllib.request.build_opener(NoRedirect).open(req, timeout=180) as response:
                    data = response.read(MAX_REPLY + 1)
                if len(data) > MAX_REPLY:
                    raise ValueError("response too large")
                reply = json.loads(data)
                ledger.settle(ident, reply)
                self.send(200, reply)
            except BudgetRefused as error:
                self.send(402, {"error": str(error)})
            except Exception as error:
                if ident:
                    ledger.unknown(ident)
                self.send(502, {
                    "error": "request failed; any reservation remains charged",
                    "failure": failure_metadata(error),
                })
            finally:
                slots.release()

    return Guard


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ledger", required=True, type=Path)
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--ready", required=True, type=Path)
    parser.add_argument("--model", choices=sorted(POLICIES), default=POLICY["model"])
    parser.add_argument("--max-output-tokens", type=int, choices=OUTPUT_LIMITS, default=4096)
    parser.add_argument(
        "--switch-policy",
        metavar="REASON",
        help="Explicitly switch the existing quiescent ledger to --model; preserve all charges",
    )
    parser.add_argument(
        "--enable-cache-accounting",
        action="store_true",
        help="Migrate the existing legacy ledger once, preserving all charges and the cap",
    )
    parser.add_argument(
        "--ceiling-cents",
        type=int,
        required=True,
        help="Cumulative campaign spending ceiling for this phase, at most 5000",
    )
    parser.add_argument(
        "--slots",
        type=int,
        default=2,
        help="Provider calls admitted at once (1 to 8); each holds its own reservation",
    )
    args = parser.parse_args()
    if not 1 <= args.slots <= 8:
        raise ValueError("slots must be between 1 and 8")
    if args.ready.exists():
        raise ValueError("ready receipt already exists")
    if args.enable_cache_accounting:
        if args.switch_policy:
            raise ValueError("cache migration and model switching require separate invocations")
        enable_cache_accounting(args.ledger)
    if not 0 < args.ceiling_cents <= 5000:
        raise ValueError("phase ceiling must be between 1 and 5000 cents")
    if args.switch_policy:
        switch_policy(args.ledger, args.model, args.switch_policy, args.max_output_tokens)
    ledger = Ledger(args.ledger, policy=policy_for(args.model, args.max_output_tokens))
    ceiling = args.ceiling_cents * 10_000_000
    # The provider key is read only by OpenSwarm's gateway. The proxy receives
    # its authorization in flight, forwards it to the fixed provider, and drops it.
    server = http.server.ThreadingHTTPServer(
        ("127.0.0.1", args.port), handler(ledger, threading.BoundedSemaphore(args.slots), ceiling)
    )
    args.ready.write_text(
        json.dumps(
            {
                "url": f"http://127.0.0.1:{server.server_port}",
                "ledger": str(args.ledger),
                "policy": ledger.policy,
                "policy_generation": ledger.generation,
                "ceiling_nano_usd": ceiling,
                "slots": args.slots,
            }
        )
        + "\n"
    )
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
