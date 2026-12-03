# 0003. Our own small gateway instead of LiteLLM + Postgres

Status: accepted for v0.1 (2026-10-13); revisit with measurements (roadmap "Later")

## Context
The design note chose LiteLLM with Postgres for now and opened an issue to find something lighter. LiteLLM needs
Postgres for virtual keys and spend, is a large Python dependency on the trust boundary, and had malicious releases on
PyPI (1.82.7, 1.82.8, 2026-03-24).

## Decision
Ship a small Rust gateway inside the `openswarm` binary. Virtual keys are unnecessary: the edge already knows the
agent. The gateway keeps the lab gateway's booking rules, writes `spend.jsonl`, and has a mock model for runs with no
spend.

## Consequences
- No Postgres, no Python on the host's hot path, one process holding the key.
- We own provider format drift (OpenAI Responses/Chat, Anthropic Messages). Passthrough keeps that small: we parse
  only `model`, `max_*tokens`, `stream` and the usage block.
- LiteLLM remains usable as an upstream (`gateway.upstream = "http://..."`) for teams that already run it.
