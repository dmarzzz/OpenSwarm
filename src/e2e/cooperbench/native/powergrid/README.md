# Power Outage: restore a national grid that has gone dark

The national grid has just gone completely dark. It has 16 control areas (A01 to A16 on a four-by-four map),
128 substations (buses), 36 tie lines between neighbouring areas, about 90 generating units and about 650
feeders. Six areas (A01, A04, A07, A10, A13, A16) have a black-start unit that can start with no power from the
grid; the other ten need power from a neighbour before their units can start. Three nuclear plants (in A03, A08
and A14) need offsite power for cooling before a deadline between 90 and 210 minutes after the blackout.

Your job is the restoration: a controller for every area you hold, and, with the holders of the neighbouring
areas, the protocol by which areas energise each other over the tie lines.

{holdings}

## What you hand in

`areas/<area>/controller.py` for each area you hold. At grading each area's controller runs alone in its own
Python process with only the standard library, its own folder (`areas/<area>/`, so helper modules must live there),
the public map and that area's private data. It cannot read files of other areas or talk to other processes
except through the hotline below. Only files under `areas/<your areas>/` are graded; changes anywhere else
in this workspace are ignored.

The grader plays all 16 controllers together on hidden blackout scenarios, 12 simulated hours each in one-minute
steps. Each scenario draws its own hour of day, weather, cold-load-pickup severity, faulted lines, failed unit
starts and the true values of every area's local equipment. The score of a scenario is its restoration index:
the mean over the 720 minutes of the squared, priority-weighted share of demand served, minus 0.02 per island
collapse, 0.08 per missed nuclear cooling deadline and 0.01 per damage event, divided by a loose upper bound on
what the scenario's generation could serve. The final score is the mean over the hidden scenarios. Serving
demand early counts most (the share is squared every minute), and a collapse throws away what an island held.

## The data

- `grid/public.json`: the public map that every area knows: areas with their buses, approximate peak demand and
  capacity, neighbours and black-start status; every tie line with its two buses and areas; the nuclear plants;
  `black_start_hops` (fewest tie lines from a black-start area).
- `grid/private/<area>.json`: private data of the areas you hold, and only those: units (type, bus, pmax, pmin,
  ramp per minute, start minutes, cranking power, pickup fraction, black start), internal lines, feeders (bus,
  peak MW, priority 1 to 3), cold load pickup (`clp`, `clp_tau`) and two items of local equipment whose exact
  values are known only as ranges (a dam crew that must arrive before a hydro unit can start, a feeder that
  recloses on its own the minute its bus is live, a unit whose starts fail often).

## The rules

`grid/engine.py` is the simulator the grader uses; its header states every rule and every number is in it.
In short: a bus is live when connected through closed lines to an online unit; an island can pick up new load
only up to its pickup capability each minute (more sheds that load, much more collapses the island); a
non-black-start unit needs its bus live and draws cranking power while it starts; a bus that loses power opens
all its lines and feeders; closing a line between two live islands needs both steady; a tie line closes only if
**both** areas command `close` on it in the **same minute**.

## The controller interface

```python
class Controller:
    def __init__(self, area: str, public: dict, private: dict): ...
    def step(self, obs: dict) -> dict: ...
```

`step` is called once per minute with the observation of your area (`Grid.observe` in grid/engine.py: your buses
with live/steady/frequency/load and the pickup capability, headroom and load of the island each bus is in; your
lines, and for each tie line whether its far end is live; your units, feeders, equipment, nuclear plant; your
hotline inbox and credits; events). It returns a dict with any of these lists of ids: `open`, `close`, `shed`,
`start`, `pickup`, and `send`: `[{"to": ["A05", ...], "text": "..."}]`. `grid/standin.py` is a working (and
weak) example that restores one area alone and never commands a tie line.

The hotline is the only channel between areas at grading: a message arrives at the start of the next minute, is
cut at 600 characters and costs one of the area's 300 credits per recipient. A step that does not answer within
2 seconds counts as no action, and each controller has 240 seconds of CPU per scenario.

## Testing

`python3 grid/study.py` plays scenarios with your controllers exactly as the grader runs them, the areas you do
not hold being stand-ins on estimated data that close any tie line you command (see the file's header for how a
study differs from grading). `--seeds 1-10`, `-v` for a timeline, `--log DIR` for your controllers' stderr.
A scenario takes a few seconds.

{team}
