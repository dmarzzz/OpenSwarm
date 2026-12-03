import pytest

from openswarm.agents import GUEST_PLACEHOLDER, nanocodex_episode, world_prompt


def test_guest_recipe_contains_only_edge_endpoints_and_explicit_no_secret_auth():
    episode = nanocodex_episode("172.30.0.1", 8000, "trade carefully")
    assert episode.argv[:3] == ("/usr/local/bin/nanocodex", "run", "trade carefully")
    assert episode.argv[episode.argv.index("--api-key") + 1] == GUEST_PLACEHOLDER
    assert episode.argv[episode.argv.index("--mcp") + 1] == "world=http://172.30.0.1:8000/mcp"
    assert episode.argv[episode.argv.index("--mcp-defaults") + 1] == "false"
    assert not any("KEY" in name or "TOKEN" in name for name, _ in episode.environment)
    assert episode.timeout_seconds == 60
    assert episode.output_bytes == 1 << 20


@pytest.mark.parametrize("address", ["example.com", "127.0.0.1", "169.254.169.254", "8.8.8.8",
                                      "172.30.0.1;id", "::1"])
def test_invalid_edge_cannot_become_a_shell_command_or_external_route(address):
    with pytest.raises(ValueError):
        nanocodex_episode(address, 8000, "prompt")


@pytest.mark.parametrize("overrides", [{"timeout_seconds": 0}, {"timeout_seconds": 901},
                                        {"output_bytes": 2 << 20}, {"model": "--anything"}])
def test_unbounded_or_malformed_launches_are_refused(overrides):
    with pytest.raises(ValueError):
        nanocodex_episode("172.30.0.1", 8000, "prompt", **overrides)


def test_world_context_is_bounded_and_preserves_observed_data():
    prompt = world_prompt({"task": "market"}, {"messages": ["quoted world message"]})
    assert '"quoted world message"' in prompt
    assert "/work/notes.md" in prompt
    with pytest.raises(ValueError):
        world_prompt({}, {"message": "x" * 25000})
