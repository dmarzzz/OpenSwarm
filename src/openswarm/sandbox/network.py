"""Host-owned TAP isolation and an explicit sealed-runtime egress phase.

Plans and mocked tests are not security evidence. verify() reads the live kernel
through iproute2/nftables and compares every managed rule, including its order.
Only root may provision; every teardown is restricted to an owned random name.
"""

from __future__ import annotations

import ipaddress
import json
import os
import platform
import re
import secrets
import shutil
import subprocess
import threading
from dataclasses import dataclass
from functools import wraps
from pathlib import Path

from .firecracker import SandboxError, _trusted_path


def _run(arguments: list[str], *, document: dict | None = None, text: bool = False):
    if platform.system() != "Linux" or os.geteuid() != 0:
        raise SandboxError("network enforcement requires Linux root")
    path = shutil.which(arguments[0], path="/usr/sbin:/usr/bin:/sbin:/bin")
    if path is None:
        raise SandboxError(f"required network executable absent: {arguments[0]}")
    binary = Path(path).resolve(strict=True)
    _trusted_path(binary)
    result = subprocess.run(
        [str(binary), *arguments[1:]], input=json.dumps(document) if document else None,
        text=True, capture_output=True, timeout=10, check=False,
        env={"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "LC_ALL": "C"},
    )
    if result.returncode:
        raise SandboxError(f"{arguments[0]} failed: {result.stderr[:2048].strip()}")
    if len(result.stdout) > 4 * 1024 * 1024:
        raise SandboxError("network read-back exceeds bound")
    if text:
        return result.stdout
    return json.loads(result.stdout) if result.stdout.strip() else None


def _match(left, right, op="=="):
    return {"match": {"op": op, "left": left, "right": right}}


def _meta(key):
    return {"meta": {"key": key}}


def _payload(protocol, field):
    return {"payload": {"protocol": protocol, "field": field}}


def _table(family, name):
    return {"table": {"family": family, "name": name}}


def _chain(family, table, name, hook, *, policy="accept", device=None):
    body = {"family": family, "table": table, "name": name,
            "type": "filter", "hook": hook, "prio": -150, "policy": policy}
    if device:
        body.update(dev=device, prio=-500)
    return {"chain": body}


def _rule(family, table, chain, conditions, verdict):
    return {"rule": {"family": family, "table": table, "chain": chain,
                     "expr": [*conditions, {"counter": None}, {verdict: None}]}}


def _normalized(items):
    """Ignore kernel handles and observed counter values, never policy semantics."""
    normalized = []
    for item in items:
        if "metainfo" in item:
            continue
        value = json.loads(json.dumps(item))
        for kind, body in value.items():
            if kind not in {"table", "chain", "rule"} or not isinstance(body, dict):
                raise SandboxError("unexpected object in managed firewall table")
            body.pop("handle", None)
            if kind == "rule":
                for expression in body.get("expr", []):
                    if "counter" in expression:
                        expression["counter"] = None
                # nft may reorder consecutive pure conjunctions while combining
                # adjacent payload loads. Their order has no policy effect; the
                # order of rules and every counter/verdict remains exact.
                expressions = body.get("expr", [])
                count = next((i for i, expr in enumerate(expressions) if "match" not in expr),
                             len(expressions))
                expressions[:count] = sorted(expressions[:count], key=lambda x: json.dumps(x, sort_keys=True))
        normalized.append(value)
    # JSON dumps list chain declarations before their rules. Stable sorting by
    # chain preserves rule order within each chain, which is security relevant.
    def object_key(item):
        kind, body = next(iter(item.items()))
        return ({"table": 0, "chain": 1, "rule": 2}[kind], body["family"],
                body.get("table", body.get("name", "")), body.get("chain", body.get("name", "")))
    return sorted(normalized, key=object_key)


def _install(items):
    # A single nft transaction publishes all chains/rules atomically. create
    # refuses collisions; it never adopts or flushes an existing table.
    commands = [{"create" if "table" in item else "add": item} for item in items]
    _run(["nft", "-j", "-f", "-"], document={"nftables": commands})


def _verify_table(items, family, name):
    actual = _run(["nft", "-j", "list", "table", family, name])
    expected = [item for item in items if next(iter(item.values()))["family"] == family]
    if family == "netdev":
        # nft 1.0.9 omits the ingress device from JSON output. Read the device
        # binding from its independent textual kernel dump, then compare all
        # remaining semantics through JSON. Missing/multiple bindings fail.
        dump = _run(["nft", "list", "table", family, name], text=True)
        devices = [item["chain"]["dev"] for item in expected if "chain" in item]
        if re.findall(r'\bdevice "([a-z0-9]+)"', dump) != devices:
            raise SandboxError("ingress device binding read-back differs")
        expected = json.loads(json.dumps(expected))
        for item in [*actual["nftables"], *expected]:
            if "chain" in item:
                item["chain"].pop("dev", None)
    if _normalized(actual["nftables"]) != _normalized(expected):
        raise SandboxError(f"firewall read-back differs: {family} {name}")
    return actual


def _tables():
    result = _run(["nft", "-j", "list", "tables"])
    return {(item["table"]["family"], item["table"]["name"])
            for item in result["nftables"] if "table" in item}


def _locked(method):
    @wraps(method)
    def call(self, *args, **kwargs):
        with self._lock:
            return method(self, *args, **kwargs)
    return call


@dataclass(frozen=True)
class NetworkLease:
    vm_id: str
    uid: int
    tap_name: str
    table_name: str
    guest_mac: str
    host_ip: str
    guest_ip: str
    prefix_length: int
    edge_port: int


def tap_policy(lease: NetworkLease):
    """Pure plan. A lease is admitted only after HostNetwork.verify succeeds."""
    table, tap = lease.table_name, lease.tap_name
    ipv4 = [
        _match(_payload("ip", "saddr"), lease.guest_ip),
        _match(_payload("ip", "daddr"), lease.host_ip),
        _match(_payload("tcp", "dport"), lease.edge_port),
    ]
    items = [
        _table("netdev", table),
        _chain("netdev", table, "ingress", "ingress", policy="drop", device=tap),
        _rule("netdev", table, "ingress", [
            _match(_payload("ether", "saddr"), lease.guest_mac),
            # No fragmented packets are admitted, including first fragments.
            _match({"&": [_payload("ip", "frag-off"), 16383]}, 0),
            *ipv4,
        ], "accept"),
        _rule("netdev", table, "ingress", [
            _match(_payload("ether", "saddr"), lease.guest_mac),
            _match(_payload("arp", "saddr ip"), lease.guest_ip),
            _match(_payload("arp", "daddr ip"), lease.host_ip),
            _match(_payload("arp", "saddr ether"), lease.guest_mac),
        ], "accept"),
        _rule("netdev", table, "ingress", [], "drop"),
        _table("inet", table),
        _chain("inet", table, "input", "input"),
        _rule("inet", table, "input", [_match(_meta("iifname"), tap), *ipv4], "accept"),
        _rule("inet", table, "input", [_match(_meta("iifname"), tap)], "drop"),
        _chain("inet", table, "forward", "forward"),
        _rule("inet", table, "forward", [_match(_meta("iifname"), tap)], "drop"),
        _rule("inet", table, "forward", [_match(_meta("oifname"), tap)], "drop"),
        _chain("inet", table, "output", "output"),
        _rule("inet", table, "output", [
            _match(_meta("oifname"), tap),
            _match(_payload("ip", "saddr"), lease.host_ip),
            _match(_payload("ip", "daddr"), lease.guest_ip),
            _match(_payload("tcp", "sport"), lease.edge_port),
            _match({"ct": {"key": "state"}}, "established"),
        ], "accept"),
        _rule("inet", table, "output", [_match(_meta("oifname"), tap)], "drop"),
    ]
    return items


class HostNetwork:
    def __init__(self):
        self._lock = threading.RLock()
        self._leases: dict[str, NetworkLease] = {}
        self._installed: dict[str, set[tuple[str, str]]] = {}

    @property
    @_locked
    def owned_leases(self):
        """Include partially acquired leases whose rollback still needs proof."""
        return tuple(self._leases.values())

    @_locked
    def provision(self, vm_id: str, uid: int, slot: int, edge_port: int) -> NetworkLease:
        if not isinstance(vm_id, str) or not re.fullmatch(r"[a-z][a-z0-9-]{0,47}", vm_id):
            raise SandboxError("invalid network VM identity")
        for value, minimum, maximum in ((uid, 100000, 2**31 - 1), (slot, 0, 16383),
                                        (edge_port, 1024, 65535)):
            if type(value) is not int or not minimum <= value <= maximum:
                raise SandboxError("invalid network uid, slot or edge port")
        if any(lease.vm_id == vm_id or lease.uid == uid for lease in self._leases.values()):
            raise SandboxError("active network identity must be unique")
        subnet = ipaddress.IPv4Network((int(ipaddress.IPv4Address("172.30.0.0")) + slot * 4, 30))
        if any(ipaddress.ip_address(lease.guest_ip) in subnet for lease in self._leases.values()):
            raise SandboxError("guest subnet is already reserved by an owned lease")
        for route in _run(["ip", "-j", "route", "show", "table", "all"]):
            destination = route.get("dst", "default")
            if destination == "default":
                continue
            network = ipaddress.ip_network(destination, strict=False)
            if network.version == 4 and subnet.overlaps(network):
                raise SandboxError(f"guest subnet overlaps an existing route: {destination}")
        suffix = secrets.token_hex(5)
        lease = NetworkLease(vm_id, uid, "osw" + suffix, "osw_" + suffix,
                             "02:" + ":".join(suffix[i:i + 2] for i in range(0, 10, 2)),
                             str(subnet[1]), str(subnet[2]), 30, edge_port)
        if any(item.get("ifname") == lease.tap_name for item in _run(["ip", "-j", "link", "show"])):
            raise SandboxError("random TAP name already exists")
        if any(name == lease.table_name for _, name in _tables()):
            raise SandboxError("random firewall name already exists")
        _run(["ip", "tuntap", "add", "dev", lease.tap_name, "mode", "tap", "user", str(uid)])
        self._leases[lease.tap_name] = lease
        self._installed[lease.tap_name] = set()
        try:
            # Keep the interface DOWN until every deny rule is installed.
            Path(f"/proc/sys/net/ipv6/conf/{lease.tap_name}/disable_ipv6").write_text("1")
            _install(tap_policy(lease))
            self._installed[lease.tap_name] = {(family, lease.table_name) for family in ("netdev", "inet")}
            _run(["ip", "address", "add", f"{lease.host_ip}/30", "dev", lease.tap_name])
            _run(["ip", "link", "set", "dev", lease.tap_name, "up"])
            self.verify(lease)
        except BaseException as original:
            try:
                self.release(lease)
            except BaseException as cleanup:
                original.add_note(f"network rollback not proven: {cleanup}")
            raise
        return lease

    def _owned(self, lease):
        if self._leases.get(lease.tap_name) is not lease:
            raise SandboxError("unknown or already released network lease")

    @_locked
    def verify(self, lease: NetworkLease) -> dict:
        self._owned(lease)
        try:
            return self._verify(lease)
        except BaseException as original:
            # A previously live VM must not retain connectivity after drift is
            # observed. Keep ownership for explicit cleanup/recovery.
            try:
                _run(["ip", "link", "set", "dev", lease.tap_name, "down"])
            except BaseException as quarantine:
                original.add_note(f"TAP quarantine not proven: {quarantine}")
            raise

    def _verify(self, lease: NetworkLease) -> dict:
        links = _run(["ip", "-j", "-d", "link", "show", "dev", lease.tap_name])
        if len(links) != 1:
            raise SandboxError("assigned TAP disappeared")
        link = links[0]
        info = link.get("linkinfo", {})
        data = info.get("info_data", {})
        if (link.get("ifname") != lease.tap_name or "UP" not in link.get("flags", [])
                or "master" in link or info.get("info_kind") != "tun"
                or data.get("type") != "tap" or data.get("user") != lease.uid):
            raise SandboxError("TAP identity, ownership, bridge or state differs")
        addresses = _run(["ip", "-j", "address", "show", "dev", lease.tap_name])
        actual = [(entry["family"], entry["local"], entry["prefixlen"])
                  for address in addresses for entry in address.get("addr_info", [])]
        if actual != [("inet", lease.host_ip, 30)]:
            raise SandboxError("TAP addresses differ from the assigned IPv4 pair")
        if Path(f"/proc/sys/net/ipv6/conf/{lease.tap_name}/disable_ipv6").read_text().strip() != "1":
            raise SandboxError("TAP IPv6 is not disabled")
        items = tap_policy(lease)
        tables = {family: _verify_table(items, family, lease.table_name)
                  for family in ("netdev", "inet")}
        return {"scope": "live-tap-policy", "tap": lease.tap_name, "guest_ip": lease.guest_ip,
                "host_ip": lease.host_ip, "edge_port": lease.edge_port, "tables": tables}

    @_locked
    def release(self, lease: NetworkLease) -> dict:
        self._owned(lease)
        # Stop the VMM before calling this. Delete the device before removing its
        # filters, preventing a transient unfiltered guest attachment.
        links = _run(["ip", "-j", "link", "show"])
        if any(item.get("ifname") == lease.tap_name for item in links):
            _run(["ip", "link", "delete", "dev", lease.tap_name])
        for family in ("netdev", "inet"):
            key = family, lease.table_name
            if key in self._installed[lease.tap_name] and key in _tables():
                _run(["nft", "delete", "table", family, lease.table_name])
        if (any(item.get("ifname") == lease.tap_name for item in _run(["ip", "-j", "link", "show"]))
                or any(name == lease.table_name for _, name in _tables())):
            raise SandboxError("network teardown not proven")
        del self._leases[lease.tap_name]
        del self._installed[lease.tap_name]
        return {"tap_absent": True, "rules_absent": True}


@dataclass(frozen=True)
class EgressGrant:
    """One exact TCP destination authorized for one host service UID; no DNS."""
    uid: int
    address: str
    port: int

    def __post_init__(self):
        if type(self.uid) is not int or not 1 <= self.uid <= 2**31 - 1:
            raise SandboxError("egress grant needs an unprivileged service UID")
        if type(self.port) is not int or not 1 <= self.port <= 65535:
            raise SandboxError("invalid egress port")
        address = ipaddress.ip_address(self.address)
        if address.is_unspecified or address.is_multicast or address.is_link_local:
            raise SandboxError("egress grant requires a specific non-link-local endpoint")
        if str(address) != self.address:
            raise SandboxError("egress addresses must be canonical IP literals")


def egress_policy(table: str, grants: tuple[EgressGrant, ...]):
    items = [_table("inet", table),
             _chain("inet", table, "output", "output", policy="drop")]
    # Replies to inbound SSH/edge connections remain possible. Established
    # outbound flows are NOT blanket allowed: endpoint/UID grants still apply.
    items.append(_rule("inet", table, "output", [
        _match({"ct": {"key": "direction"}}, "reply"),
        _match({"ct": {"key": "state"}}, {"set": ["established", "related"]}),
    ], "accept"))
    for grant in grants:
        protocol = "ip" if ipaddress.ip_address(grant.address).version == 4 else "ip6"
        conditions = [_match(_meta("skuid"), grant.uid),
                      _match(_payload(protocol, "daddr"), grant.address),
                      _match(_payload("tcp", "dport"), grant.port)]
        if ipaddress.ip_address(grant.address).is_loopback:
            conditions.insert(0, _match(_meta("oifname"), "lo"))
        items.append(_rule("inet", table, "output", conditions, "accept"))
    items.append(_rule("inet", table, "output", [], "drop"))
    return items


class HostEgress:
    """Provision dependencies first; explicitly seal before admitting agents.

    The policy has no provisioning bypass and no automatic expiry. A canary may
    arrange an external watchdog to remove its own table after a bounded test.
    Production must retain the fence through agent death and provider teardown.
    """

    def __init__(self, grants: tuple[EgressGrant, ...] = ()):
        self._lock = threading.RLock()
        if len(grants) > 64 or any(not isinstance(grant, EgressGrant) for grant in grants):
            raise SandboxError("at most 64 exact egress grants are allowed")
        self.grants = tuple(grants)
        self.table_name = "osw_host_" + secrets.token_hex(5)
        self._active = False

    @_locked
    def seal(self):
        if self._active:
            raise SandboxError("host egress policy already active")
        _install(egress_policy(self.table_name, self.grants))
        self._active = True
        try:
            return self.verify()
        except BaseException as original:
            try:
                self.release()
            except BaseException as cleanup:
                original.add_note(f"host egress rollback not proven: {cleanup}")
            raise

    @_locked
    def verify(self):
        if not self._active:
            raise SandboxError("host egress is not sealed; agent admission closed")
        table = _verify_table(egress_policy(self.table_name, self.grants), "inet", self.table_name)
        return {"scope": "live-host-egress", "table": table, "sealed": True}

    @_locked
    def release(self):
        if not self._active:
            raise SandboxError("host egress policy is not owned or active")
        if ("inet", self.table_name) in _tables():
            _run(["nft", "delete", "table", "inet", self.table_name])
        if ("inet", self.table_name) in _tables():
            raise SandboxError("host egress removal not proven")
        self._active = False
        return {"host_policy_absent": True}
