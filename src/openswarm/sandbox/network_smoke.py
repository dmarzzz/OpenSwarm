"""Linux-root kernel-network canaries. No guest or model is started.

Run after provisioning packages: python -m openswarm.sandbox.network_smoke.
The host-wide egress fence exists only during a bounded test, with an independent
watchdog and scoped cleanup. This does not seal the subsequent runtime.
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import select
import socket
import struct
import subprocess
import sys
import time

from .firecracker import SandboxError
from .network import EgressGrant, HostEgress, HostNetwork, _run


def _checksum(data):
    if len(data) % 2:
        data += b"\0"
    total = sum(struct.unpack("!" + "H" * (len(data) // 2), data))
    while total >> 16:
        total = (total & 65535) + (total >> 16)
    return (~total) & 65535


def _mac(text):
    return bytes.fromhex(text.replace(":", ""))


def _syn(source, target, source_port, target_port, *, fragment=False):
    src, dst = socket.inet_aton(source), socket.inet_aton(target)
    tcp = struct.pack("!HHIIBBHHH", source_port, target_port, 100, 0, 5 << 4, 2, 4096, 0, 0)
    check = _checksum(src + dst + struct.pack("!BBH", 0, 6, len(tcp)) + tcp)
    tcp = tcp[:16] + struct.pack("!H", check) + tcp[18:]
    ip = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 40, 1, 8192 if fragment else 0,
                     64, 6, 0, src, dst)
    return ip[:10] + struct.pack("!H", _checksum(ip)) + ip[12:] + tcp


def _drop_count(family, table, chain):
    items = _run(["nft", "-j", "list", "table", family, table])["nftables"]
    drops = [item["rule"] for item in items if "rule" in item
             and item["rule"]["chain"] == chain and item["rule"]["expr"][-1] == {"drop": None}]
    return sum(expr["counter"]["packets"] for rule in drops for expr in rule["expr"]
               if "counter" in expr)


def _observed_drop(action, family, table, chain):
    before = _drop_count(family, table, chain)
    action()
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        after = _drop_count(family, table, chain)
        if after > before:
            return {"drop_packets_before": before, "drop_packets_after": after}
        time.sleep(.01)
    raise SandboxError("negative canary produced no observed kernel drop")


def _read_until(fd, predicate, timeout=2, *, resend=None, label="response"):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if select.select([fd], [], [], max(0, min(.2, deadline - time.monotonic())))[0]:
            frame = os.read(fd, 65536)
            if predicate(frame):
                return frame
        elif resend is not None:
            resend()
    raise SandboxError(f"positive TAP canary did not receive {label}")


def tap_canary():
    import fcntl
    network = HostNetwork()
    descriptor = None
    listener = socket.socket()
    listener.bind(("0.0.0.0", 0))
    listener.listen(8)
    lease = None
    receipt = {}
    try:
        lease = network.provision("network-canary", 150001, 16000, listener.getsockname()[1])
        descriptor = os.open("/dev/net/tun", os.O_RDWR | os.O_CLOEXEC)
        fcntl.ioctl(descriptor, 0x400454CA, struct.pack("16sH", lease.tap_name.encode(), 0x1002))
        host_mac = _mac(Path(f"/sys/class/net/{lease.tap_name}/address").read_text().strip())
        guest_mac = _mac(lease.guest_mac)
        ethernet = host_mac + guest_mac + b"\x08\x00"
        arp = struct.pack("!HHBBH", 1, 0x800, 6, 4, 1) + guest_mac + socket.inet_aton(lease.guest_ip)
        arp += b"\0" * 6 + socket.inet_aton(lease.host_ip)
        arp_request = b"\xff" * 6 + guest_mac + b"\x08\x06" + arp
        os.write(descriptor, arp_request)
        _read_until(descriptor, lambda frame: len(frame) >= 42 and frame[12:14] == b"\x08\x06"
                    and frame[20:22] == b"\0\2" and frame[38:42] == socket.inet_aton(lease.guest_ip),
                    resend=lambda: os.write(descriptor, arp_request), label="ARP reply")
        source_port = 49000
        syn = ethernet + _syn(lease.guest_ip, lease.host_ip, source_port, lease.edge_port)
        os.write(descriptor, syn)
        _read_until(descriptor, lambda frame: len(frame) >= 54 and frame[12:14] == b"\x08\x00"
                    and frame[23] == 6 and frame[36:38] == struct.pack("!H", source_port)
                    and frame[47] & 0x12 == 0x12,
                    resend=lambda: os.write(descriptor, syn), label="edge SYN-ACK")
        receipt["positive"] = {"arp_reply": True, "edge_tcp_syn_ack": True}
        cases = {
            "other-host-port": ethernet + _syn(lease.guest_ip, lease.host_ip, 49001, 22),
            "metadata": ethernet + _syn(lease.guest_ip, "169.254.169.254", 49002, 80),
            "internet": ethernet + _syn(lease.guest_ip, "198.51.100.10", 49003, 443),
            "other-guest": ethernet + _syn(lease.guest_ip, "172.30.250.6", 49004, lease.edge_port),
            "spoofed-ip": ethernet + _syn("172.30.250.6", lease.host_ip, 49005, lease.edge_port),
            "spoofed-mac": host_mac + b"\x02\0\0\0\0\x99" + b"\x08\x00"
                + _syn(lease.guest_ip, lease.host_ip, 49006, lease.edge_port),
            "fragment": ethernet + _syn(lease.guest_ip, lease.host_ip, 49007, lease.edge_port, fragment=True),
            "ipv6": host_mac + guest_mac + b"\x86\xdd" + struct.pack("!IHBB16s16s", 6 << 28, 0,
                59, 64, socket.inet_pton(socket.AF_INET6, "2001:db8::2"),
                socket.inet_pton(socket.AF_INET6, "2001:db8::1")),
            "spoofed-arp": b"\xff" * 6 + guest_mac + b"\x08\x06" + arp[:14]
                + socket.inet_aton("172.30.250.6") + arp[18:],
        }
        receipt["negative"] = {name: _observed_drop(lambda packet=packet: os.write(descriptor, packet),
                              "netdev", lease.table_name, "ingress") for name, packet in cases.items()}
        receipt["readback"] = network.verify(lease)
    finally:
        if descriptor is not None:
            os.close(descriptor)
        listener.close()
        if lease is not None:
            receipt["teardown"] = network.release(lease)
    return receipt


def _connect_as(uid, address, port):
    code = """import os,socket,sys
os.setgroups([])
os.setgid(int(sys.argv[1]))
os.setuid(int(sys.argv[1]))
try:
    sock=socket.create_connection((sys.argv[2],int(sys.argv[3])), timeout=.25)
    sock.close()
except OSError:
    raise SystemExit(2)
"""
    child = subprocess.run([sys.executable, "-c", code, str(uid), address, str(port)],
                           capture_output=True, timeout=3)
    if child.returncode not in {0, 2}:
        raise SandboxError("egress probe failed unexpectedly: " + child.stderr.decode()[:1024])
    return child.returncode == 0


def egress_canary():
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(8)
    port = listener.getsockname()[1]
    uid = 150010
    fence = HostEgress((EgressGrant(uid, "127.0.0.1", port),))
    # This independent watchdog can remove only this randomly named canary
    # table if the main canary dies. It has no runtime/provisioning exemption.
    watchdog = subprocess.Popen([sys.executable, "-c",
        "import subprocess,sys,time; time.sleep(20); "
        "subprocess.run(['/usr/sbin/nft','delete','table','inet',sys.argv[1]],capture_output=True)",
        fence.table_name], start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    receipt = {}
    try:
        if not _connect_as(uid, "127.0.0.1", port):
            raise SandboxError("unsealed positive service baseline failed")
        receipt["readback"] = fence.seal()
        if not _connect_as(uid, "127.0.0.1", port):
            raise SandboxError("authorized service cannot connect through host fence")
        receipt["positive_uid_endpoint"] = True
        cases = {"wrong-uid-loopback": (uid + 1, "127.0.0.1", port),
                 "root-loopback": (0, "127.0.0.1", port),
                 "internet-ipv4": (uid, "198.51.100.10", 443),
                 "loopback-ipv6": (uid, "::1", port)}
        negative = {}
        for name, arguments in cases.items():
            def action():
                if _connect_as(*arguments):
                    raise SandboxError("unauthorized host connection succeeded")
            negative[name] = _observed_drop(action, "inet", fence.table_name, "output")
        receipt["negative"] = negative
        receipt["readback_after"] = fence.verify()
    finally:
        listener.close()
        if fence._active:
            receipt["teardown"] = fence.release()
        watchdog.terminate()
        watchdog.wait(timeout=3)
    receipt["runtime_sealed_after_test"] = False
    return receipt


def main():
    receipt = {"schema": "openswarm.network-canary.v1", "scope": "kernel-network-only",
               "kernel": os.uname().release, "started_unix": time.time(),
               "source_sha256": {name: hashlib.sha256(Path(__file__).with_name(name).read_bytes()).hexdigest()
                                 for name in ("network.py", "network_smoke.py")}}
    try:
        receipt["tap"] = tap_canary()
        receipt["host_egress"] = egress_canary()
        receipt["ok"] = True
    except Exception as error:
        receipt["ok"] = False
        receipt["error"] = f"{type(error).__name__}: {error}"
    receipt["finished_unix"] = time.time()
    print(json.dumps(receipt, sort_keys=True))
    return 0 if receipt["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
