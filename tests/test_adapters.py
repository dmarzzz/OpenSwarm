"""Adapter contracts are recipes, not claims of guest or gateway admission."""

import dataclasses
import json
import tomllib

import pytest

from openswarm.adapters import CLAUDE, CODEX, PI, claude_recipe, codex_recipe, pi_recipe
from openswarm.agents import GUEST_PLACEHOLDER, Episode


def recipe(kind, **kwargs):
    options = {"edge_address": "172.30.0.1", "edge_port": 8080, "prompt": "inspect the world"}
    if kind == "claude":
        options["model"] = "claude-sonnet-5"
    options.update(kwargs)
    return {"codex": codex_recipe, "claude": claude_recipe, "pi": pi_recipe}[kind](**options)


@pytest.mark.parametrize("kind", ["codex", "claude", "pi"])
def test_recipe_cannot_be_mistaken_for_admitted_episode(kind, monkeypatch):
    monkeypatch.setenv("OPENAI_API_KEY", "host-secret-that-must-not-be-copied")
    monkeypatch.setenv("ANTHROPIC_AUTH_TOKEN", "another-host-secret")
    monkeypatch.setenv("HTTPS_PROXY", "http://host-proxy:9000")
    result = recipe(kind)
    assert not result.guest_admitted
    assert not isinstance(result, Episode)
    assert not hasattr(result, "argv")
    assert not hasattr(result, "environment")
    assert result.blockers
    assert result.cwd == "/work"
    assert result.timeout_seconds == 60 and result.output_bytes == 1 << 20
    encoded = json.dumps(dataclasses.asdict(result))
    assert "host-secret" not in encoded and "host-proxy" not in encoded
    assert "HTTPS_PROXY" not in dict(result.guest_environment)
    assert result == recipe(kind)


@pytest.mark.parametrize("kind", ["codex", "claude", "pi"])
@pytest.mark.parametrize("address", ["127.0.0.1", "1.1.1.1", "169.254.169.254", "::1",
                                    "edge.internal", "http://172.30.0.1", "172.30.0.1/path",
                                    "user@172.30.0.1", 1234])
def test_edge_address_requires_literal_private_guest_network(kind, address):
    with pytest.raises(ValueError, match="private IPv4"):
        recipe(kind, edge_address=address)


@pytest.mark.parametrize("kind", ["codex", "claude", "pi"])
@pytest.mark.parametrize("changes", [{"edge_port": True}, {"edge_port": 0}, {"edge_port": 65536},
                                      {"timeout_seconds": True}, {"timeout_seconds": 901},
                                      {"output_bytes": 1 << 21}, {"output_bytes": 0},
                                      {"prompt": ""}, {"prompt": "a\0b"},
                                      {"prompt": "é" * 12001},
                                      {"model": "gpt-foo\nnew-config=true"}])
def test_contract_bounds_fail_before_launch(kind, changes):
    with pytest.raises(ValueError):
        recipe(kind, **changes)


@pytest.mark.parametrize("kind", ["codex", "claude", "pi"])
@pytest.mark.parametrize("prompt", ["--help", "@/etc/passwd", "$(cat /etc/passwd); `whoami`\nhello"])
def test_prompt_is_a_single_literal_argument(kind, prompt):
    result = recipe(kind, prompt=prompt)
    assert result.command[-2] == "--"
    assert result.command[-1] == ("Shared-world episode context:\n" if kind == "pi" else "") + prompt
    assert result.command[0] not in ("sh", "bash", "/bin/sh")


def test_codex_config_is_toml_and_separates_mcp_from_dummy_model_auth():
    result = recipe("codex")
    args = result.command
    config = tomllib.loads("\n".join(args[i + 1] for i, value in enumerate(args) if value == "-c"))
    provider = config["model_providers"]["openswarm"]
    assert provider["base_url"] == "http://172.30.0.1:8080/v1"
    assert provider["wire_api"] == "responses"
    assert provider["request_max_retries"] == provider["stream_max_retries"] == 0
    assert provider["requires_openai_auth"] is False
    assert provider["supports_websockets"] is False
    assert dict(result.guest_environment)[provider["env_key"]] == GUEST_PLACEHOLDER
    mcp = config["mcp_servers"]["world"]
    assert mcp["url"] == "http://172.30.0.1:8080/mcp"
    assert mcp["required"] and not mcp["supports_parallel_tool_calls"]
    assert "world_act" in mcp["enabled_tools"]
    assert "bearer_token_env_var" not in mcp and "http_headers" not in mcp
    assert not config["features"]["enable_request_compression"]
    assert "--ignore-user-config" in args and "--ephemeral" in args
    assert result.pin == CODEX


def test_claude_messages_is_explicitly_blocked_and_does_not_double_v1():
    result = recipe("claude")
    env = dict(result.guest_environment)
    assert env["ANTHROPIC_BASE_URL"] == "http://172.30.0.1:8080"
    assert env["ANTHROPIC_AUTH_TOKEN"] == GUEST_PLACEHOLDER
    args = result.command
    config = json.loads(args[args.index("--mcp-config") + 1])
    assert config == {"mcpServers": {"world": {"type": "http", "url": "http://172.30.0.1:8080/mcp"}}}
    assert result.capabilities.model_protocol == "anthropic-messages"
    assert "/v1/messages" in result.capabilities.model_paths
    assert any("no Anthropic" in blocker for blocker in result.blockers)
    assert "--strict-mcp-config" in args
    assert args[args.index("--setting-sources") + 1] == ""
    assert result.pin == CLAUDE
    with pytest.raises(ValueError, match="model identifier"):
        recipe("claude", model="gpt-6-luna")


def test_pi_stages_only_named_configs_and_explicit_builtin_mcp():
    result = recipe("pi")
    files = {config.path.rsplit("/", 1)[-1]: json.loads(config.content)
             for config in result.config_files}
    assert set(files) == {"models.json", "settings.json", "mcp.json"}
    assert all(config.path.startswith("/work/.pi/agent/") and config.mode == 0o600
               for config in result.config_files)
    model = files["models.json"]["providers"]["openswarm"]
    assert model["apiKey"] == GUEST_PLACEHOLDER
    assert model["api"] == "openai-responses"
    assert model["baseUrl"] == "http://172.30.0.1:8080/v1"
    settings = files["settings.json"]
    assert settings["transport"] == "sse" and not settings["retry"]["enabled"]
    assert settings["retry"]["provider"]["maxRetries"] == 0
    assert settings["cacheWarming"] == "off" and not settings["enableAnalytics"]
    assert files["mcp.json"]["mcpServers"]["world"]["exposure"] == "direct"
    assert result.command[result.command.index("--extension") + 1] == "builtin:mcp"
    assert "--no-extensions" in result.command and "--no-approve" in result.command
    assert dict(result.guest_environment)["PI_PACKAGE_DIR"] == "/opt/openswarm/agents/pi"
    assert any("reconnect behavior" in blocker for blocker in result.blockers)
    assert result.pin == PI
