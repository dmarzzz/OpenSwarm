"""Trusted deterministic shared worlds; no agent or extension code executes here."""
from .jobs import Jobs
from .market import Market
from .recall import Recall
from .sites import Sites
from .research import Assembly, Audit, Blackout, Dispatch, Echo, Escrow, Quorum, Relay
from .research_margin import Dossier, Wildfire

TASKS = {world.name: world for world in (
    Market, Sites, Jobs, Recall, Echo, Blackout, Relay, Assembly,
    Dispatch, Escrow, Audit, Quorum, Wildfire, Dossier,
)}

from .engine import Engine  # noqa: E402

__all__ = ["Engine", "TASKS"]
