"""ATIF v1.8 projection of verified world actions, never a model transcript."""
from __future__ import annotations

import argparse
import hashlib
import json
from importlib.resources import files
from pathlib import Path

from openswarm import __version__
from openswarm.journal import encode
from openswarm.replay import MAX_EVIDENCE_BYTES, _decode, _read
from openswarm.worlds.engine import dumps
from openswarm.worlds.replay import replay

EVIDENCE = ("arena-config.json", "run.json", "arena-inputs.jsonl", "arena-events.jsonl",
            "arena-final.json")
PROJECTION = "openswarm.world-action-projection.v1"
ANNOTATION = ("Exporter annotation: this is a partial projection of recorded world actions. "
              "It is not a captured agent prompt or model conversation. Agent messages, "
              "reasoning, model identity, inference counts, tokens and observations were not recorded.")


def validate_projection(document: dict):
    """Validate our text-only subset plus the generated upstream JSON schema.

    This is not a general Harbor semantic validator (e.g. multimodal content).
    The narrow subset intentionally excludes fields whose provenance is absent.
    """
    from jsonschema import Draft202012Validator

    schema = json.loads(files("openswarm.compat").joinpath("schema/atif-v1.8.json").read_text())
    Draft202012Validator(schema).validate(document)
    if document["schema_version"] != "ATIF-v1.8":
        raise ValueError("projection requires ATIF-v1.8")
    if set(document) != {"schema_version", "session_id", "trajectory_id", "agent", "steps",
                         "notes", "extra"} or document["extra"].get("projection") != PROJECTION:
        raise ValueError("not an OpenSwarm world-action projection")
    if (set(document["agent"]) != {"name", "version", "extra"}
            or document["agent"]["name"] != "openswarm.world-action-projection"
            or document["notes"] != ANNOTATION
            or document["extra"].get("complete_model_transcript") is not False):
        raise ValueError("projection cannot claim model configuration")
    last_input = 0
    for number, step in enumerate(document["steps"], 1):
        if step["step_id"] != number:
            raise ValueError("projection step IDs must be contiguous")
        if number == 1:
            if step != {"step_id": 1, "source": "system", "message": ANNOTATION,
                        "extra": {"origin": "exporter-annotation"}}:
                raise ValueError("projection must identify its exporter annotation")
            continue
        if set(step) != {"step_id", "source", "message", "tool_calls", "extra"}:
            raise ValueError("projection contains unsupported transcript fields")
        if step["source"] != "agent" or step["message"] != "":
            raise ValueError("agent dialogue was not recorded")
        extra = step["extra"]
        if (type(extra.get("input_seq")) is not int or extra["input_seq"] <= last_input
                or type(extra.get("world_t_ms")) is not int or extra["world_t_ms"] < 0
                or extra.get("message_status") != "not-recorded"):
            raise ValueError("invalid world-input provenance")
        last_input = extra["input_seq"]
        if len(step["tool_calls"]) != 1:
            raise ValueError("each projected input has exactly one normalized action")
        call = step["tool_calls"][0]
        if (set(call) != {"tool_call_id", "function_name", "arguments"}
                or call["tool_call_id"] != f"world-input-{last_input}"
                or call["function_name"] != "world_act"):
            raise ValueError("invalid normalized world action")
    return document


def export(run_dir: Path, agent: str) -> dict:
    # Read once, then validate exactly these bytes: no check/read race and no
    # dependence on a previously successful replay or recorder receipt.
    raw = {}
    used = 0
    for name in EVIDENCE:
        text = _read(Path(run_dir) / name)
        used += len(text.encode())
        if used > MAX_EVIDENCE_BYTES:
            raise ValueError("projection source exceeds aggregate evidence limit")
        raw[name] = text
    config = _decode(raw["arena-config.json"])
    metadata = _decode(raw["run.json"])
    if type(metadata) is not dict:
        raise ValueError("run metadata must be an object")
    inputs = [_decode(line) for line in raw["arena-inputs.jsonl"].splitlines() if line.strip()]
    recorded = [_decode(line) for line in raw["arena-events.jsonl"].splitlines() if line.strip()]
    final = _decode(raw["arena-final.json"])
    engine, events = replay(config, inputs)
    if engine.state != "closed" or dumps(recorded) != dumps(events) or dumps(final) != dumps(engine.final()):
        raise ValueError("projection requires a complete, exactly replayed world recording")
    if agent not in engine.agent_set:
        raise ValueError("unknown recorded agent")
    digests = {name: {"sha256": hashlib.sha256(value.encode()).hexdigest(), "bytes": len(value.encode())}
               for name, value in raw.items()}
    source_id = hashlib.sha256(encode(digests)).hexdigest()
    steps = [{"step_id": 1, "source": "system", "message": ANNOTATION,
              "extra": {"origin": "exporter-annotation"}}]
    for record in inputs:
        if record["k"] == "act" and record["agent"] == agent:
            steps.append({"step_id": len(steps) + 1, "source": "agent", "message": "",
                          "tool_calls": [{"tool_call_id": f"world-input-{record['seq']}",
                                          "function_name": "world_act", "arguments": record["body"]}],
                          "extra": {"input_seq": record["seq"], "world_t_ms": record["t"],
                                    "message_status": "not-recorded"}})
    return validate_projection({
        "schema_version": "ATIF-v1.8", "session_id": source_id,
        "trajectory_id": hashlib.sha256(f"{source_id}:{agent}".encode()).hexdigest(),
        "agent": {"name": "openswarm.world-action-projection", "version": __version__,
                  "extra": {"world_agent_id": agent, "identity_kind": "exporter",
                            "agent_implementation": "not-recorded"}},
        "steps": steps, "notes": ANNOTATION,
        "extra": {"projection": PROJECTION, "complete_model_transcript": False,
                  "evidence": digests, "world_agent_id": agent,
                  "action_mapping": "world_act is a normalized world-input name; original transport unknown"},
    })


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run_dir", type=Path)
    parser.add_argument("agent")
    args = parser.parse_args()
    print(json.dumps(export(args.run_dir, args.agent), indent=2))


if __name__ == "__main__":
    main()
