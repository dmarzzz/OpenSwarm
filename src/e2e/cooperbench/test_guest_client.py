"""Exercise protocol-sized patches and bounded guest tool output without a model."""

import json
import random
from pathlib import Path
from types import SimpleNamespace
from urllib.error import HTTPError

import guest_client

import pytest
from guest_client import copy_baseline, patch_chunks, shell, wire


@pytest.mark.parametrize("limit", [4, 64, 1024, 4096])
def test_patch_chunks_preserve_unicode_and_respect_both_wire_bounds(limit):
    rng = random.Random(20261026)
    text = "".join(rng.choice('abc\n\t"\\éΩ😀\x01') for _ in range(10000))
    chunks = list(patch_chunks(text, limit))
    assert "".join(chunks) == text
    for index, chunk in enumerate(chunks):
        assert 0 < len(chunk.encode()) <= limit
        assert len(wire({"a": "append", "index": index, "text": chunk})) <= 1900


def test_empty_patch_has_no_chunks():
    assert list(patch_chunks("")) == []


def test_tool_output_preserves_exit_status_and_reports_truncation(tmp_path):
    result = shell("printf 'abcdefgh'; exit 7", tmp_path, output_cap=4)
    assert result == {
        "exit_code": 7,
        "timed_out": False,
        "output": "abcd",
        "output_bytes": 8,
        "truncated": True,
    }


def test_tool_deadline_kills_process_group_and_retains_output(tmp_path):
    result = shell("printf started; sleep 10", tmp_path, timeout=0.2)
    assert result["timed_out"] is True
    assert result["exit_code"] == -9
    assert result["output"] == "started"


def test_tools_import_writable_repository_source(tmp_path):
    (tmp_path / "src").mkdir()
    (tmp_path / "src/cb_fixture.py").write_text("value = 17\n")
    result = shell("python3 -c 'import cb_fixture; print(cb_fixture.value)'", tmp_path)
    assert result["exit_code"] == 0
    assert result["output"] == "17\n"
    assert not (tmp_path / "src/__pycache__").exists()


def test_provider_refusal_preserves_work_but_remains_a_failed_episode(tmp_path, monkeypatch):
    source = tmp_path / "source"
    source.mkdir()
    (source / "README").write_text("baseline\n")
    requests, patches = [], []

    def provider(path, body):
        requests.append(body)
        if len(requests) == 2:
            raise HTTPError("http://fixture", 402, "spending cap", None, None)
        return {
            "choices": [
                {
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": None,
                        "tool_calls": [
                            {
                                "id": "edit",
                                "function": {
                                    "name": "bash",
                                    "arguments": '{"command":"printf implementation > change.txt"}',
                                },
                            }
                        ],
                    }
                }
            ]
        }

    monkeypatch.setattr(guest_client, "request", provider)
    monkeypatch.setattr(guest_client, "submit", patches.append)
    args = SimpleNamespace(
        max_actions=3, model="fixture", max_output_tokens=32, reasoning_effort=""
    )
    task = {"description": "fixture task", "communication": False, "peer": "agent-2"}
    with pytest.raises(HTTPError) as error:
        guest_client.coding(args, task, work=tmp_path / "work", source=source)
    assert error.value.code == 402
    assert len(patches) == 1
    assert "diff --git a/change.txt b/change.txt" in patches[0]
    assert "+implementation" in patches[0]


def test_baseline_copy_retains_bytes_and_executable_bits_but_is_writable(tmp_path):
    source = tmp_path / "source"
    source.mkdir()
    (source / "nested").mkdir()
    (source / "nested/data").write_bytes(b"\x00\xffbinary")
    (source / "nested/data").chmod(0o444)
    (source / "run.sh").write_text("#!/bin/sh\nprintf fixture")
    (source / "run.sh").chmod(0o555)
    target = tmp_path / "work"
    copy_baseline(source, target)
    assert (target / "nested/data").read_bytes() == b"\x00\xffbinary"
    assert (target / "nested/data").stat().st_mode & 0o777 == 0o644
    assert (target / "run.sh").stat().st_mode & 0o777 == 0o755


def test_baseline_copy_refuses_links_outside_export(tmp_path):
    source = tmp_path / "source"
    source.mkdir()
    (source / "link").symlink_to(tmp_path / "not-a-baseline-file")
    with pytest.raises(ValueError, match="symlinks"):
        copy_baseline(source, tmp_path / "work")


def test_communication_ablation_preserves_prompt_and_removes_tool_and_inbox(tmp_path, monkeypatch):
    source = tmp_path / "source"
    source.mkdir()
    (source / "README").write_text("baseline\n")
    captured = []
    for enabled in (True, False):
        calls, inboxes, patches = [], [], []

        def provider(path, body=None):
            if path.startswith("/world/messages"):
                inboxes.append(path)
                return {"messages": []}
            assert path == "/v1/chat/completions"
            calls.append(body)
            return {"choices": [{"finish_reason": "stop",
                                 "message": {"role": "assistant", "content": "done"}}]}

        monkeypatch.setattr(guest_client, "request", provider)
        monkeypatch.setattr(guest_client, "submit", patches.append)
        args = SimpleNamespace(
            max_actions=100, model="fixture", max_output_tokens=4096, reasoning_effort="low"
        )
        task = {"description": "same private feature", "communication": enabled, "peer": "agent-2"}
        guest_client.coding(args, task, work=tmp_path / str(enabled), source=source)
        assert len(calls) == len(patches) == 1
        assert bool(inboxes) is enabled
        assert {tool["function"]["name"] for tool in calls[0]["tools"]} == (
            {"bash", "send_message"} if enabled else {"bash"}
        )
        captured.append(calls[0])
    captured[0]["tools"] = captured[0]["tools"][:1]
    assert captured[0] == captured[1]


@pytest.mark.parametrize("finish", ["length", "content_filter", None])
def test_incomplete_model_response_preserves_patch_without_retry_or_partial_tool(
    tmp_path, monkeypatch, finish
):
    source = tmp_path / "source"
    source.mkdir()
    (source / "README").write_text("baseline\n")
    calls, patches = [], []

    def provider(path, body):
        calls.append(body)
        first = len(calls) == 1
        return {"choices": [{
            "finish_reason": "tool_calls" if first else finish,
            "message": {"role": "assistant", "content": "", "tool_calls": [{
                "id": "edit" if first else "partial",
                "function": {"name": "bash", "arguments": (
                    '{"command":"printf implementation > change.txt"}' if first else '{"command":'
                )},
            }]},
        }]}

    monkeypatch.setattr(guest_client, "request", provider)
    monkeypatch.setattr(guest_client, "submit", patches.append)
    args = SimpleNamespace(max_actions=3, model="fixture", max_output_tokens=32,
                           reasoning_effort="medium")
    task = {"description": "fixture", "communication": False, "peer": None}
    with pytest.raises(RuntimeError, match="model response incomplete"):
        guest_client.coding(args, task, work=tmp_path / "work", source=source)
    assert len(calls) == 2
    assert len(patches) == 1
    assert "+implementation" in patches[0]


class KeepWorld:
    """A model that edits once then says it is finished, and a world that records share actions."""

    def __init__(self, tokens_per_call=100, fail_at=(), cut_at=()):
        self.calls, self.inputs, self.events, self.seq = [], [], [], 0
        self.tokens_per_call, self.fail_at, self.cut_at = tokens_per_call, set(fail_at), set(cut_at)

    def request(self, path, body=None):
        if path == "/world/view":
            return {"submissionLimits": {"maxPatchBytes": 262144, "chunkBytes": 2048, "maxChunks": 128}}
        if path == "/world/act":
            self.seq += 1
            self.inputs.append({"k": "act", "agent": "agent-1", "body": body, "seq": self.seq, "t": 1000 + self.seq})
            self.events.append({"kind": "task.shared", "seq": self.seq, "actor": "agent-1"})
            return {"ok": True}
        assert path == "/v1/responses"
        self.calls.append(json.loads(json.dumps(body)))
        n = len(self.calls)
        if n in self.fail_at:
            self.fail_at.discard(n)
            self.calls.pop()
            raise HTTPError("http://fixture", 503, "upstream", None, None)
        usage = {"input_tokens": self.tokens_per_call - 10, "output_tokens": 10, "total_tokens": self.tokens_per_call}
        if n in self.cut_at:
            return {"status": "incomplete", "output": [], "usage": usage}
        if n % 2:  # odd calls edit a file named after the call, even calls say finished
            item = {"type": "function_call", "call_id": f"c{n}", "name": "bash",
                    "arguments": json.dumps({"command": f"printf {n} > step{n}.txt; test -f /nonexistent || cat {guest_client.NOTES_FILE} 2>/dev/null; true"})}
        else:
            item = {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "finished"}]}
        return {"status": "completed", "output": [item], "usage": usage}

    def write_export(self, root):
        witness = root / "tree/var/lib/openswarm/r0/witness"
        witness.mkdir(parents=True)
        (witness / "inputs.jsonl").write_text("".join(json.dumps(r) + "\n" for r in self.inputs))
        (witness / "events.jsonl").write_text("".join(json.dumps(r) + "\n" for r in self.events))


def keep_args(**kw):
    base = dict(max_actions=50, model="fixture", max_output_tokens=32, reasoning_effort="", api="responses")
    return SimpleNamespace(**{**base, **kw})


def run_keep(tmp_path, monkeypatch, world, **kw):
    source = tmp_path / "source"
    source.mkdir()
    (source / "README").write_text("baseline\n")
    patches = []
    monkeypatch.setattr(guest_client, "request", world.request)
    monkeypatch.setattr(guest_client, "submit", patches.append)
    monkeypatch.setattr(guest_client.time, "sleep", lambda s: None)
    task = {"description": "fixture task", "communication": False, "peer": None}
    guest_client.coding(keep_args(**kw), task, work=tmp_path / "work", source=source)
    return patches


def test_keep_going_continues_past_finished_until_the_token_budget_and_records_each_stop(tmp_path, monkeypatch):
    import sys
    sys.path.insert(0, str(Path(__file__).resolve().parent / "native"))
    import snapshots

    world = KeepWorld()
    patches = run_keep(tmp_path, monkeypatch, world, keep_tokens=600, marks="300")
    assert len(world.calls) == 6  # 600 tokens at 100 a call; the agent said finished three times
    said = [m["content"] for m in world.calls[-1]["input"] if m.get("role") == "user"]
    assert said[0] == "fixture task"
    assert said[1] == guest_client.KEEP_GOING_TEXT.replace("{left}", "about 67%")
    assert said[2] == guest_client.KEEP_GOING_TEXT.replace("{left}", "about 33%")
    assert len(patches) == 1 and all(f"step{n}.txt" in patches[0] for n in (1, 3, 5))
    world.write_export(tmp_path / "export")
    rows = snapshots.read(tmp_path / "export")["agent-1"]
    assert [(r["reason"], r["tokens"], r["stops"]) for r in rows] == [
        ("finished", 200, 1), ("mark", 300, 1), ("finished", 400, 2), ("finished", 600, 3), ("end", 600, 3)]
    assert all(r["complete"] for r in rows)
    assert "step1.txt" in rows[0]["patch"] and "step3.txt" not in rows[0]["patch"]
    assert rows[1]["same_as"] == 1 and rows[1]["patch"] == rows[0]["patch"]  # nothing changed before the mark
    assert rows[-1]["patch"] == patches[0]  # the end snapshot is the sealed hand-in
    assert snapshots.standing_for(rows, 300)["k"] == 2 and snapshots.standing_for(rows, 500)["k"] == 3
    assert snapshots.standing_for(rows, 100) is None


def test_without_a_keep_limit_the_session_and_its_requests_are_unchanged(tmp_path, monkeypatch):
    world = KeepWorld()
    patches = run_keep(tmp_path, monkeypatch, world)
    assert len(world.calls) == 2 and len(patches) == 1 and world.inputs == []
    assert [m.get("role") for m in world.calls[-1]["input"] if m.get("role")] == ["user"]


def test_fresh_sessions_restart_the_conversation_and_keep_the_workspace(tmp_path, monkeypatch):
    world = KeepWorld()
    patches = run_keep(tmp_path, monkeypatch, world, keep_tokens=400, fresh=True)
    first, third = world.calls[0]["input"], world.calls[2]["input"]
    assert first[0]["content"] == "fixture task\n\n" + guest_client.FRESH_FIRST_TEXT + "\n"
    assert len(third) == 1  # no memory of the first session
    assert third[0]["content"] == ("fixture task\n\n" + guest_client.FRESH_NEXT_TEXT.replace("{left}", "About 50%") + "\n")
    assert "step1.txt" in patches[0] and "step3.txt" in patches[0]


def test_keep_going_retries_a_transient_failure_and_survives_a_cut_off_response(tmp_path, monkeypatch):
    world = KeepWorld(fail_at=[3], cut_at=[5])
    patches = run_keep(tmp_path, monkeypatch, world, keep_tokens=800)
    assert len(patches) == 1 and "step3.txt" in patches[0]
    assert guest_client.CUT_OFF_TEXT in [m.get("content") for m in world.calls[-1]["input"]]


def test_compact_stubs_old_outputs_then_drops_whole_steps_and_never_splits_a_call():
    messages = [{"role": "system", "content": "s"}, {"role": "user", "content": "task"}]
    for n in range(10):
        messages += [{"type": "reasoning", "id": f"r{n}"},
                     {"type": "function_call", "call_id": f"c{n}", "name": "bash", "arguments": "{}"},
                     {"type": "function_call_output", "call_id": f"c{n}", "output": "x" * 1000}]
    did = guest_client.compact(messages, 2500)
    assert did["outputs_stubbed"] == 3 and did["items_dropped"] == 0
    assert [m["output"] for m in messages if m.get("type") == "function_call_output"][:4] == [guest_client.DROPPED_OUTPUT] * 3 + ["x" * 1000]
    did = guest_client.compact(messages, 10**6)
    assert did["items_dropped"] > 0 and messages[:2] == [{"role": "system", "content": "s"}, {"role": "user", "content": "task"}]
    assert messages[2] == {"role": "user", "content": guest_client.DROPPED_STEPS}
    calls = {m["call_id"] for m in messages if m.get("type") == "function_call"}
    assert calls == {m["call_id"] for m in messages if m.get("type") == "function_call_output"} and len(calls) == 2


def test_a_large_snapshot_is_split_over_several_drafts_and_read_back(tmp_path):
    import sys
    sys.path.insert(0, str(Path(__file__).resolve().parent / "native"))
    import snapshots

    rng = random.Random(7)
    patch = "".join(rng.choice("abcdefghijklmnop\n") for _ in range(40000))
    header = {"k": 1, "reason": "end", "tokens": 5, "seconds": 1.0, "bytes": len(patch.encode()),
              "sha256": __import__("hashlib").sha256(patch.encode()).hexdigest()}
    drafts = guest_client.snapshot_drafts(header, patch, 100, 8)
    assert len(drafts) > 2 and all(len(d) <= 8 and all(len(c) <= 400 for c in d) for d in drafts)
    world = KeepWorld()
    for draft in drafts:
        for index, text in enumerate(draft):
            world.request("/world/act", {"a": "share", "index": index, "text": text})
    world.write_export(tmp_path / "export")
    (row,) = snapshots.read(tmp_path / "export")["agent-1"]
    assert row["complete"] and row["patch"] == patch


def test_each_snapshot_carries_the_tasks_own_check_run_on_a_clean_copy_with_baseline_tests(tmp_path, monkeypatch):
    import sys
    sys.path.insert(0, str(Path(__file__).resolve().parent / "native"))
    import snapshots

    root = tmp_path / "image/tasks/lib-1"
    (root / "repo/tests").mkdir(parents=True)
    (root / "repo/tests/keep.txt").write_text("original\n")
    (root / "reference.txt").write_text("t::a\nt::b\n")
    xml = '<testsuite><testcase classname=\\"t\\" name=\\"a\\"/><testcase classname=\\"t\\" name=\\"b\\">%s</testcase><testcase classname=\\"t\\" name=\\"extra\\"/></testsuite>'
    (root / "check.json").write_text(json.dumps({
        "restore": ["tests"], "reference": "reference.txt", "timeout": 20,
        "command": f'grep -q original tests/keep.txt && test ! -e .git && if test -f step3.txt; then printf "{xml % ""}" > $JUNIT; '
                   f'else printf "{xml % "<failure/>"}" > $JUNIT; fi'}))
    monkeypatch.setattr(guest_client, "CHECK_ROOT", tmp_path / "image")
    monkeypatch.setitem(guest_client.TASK_ENV, "COOPERBENCH_TASK", "lib-1")
    world = KeepWorld()
    (tmp_path / "w").mkdir()
    (tmp_path / "source").mkdir()
    (tmp_path / "source/tests").mkdir()
    (tmp_path / "source/tests/keep.txt").write_text("edited by the agent\n")
    patches = []
    monkeypatch.setattr(guest_client, "request", world.request)
    monkeypatch.setattr(guest_client, "submit", patches.append)
    monkeypatch.setattr(guest_client.time, "sleep", lambda s: None)
    task = {"description": "fixture task", "communication": False, "peer": None}
    guest_client.coding(keep_args(keep_tokens=400, check=True), task, work=tmp_path / "w/repo", source=tmp_path / "source")
    world.write_export(tmp_path / "export")
    rows = snapshots.read(tmp_path / "export")["agent-1"]
    got = [(r["reason"], r["check"]["lib-1"]["passed"], r["check"]["lib-1"]["total"], r["check"]["lib-1"]["ran"]) for r in rows]
    assert got == [("finished", 1, 2, 3), ("finished", 2, 2, 3), ("end", 2, 2, 3)]
    assert rows[0]["check"]["lib-1"]["by_file"] == {"t": [1, 2]}
    assert not (tmp_path / "w/.check").exists() and ".check" not in patches[0]


def test_work_larger_than_the_hand_in_limit_is_sealed_as_a_pointer_to_the_end_snapshot(tmp_path, monkeypatch):
    world = KeepWorld()
    sealed, limit = [], [200]

    def submit(text):
        if len(text) > limit[0]:
            raise ValueError("patch exceeds declared submission limits")
        sealed.append(text)

    (tmp_path / "source").mkdir()
    (tmp_path / "source/README").write_text("baseline\n")
    monkeypatch.setattr(guest_client, "request", world.request)
    monkeypatch.setattr(guest_client, "submit", submit)
    monkeypatch.setattr(guest_client.time, "sleep", lambda s: None)
    task = {"description": "fixture task", "communication": False, "peer": None}
    guest_client.coding(keep_args(keep_tokens=400), task, work=tmp_path / "work", source=tmp_path / "source")
    assert len(sealed) == 1 and sealed[0].startswith("The work is larger than the hand-in limit.")
    limit[0] = 50
    with pytest.raises(ValueError):  # without the record there is no other copy, so the failure stays a failure
        guest_client.coding(keep_args(), task, work=tmp_path / "work2", source=tmp_path / "source")


@pytest.mark.parametrize("api", ["responses", "chat"])
def test_parallel_runs_every_bash_call_of_one_turn_in_order_and_counts_each(tmp_path, monkeypatch, api):
    source = tmp_path / "source"
    source.mkdir()
    (source / "README").write_text("baseline\n")
    bodies, patches = [], []
    commands = ["printf a >> log.txt", "printf b >> log.txt", "printf c >> log.txt", "printf d >> log.txt"]

    def provider(path, body=None):
        bodies.append(json.loads(json.dumps(body)))
        first = len(bodies) == 1
        if path == "/v1/responses":
            out = ([{"type": "function_call", "call_id": f"c{i}", "name": "bash", "arguments": json.dumps({"command": c})}
                    for i, c in enumerate(commands)] if first
                   else [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}])
            return {"status": "completed", "output": out}
        calls = [{"id": f"c{i}", "function": {"name": "bash", "arguments": json.dumps({"command": c})}} for i, c in enumerate(commands)]
        return {"choices": [{"finish_reason": "tool_calls" if first else "stop",
                             "message": {"role": "assistant", "content": "", **({"tool_calls": calls} if first else {})}}]}

    monkeypatch.setattr(guest_client, "request", provider)
    monkeypatch.setattr(guest_client, "submit", patches.append)
    task = {"description": "fixture", "communication": False, "peer": None}
    guest_client.coding(keep_args(api=api, parallel=True, max_actions=3), task, work=tmp_path / "work", source=source)
    assert bodies[0]["parallel_tool_calls"] is True
    tool = bodies[0]["tools"][0]
    assert "several independent commands at once" in (tool.get("description") or tool["function"]["description"])
    assert (tmp_path / "work/log.txt").read_text() == "abc"  # in order; the fourth is past the action limit
    sent = bodies[1]["input"] if api == "responses" else bodies[1]["messages"]
    outputs = [m for m in sent if m.get("type") == "function_call_output" or m.get("role") == "tool"]
    assert [m.get("call_id") or m.get("tool_call_id") for m in outputs] == ["c0", "c1", "c2", "c3"]
    assert "action budget exhausted" in (outputs[3].get("output") or outputs[3].get("content"))
    assert "tools" not in bodies[1]  # the action limit was reached


def test_without_parallel_the_request_still_forbids_several_calls(tmp_path, monkeypatch):
    world = KeepWorld()
    run_keep(tmp_path, monkeypatch, world)
    assert world.calls[0]["parallel_tool_calls"] is False
    assert world.calls[0]["tools"][0]["description"] == "Run a local shell command in /work/repo."


def test_send_message_refusals_are_tool_errors_not_session_failures(monkeypatch):
    sent = []

    def edge(path, body=None):
        sent.append(body)
        if body["text"] == "refused":
            raise HTTPError("http://edge/world/act", 413, "Payload Too Large", {}, None)
        return {"ok": True}

    monkeypatch.setattr(guest_client, "request", edge)
    too_long = guest_client.send_message(["agent-2", "agent-3"], '"' * 1200)
    assert "too long" in too_long["error"] and sent == []
    assert "HTTP 413" in guest_client.send_message(["agent-2"], "refused")["error"]
    assert guest_client.send_message(["agent-2", "agent-3"], "plan is ready") == {"ok": True}
    assert [b["to"] for b in sent[1:]] == ["agent-2", "agent-3"]
    assert "error" in guest_client.send_message(["agent-2"], None)


def test_an_upstream_error_inside_a_200_reply_is_transient(monkeypatch):
    reply = {"choices": [{"index": 0, "finish_reason": "error", "message": {"role": "assistant", "content": None},
                          "error": {"code": 504, "message": "Upstream idle timeout exceeded"}}]}
    monkeypatch.setattr(guest_client, "request", lambda path, body=None: reply)
    args = SimpleNamespace(model="m", max_output_tokens=16, reasoning_effort="", parallel=False)
    messages = [{"role": "system", "content": "s"}, {"role": "user", "content": "u"}]
    with pytest.raises(guest_client.UpstreamChoiceError) as caught:
        guest_client.chat_step(args, messages, [], True)
    assert guest_client.transient(caught.value) and len(messages) == 2
