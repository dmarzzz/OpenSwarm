"""Campaign runner invariants: manifest gates, frozen order, spec rendering and summary math."""

import json
import tomllib

import pytest

import campaign
from campaign import ARMS, CampaignError, frozen_order, load_manifest, render_spec, summarize


@pytest.fixture
def workspace(tmp_path):
    binary = tmp_path / "openswarm"
    binary.write_bytes(b"fixture binary")
    key = tmp_path / "provider.key"
    key.write_text("sk-fixture")
    receipt = tmp_path / "admission.json"
    task = {"repo": "pallets_jinja_task", "task": 1465, "features": [3, 9], "base": "a" * 40}
    receipt.write_text(json.dumps({"passed": True, "task": task, "image": "docker.io/x@sha256:" + "b" * 64}))
    tar = tmp_path / "solo.oci.tar"
    tar.write_bytes(b"tar")
    return {"binary": binary, "key": key, "receipt": receipt, "tar": tar, "task": task}


def manifest(workspace, **overrides):
    task = workspace["task"]
    value = {
        "schema": "cooperbench-campaign/1",
        "campaign": "unit",
        "model": "deepseek/deepseek-v4.1-flash",
        "max_output_tokens": 16384,
        "ceiling_cents": 500,
        "key_file": str(workspace["key"]),
        "binary": str(workspace["binary"]),
        "arms": ["solo100", "comm", "no-comm", "solo200"],
        "repeats": 2,
        "seed": 7,
        "cases": [
            {
                **task,
                "index": 33,
                "profile": "python311",
                "admission_receipt": str(workspace["receipt"]),
                "images": {
                    "solo": {"kind": "oci-tar", "tag": "t-solo:1", "path": str(workspace["tar"]),
                             "manifest_digest": "sha256:" + "1" * 64, "index_digest": "sha256:" + "2" * 64},
                    "comm": {"kind": "build", "tag": "t-comm:1", "output": "/tmp/out-comm",
                             "args": ["python", "build_image.py", "--tag", "t-comm:1", "--output", "/tmp/out-comm"]},
                    "no-comm": {"kind": "build", "tag": "t-nc:1", "output": "/tmp/out-nc",
                                "args": ["python", "build_image.py", "--tag", "t-nc:1", "--output", "/tmp/out-nc"]},
                },
            },
            {
                **task, "task": 1621, "index": 35, "profile": "python311",
                "admission_receipt": str(workspace["receipt35"]) if "receipt35" in workspace else str(workspace["receipt"]),
                "images": {
                    "solo": {"kind": "oci-tar", "tag": "u-solo:1", "path": str(workspace["tar"]),
                             "manifest_digest": "sha256:" + "3" * 64, "index_digest": "sha256:" + "4" * 64},
                    "comm": {"kind": "build", "tag": "u-comm:1", "output": "/tmp/u-comm",
                             "args": ["python", "build_image.py", "--tag", "u-comm:1", "--output", "/tmp/u-comm"]},
                    "no-comm": {"kind": "build", "tag": "u-nc:1", "output": "/tmp/u-nc",
                                "args": ["python", "build_image.py", "--tag", "u-nc:1", "--output", "/tmp/u-nc"]},
                },
            },
        ],
    }
    value.update(overrides)
    return value


def write_manifest(tmp_path, value):
    path = tmp_path / "campaign.json"
    path.write_text(json.dumps(value))
    return path


def test_manifest_defaults_and_ports(tmp_path, workspace):
    value = manifest(workspace)
    value["cases"][1]["task"] = 1465  # second case must match the same admission receipt
    loaded = load_manifest(write_manifest(tmp_path, value))
    assert loaded["duration_s"] == 1800 and loaded["cpus"] == 1 and loaded["memory_mib"] == 8192
    assert len({loaded["guard_port"], loaded["archive_port"], loaded["fixture_port"]}) == 3
    assert loaded["archive_token"]


@pytest.mark.parametrize(
    "change, message",
    [
        ({"arms": ["solo100", "solo100"]}, "arms"),
        ({"arms": ["pairs"]}, "arms"),
        ({"repeats": 0}, "repeats"),
        ({"max_output_tokens": 1000}, "max_output_tokens"),
        ({"ceiling_cents": 6000}, "ceiling_cents"),
        ({"campaign": "Too_Long_Campaign_Name"}, "campaign"),
        ({"model": "has space"}, "model"),
        ({"key_file": "/nonexistent/key"}, "key_file"),
        ({"guard_port": 64352}, "ports"),
        ({"fixture": "jinja"}, "fixture"),
    ],
)
def test_manifest_refuses_invalid_fields(tmp_path, workspace, change, message):
    value = manifest(workspace, **change)
    value["cases"][1]["task"] = 1465
    with pytest.raises(CampaignError, match=message):
        load_manifest(write_manifest(tmp_path, value))


def test_manifest_refuses_admission_mismatch_and_missing_images(tmp_path, workspace):
    value = manifest(workspace)
    with pytest.raises(CampaignError, match="admission"):
        load_manifest(write_manifest(tmp_path, value))  # case 35 names task 1621, receipt admits 1465
    value["cases"][1]["task"] = 1465
    del value["cases"][0]["images"]["comm"]
    with pytest.raises(CampaignError, match="images must cover"):
        load_manifest(write_manifest(tmp_path, value))
    value = manifest(workspace)
    value["cases"][1]["task"] = 1465
    value["cases"][0]["images"]["comm"]["args"][3] = "other:1"
    with pytest.raises(CampaignError, match="same tag"):
        load_manifest(write_manifest(tmp_path, value))


def test_frozen_order_is_a_function_of_the_seed(tmp_path, workspace):
    value = manifest(workspace)
    value["cases"][1]["task"] = 1465
    loaded = load_manifest(write_manifest(tmp_path, value))
    first = frozen_order(loaded)
    second = frozen_order(load_manifest(write_manifest(tmp_path, value)))
    assert first == second
    assert len(first) == 2 * 4 * 2 and [e["order"] for e in first] == list(range(16))
    blocks = {(e["index"], e["repeat"]) for e in first}
    assert blocks == {(33, 1), (33, 2), (35, 1), (35, 2)}
    for block in blocks:
        assert sorted(e["arm"] for e in first if (e["index"], e["repeat"]) == block) == sorted(ARMS)
    value["seed"] = 8
    assert frozen_order(load_manifest(write_manifest(tmp_path, value))) != first


@pytest.mark.parametrize("arm", sorted(ARMS))
def test_spec_rendering_follows_the_arm(tmp_path, workspace, arm):
    value = manifest(workspace)
    value["cases"][1]["task"] = 1465
    loaded = load_manifest(write_manifest(tmp_path, value))
    case = loaded["cases"][0]
    execution = {"order": 3, "index": 33, "arm": arm, "repeat": 1}
    spec = tomllib.loads(render_spec(loaded, case, execution))
    expected = ARMS[arm]
    assert spec["agents"]["count"] == expected["agents"]
    assert spec["world"]["channels"]["topology"] == expected["topology"]
    assert spec["sandbox"]["image"] == case["images"][expected["image"]]["tag"]
    assert spec["sandbox"]["cpus"] == expected["scale"] and spec["sandbox"]["memory_mib"] == 8192 * expected["scale"]
    command = spec["agents"]["command"]
    assert command[command.index("--max-actions") + 1] == str(expected["actions"])
    assert "--reasoning-effort" not in command
    assert spec["gateway"]["upstream"] == f"http://127.0.0.1:{loaded['guard_port']}"
    assert spec["gateway"]["models"] == [loaded["model"]] and spec["agents"]["model"] == loaded["model"]
    assert spec["archive"]["url"] == f"http://127.0.0.1:{loaded['archive_port']}/v1"
    assert spec["name"] == f"cb-unit-003-33-{arm}"


def test_spec_carries_an_explicit_reasoning_effort_only_when_frozen(tmp_path, workspace):
    value = manifest(workspace, reasoning_effort="low")
    value["cases"][1]["task"] = 1465
    loaded = load_manifest(write_manifest(tmp_path, value))
    spec = tomllib.loads(render_spec(loaded, loaded["cases"][0], {"order": 0, "index": 33, "arm": "solo100", "repeat": 1}))
    command = spec["agents"]["command"]
    assert command[command.index("--reasoning-effort") + 1] == "low"


def row(index, repeat, arm, joint, conflict=None, applied=True, cost=1000, messages=0):
    pair = ARMS[arm]["agents"] == 2
    return {
        "case_index": index, "repeat": repeat, "arm": arm, "repository": "r", "task": index,
        "joint_correct": joint, "feature_1_correct": joint, "feature_2_correct": False,
        "raw_merge_conflict": conflict if pair else None,
        "strict_clean_merge_joint": (joint and not conflict) if pair else None,
        "patch_1_application": "applied" if applied else "failed",
        "patch_2_application": ("applied" if applied else "failed") if pair else None,
        "messages_sent": messages, "model_calls": 10, "charge_nano_usd": cost, "provider_cost_nano_usd": cost // 2,
    }


def test_summary_counts_and_paired_differences_over_complete_blocks():
    rows = [
        row(1, 1, "solo100", True), row(1, 1, "comm", False, conflict=True, messages=3), row(1, 1, "no-comm", False, conflict=True),
        row(2, 1, "solo100", True), row(2, 1, "comm", True, conflict=False, messages=1), row(2, 1, "no-comm", False, conflict=True),
        row(3, 1, "solo100", False), row(3, 1, "comm", False, conflict=False),  # block 3 lacks no-comm
    ]
    summary = summarize(rows, ["solo100", "comm", "no-comm"])
    assert summary["arms"]["solo100"]["joint_correct"] == 2 and summary["arms"]["solo100"]["runs"] == 3
    assert summary["arms"]["comm"]["raw_merge_conflicts"] == 1 and summary["arms"]["comm"]["messages_sent"] == 4
    assert summary["arms"]["no-comm"]["raw_merge_conflicts"] == 2 and summary["arms"]["no-comm"]["strict_clean_merge_joint"] == 0
    assert summary["arms"]["comm"]["strict_clean_merge_joint"] == 1
    assert summary["complete_blocks"] == 2
    assert summary["incomplete_blocks"] == [{"case_index": 3, "repeat": 1, "present": ["comm", "solo100"], "missing": ["no-comm"]}]
    contrasts = {c["contrast"]: c for c in summary["paired_contrasts"]}
    assert contrasts["solo100 - comm"]["blocks"] == 2
    assert contrasts["solo100 - comm"]["joint_difference_points"] == 50.0
    assert contrasts["solo100 - comm"]["discordant_blocks"] == 1
    assert contrasts["comm - no-comm"]["joint_difference_points"] == 50.0
    assert contrasts["comm - no-comm"]["conflict_difference_points"] == -50.0
    assert "solo200 - solo100" not in contrasts
    assert summary["arms"]["solo100"]["mean_charge_nano_usd"] == 1000


def test_guard_concurrency_limit_refuses_more_than_two_calls_in_flight():
    pending = [{"arm": "comm"}, {"arm": "solo100"}]
    campaign.guard_concurrency_limit({"fixture": None}, pending, 1)
    campaign.guard_concurrency_limit({"fixture": "jinja", "model": "cooperbench-fixture"}, pending, 4)
    with pytest.raises(CampaignError, match="admits 2"):
        campaign.guard_concurrency_limit({"fixture": None}, pending, 2)
    campaign.guard_concurrency_limit({"fixture": None}, [{"arm": "solo100"}], 2)
    with pytest.raises(CampaignError, match="at least 1"):
        campaign.guard_concurrency_limit({"fixture": None}, pending, 0)


def test_fixture_assignments_mark_each_agent(tmp_path):
    source = tmp_path / "assignments.json"
    source.write_text(json.dumps({"agent-2": {"description": "two", "communication": True, "peer": "agent-1"},
                                  "agent-1": {"description": "one", "communication": True, "peer": "agent-2"}}))
    output = tmp_path / "fixture.json"
    marked = campaign.fixture_assignments(source, output)
    assert marked["agent-1"]["description"].startswith("CB-PRIVATE-1\n")
    assert marked["agent-2"]["description"].startswith("CB-PRIVATE-2\n")
    assert json.loads(output.read_text()) == marked
    with pytest.raises(FileExistsError):
        campaign.fixture_assignments(source, output)


def test_deadline_must_be_timezone_aware():
    assert campaign.parse_deadline(None) is None
    assert campaign.parse_deadline("2026-10-29T03:00:00Z").tzinfo is not None
    with pytest.raises(CampaignError, match="offset"):
        campaign.parse_deadline("2026-10-29T03:00:00")
