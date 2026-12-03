"""Pinned Firecracker 1.17 token buckets, checked through its live Unix API.

Buckets have one second's ordinary capacity and replenish at the declared rate;
one_time_burst is explicitly zero. Firecracker may allow a single oversized
operation, then throttle following operations: these are average rate controls,
not instantaneous byte ceilings. The read-only virtio root drive and both
NIC directions have independent byte and operation bounds. Scratch is separately
memory/inode bounded in the guest. These are not physical host disk quotas.
"""
from __future__ import annotations

import json

from .firecracker import SandboxError, _UnixHTTP


def rate_limiter(bytes_per_second: int, operations_per_second: int) -> dict:
    if type(bytes_per_second) is not int or type(operations_per_second) is not int \
            or not 65536 <= bytes_per_second <= 1024**3 or not 100 <= operations_per_second <= 100000:
        raise SandboxError("device rate limit outside bounded policy")
    return {"bandwidth": {"size": bytes_per_second, "refill_time": 1000, "one_time_burst": 0},
            "ops": {"size": operations_per_second, "refill_time": 1000, "one_time_burst": 0}}


def _object(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise SandboxError("duplicate Firecracker configuration field")
        value[key] = item
    return value


def _invalid(value):
    raise SandboxError("invalid Firecracker configuration number")


def _match(actual, expected):
    if type(actual) is not dict or set(actual) != {"bandwidth", "ops"}:
        raise SandboxError("device byte/operation limiter missing")
    for name in ("bandwidth", "ops"):
        bucket = actual[name]
        if type(bucket) is not dict or set(bucket) != {"size", "refill_time", "one_time_burst"}:
            raise SandboxError("device token bucket fields missing")
        # FC1.17 TokenBucketConfig::from converts initial burst0 to Option::None
        # (JSON null). Only that exact equivalent representation is normalized.
        normalized = {**bucket, "one_time_burst": 0 if bucket["one_time_burst"] is None else bucket["one_time_burst"]}
        if any(type(normalized[k]) is not int for k in normalized) or normalized != expected[name]:
            raise SandboxError("device token bucket differs from required policy: " + repr(bucket)[:512])


def validate_configuration(config, spec, lease) -> dict:
    """Validate an API readback. This pure check alone is not host attestation."""
    if type(config) is not dict:
        raise SandboxError("invalid Firecracker VM configuration")
    drives, nics = config.get("drives"), config.get("network-interfaces")
    if type(drives) is not list or len(drives) != 1 or type(drives[0]) is not dict:
        raise SandboxError("unexpected Firecracker drive configuration")
    root = drives[0]
    if root.get("drive_id") != "rootfs" or root.get("path_on_host") != "/rootfs.ext4" \
            or root.get("is_root_device") is not True or root.get("is_read_only") is not True:
        raise SandboxError("root drive binding or readonly state changed")
    drive_limit = rate_limiter(spec.io_bytes_per_second, spec.io_ops_per_second)
    _match(root.get("rate_limiter"), drive_limit)
    if type(nics) is not list or len(nics) != (1 if lease is not None else 0):
        raise SandboxError("unexpected Firecracker network interface count")
    network_limit = rate_limiter(spec.network_bytes_per_second, spec.network_ops_per_second)
    if lease is not None:
        nic = nics[0]
        if type(nic) is not dict or nic.get("iface_id") != "eth0" or nic.get("host_dev_name") != lease.tap_name:
            raise SandboxError("rate-limited NIC is not the owned TAP")
        _match(nic.get("rx_rate_limiter"), network_limit)
        _match(nic.get("tx_rate_limiter"), network_limit)
    return {"root_drive": drive_limit, "network_rx": network_limit if lease is not None else None,
            "network_tx": network_limit if lease is not None else None,
            "source": "live Firecracker /vm/config", "burst_window_seconds": 1}


def verify_device_limits(provider, handle) -> dict:
    if provider._active.get(handle.spec.vm_id) is not handle:
        raise SandboxError("device readback requires an owned live VM")
    connection = _UnixHTTP(handle.plan.api_socket)
    try:
        connection.request("GET", "/vm/config")
        response = connection.getresponse()
        body = response.read(65537)
        if response.status != 200 or len(body) > 65536:
            raise SandboxError("Firecracker device configuration readback failed")
        config = json.loads(body, object_pairs_hook=_object, parse_constant=_invalid)
        return validate_configuration(config, handle.spec, handle.network_lease)
    finally:
        connection.close()
