from dataclasses import replace
from types import SimpleNamespace

import pytest

from openswarm.sandbox.firecracker import SandboxError
from openswarm.sandbox.metrics import ResourceSample, _counters, _status_bytes, resource_delta, sample_resources


def baseline():
    return ResourceSample("vm-one", 100, "123", 8, 99, 1000, 2000,
                          10, 6, 4, 0, 1024, 2048, 512, 1024, 3)


@pytest.mark.parametrize("counter", ["usage_usec -1", "usage_usec 1\nusage_usec 2", "usage_usec nan", "usage_usec 1 2"])
def test_reject_malformed_or_duplicate_kernel_counters(counter):
    with pytest.raises(SandboxError):
        _counters(counter)


def test_process_rss_units_and_missing_fields():
    assert _status_bytes("VmRSS:\t12 kB\nVmHWM:\t15 kB", "VmRSS") == 12288
    for raw in ("VmRSS: 5 MB", "VmHWM: 10 kB", "VmRSS: 1 kB\nVmRSS: 2 kB"):
        with pytest.raises(SandboxError):
            _status_bytes(raw, "VmRSS")


def test_delta_measures_core_equivalent_and_lifetime_peak():
    first = baseline()
    last = replace(first, observed_start_ns=2000001000, observed_end_ns=2000002000,
                   cpu_usage_usec=500010, cpu_user_usec=500006, memory_current_bytes=1536)
    delta = resource_delta(first, last)
    assert delta["cpu_cores_used"] == .25
    assert delta["elapsed_seconds"] == 2
    assert delta["memory_lifetime_peak_bytes"] == 2048


@pytest.mark.parametrize("change", [{"pid": 101}, {"process_start_time": "124"},
    {"cgroup_inode": 100}, {"vm_id": "vm-two"}, {"cpu_usage_usec": 1},
    {"observed_start_ns": 1500}, {"observed_start_ns": 100}])
def test_delta_rejects_reuse_counter_reset_and_overlap(change):
    first = baseline()
    values = {"observed_start_ns": 3000, "observed_end_ns": 4000, **change}
    with pytest.raises(SandboxError):
        resource_delta(first, replace(first, **values))


def test_sample_rejects_caller_supplied_unowned_handle():
    provider = SimpleNamespace(_active={})
    handle = SimpleNamespace(spec=SimpleNamespace(vm_id="borrowed"))
    with pytest.raises(SandboxError, match="owned live"):
        sample_resources(provider, handle)
