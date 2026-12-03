"""Spending-cap invariants under concurrency, failure and process restart."""

from concurrent.futures import ThreadPoolExecutor
import http.client
import http.server
import io
import json
import threading
import urllib.error

import pytest
import hashlib

from budget_guard import (
    BudgetRefused,
    Ledger,
    OPENAI_ENDPOINT,
    OPENROUTER_ENDPOINT,
    POLICY,
    MINI_POLICY,
    NANO_POLICY,
    GPT5_NANO_POLICY,
    LEGACY_POLICY,
    QWEN_FLASH_POLICY,
    DEEPSEEK_FLASH_POLICY,
    MIMO_FLASH_POLICY,
    enable_cache_accounting,
    endpoint_for,
    failure_metadata,
    handler,
    outbound_body,
    policy_for,
    switch_policy,
)


def body(**overrides):
    return {
        "model": POLICY["model"],
        "messages": [{"role": "user", "content": "fixture"}],
        "max_completion_tokens": 4096,
        **overrides,
    }


def reply(prompt=100, completion=20, cached=None, **overrides):
    usage = {"prompt_tokens": prompt, "completion_tokens": completion}
    if cached is not None:
        usage["prompt_tokens_details"] = {"cached_tokens": cached}
    return {
        "model": POLICY["model"],
        "usage": usage,
        **overrides,
    }


def test_concurrent_reservations_cannot_overcommit_and_restart_keeps_unknown_charges(tmp_path):
    path = tmp_path / "ledger.sqlite3"
    ledger = Ledger(path, cap=1_100_000_000)

    def attempt(_):
        try:
            return ledger.reserve(body())
        except BudgetRefused:
            return None

    with ThreadPoolExecutor(max_workers=16) as pool:
        accepted = [ident for ident in pool.map(attempt, range(64)) if ident]
    assert len(accepted) == 2
    summary = ledger.summary()
    assert summary["charged_upper_bound_nano_usd"] == 2 * 540_960_000
    restarted = Ledger(path, cap=1_100_000_000)
    with pytest.raises(BudgetRefused):
        restarted.reserve(body())
    restarted.unknown(accepted[0])
    assert (
        restarted.summary()["charged_upper_bound_nano_usd"]
        == summary["charged_upper_bound_nano_usd"]
    )
    restarted.settle(accepted[1], reply())
    assert restarted.summary()["charged_upper_bound_nano_usd"] == 540_960_000 + 325_000
    assert restarted.reserve(body())


def test_missing_or_invalid_usage_keeps_worst_case_charged(tmp_path):
    ledger = Ledger(tmp_path / "ledger.sqlite3")
    for result in (
        {},
        reply(prompt=True),
        reply(model="another-model"),
        reply(service_tier="priority"),
    ):
        ident = ledger.reserve(body())
        ledger.settle(ident, result)
    summary = ledger.summary()
    assert summary["charged_upper_bound_nano_usd"] == 4 * 540_960_000
    assert all(row["status"] == "unknown-charged" for row in summary["calls"])


def test_gateway_storage_policy_is_accepted_only_when_disabled(tmp_path):
    ledger = Ledger(tmp_path / "ledger.sqlite3")
    assert ledger.reserve(body(store=False))
    with pytest.raises(BudgetRefused, match="storage"):
        ledger.reserve(body(store=True))


def test_phase_ceiling_counts_prior_spending_and_does_not_reset_campaign(tmp_path):
    path = tmp_path / "ledger.sqlite3"
    ledger = Ledger(path)
    ident = ledger.reserve(body(), ceiling=600_000_000)
    ledger.unknown(ident)
    with pytest.raises(BudgetRefused):
        Ledger(path).reserve(body(), ceiling=600_000_000)
    Ledger(path).reserve(body(), ceiling=1_100_000_000)
    assert Ledger(path).summary()["charged_upper_bound_nano_usd"] == 1_081_920_000
    with pytest.raises(BudgetRefused):
        ledger.reserve(body(), ceiling=50_000_000_001)


def test_verified_cache_discount_and_invalid_counts(tmp_path):
    ledger = Ledger(tmp_path / "ledger.sqlite3")
    ident = ledger.reserve(body())
    ledger.settle(ident, reply(prompt=100, completion=20, cached=80))
    row = ledger.summary()["calls"][0]
    assert row["charged"] == 20 * 1250 + 80 * 125 + 20 * 10000
    assert row["cached_input_tokens"] == 80
    for cached in (-1, 101, True, "80"):
        ident = ledger.reserve(body())
        ledger.settle(ident, reply(cached=cached))
        assert ledger.summary()["calls"][-1]["status"] == "unknown-charged"
        assert ledger.summary()["calls"][-1]["charged"] == 540_960_000


def test_policy_upgrade_preserves_historical_charges_and_cap(tmp_path):
    path = tmp_path / "ledger.sqlite3"
    old = Ledger(path, cap=1_100_000_000, policy=LEGACY_POLICY)
    ident = old.reserve(body())
    with pytest.raises(ValueError, match="in flight"):
        enable_cache_accounting(path)
    old.settle(ident, reply(cached=80))
    assert old.summary()["calls"][0]["charged"] == 325_000
    enable_cache_accounting(path)
    current = Ledger(path, cap=1_100_000_000)
    assert current.summary()["charged_upper_bound_nano_usd"] == 325_000
    assert current.summary()["cap_nano_usd"] == 1_100_000_000
    ident = current.reserve(body())
    current.settle(ident, reply(cached=80))
    assert current.summary()["charged_upper_bound_nano_usd"] == 325_000 + 235_000
    with pytest.raises(ValueError, match="legacy"):
        enable_cache_accounting(path)
    with pytest.raises(ValueError, match="differs"):
        Ledger(path, cap=50_000_000_000)


def test_changed_cap_or_rate_cannot_reset_existing_ledger(tmp_path):
    path = tmp_path / "ledger.sqlite3"
    ledger = Ledger(path)
    ledger.reserve(body())
    with pytest.raises(ValueError, match="differs"):
        Ledger(path, cap=1_000_000_000)
    with pytest.raises(ValueError, match="differs"):
        Ledger(path, policy={**POLICY, "input_nano_usd_per_token": 1})
    with pytest.raises(ValueError, match="USD 50"):
        Ledger(tmp_path / "other.sqlite3", cap=50_000_000_001)


@pytest.mark.parametrize(
    "policy,charge", [(MINI_POLICY, 47_000), (NANO_POLICY, 30_600), (GPT5_NANO_POLICY, 9_400)]
)
def test_model_switch_preserves_unknown_charges_and_rejects_stale_proxies(tmp_path, policy, charge):
    path = tmp_path / "ledger.sqlite3"
    # Leave room for exactly one request under the destination model's rates.
    reservation = (
        policy["context_tokens"] * policy["input_nano_usd_per_token"]
        + policy["max_output_tokens"] * policy["output_nano_usd_per_token"]
    )
    cap = 540_960_000 + reservation + 1
    original = Ledger(path, cap=cap)
    ident = original.reserve(body())
    with pytest.raises(ValueError, match="in flight"):
        switch_policy(path, policy["model"], "calibration cost comparison")
    original.unknown(ident)
    before = original.summary()
    transition = switch_policy(path, policy["model"], "calibration cost comparison")
    mini = Ledger(path, cap=cap, policy=policy)
    assert mini.summary()["calls"] == before["calls"]
    assert transition["prior_charged_nano_usd"] == 540_960_000
    assert mini.summary()["cap_nano_usd"] == cap
    with pytest.raises(BudgetRefused, match="stale"):
        original.reserve(body())
    ident = mini.reserve(body(model=policy["model"]))
    with pytest.raises(BudgetRefused, match="spending cap"):
        mini.reserve(body(model=policy["model"]))
    mini.settle(ident, reply(cached=80, model=policy["model"]))
    assert mini.summary()["charged_upper_bound_nano_usd"] == 540_960_000 + charge
    switch_policy(path, POLICY["model"], "return to prior model without resetting spending")
    with pytest.raises(BudgetRefused, match="stale"):
        original.reserve(body())  # Same model again must not revive an old process.
    restored = Ledger(path, cap=cap)
    assert restored.summary()["charged_upper_bound_nano_usd"] == 540_960_000 + charge
    assert [row["generation"] for row in restored.summary()["policy_history"]] == [1, 2]
    with pytest.raises(BudgetRefused, match="spending cap"):
        restored.reserve(body())


@pytest.mark.parametrize("limit,reservation", [(4096, 21_638_400), (16384, 26_553_600)])
def test_gpt5_nano_reserves_full_context_and_keeps_unknown_billing(tmp_path, limit, reservation):
    policy = policy_for("gpt-5-nano-2025-08-07", limit)
    ledger = Ledger(tmp_path / "ledger.sqlite3", cap=reservation, policy=policy)
    request = body(model=policy["model"], max_completion_tokens=limit)
    ident = ledger.reserve(request)
    assert ledger.summary()["charged_upper_bound_nano_usd"] == reservation
    with pytest.raises(BudgetRefused, match="spending cap"):
        ledger.reserve(request)
    ledger.unknown(ident)
    restarted = Ledger(ledger.path, cap=reservation, policy=policy)
    assert restarted.summary()["charged_upper_bound_nano_usd"] == reservation
    with pytest.raises(BudgetRefused, match="spending cap"):
        restarted.reserve(request)


def test_output_allowance_transition_preserves_charges_and_reserves_larger_bound(tmp_path):
    path = tmp_path / "ledger.sqlite3"
    model = MINI_POLICY["model"]
    original = Ledger(path, cap=300_000_000, policy=MINI_POLICY)
    ident = original.reserve(body(model=model))
    with pytest.raises(ValueError, match="in flight"):
        switch_policy(path, model, "repair reasoning cutoff", 16384)
    original.unknown(ident)
    with pytest.raises(ValueError, match="differs"):
        Ledger(path, cap=300_000_000, policy=policy_for(model, 16384))
    before = original.summary()
    transition = switch_policy(path, model, "repair reasoning cutoff", 16384)
    upgraded = Ledger(path, cap=300_000_000, policy=policy_for(model, 16384))
    assert upgraded.summary()["calls"] == before["calls"]
    assert transition["prior_charged_nano_usd"] == 108_192_000
    with pytest.raises(BudgetRefused, match="stale"):
        original.reserve(body(model=model))
    request = body(model=model, max_completion_tokens=16384)
    ident = upgraded.reserve(request)
    assert upgraded.summary()["charged_upper_bound_nano_usd"] == 108_192_000 + 132_768_000
    with pytest.raises(BudgetRefused, match="spending cap"):
        upgraded.reserve(request)
    upgraded.settle(ident, reply(completion=5000, model=model))
    assert upgraded.summary()["charged_upper_bound_nano_usd"] == 108_192_000 + 10_025_000
    assert upgraded.summary()["cap_nano_usd"] == 300_000_000
    with pytest.raises(ValueError, match="supported output"):
        switch_policy(path, model, "unrecognized allowance", 32768)
    switch_policy(path, model, "restore smaller allowance", 4096)
    with pytest.raises(BudgetRefused, match="stale"):
        original.reserve(body(model=model))


def test_model_switch_refuses_unrecognized_policy_missing_reason_and_halt(tmp_path):
    path = tmp_path / "ledger.sqlite3"
    with pytest.raises(ValueError, match="existing ledger"):
        switch_policy(path, MINI_POLICY["model"], "new model")
    ledger = Ledger(path)
    for model, reason in [("alias", "new model"), (MINI_POLICY["model"], " ")]:
        with pytest.raises(ValueError, match="pinned model"):
            switch_policy(path, model, reason)
    with pytest.raises(ValueError, match="already active"):
        switch_policy(path, POLICY["model"], "same policy")
    ident = ledger.reserve(body())
    ledger.settle(ident, reply(prompt=500000))
    before = ledger.summary()
    with pytest.raises(ValueError, match="halted"):
        switch_policy(path, MINI_POLICY["model"], "must not clear halt")
    assert ledger.summary() == before


def test_model_switch_and_reservation_are_atomic(tmp_path):
    path = tmp_path / "ledger.sqlite3"
    ledger = Ledger(path)
    barrier = threading.Barrier(2)

    def reserve():
        barrier.wait()
        try:
            return ledger.reserve(body())
        except BudgetRefused:
            return None

    def change():
        barrier.wait()
        try:
            return switch_policy(path, MINI_POLICY["model"], "concurrent transition test")
        except ValueError as error:
            assert "in flight" in str(error)
            return None

    with ThreadPoolExecutor(max_workers=2) as pool:
        reservation, transition = pool.submit(reserve), pool.submit(change)
        reservation, transition = reservation.result(), transition.result()
    assert bool(reservation) != bool(transition)
    if reservation:
        assert ledger.summary()["policy_generation"] == 0
        ledger.unknown(reservation)
    else:
        assert Ledger(path, policy=MINI_POLICY).summary()["calls"] == []


def test_unexpected_usage_halts_further_calls_instead_of_hiding_overrun(tmp_path):
    ledger = Ledger(tmp_path / "ledger.sqlite3")
    ident = ledger.reserve(body())
    ledger.settle(ident, reply(prompt=500000))
    assert ledger.summary()["calls"][0]["status"] == "bound-violation"
    with pytest.raises(BudgetRefused):
        ledger.reserve(body())


@pytest.mark.parametrize(
    "change",
    [
        {"model": "gpt-5"},
        {"max_completion_tokens": 4097},
        {"max_completion_tokens": True},
        {"stream": True},
        {"service_tier": "priority"},
        {"n": 2},
        {"tools": [{"type": "web_search"}]},
        {
            "messages": [
                {
                    "role": "user",
                    "content": [{"type": "image_url", "image_url": "https://example.com"}],
                }
            ]
        },
    ],
)
def test_unbudgeted_modalities_options_or_model_aliases_are_refused(tmp_path, change):
    ledger = Ledger(tmp_path / "ledger.sqlite3")
    with pytest.raises(BudgetRefused):
        ledger.reserve(body(**change))
    assert ledger.summary()["calls"] == []


def test_http_proxy_reserves_before_forwarding_and_keeps_failed_call_charged(tmp_path, monkeypatch):
    ledger = Ledger(tmp_path / "ledger.sqlite3", cap=1_100_000_000)
    forwarded = []

    class Provider:
        def open(self, request, timeout):
            assert ledger.summary()["calls"][-1]["status"] == "reserved"
            assert request.full_url == "https://api.openai.com/v1/chat/completions"
            assert request.get_header("Authorization") == "Bearer fixture-secret"
            assert timeout == 180
            forwarded.append(json.loads(request.data))
            if len(forwarded) == 2:
                raise TimeoutError("simulated uncertain billing")
            return io.BytesIO(json.dumps(reply()).encode())

    monkeypatch.setattr("budget_guard.urllib.request.build_opener", lambda *_: Provider())
    server = http.server.ThreadingHTTPServer(
        ("127.0.0.1", 0), handler(ledger, threading.BoundedSemaphore(2))
    )
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    def call(payload, auth="Bearer fixture-secret"):
        connection = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
        try:
            connection.request(
                "POST", "/v1/chat/completions", json.dumps(payload), {"Authorization": auth}
            )
            response = connection.getresponse()
            return response.status, json.loads(response.read())
        finally:
            connection.close()

    try:
        assert call(body(), auth="")[0] == 401
        assert call(body(n=2))[0] == 402
        assert forwarded == []
        assert call(body())[0] == 200
        status, failure = call(body())
        assert status == 502 and failure["failure"] == {"kind": "timeout"}
        assert ledger.summary()["charged_upper_bound_nano_usd"] == 325_000 + 540_960_000
        assert forwarded[0]["service_tier"] == "default"
        assert "fixture-secret" not in json.dumps(ledger.summary())
        switch_policy(ledger.path, MINI_POLICY["model"], "stale HTTP proxy check")
        assert call(body())[0] == 402
        assert len(forwarded) == 2
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def test_http_failure_metadata_retains_safe_codes_but_never_provider_secrets():
    detail = {"error": {"message": "fixture-secret in echoed request", "type": "invalid_request_error", "code": "unsupported_value", "param": "parallel_tool_calls"}}
    error = urllib.error.HTTPError("https://fixture-secret.invalid", 400, "fixture-secret", {"Authorization": "fixture-secret"}, io.BytesIO(json.dumps(detail).encode()))
    value = failure_metadata(error)
    assert value == {"kind": "provider_http", "status": 400, "type": "invalid_request_error", "code": "unsupported_value", "param": "parallel_tool_calls"}
    assert "fixture-secret" not in json.dumps(value)


@pytest.mark.parametrize("payload", [b"not JSON fixture-secret", b"x" * 16385, b'{"error":{"code":"fixture-secret","type":"fixture-secret","param":"fixture-secret"}}'])
def test_untrusted_error_details_do_not_escape_the_allowlist(payload):
    error = urllib.error.HTTPError("https://provider.invalid", 403, "fixture-secret", {}, io.BytesIO(payload))
    assert failure_metadata(error) == {"kind": "provider_http", "status": 403}


@pytest.mark.parametrize("error,kind", [(TimeoutError("fixture-secret"), "timeout"), (urllib.error.URLError("fixture-secret"), "transport"), (ValueError("fixture-secret"), "response_or_accounting")])
def test_non_http_failures_never_expose_exception_text(error, kind):
    assert failure_metadata(error) == {"kind": kind}


# Qwen flash: 1,000,000 context * 30 + 4096 output * 130 nano-USD.
QWEN_RESERVATION = 30_532_480


def canonical(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def openrouter_reply(cost=None, provider="Alibaba", prompt=100, completion=20, cached=0):
    usage = {
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "prompt_tokens_details": {"cached_tokens": cached, "cache_write_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 7},
    }
    if cost is not None:
        usage["cost"] = cost
    return {"model": QWEN_FLASH_POLICY["model"], "provider": provider, "usage": usage}


def test_openai_policies_keep_their_bytes_and_direct_endpoint():
    for policy in (POLICY, MINI_POLICY, NANO_POLICY, GPT5_NANO_POLICY, LEGACY_POLICY):
        assert "endpoint" not in policy and "provider" not in policy
        assert endpoint_for(policy) == OPENAI_ENDPOINT
        assert outbound_body(policy, body()) is not None and "provider" not in outbound_body(policy, body())
    for policy in (QWEN_FLASH_POLICY, DEEPSEEK_FLASH_POLICY, MIMO_FLASH_POLICY):
        assert endpoint_for(policy) == OPENROUTER_ENDPOINT and "/" in policy["model"]
        assert policy_for(policy["model"], 16384)["provider"] == policy["provider"]


def test_openrouter_proxy_translates_the_request_and_audits_the_gateway_body(tmp_path, monkeypatch):
    policy = policy_for(QWEN_FLASH_POLICY["model"], 4096)
    ledger = Ledger(tmp_path / "ledger.sqlite3", cap=100_000_000, policy=policy)
    forwarded = []

    class Provider:
        def open(self, request, timeout):
            assert request.full_url == OPENROUTER_ENDPOINT
            assert request.get_header("Authorization") == "Bearer fixture-secret"
            assert timeout == 180
            forwarded.append(json.loads(request.data))
            return io.BytesIO(json.dumps(openrouter_reply(cost=0.000001)).encode())

    monkeypatch.setattr("budget_guard.urllib.request.build_opener", lambda *_: Provider())
    server = http.server.ThreadingHTTPServer(
        ("127.0.0.1", 0), handler(ledger, threading.BoundedSemaphore(2))
    )
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    payload = body(
        model=policy["model"],
        tools=[{"type": "function", "function": {"name": "bash", "parameters": {}}}],
        parallel_tool_calls=False,
    )
    try:
        connection = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
        connection.request(
            "POST", "/v1/chat/completions", json.dumps(payload), {"Authorization": "Bearer fixture-secret"}
        )
        response = connection.getresponse()
        status, reply_body = response.status, json.loads(response.read())
        connection.close()
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
    assert status == 200 and reply_body == openrouter_reply(cost=0.000001)
    sent = forwarded[0]
    assert sent["max_tokens"] == 4096 and "max_completion_tokens" not in sent
    assert "service_tier" not in sent and "store" not in sent
    assert sent["provider"] == {"order": ["Alibaba"], "allow_fallbacks": False}
    assert sent["usage"] == {"include": True}
    assert sent["tools"] == payload["tools"] and sent["parallel_tool_calls"] is False
    row = ledger.summary()["calls"][0]
    assert row["request_sha256"] == canonical({**payload, "service_tier": "default"})
    assert row["response_sha256"] == canonical(openrouter_reply(cost=0.000001))
    assert row["status"] == "settled-upper-bound"
    assert row["charged"] == 100 * 30 + 20 * 130 and row["provider_cost_nano_usd"] == 1_000
    assert "fixture-secret" not in json.dumps(ledger.summary())


def test_openrouter_reply_from_another_provider_keeps_reservation_and_halts(tmp_path):
    path = tmp_path / "ledger.sqlite3"
    Ledger(path)
    switch_policy(path, QWEN_FLASH_POLICY["model"], "cheaper calibration candidate")
    policy = policy_for(QWEN_FLASH_POLICY["model"], 4096)
    ledger = Ledger(path, policy=policy)
    ident = ledger.reserve(body(model=policy["model"]))
    ledger.settle(ident, openrouter_reply(cost=0.000001, provider="Fireworks"))
    row = ledger.summary()["calls"][0]
    assert row["status"] == "provider-mismatch" and row["charged"] == QWEN_RESERVATION
    assert row["input_tokens"] is None and row["output_tokens"] is None
    with pytest.raises(BudgetRefused, match="halt"):
        ledger.reserve(body(model=policy["model"]))
    with pytest.raises(ValueError, match="halted"):
        switch_policy(path, POLICY["model"], "a switch must not clear the halt")


@pytest.mark.parametrize(
    "cost,charged,recorded",
    [
        (0.00001, 10_000, 10_000),  # Provider cost above the pinned rate raises the charge.
        (0.000001, 5_600, 1_000),  # Below it, the pinned rate stays.
        (None, 5_600, None),  # Missing cost keeps rate-based accounting.
        ("0.1", 5_600, None),  # A non-numeric cost is ignored, never trusted.
    ],
)
def test_openrouter_cost_only_raises_the_pinned_charge(tmp_path, cost, charged, recorded):
    policy = policy_for(QWEN_FLASH_POLICY["model"], 4096)
    ledger = Ledger(tmp_path / "ledger.sqlite3", cap=100_000_000, policy=policy)
    ident = ledger.reserve(body(model=policy["model"]))
    ledger.settle(ident, openrouter_reply(cost=cost))
    row = ledger.summary()["calls"][0]
    assert (row["status"], row["charged"], row["provider_cost_nano_usd"]) == (
        "settled-upper-bound",
        charged,
        recorded,
    )
    assert row["cached_input_tokens"] == 0


def test_openrouter_cost_above_the_reservation_halts(tmp_path):
    policy = policy_for(QWEN_FLASH_POLICY["model"], 4096)
    ledger = Ledger(tmp_path / "ledger.sqlite3", cap=100_000_000, policy=policy)
    ident = ledger.reserve(body(model=policy["model"]))
    ledger.settle(ident, openrouter_reply(cost=0.05))
    row = ledger.summary()["calls"][0]
    assert row["status"] == "bound-violation" and row["charged"] == 50_000_000
    with pytest.raises(BudgetRefused, match="halt"):
        ledger.reserve(body(model=policy["model"]))


def test_openrouter_numeric_error_code_is_kept_without_its_message():
    detail = {"error": {"message": "No endpoints found fixture-secret", "code": 404, "metadata": {"routing_funnel": ["fixture-secret"]}}}
    error = urllib.error.HTTPError(OPENROUTER_ENDPOINT, 404, "fixture-secret", {}, io.BytesIO(json.dumps(detail).encode()))
    value = failure_metadata(error)
    assert value == {"kind": "provider_http", "status": 404, "provider_code": 404}
    assert "fixture-secret" not in json.dumps(value)
