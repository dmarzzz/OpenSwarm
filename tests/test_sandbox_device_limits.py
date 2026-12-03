from copy import deepcopy
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import pytest

from openswarm.sandbox.firecracker import Artifact, SandboxSpec, SandboxError
from openswarm.sandbox.device_limits import rate_limiter, validate_configuration
from openswarm.sandbox.host_assessment import assess_production_host, validate_production_assessment


@pytest.fixture
def configuration():
    artifact = Artifact(Path("/opt/input"), "a" * 64)
    spec = SandboxSpec("limit-test", artifact, artifact, 100000, 100000, 3)
    lease = SimpleNamespace(tap_name="sw-test")
    config = {
        "drives": [
            {
                "drive_id": "rootfs",
                "path_on_host": "/rootfs.ext4",
                "is_root_device": True,
                "is_read_only": True,
                "rate_limiter": rate_limiter(spec.io_bytes_per_second, spec.io_ops_per_second),
            }
        ],
        "network-interfaces": [
            {
                "iface_id": "eth0",
                "host_dev_name": lease.tap_name,
                "rx_rate_limiter": rate_limiter(
                    spec.network_bytes_per_second, spec.network_ops_per_second
                ),
                "tx_rate_limiter": rate_limiter(
                    spec.network_bytes_per_second, spec.network_ops_per_second
                ),
            }
        ],
    }
    return spec, lease, config


def test_exact_bounds_and_both_nic_directions(configuration):
    spec, lease, config = configuration
    result = validate_configuration(config, spec, lease)
    assert result["root_drive"]["bandwidth"]["size"] == 67108864
    assert result["network_rx"] == result["network_tx"]
    assert result["network_rx"]["bandwidth"]["one_time_burst"] == 0


def test_actual_fc_null_initial_burst_is_exact_zero_equivalent(configuration):
    spec, lease, config = configuration
    for bucket in config["drives"][0]["rate_limiter"].values():
        bucket["one_time_burst"] = None
    validate_configuration(config, spec, lease)


@pytest.mark.parametrize(
    "field,value",
    [
        ("io_bytes_per_second", 0),
        ("network_bytes_per_second", True),
        ("io_ops_per_second", -1),
        ("network_ops_per_second", 100001),
    ],
)
def test_disabled_or_unbounded_spec_refused(configuration, field, value):
    with pytest.raises(SandboxError):
        replace(configuration[0], **{field: value})


@pytest.mark.parametrize(
    "mutation",
    [
        "missing-drive",
        "writable",
        "extra-drive",
        "wrong-tap",
        "extra-nic",
        "no-rx",
        "no-tx",
        "no-ops",
        "zero",
        "burst",
        "wrong-refill",
        "bool",
    ],
)
def test_readback_drift_is_failure(configuration, mutation):
    spec, lease, original = configuration
    config = deepcopy(original)
    drive, nic = config["drives"][0], config["network-interfaces"][0]
    bucket = nic["tx_rate_limiter"]["bandwidth"]
    if mutation == "missing-drive":
        config["drives"] = []
    elif mutation == "writable":
        drive["is_read_only"] = False
    elif mutation == "extra-drive":
        config["drives"].append(deepcopy(drive))
    elif mutation == "wrong-tap":
        nic["host_dev_name"] = "sw-other"
    elif mutation == "extra-nic":
        config["network-interfaces"].append(deepcopy(nic))
    elif mutation == "no-rx":
        nic.pop("rx_rate_limiter")
    elif mutation == "no-tx":
        nic.pop("tx_rate_limiter")
    elif mutation == "no-ops":
        drive["rate_limiter"].pop("ops")
    elif mutation == "zero":
        bucket["size"] = 0
    elif mutation == "burst":
        bucket["one_time_burst"] = 100
    elif mutation == "wrong-refill":
        bucket["refill_time"] = 999
    elif mutation == "bool":
        bucket["one_time_burst"] = False
    with pytest.raises(SandboxError):
        validate_configuration(config, spec, lease)


def test_all_green_kernel_strings_do_not_attest_physical_host(tmp_path):
    entry = tmp_path / "example"
    entry.write_text("Not affected\n")
    with (
        patch("platform.system", return_value="Linux"),
        patch.object(Path, "iterdir", return_value=iter([entry])),
    ):
        report = assess_production_host()
    assert report["verified"] is False
    assert report["status"] == "operator-review-required"


def test_kernel_unknown_and_vulnerable_remain_blockers(tmp_path):
    entry = tmp_path / "example"
    entry.write_text("Unknown: Dependent on hypervisor status\n")
    with (
        patch("platform.system", return_value="Linux"),
        patch.object(Path, "iterdir", return_value=iter([entry])),
    ):
        report = assess_production_host()
    assert report["verified"] is False and report["status"] == "blocked-or-unknown"
    assert "Unknown" in report["blockers"][0]
    report["blockers"] = []
    report["status"] = "operator-review-required"
    with pytest.raises(ValueError, match="blocker was omitted"):
        validate_production_assessment(report)
