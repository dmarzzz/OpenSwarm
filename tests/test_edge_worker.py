import asyncio
import json
import os
from pathlib import Path
import sys
import tempfile

import aiohttp

from openswarm.journal import Journal
from openswarm.services import Access, WorldService
from openswarm.sequencer import Sequencer


async def test_real_edge_subprocess_uses_only_world_rpc(tmp_path):
    config = {"task": "market", "agents": ["box/a", "box/b"], "durationS": 10}
    journal = Journal(tmp_path / "world", config, {"runtime": "edge-process-test"})
    seq = Sequencer(config, journal)
    process = None
    with tempfile.TemporaryDirectory(prefix="osw-", dir="/tmp") as directory:
        socket = Path(directory).resolve() / "world.sock"
        service = WorldService(seq, socket, {os.geteuid(): Access(frozenset(config["agents"]), False)})
        await service.start()
        await seq.open()
        try:
            spec = {"protocol": "openswarm.edge-worker.v1", "world_socket": str(socket),
                    "world_uid": os.geteuid(), "peers": {"127.0.0.1": "box/a"}, "listen_host": "127.0.0.1",
                    "port": 0, "evidence_dir": str(tmp_path / "edge"), "models": None}
            process = await asyncio.create_subprocess_exec(sys.executable, "-m", "openswarm.edge_worker",
                stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
            process.stdin.write((json.dumps(spec) + "\n").encode())
            await process.stdin.drain()
            process.stdin.close()
            ready = json.loads(await asyncio.wait_for(process.stdout.readline(), 5))
            assert ready["kind"] == "edge-service-ready" and ready["pid"] == process.pid
            url = "http://127.0.0.1:" + str(ready["port"])
            async with aiohttp.ClientSession() as client:
                async with client.post(url + "/act", json={"a": "order", "price": 30}) as response:
                    assert response.status == 200 and (await response.json())["ok"]
                async with client.post(url + "/act", json={"a": "order", "price": 30}, headers={"x-agent-id": "box/b"}) as response:
                    assert response.status == 403
                async with client.post(url + "/v1/responses", json={}) as response:
                    assert response.status == 404
            assert seq.engine.used.get("box/a") == 1
            assert seq.engine.used.get("box/b", 0) == 0
            process.terminate()
            stdout, stderr = await asyncio.wait_for(process.communicate(), 5)
            terminal = json.loads(stdout)
            assert terminal["ok"] and terminal["models"] is False
            assert process.returncode == 0
            assert b"Traceback" not in stderr
        finally:
            if process is not None and process.returncode is None:
                process.kill()
                await process.wait()
            await service.close()
            journal.close()
