"""Frozen condition semantics shared by the pilot and exporter confirmation.

The original pilot keeps metrics running in both modes and toggles diagnostics.
The confirmation toggles the metrics stack and never enables host diagnostics.
These experiments must not be confused when accepting or comparing evidence.
"""

PILOT = "instrumentation"
CONFIRMATION = "exporter-confirmation"


def kind(config):
    value = config.get("experiment", PILOT)
    if value not in (PILOT, CONFIRMATION):
        raise ValueError("unknown metrics experiment")
    return value


def conditions(config, mode):
    if mode not in ("on", "off"):
        raise ValueError("unknown metrics condition")
    if kind(config) == CONFIRMATION:
        return mode == "on", False
    return True, mode == "on"


def allocation(config=None):
    confirmation = kind(config or {}) == CONFIRMATION
    count, prefix = (48, "metricsconfirm") if confirmation else (24, "metricstrace")
    return [
        {
            "index": i,
            "pair": i // 2 + 1,
            "mode": ("off", "on", "on", "off")[i % 4],
            "run": f"{prefix}-p{i // 2 + 1}-" + ("off", "on", "on", "off")[i % 4],
        }
        for i in range(count)
    ]
