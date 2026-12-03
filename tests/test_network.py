"""Failure-path contracts; mocked kernels are NOT running isolation evidence."""

import copy
import dataclasses
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from openswarm.sandbox import SandboxError
from openswarm.sandbox import network as n


class Kernel:
    def __init__(self):
        self.tables = {}
        self.links = {}
        self.addresses = {}
        self.routes = []
        self.commands = []
        self.fail_install = False
        self.fail_delete = False
        self.wrong_device = False

    def run(self, command, *, document=None, text=False):
        self.commands.append(command)
        if command == ["ip", "-j", "route", "show", "table", "all"]:
            return copy.deepcopy(self.routes)
        if command == ["ip", "-j", "link", "show"]:
            return copy.deepcopy(list(self.links.values()))
        if command[:5] == ["ip", "-j", "-d", "link", "show"]:
            return copy.deepcopy([self.links[command[-1]]])
        if command[:4] == ["ip", "-j", "address", "show"]:
            return [{"addr_info": copy.deepcopy(self.addresses[command[-1]])}]
        if command[:3] == ["ip", "tuntap", "add"]:
            name = command[4]
            self.links[name] = {"ifname": name, "flags": [], "linkinfo": {
                "info_kind": "tun", "info_data": {"type": "tap", "user": int(command[-1])}}}
        elif command[:4] == ["ip", "link", "set", "dev"]:
            self.links[command[4]]["flags"] = ["UP"] if command[5] == "up" else []
        elif command[:3] == ["ip", "address", "add"]:
            self.addresses[command[-1]] = [{"family": "inet", "local": command[3].split("/")[0],
                                           "prefixlen": 30}]
        elif command[:4] == ["ip", "link", "delete", "dev"]:
            del self.links[command[-1]]
        elif command == ["nft", "-j", "-f", "-"]:
            if self.fail_install:
                raise SandboxError("injected transaction failure")
            for operation in document["nftables"]:
                item = copy.deepcopy(next(iter(operation.values())))
                kind, body = next(iter(item.items()))
                key = body["family"], body.get("table", body.get("name"))
                if kind == "table":
                    if key in self.tables:
                        raise SandboxError("table already exists")
                    self.tables[key] = []
                self.tables[key].append(item)
        elif command == ["nft", "-j", "list", "tables"]:
            return {"nftables": [n._table(family, name) for family, name in self.tables]}
        elif command[:4] == ["nft", "-j", "list", "table"]:
            if tuple(command[-2:]) not in self.tables:
                raise SandboxError("table absent")
            return {"nftables": copy.deepcopy(self.tables[tuple(command[-2:])])}
        elif command[:3] == ["nft", "list", "table"] and text:
            items = self.tables[tuple(command[-2:])]
            device = next(item["chain"]["dev"] for item in items if "chain" in item)
            return f'device "{"wrong" if self.wrong_device else device}"'
        elif command[:3] == ["nft", "delete", "table"]:
            if self.fail_delete:
                raise SandboxError("injected deletion failure")
            del self.tables[tuple(command[-2:])]
        else:
            raise AssertionError(command)


@pytest.fixture
def kernel(monkeypatch, tmp_path):
    kernel = Kernel()
    monkeypatch.setattr(n, "_run", kernel.run)
    # Only isolate the per-TAP sysctl. Production has no alternate backend or
    # caller-supplied verification facts.
    def path(value):
        if str(value).startswith("/proc/sys/net/ipv6/conf/"):
            return tmp_path / str(value).split("/")[-2]
        return Path(value)
    monkeypatch.setattr(n, "Path", path)
    return kernel


def test_owned_lease_and_scoped_teardown(kernel):
    kernel.tables[("inet", "unrelated")] = [n._table("inet", "unrelated")]
    net = n.HostNetwork()
    lease = net.provision("agent-a", 100001, 1, 8080)
    assert lease.host_ip == "172.30.0.5" and lease.guest_ip == "172.30.0.6"
    assert net.verify(lease)["scope"] == "live-tap-policy"
    with pytest.raises(SandboxError, match="unknown"):
        net.release(dataclasses.replace(lease))
    assert net.release(lease) == {"tap_absent": True, "rules_absent": True}
    assert list(kernel.tables) == [("inet", "unrelated")]
    with pytest.raises(SandboxError, match="unknown"):
        net.verify(lease)
    assert not any("flush" in command for command in kernel.commands)


@pytest.mark.parametrize("mutation", ["rule", "order", "dormant", "binding", "owner", "bridge", "ipv6"])
def test_live_drift_quarantines_tap_and_blocks_admission(kernel, mutation):
    net = n.HostNetwork()
    lease = net.provision("agent-a", 100001, 1, 8080)
    table = kernel.tables[("netdev", lease.table_name)]
    if mutation == "rule":
        table[-1]["rule"]["expr"][-1] = {"accept": None}
    elif mutation == "order":
        table[2], table[-1] = table[-1], table[2]
    elif mutation == "dormant":
        table[0]["table"]["flags"] = ["dormant"]
    elif mutation == "binding":
        kernel.wrong_device = True
    elif mutation == "owner":
        kernel.links[lease.tap_name]["linkinfo"]["info_data"]["user"] = 0
    elif mutation == "bridge":
        kernel.links[lease.tap_name]["master"] = "br0"
    else:
        kernel.addresses[lease.tap_name].append({"family": "inet6", "local": "::1", "prefixlen": 128})
    with pytest.raises(SandboxError):
        net.verify(lease)
    assert kernel.links[lease.tap_name]["flags"] == []
    net.release(lease)


def test_failed_transaction_removes_owned_tap_without_touching_other_rules(kernel):
    kernel.fail_install = True
    net = n.HostNetwork()
    with pytest.raises(SandboxError, match="transaction"):
        net.provision("agent-a", 100001, 1, 8080)
    assert not kernel.links and not kernel.tables and not net._leases


def test_failed_cleanup_retains_ownership_for_retry(kernel):
    net = n.HostNetwork()
    lease = net.provision("agent-a", 100001, 1, 8080)
    kernel.fail_delete = True
    with pytest.raises(SandboxError, match="deletion"):
        net.release(lease)
    assert not kernel.links and net._leases[lease.tap_name] is lease
    kernel.fail_delete = False
    assert net.release(lease)["rules_absent"]


def test_route_collision_rejected_before_mutation(kernel):
    kernel.routes = [{"dst": "172.30.0.0/16"}]
    with pytest.raises(SandboxError, match="overlap"):
        n.HostNetwork().provision("agent-a", 100001, 1, 8080)
    assert not kernel.links and not kernel.tables


def test_duplicate_owned_subnet_rejected_even_without_kernel_route(kernel):
    net = n.HostNetwork()
    first = net.provision("agent-a", 100001, 1, 8080)
    # The fake kernel intentionally never publishes its connected route. Lease
    # reservation, not eventual route appearance, must prevent double allocation.
    with pytest.raises(SandboxError, match="already reserved"):
        net.provision("agent-b", 100002, 1, 8080)
    assert len(net._leases) == 1
    net.release(first)


def test_parallel_provision_cannot_allocate_same_subnet_twice(kernel):
    import threading
    net = n.HostNetwork()
    ready = threading.Barrier(2)

    def provision(index):
        ready.wait(timeout=2)
        try:
            return net.provision(f"agent-{index}", 100001 + index, 1, 8080)
        except SandboxError as error:
            return error

    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(provision, range(2)))
    leases = [value for value in results if isinstance(value, n.NetworkLease)]
    failures = [value for value in results if isinstance(value, SandboxError)]
    assert len(leases) == len(failures) == 1
    assert "already reserved" in str(failures[0])
    assert len(kernel.links) == 1
    net.release(leases[0])


def test_failed_create_never_deletes_colliding_unowned_firewall_table(kernel, monkeypatch):
    net = n.HostNetwork()
    run = kernel.run

    def raced_command(command, **kwargs):
        if command == ["nft", "-j", "-f", "-"]:
            first = kwargs["document"]["nftables"][0]["create"]
            key = first["table"]["family"], first["table"]["name"]
            kernel.tables[key] = [copy.deepcopy(first)]
            raise SandboxError("injected concurrent name collision")
        return run(command, **kwargs)

    monkeypatch.setattr(n, "_run", raced_command)
    with pytest.raises(SandboxError, match="name collision") as raised:
        net.provision("agent-a", 100001, 1, 8080)
    assert kernel.tables and not kernel.links
    assert not any(command[:3] == ["nft", "delete", "table"] for command in kernel.commands)
    assert any("rollback not proven" in note for note in raised.value.__notes__)


@pytest.mark.parametrize("uid,slot,port", [(0, 1, 8080), (True, 1, 8080),
                                         (100001, 16384, 8080), (100001, 1, 65536)])
def test_network_bounds_precede_host_operations(kernel, uid, slot, port):
    with pytest.raises(SandboxError):
        n.HostNetwork().provision("agent-a", uid, slot, port)
    assert not kernel.commands


def test_unsealed_or_changed_host_policy_closes_admission(kernel):
    fence = n.HostEgress((n.EgressGrant(100010, "127.0.0.1", 9000),
                          n.EgressGrant(100010, "203.0.113.10", 443)))
    with pytest.raises(SandboxError, match="admission closed"):
        fence.verify()
    assert fence.seal()["sealed"]
    rules = kernel.tables[("inet", fence.table_name)]
    rules[-1]["rule"]["expr"][-1] = {"accept": None}
    with pytest.raises(SandboxError, match="differs"):
        fence.verify()
    assert fence.release()["host_policy_absent"]


@pytest.mark.parametrize("uid,address,port", [(0, "127.0.0.1", 80), (100001, "0.0.0.0", 80),
    (100001, "169.254.169.254", 80), (100001, "example.com", 443), (100001, "::1", 0)])
def test_host_grants_cannot_be_wildcard_root_or_metadata(uid, address, port):
    with pytest.raises((SandboxError, ValueError)):
        n.EgressGrant(uid, address, port)


def test_kernel_counter_values_do_not_hide_semantic_drift():
    expected = n.egress_policy("osw_test", ())
    actual = copy.deepcopy(expected)
    for index, item in enumerate(actual):
        body = next(iter(item.values()))
        body["handle"] = index
        for expression in body.get("expr", []):
            if "counter" in expression:
                expression["counter"] = {"packets": 123, "bytes": 1000}
    assert n._normalized(actual) == n._normalized(expected)
    actual[-1]["rule"]["expr"][-1] = {"accept": None}
    assert n._normalized(actual) != n._normalized(expected)


def test_host_egress_cleanup_retry_after_successful_delete_failed_readback(kernel, monkeypatch):
    fence = n.HostEgress()
    fence.seal()
    original = kernel.run
    deleted = False

    def run(command, **kwargs):
        nonlocal deleted
        if command[:3] == ["nft", "delete", "table"]:
            result = original(command, **kwargs)
            deleted = True
            return result
        if command == ["nft", "-j", "list", "tables"] and deleted:
            deleted = False
            raise SandboxError("injected post-delete readback failure")
        return original(command, **kwargs)

    monkeypatch.setattr(n, "_run", run)
    with pytest.raises(SandboxError, match="readback failure"):
        fence.release()
    assert fence._active and not kernel.tables
    assert fence.release() == {"host_policy_absent": True}
    assert not fence._active
