import dataclasses
import hashlib
import io
import json
import tarfile
from unittest.mock import Mock
from types import SimpleNamespace

import pytest

from openswarm.adapter_episode import capsule_adapter, diagnostic_episode
from openswarm.adapters import CODEX
from openswarm.sandbox.build_adapter_image import copy_ingredient, extract_archive, verify_archive
from openswarm.sandbox.runtime import GuestRuntime
from openswarm.sandbox.firecracker import SandboxError


@pytest.mark.parametrize("kind", ["codex", "pi"])
@pytest.mark.parametrize("prompt", ["inspect the world", "@/etc/passwd", "--help", 'quotes " and é' * 500])
def test_guest_capsule_stays_bounded_and_does_not_inherit_credentials(kind, prompt, monkeypatch):
    monkeypatch.setenv("OPENAI_API_KEY", "must-never-enter-guest")
    recipe = diagnostic_episode(kind, "172.30.0.1", 8080, prompt)
    assert recipe.argv[:2] == ("/usr/bin/python3", "/opt/openswarm/adapter_bootstrap.py")
    assert not recipe.environment and len(recipe.argv) <= 64
    payload = json.loads("".join(recipe.argv[2:]))
    assert payload["adapter"] == kind and "must-never-enter-guest" not in repr(payload)
    assert payload["argv"][-1] == ("Shared-world episode context:\n" if kind == "pi" else "") + prompt
    args, env = GuestRuntime._launch_tokens(recipe.argv, {}, recipe.timeout_seconds, recipe.output_bytes)
    assert len(args) + len(env) < 131000


def test_messages_adapter_cannot_get_a_responses_episode():
    with pytest.raises(ValueError, match="Messages is unsupported"):
        diagnostic_episode("claude", "172.30.0.1", 8080, "inspect")


def test_pi_capsule_overrides_upstream_reasoning_summary_without_relaxing_edge():
    recipe = diagnostic_episode("pi", "172.30.0.1", 8080, "inspect")
    capsule = json.loads("".join(recipe.argv[2:]))
    config = json.loads(next(item["content"] for item in capsule["files"] if item["path"].endswith("models.json")))
    controls = config["providers"]["openswarm"]["models"][0]["samplingParams"]
    assert controls == {"reasoning": {"effort": "low"}, "parallel_tool_calls": False, "text": {"verbosity": "low"}}


def test_codex_custom_edge_catalog_selects_direct_tools_without_sidecar():
    recipe = diagnostic_episode("codex", "172.30.0.1", 8080, "inspect")
    capsule = json.loads("".join(recipe.argv[2:]))
    assert len(capsule["files"]) == 1 and capsule["files"][0]["path"] == "/work/.codex/models.json"
    model = json.loads(capsule["files"][0]["content"])["models"][0]
    assert model["slug"] == "gpt-6-luna" and model["tool_mode"] == "direct"
    assert model["use_responses_lite"] is True and model["context_window"] == 32768
    assert model["input_modalities"] == ["text"]
    assert "independent participant" in model["model_messages"]["instructions_template"]


def test_json_expansion_cannot_overflow_control_frame():
    with pytest.raises(ValueError, match="control frame"):
        diagnostic_episode("codex", "172.30.0.1", 8080, "\x01" * 24000)


def archive(path, entries):
    with tarfile.open(path, "w:gz") as output:
        for name, content, mode in entries:
            item = tarfile.TarInfo(name)
            item.mode = mode
            if content is None:
                item.type, item.linkname = tarfile.SYMTYPE, "/etc/passwd"
                output.addfile(item)
            else:
                item.size = len(content)
                output.addfile(item, io.BytesIO(content))


def test_archive_integrity_is_checked_before_extraction(tmp_path):
    path = tmp_path / "vendor.tar.gz"
    archive(path, [("binary", b"hello", 0o7777)])
    pin = dataclasses.replace(CODEX, archive_integrity="sha256:" + hashlib.sha256(path.read_bytes()).hexdigest())
    verify_archive(path, pin)
    extract_archive(path, tmp_path / "good")
    assert (tmp_path / "good/binary").read_bytes() == b"hello"
    assert (tmp_path / "good/binary").stat().st_mode & 0o7777 == 0o555
    path.write_bytes(path.read_bytes() + b"changed")
    with pytest.raises(ValueError, match="distribution pin"):
        verify_archive(path, pin)


@pytest.mark.parametrize("entries", [
    [("../escaped", b"bad", 0o644)], [("/absolute", b"bad", 0o644)],
    [("link", None, 0o777)], [("same", b"a", 0o444), ("same", b"b", 0o444)],
])
def test_vendor_extraction_rejects_unsafe_entries(tmp_path, entries):
    path = tmp_path / "bad.tar.gz"
    archive(path, entries)
    with pytest.raises(ValueError, match="unsafe"):
        extract_archive(path, tmp_path / "unpublished")
    assert not (tmp_path / "escaped").exists()


def test_archive_symlink_or_writable_file_never_is_trusted(tmp_path):
    target = tmp_path / "target"
    target.write_bytes(b"archive")
    link = tmp_path / "link"
    link.symlink_to(target)
    with pytest.raises(ValueError, match="trusted regular"):
        verify_archive(link, CODEX)
    target.chmod(0o666)
    with pytest.raises(ValueError, match="trusted regular"):
        verify_archive(target, CODEX)


@pytest.mark.parametrize("link_kind", ["file", "directory", "hardlink"])
def test_image_copy_never_follows_extracted_destination_links(tmp_path, link_kind):
    source, outside, root = tmp_path / "ingredient", tmp_path / "outside", tmp_path / "image"
    source.write_bytes(b"new bytes")
    outside.mkdir()
    sentinel = outside / "sentinel"
    sentinel.write_bytes(b"must remain")
    root.mkdir()
    target = root / "target"
    if link_kind == "directory":
        target.symlink_to(outside, target_is_directory=True)
        target /= "sentinel"
    elif link_kind == "file":
        target.symlink_to(sentinel)
    else:
        target.hardlink_to(sentinel)
    with pytest.raises(ValueError, match="image destination"):
        copy_ingredient(source, target, root)
    assert sentinel.read_bytes() == b"must remain"


def test_image_copy_accepts_only_owned_regular_destination(tmp_path):
    source, root = tmp_path / "ingredient", tmp_path / "image"
    source.write_bytes(b"pinned executable")
    root.mkdir()
    target = root / "usr/local/bin/cli"
    copy_ingredient(source, target, root, executable=True)
    assert target.read_bytes() == source.read_bytes()
    assert target.stat().st_mode & 0o777 == 0o555


def test_guest_config_staging_never_runs_as_host_uid(monkeypatch):
    from openswarm.sandbox import adapter_bootstrap
    monkeypatch.setattr(adapter_bootstrap.os, "getuid", lambda: 0)
    with pytest.raises(RuntimeError, match="guest agent UID"):
        adapter_bootstrap.main()


def test_unadmitted_binaries_are_not_production_runtime_launchers():
    for path in ("/usr/local/bin/codex", "/usr/local/bin/claude", "/opt/openswarm/agents/pi/pi"):
        with pytest.raises(SandboxError, match="executable"):
            GuestRuntime._launch_tokens((path, "--version"), {}, 5, 65536)


def test_adapter_diagnostic_requires_own_receipts_and_explicit_entrypoint():
    runtime = GuestRuntime(None, SimpleNamespace())
    runtime._verify_episode_admission = Mock()
    runtime._start = Mock()
    episode = diagnostic_episode("codex", "172.30.0.1", 8080, "hello")
    kwargs = {"deadline_s": 5, "output_limit_bytes": 65536}
    assert capsule_adapter(episode.argv) == "codex"
    with pytest.raises(SandboxError, match="explicit diagnostic"):
        runtime.start_episode(episode.argv, {}, **kwargs)
    runtime._verified_recipes = {"nanocodex-version", "nanocodex-help", "pi-version", "pi-help"}
    with pytest.raises(SandboxError, match="own observed"):
        runtime.start_adapter_diagnostic(episode.argv, {}, **kwargs)
    runtime._start.assert_not_called()
    runtime._verified_recipes |= {"codex-version", "codex-help"}
    runtime.start_adapter_diagnostic(episode.argv, {}, **kwargs)
    runtime._verify_episode_admission.assert_called_once()
    runtime._start.assert_called_once()
    body = json.loads("".join(episode.argv[2:]))
    body["adapter"] = "pi"
    with pytest.raises(ValueError, match="exact Responses"):
        capsule_adapter((*episode.argv[:2], json.dumps(body)))


async def test_mock_uses_native_function_sse_and_never_hides_policy_rejection():
    from openswarm.models.service import _ResponseUsage
    from openswarm.sandbox.adapter_smoke import AdapterMock
    mock = AdapterMock()
    body = {"model": "gpt-6-luna", "input": "test", "stream": True,
            "tools": [{"type": "function", "name": "mcp__world__world_" + name,
                       "parameters": {"type": "object"}} for name in ("view", "act")]}
    for step in range(3):
        response = await mock.responses("box/a", body)
        raw = b"".join([part async for part in response])
        usage = _ResponseUsage(True)
        events = usage.feed(raw)
        assert events[-1].startswith(b"event: response.completed\n")
        terminal = usage.finish()
        assert terminal["usage"]["total_tokens"] == 14
        item = terminal["output"][0]
        if step == 1:
            assert item["name"] == "mcp__world__world_act"
            assert json.loads(item["arguments"]) == {"action": {"a": "order", "price": 30}}
        assert mock.calls[-1]["default_policy_accepted"]
    with pytest.raises(ValueError, match="at most three"):
        await mock.responses("box/a", body)
    assert mock.request_count == 4 and len(mock.calls) == 3
    denied = AdapterMock()
    await denied.responses("box/a", {**body, "parallel_tool_calls": True})
    assert not denied.calls[0]["default_policy_accepted"]


async def test_mock_handles_codex_inline_namespaced_tools_and_retains_wire():
    from openswarm.sandbox.adapter_smoke import AdapterMock
    mock = AdapterMock()
    response = await mock.responses("box/a", {"model": "gpt-6-luna", "stream": True,
        "input": [{"type": "additional_tools", "role": "developer", "tools": [
            {"type": "namespace", "name": "mcp__world", "tools": [
                {"type": "function", "name": "world_view", "parameters": {"type": "object"}}]}]}]})
    raw = b"".join([part async for part in response])
    call = mock.calls[0]
    assert call["response"]["output"][0]["namespace"] == "mcp__world"
    assert call["default_policy_accepted"] and call["wire"].encode() == raw
    assert call["wire_sha256"] == hashlib.sha256(raw).hexdigest()


async def test_fault_discards_real_tcp_reply_only_after_action_handler_returns():
    import aiohttp
    from aiohttp import web
    from openswarm.sandbox.adapter_smoke import capture_mcp
    events, committed, model_events = [], [], []
    app = web.Application(middlewares=[capture_mcp(events, drop_action_reply=True, model_events=model_events)])
    async def action(request):
        committed.append(await request.json())
        return web.json_response({"ok": True})
    app.router.add_post("/mcp", action)
    async def denied(request):
        return web.json_response({"error": "upstream limited"}, status=429)
    app.router.add_post("/v1/responses", denied)
    runner = web.AppRunner(app)
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", 0)
    await site.start()
    try:
        port = site._server.sockets[0].getsockname()[1]
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=1)) as session:
            async with session.post(f"http://127.0.0.1:{port}/v1/responses", json={}) as response:
                assert response.status == 429
            assert model_events[0]["status"] == 429 and not model_events[0]["truncated"]
            assert json.loads(model_events[0]["body"]) == {"error": "upstream limited"}
            with pytest.raises(aiohttp.ServerDisconnectedError):
                await session.post(f"http://127.0.0.1:{port}/mcp", json={
                    "method": "tools/call", "params": {"name": "world_act"}})
        assert len(committed) == len(events) == 1
        assert events[0]["reply_discarded"] and events[0]["status"] == 200
    finally:
        await runner.cleanup()
