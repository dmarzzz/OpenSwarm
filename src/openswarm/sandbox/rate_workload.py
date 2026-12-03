"""Bounded trusted diagnostic workloads, not guest-supplied security evidence."""
from __future__ import annotations

import hashlib
from http.server import BaseHTTPRequestHandler
import socket
import time

from .firecracker import SandboxError

NETWORK_BYTES = 8 * 1024**2
DRIVE_BYTES = 32 * 1024**2
BLOCK = b"openswarm-rate-fixture\n" * 128
PAYLOAD = (BLOCK * (NETWORK_BYTES // len(BLOCK) + 1))[:NETWORK_BYTES]
PAYLOAD_SHA256 = hashlib.sha256(PAYLOAD).hexdigest()


def rate_handler(records):
    class RateHandler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/health":
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"ready")
            elif self.path == "/download":
                started = time.monotonic()
                self.connection.settimeout(20)
                self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 32768)
                self.send_response(200)
                self.send_header("Content-Length", str(NETWORK_BYTES))
                self.end_headers()
                self.wfile.write(PAYLOAD)
                self.wfile.flush()
                records.append({"direction": "download", "bytes": NETWORK_BYTES,
                                "sha256": PAYLOAD_SHA256,
                                "host_send_seconds": time.monotonic() - started})
            else:
                self.send_error(404)

        def do_POST(self):
            if self.path != "/upload" or self.headers.get("Content-Length") != str(NETWORK_BYTES):
                self.send_error(400)
                return
            self.connection.settimeout(20)
            started = time.monotonic()
            remaining, digest = NETWORK_BYTES, hashlib.sha256()
            while remaining:
                block = self.rfile.read(min(remaining, 65536))
                if not block:
                    self.send_error(400)
                    return
                remaining -= len(block)
                digest.update(block)
            record = {"direction": "upload", "bytes": NETWORK_BYTES,
                      "sha256": digest.hexdigest(), "host_receive_seconds": time.monotonic() - started}
            records.append(record)
            self.send_response(200 if record["sha256"] == PAYLOAD_SHA256 else 400)
            self.end_headers()
            self.wfile.write(b"received")

        def log_message(self, *args):
            pass
    return RateHandler


def _episode(runtime, program, *, maximum_seconds=35):
    started = time.monotonic()
    episode = runtime.start_episode(("/usr/bin/python3", "-c", program), {},
                                    deadline_s=maximum_seconds, output_limit_bytes=1024)
    while runtime.poll_episode(episode)["state"] == "running":
        time.sleep(.05)
    result = runtime.finish_episode(episode)
    elapsed = time.monotonic() - started
    if result["outcome"]["state"] != "exited" or result["outcome"]["exit_code"] != 0 \
            or result["stdout"] != b"trusted rate fixture complete\n" or result["stderr"]:
        raise SandboxError("trusted rate workload failed: " + repr(result)[:2048])
    return {"host_elapsed_seconds": elapsed, "outcome": result["outcome"],
            "cohort_empty": result["cohort_empty"], "stdout_hex": result["stdout"].hex()}


def measure_rates(runtime, records, native_binary):
    """Measure pinned code after ordinary admission; never grants admission."""
    with native_binary.open("rb") as stream:
        expected = stream.read(DRIVE_BYTES)
    if len(expected) != DRIVE_BYTES:
        raise SandboxError("native binary too small for direct-read fixture")
    digest = hashlib.sha256(expected).hexdigest()
    program = f'''import os,mmap,hashlib
assert os.getuid()==1000
fd=os.open('/usr/local/bin/nanocodex',os.O_RDONLY|os.O_DIRECT)
buffer=mmap.mmap(-1,65536)
digest=hashlib.sha256()
for index in range({DRIVE_BYTES}//65536):
 n=os.readv(fd,[buffer])
 assert n==65536
 digest.update(buffer[:n])
os.close(fd)
buffer.close()
assert digest.hexdigest()=={digest!r}
print('trusted rate fixture complete')
'''
    drive = _episode(runtime, program)
    drive["bytes"], drive["sha256"], drive["guest_cache_bypass"] = DRIVE_BYTES, digest, "O_DIRECT"
    drive["required_minimum_seconds"] = max(0, (DRIVE_BYTES - 2 * runtime.handle.spec.io_bytes_per_second)
                                              / runtime.handle.spec.io_bytes_per_second * .8)
    if drive["host_elapsed_seconds"] < drive["required_minimum_seconds"]:
        raise SandboxError("direct root-drive workload did not exhibit required rate bound")
    lease = runtime.handle.network_lease
    base = f"http://{lease.host_ip}:{lease.edge_port}"
    network = []
    for direction in ("upload", "download"):
        program = f'''import hashlib,urllib.request,os
assert os.getuid()==1000
block=b'openswarm-rate-fixture\\n'*128
payload=(block*({NETWORK_BYTES}//len(block)+1))[:{NETWORK_BYTES}]
url={base!r}+'/'+{direction!r}
if {direction!r}=='upload':
 request=urllib.request.Request(url,data=payload,method='POST')
 with urllib.request.urlopen(request,timeout=25) as response:
  assert response.status==200 and response.read()==b'received'
else:
 with urllib.request.urlopen(url,timeout=25) as response:
  body=response.read({NETWORK_BYTES}+1)
  assert response.status==200 and len(body)=={NETWORK_BYTES}
  assert hashlib.sha256(body).hexdigest()=={PAYLOAD_SHA256!r}
print('trusted rate fixture complete')
'''
        outcome = _episode(runtime, program)
        matching = [record for record in records if record["direction"] == direction]
        if len(matching) != 1 or matching[0]["sha256"] != PAYLOAD_SHA256:
            raise SandboxError("host rate fixture transfer evidence missing")
        record = {**outcome, **matching[0]}
        record["required_minimum_seconds"] = ((NETWORK_BYTES - 2 * runtime.handle.spec.network_bytes_per_second)
                                               / runtime.handle.spec.network_bytes_per_second * .8)
        if record["host_elapsed_seconds"] < record["required_minimum_seconds"]:
            raise SandboxError("NIC workload did not exhibit required rate bound")
        network.append(record)
    return {"scope": "fixed trusted UID1000 workload timing; no production-host attestation",
            "root_drive": drive, "network": network}
