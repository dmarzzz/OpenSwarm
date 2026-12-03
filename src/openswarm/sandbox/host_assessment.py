"""Read-only production-host observations, deliberately separate from bootstrap.

Kernel sysfs cannot attest a cloud hypervisor's physical firmware, microcode,
SMT topology or memory hardware. Even all-green strings require operator review;
this helper never labels production untrusted multi-tenant admission verified.
"""
from pathlib import Path
import platform
import re


def validate_production_assessment(value: object) -> dict:
    """Accept bounded observations, never a claim of production admission."""
    expected = {"verified", "scope", "kernel", "architecture", "vulnerabilities",
                "blockers", "unverified", "status"}
    if type(value) is not dict or set(value) != expected:
        raise ValueError("invalid production-host assessment fields")
    if value["verified"] is not False or value["scope"] != "production-host-assessment":
        raise ValueError("production-host assessment cannot establish verified admission")
    for name, maximum in (("kernel", 256), ("architecture", 64)):
        if type(value[name]) is not str or not 1 <= len(value[name]) <= maximum:
            raise ValueError("invalid production-host assessment identity")
    statuses = value["vulnerabilities"]
    if type(statuses) is not dict or len(statuses) > 64:
        raise ValueError("invalid production-host vulnerability observations")
    for name, detail in statuses.items():
        if (type(name) is not str or not re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", name)
                or type(detail) is not str or not 1 <= len(detail) <= 512):
            raise ValueError("invalid production-host vulnerability observation")
    for name, minimum in (("blockers", 0), ("unverified", 1)):
        items = value[name]
        if (type(items) is not list or not minimum <= len(items) <= 65
                or any(type(item) is not str or not 1 <= len(item) <= 1024 for item in items)):
            raise ValueError("invalid production-host review observations")
    if not statuses and not value["blockers"]:
        raise ValueError("missing production-host observations cannot be clear")
    for name, detail in statuses.items():
        if (not (detail.startswith("Not affected") or detail.startswith("Mitigation:")
                 or detail.startswith("KVM: Mitigation:"))
                and name + ": " + detail not in value["blockers"]):
            raise ValueError("production-host vulnerability blocker was omitted")
    expected_status = "blocked-or-unknown" if value["blockers"] else "operator-review-required"
    if value["status"] != expected_status:
        raise ValueError("inconsistent production-host assessment status")
    return value


def unknown_production_assessment(architecture: str) -> dict:
    """Explicit absence of evidence from an older bootstrap-only worker."""
    return validate_production_assessment({
        "verified": False, "scope": "production-host-assessment", "kernel": "unknown",
        "architecture": architecture, "vulnerabilities": {},
        "blockers": ["worker did not report production-host evidence"],
        "unverified": ["complete Firecracker production-host recommendations"],
        "status": "blocked-or-unknown",
    })


def assess_production_host() -> dict:
    report = {"verified": False, "scope": "production-host-assessment",
              "kernel": platform.release(), "architecture": platform.machine(),
              "vulnerabilities": {}, "blockers": [],
              "unverified": ["physical host microcode/firmware and distribution security advisories",
                             "physical host SMT and memory hardware mitigations",
                             "complete Firecracker production-host recommendations"]}
    if platform.system() != "Linux":
        report["status"] = "blocked-or-unknown"
        report["blockers"].append("Linux production-host evidence unavailable")
        return report
    try:
        paths = sorted(Path("/sys/devices/system/cpu/vulnerabilities").iterdir())
        if not paths or len(paths) > 64:
            raise ValueError("missing or excessive kernel vulnerability entries")
        for path in paths:
            with path.open() as stream:
                value = stream.read(513).strip()
            if len(value) > 512 or not value:
                raise ValueError("invalid kernel vulnerability status")
            report["vulnerabilities"][path.name] = value
            if not (value.startswith("Not affected") or value.startswith("Mitigation:")
                    or value.startswith("KVM: Mitigation:")):
                report["blockers"].append(path.name + ": " + value)
    except (OSError, ValueError) as error:
        report["blockers"].append("kernel vulnerability evidence unavailable: " + str(error))
    report["status"] = "blocked-or-unknown" if report["blockers"] else "operator-review-required"
    return report
