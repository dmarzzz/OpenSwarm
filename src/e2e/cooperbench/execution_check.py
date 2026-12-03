"""Validate complete agent evidence, including the final response after action exhaustion."""
import json

def validate(bodies, facts, submissions, arm, model):
    assert arm in {"solo100", "solo200", "no-comm", "comm"}
    agents = {"agent-1", "agent-2"} if arm in {"no-comm", "comm"} else {"agent-1"}
    episodes = [fact for fact in facts if fact["k"] == "episode"]
    assert len(episodes) == len(agents), "Missing or duplicate agent episode"
    assert {episode["agent"] for episode in episodes} == agents, "Episode identity mismatch"
    for episode in episodes:
        assert episode["state"] == "exited" and episode["exit_code"] == 0, "Agent failed"
        assert episode["oom_kills"] == 0, "Agent OOM"
        assert episode["cgroup_empty"] and episode["agent_procs"] == 0, "Agent processes remain"
    assert set(submissions) == agents, "Submission identity mismatch"
    assert all(row["status"] == "submitted" for row in submissions.values()), "Missing authenticated submission"
    assert bodies and {body["agent"] for body in bodies} == {"local/" + agent for agent in agents}, "Missing agent transcript"
    expected_tools = {"bash", "send_message"} if arm == "comm" else {"bash"}
    requests = set()
    for body in bodies:
        assert body["request"] not in requests, "Duplicate request transcript"
        requests.add(body["request"])
        assert body["status"] == 200, "Failed provider request"
        assert body["truncated"] == {"request": False, "response": False}, "Truncated transcript"
        assert body["model"] == model and body["requestBody"]["model"] == model, "Model mismatch"
        request = body["requestBody"]
        limit = 200 if arm == "solo200" else 100
        used = sum(message["role"] == "tool" and json.loads(message["content"]).get("error") != "action budget exhausted" for message in request["messages"])
        assert used <= limit, "Action allowance exceeded"
        if used == limit:
            assert "tools" not in request and "parallel_tool_calls" not in request, "Tools remain after action exhaustion"
        else:
            assert "tools" in request, "Tools absent before action exhaustion"
            tools = request["tools"]
            assert len(tools) == len(expected_tools), "Tool count mismatch"
            assert {tool["function"]["name"] for tool in tools} == expected_tools, "Unexpected tool access"
        choices = body["responseBody"]["choices"]
        assert len(choices) == 1 and choices[0]["finish_reason"] in {"stop", "tool_calls"}, "Incomplete model completion"
    return {"agents": sorted(agents), "episodes": len(episodes), "calls": len(bodies), "tools": sorted(expected_tools), "passed": True}
