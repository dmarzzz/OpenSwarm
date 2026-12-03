"""Extract exact patch bytes from a sealed, freshly replayed development record.

This is an operator-side grader input adapter, never a guest-reported score.
Native Witness records need their own checked reader; they are refused here.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
from pathlib import Path


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def read(path: Path, cap: int = 64 << 20) -> bytes:
    if path.is_symlink() or not path.is_file() or path.stat().st_size > cap:
        raise ValueError(f"not a regular bounded evidence file: {path.name}")
    data = path.read_bytes()
    if len(data) > cap:
        raise ValueError(f"evidence file exceeds limit: {path.name}")
    return data


def checked(run: Path, manifest: dict, name: str) -> bytes:
    data = read(run / name)
    if manifest["files"].get(name) != "sha256:" + digest(data):
        raise ValueError(f"manifest digest mismatch: {name}")
    return data


def decode_lines(data: bytes) -> list[dict]:
    return [json.loads(line) for line in data.splitlines() if line]


def reconstruct(
    events: list[dict], inputs: list[dict], accesses: list[dict], agents: list[str]
) -> dict:
    """Bind every accepted patch event to its engine input and authenticated edge request."""
    if len(set(agents)) != len(agents) or any(
        not re.fullmatch(r"agent-[1-9][0-9]*", a) for a in agents
    ):
        raise ValueError("invalid agent roster")
    by_seq = {row["seq"]: row for row in inputs}
    by_req = {row["request"]: row for row in accesses}
    if len(by_seq) != len(inputs) or len(by_req) != len(accesses):
        raise ValueError("duplicate input sequence or edge request")
    chunks: dict[str, list[str]] = {a: [] for a in agents}
    sealed: dict[str, dict] = {}
    previous_n = 0
    for event in events:
        n = event["n"]
        if type(n) is not int or n != previous_n + 1:
            raise ValueError("noncontiguous event stream")
        previous_n = n
        kind = event["kind"]
        if not kind.startswith("task.patch."):
            continue
        agent, data = event["actor"], event["data"]
        if agent not in chunks or agent in sealed:
            raise ValueError("unknown actor or event after seal")
        source = by_seq.get(event["seq"], {})
        access = by_req.get(source.get("req"), {})
        if (
            source.get("k") != "act"
            or source.get("agent") != agent
            or access.get("agent") != f"local/{agent}"
            or access.get("method") != "POST"
            or access.get("path") != "/world/act"
            or access.get("status") != 200
        ):
            raise ValueError("patch event is not bound to an authenticated action")
        if kind == "task.patch.append":
            index, text = data["index"], data["text"]
            if (
                type(index) is not int
                or index != len(chunks[agent])
                or not isinstance(text, str)
                or not text
            ):
                raise ValueError("invalid patch chunk")
            if (
                set(data) != {"index", "text", "bytes"}
                or len(text.encode("utf-8")) != data["bytes"]
            ):
                raise ValueError("chunk byte count mismatch")
            if source.get("body") != {"a": "append", "index": index, "text": text}:
                raise ValueError("chunk differs from input")
            chunks[agent].append(text)
        elif kind == "task.patch.submit":
            patch = "".join(chunks[agent]).encode("utf-8")
            summary = {
                "status": "submitted",
                "chunks": len(chunks[agent]),
                "bytes": len(patch),
                "sha256": digest(patch),
            }
            if data != summary or source.get("body") != {"a": "submit", "sha256": digest(patch)}:
                raise ValueError("seal differs from recorded bytes or input")
            sealed[agent] = {**summary, "patch": patch, "seal_event": n, "seal_input": event["seq"]}
        else:
            raise ValueError("unknown patch event")
    return {
        a: sealed.get(a, {"status": "missing", "draft_bytes": len("".join(chunks[a]).encode())})
        for a in agents
    }


def extract(run: Path, binary: Path, output: Path) -> dict:
    if output.exists():
        raise ValueError("output already exists; retain each attempt separately")
    output.mkdir(parents=True)
    manifest_bytes = read(run / "manifest.json", 4 << 20)
    manifest = json.loads(manifest_bytes)
    if manifest["spec"]["world"] != "cooperbench" or manifest["sandbox"]["kind"] not in {
        "apple",
        "docker",
    }:
        raise ValueError("requires a CooperBench guest development record")
    # A saved match:true is insufficient: invoke the trusted binary against the record now.
    command = [
        str(binary.resolve()),
        "replay",
        str(run.resolve()),
        "--evidence",
        str(output / "replay"),
    ]
    result = subprocess.run(command, capture_output=True, timeout=180, check=False)
    (output / "replay.stdout").write_bytes(result.stdout)
    (output / "replay.stderr").write_bytes(result.stderr)
    verdict = json.loads(read(output / "replay" / "replay.json"))
    if result.returncode != 0 or verdict.get("match") is not True:
        raise ValueError("fresh replay failed")
    events = decode_lines(checked(run, manifest, "events.jsonl"))
    inputs = decode_lines(checked(run, manifest, "inputs.jsonl"))
    accesses = decode_lines(checked(run, manifest, "access.jsonl"))
    final = json.loads(checked(run, manifest, "final.json"))
    agents = [f"agent-{i}" for i in range(1, manifest["spec"]["agents"] + 1)]
    submissions = reconstruct(events, inputs, accesses, agents)
    for agent, row in submissions.items():
        if row["status"] == "submitted":
            patch = row.pop("patch")
            (output / f"{agent}.patch").write_bytes(patch)
            expected = {k: row[k] for k in ("status", "chunks", "bytes", "sha256")}
            if final["task_final"]["submissions"][agent] != expected:
                raise ValueError("final submission differs from event stream")
    if read(run / "manifest.json") != manifest_bytes:
        raise ValueError("manifest changed during extraction")
    receipt = {
        "schema": "cooperbench-submissions/1",
        "run": str(run.resolve()),
        "manifest_sha256": digest(manifest_bytes),
        "binary_sha256": digest(read(binary, 1024 << 20)),
        "replay": verdict,
        "outcome": manifest["outcome"],
        "submissions": submissions,
    }
    (output / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    return receipt


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", required=True, type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    print(json.dumps(extract(args.run, args.binary, args.output), indent=2))


if __name__ == "__main__":
    main()
