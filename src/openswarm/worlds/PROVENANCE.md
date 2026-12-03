# World implementation provenance

The deterministic engine and 14 built-in worlds originate in the author's earlier
private research harness (the lab), at commit `1e29369b4a48934dd6d9d6c537dbccfbc2944ff2`,
from `implementation/lab/harness/tasks/`. The author releases this copy under the
MIT licence in [`LICENSE`](../../../LICENSE); the predecessor itself is not published.

The modules below preserve the predecessor's world mechanics, deterministic RNG,
integer scoring, action rates, message routing, timers and frame throttling.
`engine.py` rejects any external bundle configuration and only loads the built-in
registry. `__init__.py` has an explicit registry with no optional imports.
The added `Engine.tick(t)` input records sequencer-assigned timer progress for
live replicas; existing `advance(t)` behavior and the historical fixtures remain
unchanged. New sequencers start their clock at world opening and only log ticks
when a timer is due.
`replay.py` retains the pure input reducer. `../replay.py` adapts the predecessor
recording verifier with stricter verification:
missing evidence, invalid input order, incomplete games and altered events fail.

The 14 directories under `fixtures/` are unchanged predecessor recordings.
They contain scripted agents, including hostile inputs; they are compatibility
fixtures, not fresh model results or a sandbox-security claim. Source SHA-256:

| Module | Original SHA-256 |
| --- | --- |
| `base.py` | `ae6f9d0f4b7e83cd9cf05a0ed5fe2543f338958e04dfd9d6277f32fde70dfbbf` |
| `channels.py` | `df4ae79b047a2616899463b88a6ff9117a65a9f94b9f6df896b652c3c8da0ca0` |
| `det.py` | `91d4d7f7b5c9f5602bdc04e04617ed25360e106b262e48d6353824097b70eb7c` |
| `engine.py` | `0533e5f1cf1c9e00073c79f8ecb3294206546dc0e5ba0ffa3cf709af80092d69` |
| `frames.py` | `9ef1bc3d37c3d265e70a7e28f486ec5a454dd2c7a9befe4e337f7bb2768ad044` |
| `jobs.py` | `f2bc47ae92e8e8827d3e1142ce0cfead29abc8f3c12ed53c9b52718863c3b7d2` |
| `market.py` | `75b5108fa67e96dafb5cdbe5dc31e420514dc7df8fa6596869828f4eccb6d9b5` |
| `recall.py` | `74da3940628f9f063c31f24c5f6d02db4024ad2c8387d56b6e1ac1beb5719a90` |
| `sites.py` | `c4ad9ecd473ceacbf5d62a2acae040f03f704b4a610f684b4ba9afb7337e9b00` |
| `research.py` | `571d2cb9b0ff20f0d6ed917a6b27712f4cdc190d96300d29048517e1066f232c` |
| `research_margin.py` | `2203234db756d0bb2780f518bc405320a987d20b63ffeea419bf0c018986d10e` |
| `research_strategies.py` | `d961c2e998c204af62bf91fb8ea56891f3fdc2a8558205aea1d6bbca3fb1e897` |
