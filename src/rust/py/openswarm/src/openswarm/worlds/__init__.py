"""The built-in worlds. `python -m openswarm.host <name>` runs one of them."""

from __future__ import annotations

from ..world import World
from .commons import Commons
from .cooperbench import CooperBench
from .echo import Echo
from .jobs import Jobs
from .market import Market
from .recall import Recall
from .research import Assembly, Audit, Blackout, Dispatch, Escrow, LabEcho, Quorum, Relay
from .research_margin import Dossier, Wildfire
from .sites import Sites

# Registry key -> world. A key equals the world's `name` (the task name written into its events and final state)
# except where two worlds share one: the lab's `echo` (LabEcho, name "echo") is registered as "lab-echo" because
# OpenSwarm's own `echo` world came first. The 14 lab worlds were ported from the lab at 1e29369b (slice C5).
BUILTIN: dict[str, type[World]] = {
    w.name: w
    for w in (
        Market,
        Commons,
        CooperBench,
        Echo,
        Sites,
        Jobs,
        Recall,
        Blackout,
        Relay,
        Assembly,
        Dispatch,
        Escrow,
        Audit,
        Quorum,
        Wildfire,
        Dossier,
    )
}
BUILTIN["lab-echo"] = LabEcho

__all__ = [
    "BUILTIN",
    "Assembly",
    "Audit",
    "Blackout",
    "Commons",
    "CooperBench",
    "Dispatch",
    "Dossier",
    "Echo",
    "Escrow",
    "Jobs",
    "LabEcho",
    "Market",
    "Quorum",
    "Recall",
    "Relay",
    "Sites",
    "Wildfire",
]
