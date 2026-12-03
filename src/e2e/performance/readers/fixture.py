"""Real loopback HTTP/SSE fixture. Synthetic provider data, never benchmark evidence."""

from __future__ import annotations

import argparse
import asyncio
from dataclasses import replace
import json
from pathlib import Path
import socket
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.readers import Settings, canonical, run_readers


def frame(event, data, ident=None):
    prefix = f"id: {ident}\n" if ident is not None else ""
    return (prefix + f"event: {event}\ndata: ").encode() + canonical(data).rstrip(b"\n") + b"\n\n"


class Fixture:
    """Own every connection task; stop closes sockets and awaits all handlers."""

    def __init__(self, mode="normal"):
        self.mode = mode
        self.rid = "reader-fixture"
        self.tasks = set()
        self.requests = []
        self.active = self.peak_active = self.closed = self.blocked_writes = 0

    async def start(self):
        self.start_time = asyncio.get_running_loop().time()
        self.server = await asyncio.start_server(self.accept, "127.0.0.1", 0, limit=8192)
        self.url = f"http://127.0.0.1:{self.server.sockets[0].getsockname()[1]}"
        return self

    def accept(self, reader, writer):
        task = asyncio.create_task(self.handle(reader, writer))
        self.tasks.add(task)
        task.add_done_callback(self.tasks.discard)

    async def stop(self):
        self.server.close()
        await self.server.wait_closed()
        owned = tuple(self.tasks)
        for task in owned:
            task.cancel()
        await asyncio.gather(*owned, return_exceptions=True)
        # Python versions differ on whether done callbacks run before gather
        # resumes for already-finished tasks. These owned tasks are now reaped.
        self.tasks.difference_update(owned)

    async def handle(self, reader, writer):
        self.active += 1
        self.peak_active = max(self.peak_active, self.active)
        try:
            raw = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 2)
            lines = raw.decode("ascii").split("\r\n")
            assert lines[0] == f"GET /v1/runs/{self.rid}/stream HTTP/1.1"
            values = dict(line.split(": ", 1) for line in lines[1:] if ": " in line)
            cursor = int(values["Last-Event-ID"])
            role = values["User-Agent"].split("/")[-1]
            self.requests.append({"role": role, "cursor": cursor})
            if self.mode == "stall_headers":
                await reader.read()
                return
            writer.write(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"
                         b"Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n")

            async def send(data):
                writer.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
                await writer.drain()

            head = max(cursor, int((asyncio.get_running_loop().time() - self.start_time) / 0.01))
            hello = {"schema": "openswarm.events/1", "rid": self.rid, "head": head,
                     "retained": {"from": int(head > 0), "to": head}}
            await send(frame("hello", hello))
            if self.mode == "stall_body":
                await reader.read()
                return
            if self.mode == "partial":
                await send(b"id: 1\nevent: run.phase\ndata: {\"secret\":\"must-not-retain\"")
                writer.write(b"0\r\n\r\n")
                await writer.drain()
                return
            if self.mode == "oversized":
                await send(b"data: " + b"x" * 65536)
                await reader.read()
                return
            if self.mode == "early_eof":
                writer.write(b"0\r\n\r\n")
                await writer.drain()
                return
            if self.mode == "bad_json":
                await send(b"id: 1\nevent: run.phase\ndata: " + b"[" * 4000 + b"\n\n")
                await reader.read()
                return
            if self.mode == "flood" and role == "slow":
                writer.get_extra_info("socket").setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 8192)
                writer.transport.set_write_buffer_limits(high=8192, low=4096)
                while True:
                    cursor += 1
                    data = frame("run.phase", {"rid": self.rid, "kind": "run.phase", "seq": cursor,
                                               "padding": "x" * 8192}, cursor)
                    writer.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
                    try:
                        await asyncio.wait_for(writer.drain(), 0.05)
                    except asyncio.TimeoutError:
                        self.blocked_writes += 1
                        await writer.drain()
            while True:
                cursor += 1
                emitted = cursor - 1 if self.mode == "duplicate" and cursor > 1 else cursor
                await send(frame("run.phase", {"rid": self.rid, "kind": "run.phase", "seq": emitted,
                                               "t": 0, "host": "fixture", "phase": "running"}, emitted))
                if self.mode == "gap" and cursor == 2:
                    await send(frame("gap", {"fromSeq": 3, "toSeq": 6}))
                    await send(frame("snapshot", {"schema": "openswarm.events/1", "rid": self.rid,
                                                   "head": 6}, 6))
                    cursor = 6
                await asyncio.sleep(0.01)
        except (OSError, asyncio.IncompleteReadError, asyncio.TimeoutError):
            pass
        finally:
            writer.transport.abort()
            try:
                await writer.wait_closed()
            except OSError:
                pass
            self.active -= 1
            self.closed += 1


async def journey(out, mode="normal"):
    fixture = await Fixture(mode).start()
    settings = replace(Settings(), duration_s=1.2, connection_timeout_s=3, idle_timeout_s=1,
                       reconnect_s=0.25, slow_read_delay_s=0.03, read_bytes=512)
    try:
        result = await run_readers(fixture.url, fixture.rid, out, settings)
    finally:
        await fixture.stop()
    print(json.dumps({"scope": "local_http_fixture", "load_complete": result["load_complete"],
                      "failure": result["failure"], "requests": result["requests"],
                      "server_connections_remaining": fixture.active,
                      "native_acceptance": False}, sort_keys=True))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--case", choices=("normal", "gap", "partial", "stall_headers", "flood"), default="normal")
    arguments = parser.parse_args()
    asyncio.run(journey(arguments.out, arguments.case))
