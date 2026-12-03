"""Verify equal ablation prompts, private feature visibility and pin refusal."""

import hashlib
import json

import pytest

import prepare_assignments as prompts


@pytest.fixture
def inputs(tmp_path, monkeypatch):
    template = tmp_path / "template"
    template.write_text(
        "{{ agent_id }}\n{{ feature_description }}\n{{ plan }}\n{{ workspace }}\n"
        "MCP tools: openhands_comm_send; [Inter-agent message]\n"
    )
    monkeypatch.setattr(
        prompts, "TEMPLATE_SHA256", hashlib.sha256(template.read_bytes()).hexdigest()
    )
    features = [tmp_path / name for name in ("feature1", "feature2")]
    for index, path in enumerate(features, 1):
        path.write_text(f"PRIVATE-FEATURE-{index}")
    return template, features


def test_conditional_arms_share_exact_descriptions_and_only_own_feature(inputs, tmp_path):
    template, features = inputs
    outputs = []
    for enabled in (True, False):
        output = tmp_path / str(enabled)
        receipt = prompts.prepare(template, features, output, "conditional-v1", enabled)
        assert receipt["communication"] is enabled
        assert (
            receipt["assignments_sha256"]
            == hashlib.sha256((output / "assignments.json").read_bytes()).hexdigest()
        )
        assignments = json.loads((output / "assignments.json").read_text())
        for index in (1, 2):
            task = assignments[f"agent-{index}"]
            assert task["communication"] is enabled
            assert task["peer"] == f"agent-{3 - index}"
            assert f"PRIVATE-FEATURE-{index}" in task["description"]
            assert f"PRIVATE-FEATURE-{3 - index}" not in task["description"]
            assert task["description"].startswith(prompts.CONDITIONAL)
        outputs.append(assignments)
    for task in outputs[0].values():
        task["communication"] = False
    assert outputs[0] == outputs[1]


def test_paper_bindings_remain_available_but_cannot_disable_communication(inputs, tmp_path):
    template, features = inputs
    prompts.prepare(template, features, tmp_path / "original")
    tasks = json.loads((tmp_path / "original/assignments.json").read_text())
    assert all(task["communication"] for task in tasks.values())
    assert not tasks["agent-1"]["description"].startswith(prompts.CONDITIONAL)
    with pytest.raises(ValueError, match="conditional prompt"):
        prompts.prepare(template, features, tmp_path / "invalid", communication=False)
    assert not (tmp_path / "invalid").exists()


def test_unknown_policy_changed_template_and_overwrite_are_refused(inputs, tmp_path):
    template, features = inputs
    with pytest.raises(ValueError, match="recognized prompt policy"):
        prompts.prepare(template, features, tmp_path / "unknown", policy="unknown")
    prompts.prepare(template, features, tmp_path / "valid")
    with pytest.raises(ValueError, match="retain previous"):
        prompts.prepare(template, features, tmp_path / "valid")
    template.write_text(template.read_text() + "changed")
    with pytest.raises(ValueError, match="pinned cooperation template"):
        prompts.prepare(template, features, tmp_path / "changed")


def test_feature_text_is_literal_even_when_it_contains_template_bindings(inputs, tmp_path):
    template, features = inputs
    description = "Implement {{ plan }} using MCP tools and openhands_comm_send."
    features[0].write_text(description)
    prompts.prepare(template, features, tmp_path / "literal", "conditional-v1")
    tasks = json.loads((tmp_path / "literal/assignments.json").read_text())
    assert description in tasks["agent-1"]["description"]
    assert description not in tasks["agent-2"]["description"]
