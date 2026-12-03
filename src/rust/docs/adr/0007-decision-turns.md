# 0007. Decision turns: worlds mark when an agent thinks, agents think in turns

Status: pending approval (2026-10-16). Built and run on branch `codex/autonomous-civilization-poc` (issue #10);
nothing here is on main until approved.

## Context
The autonomous civilization world asks for a hybrid mode: the world runs the routine and model agents
decide only at meaningful points. A proof of concept ran that world on DigitalOcean three times on 2026-10-16
(seed 42, 600 game s, 9 agents, g-16vcpu-64gb sfo2). The world raises decision points as `task.decision` events with
a wake on the agent's `mine` topic, and its view lists the pending reasons. With 9 nanocodex agents on gpt-6-luna
in today's loop mode (r1016-220232), each agent ran 1 to 4 episodes for the whole game and polled the world itself:
1,667 model calls, 67.8M input tokens, and 73% of calls (70% of input tokens) followed no new decision. Nothing in
the record joins a model call to the decision it answered, and the default of 12 episodes ends a runner mid-game.

## Decision
1. Decision points become an SDK primitive: `eng.decide(agent, reason)` emits `task.decision {reason, pending}`
   and wakes `(agent, mine)`; the view key `decisions` is reserved for the pending list. Worlds opt in.
2. Turn mode: `agents.turns` (bool, default false). True: the runner waits between episodes only on `mine`,
   `messages` and `closed`, the prompt asks for one turn (look, act at most a few times, stop), and
   `agents.episodes` is a ceiling, default 1000 with turns. False is byte-identical to today.
3. The episode fact carries the runner's `cursor` and `woke` as guest claims. Every root fact variant is
   round-tripped through the guest frame, the protocol allowlist and the lifecycle structural check in one test.
4. Per-call attribution: the world server appends `{at_ms, agent, request, route, cursor}` to `served.jsonl` for
   each view or wait answer, keyed by the edge's request id (needs issue #8 A11). `attribution.json` v2 joins each
   model call to the last cursor its agent was served, and so to the decisions it answered. The episode summary
   (v1) and a clock-join fallback stay, labelled.
5. The civilization world lands in the catalog with calibration, learning, proposals and groups, and a
   turn-mode spec.

## Consequences
- Measured on the same workload with turns (r1016-224009): input tokens 67.8M to 10.8M, calls 1,667 to 1,068,
  decisions with no turn 285 to 3; replay matched; the economy came out no worse. One run per arm.
- Nothing is added to an agent's path; `served.jsonl` is one append per view or wait (about 0.4 MB for E2E-2,
  derived).
- Open: real agents used no proposal, group, delegation or teaching in either run and coordinated by message, which
  the world cannot see; messages join the attribution next (record side). Dynamic roster and moving the game
  server off the host stay deferred: the world program costs 8.5 s for a 600 s game at 101 scripted agents.

Full ADR with the evidence, data types, figures and decisions D1 to D10: `artifacts/decision-turns-adr/`
(source `src/reports/decision-turns-adr/`). Evidence and code: branch `codex/autonomous-civilization-poc`,
`src/worlds/autonomous-civilization/evidence/` and `notes/civ-poc/PLAN.md`.
