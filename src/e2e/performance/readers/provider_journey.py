"""Exercise the real collector/provider binary over an owned synthetic live projection."""

import argparse
import asyncio
from dataclasses import replace
import hashlib
import json
from pathlib import Path
import shutil
import socket
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.readers import Settings, canonical, run_readers, save, within


RID = "01K7Q8Y9AZ7B6C5D4E3F2G1H0J"


def digest(path):
    with path.open("rb") as source:
        result = hashlib.sha256()
        for chunk in iter(lambda: source.read(65536), b""):
            result.update(chunk)
        return result.hexdigest()


async def stop_provider(process, timeout_s=5):
    """Bound both graceful exit and forced reap; a timeout is not confirmed cleanup."""
    failure = None
    if process.returncode is None:
        try:
            process.terminate()
        except ProcessLookupError:
            pass
        except OSError:
            failure = "TERMINATE_FAILED"
    try:
        await within(process.wait(), timeout_s)
    except asyncio.TimeoutError:
        try:
            process.kill()
        except ProcessLookupError:
            pass
        except OSError:
            failure = failure or "KILL_FAILED"
        try:
            await within(process.wait(), timeout_s)
        except asyncio.TimeoutError:
            failure = failure or "REAP_UNCONFIRMED"
        except OSError:
            failure = failure or "REAP_FAILED"
    except OSError:
        failure = failure or "REAP_FAILED"
    return failure


async def journey(binary, revision, out):
    binary = binary.resolve()
    before = digest(binary)
    out.mkdir(mode=0o700)
    runs = out / "runs"
    runs.mkdir()
    run = runs / "fixture-directory"
    fixture = Path(__file__).resolve().parents[3] / "rust/crates/openswarm-collector/tests/fixtures/nanocodex-5-60s"
    shutil.copytree(fixture, run)
    # A local fixture plan pins a valid canonical ULID independently of its
    # directory name; the actual collector emits all row/event/snapshot IDs.
    (run / "plan.json").write_bytes(canonical({
        "rid": RID, "sourceName": "fixture-directory", "name": "reader transport fixture", "live": True,
        "agents": [{"agent": f"agent-{n}", "slot": n} for n in range(1, 6)],
    }))
    subprocess.run([str(binary), "collector", "--once", str(run)], check=True, timeout=20,
                   stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    row_path = run / "live/row.json"
    row_before = digest(row_path)
    row = json.loads(row_path.read_bytes())
    assert row["rid"] == RID and run.name != RID
    # Keep the real provider's stream open for the fixed load duration. This
    # changes only an owned fixture projection, not actual native run state.
    row.update(state="live", live=True)
    row_path.write_bytes(canonical(row))
    cursor = json.loads((run / "live/cursor.json").read_bytes())
    process = await asyncio.create_subprocess_exec(
        str(binary), "provider", "--runs", str(runs), "--bind", "127.0.0.1:0",
        stdin=subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE,
        stderr=subprocess.DEVNULL, limit=4096,
    )
    address = None
    result = None
    failure = None
    try:
        ready = json.loads(await within(process.stdout.readline(), 5))
        address = ready["provider"]
        settings = replace(Settings(), duration_s=1.5, connection_timeout_s=4, idle_timeout_s=3,
                           reconnect_s=0.3, slow_read_delay_s=0.005, read_bytes=8192)
        result = await run_readers("http://" + address, RID, out / "load", settings)
    except BaseException as error:
        failure = error
    cleanup_failure = await stop_provider(process)
    closed = False
    if address:
        host, port = address.rsplit(":", 1)
        try:
            connection = socket.create_connection((host, int(port)), timeout=0.5)
        except ConnectionRefusedError:
            closed = True
        else:
            connection.close()
    proof = {"scope": "real_provider_local_fixture", "binary_sha256": before,
             "source_revision": revision, "binary_unchanged": digest(binary) == before,
             "canonical_rid": RID, "directory_name": run.name,
             "collector_head": cursor["seq"], "collector_cursor_sha256": digest(run / "live/cursor.json"),
             "row_before_sha256": row_before, "projection_changes": {"state": "live", "live": True},
             "provider_returncode": process.returncode, "port_closed": closed,
             "cleanup_failure": cleanup_failure, "journey_error": type(failure).__name__ if failure else None,
             "reader_cursors": [state["cursor"] for state in result["readers"]] if result else [],
             "load_complete": result is not None and result["load_complete"], "native_acceptance": False}
    try:
        save(out / "proof.json", proof)
    except OSError:
        if failure is None:
            raise
    if failure is not None:
        raise failure
    assert (proof["binary_unchanged"] and proof["port_closed"] and proof["load_complete"]
            and cleanup_failure is None and proof["reader_cursors"] == [cursor["seq"]] * 4), proof
    print(json.dumps(proof, sort_keys=True))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--source-revision", required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    asyncio.run(journey(args.binary, args.source_revision, args.out))
