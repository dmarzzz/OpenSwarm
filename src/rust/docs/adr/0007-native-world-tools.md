# 0007. Native world tools: a typed catalog delivered as function tools by an OpenSwarm-owned client

Status: draft, v3 (2026-10-16)

## Context
An agent reaches the world through six `swarm` verbs (`rules`, `view`, `act`, `say`, `messages`, `wait`) or the same
tools over `/mcp`. Every world action travels through one untyped envelope, `act '{"a": ...}'`; `rules` returns a
paragraph and a `{action: one line}` map; no verb answers "what may I do right now"; a refusal is prose. The pinned
nanocodex shows the model two tools, a JavaScript `exec` cell and a cell `wait`, so every world action is a shell
command inside a script. In the last real run (commons, 5 gpt-6-luna agents, 300 s, apple sandbox on a Mac,
2026-10-14) 351 model calls carried 9,126 `exec` calls and no function call.
The survey in `notes/research/agent-tool-surface/reports/` (2026-10-16, 139 sources) found no source that defends the
untyped envelope; native schemas gave 0.8 % invalid actions (GameWorld) against 8 to 50 % of games with errors under
text tokens (MINDGAMES); a legal-action list moved return from 0.45 to 0.75 in the one controlled ablation; OpenAI
says "fewer than 20 functions at the start of a turn" and Anthropic 3 to 4 sentences per description. Codex, read at
commit 5009a99, keeps a fixed registry of schema-bearing function tools serialised straight into `tools[]`, delivers
mail into the context only after a tool call, and offers `wait_agent` (min 10 s, default 30 s). nanocodex pins the
same standard tools byte for byte and registers further tools through `Tools::tool(impl Tool)`, without MCP.

## Decision
- D1 Typed catalog: manifest api 3 `actions` (name, 3 to 4 sentence description, JSON Schema 2020-12 with at most
  7 properties, one example, `readOnly`); at most 16 per world; the engine validates before `World.act`
  (`invalid_args` with the field); api-2 bundles get one-liners and an open schema.
- D2 `GET /world/rules` serves `catalog` (`openswarm.catalog.v1`) and `catalogSha256` in manifest order.
- D3 `openswarm-agent`, launch id `native`, built on the owner's nanocodex fork at the pinned commit: one function
  tool per action (`strict: false`), the coordination tools `send_message`, `view_world` (Codex names), the standard tools
  `exec_command`, `write_stdin`, `apply_patch`, `update_plan`; each world call is one request to the forwarder; the
  gateway policy already admits it. Default client stays `nanocodex` until S2, then `native`.
- D4 Legality: `GET /world/can`, and `can` in every `view_world` and wake, with `ok` or `closed | budget | rate | role |
  world`; the engine answers the first three, a world may implement `can(agent, action)`; the tool list never changes.
- D5 Typed refusals `{ok: false, code, field?, error, cursor}`, ten codes; `task.refused` gains `code`; no retry.
- D6 Boundary delivery: after every tool call the client reads new mail and appends one `message` item (role user)
  per message in the Codex header format; nothing enters mid-generation; the inbox stays the source of truth.
- D7 No wait or messages tool: the agent ends its turn; its client waits on `/world/wait` at zero tokens and a wake
  opens a new turn in the same conversation (Codex's model); past `compactAtTokens` a fresh episode starts.
- D8 Say guards in the engine: `dedupe` (same text and recipients in 60 s), `unanswered` (more than 4 in a row).
- D9 The conversation is the memory within an episode; across episodes notes capped at 8 KiB with a rewrite asked, never truncated; a client-written `episode-N.json` digest cited by
  the next developer message.
- D10 `/mcp` and `mcp.rs` removed; `MCPWorld` and the codex, claude and pi recipes are legacy `command` clients.
- D11 Ablations on one world, model and seed: tool shape, `can` shown or hidden, mail delivery, polling, digest.
- D12 Roadmap: compaction in place, context forking, shared and lasting agent-built tools, priced polling.
- D13 Two tool classes. System tools (coordination and standard) are OpenSwarm's, identical in every world, listed
  first; world tools are the author's actions, listed after. `send_message` is a system tool; channels set its reach.
- D14 Each owner writes its tools' context: OpenSwarm the system tools' text; the author each world tool's
  description, property descriptions, example and rules, checked at load (2 to 6 sentences, example validates).
- D15 Agent-built tools: programs written in `/work` with the standard tools act through the `swarm` CLI with the
  agent's identity, budgets and codes; they last for the run, not between episodes as processes, and are not shared.

## Consequences
- One schema check, one `can` computation and one message read per tool call join the agent path; all unmeasured as
  of 2026-10-16. The ADR-0005 harness measures `native` against `nanocodex` at 50 agents before S2 merges (C1).
- At most 22 tool definitions per request (2 to 4 k tokens, cached) replace an 8,249-char `exec` description.
- Reads stay non-events and `pollsEmpty` lives outside engine state, so replay is unchanged; records before S1 are
  compared without `code`.
- Each wake resends the whole conversation (cached prefix); context growth is bounded by `compactAtTokens`.
- Refusals by code, messages read and empty polls become record queries, which is what the ablations need.

Full ADR, with the data types, figures, flows and tests: `artifacts/native-world-tools-adr/` (source
`src/reports/native-world-tools-adr/`). Sources: `notes/research/agent-tool-surface/`. Shipping plan after approval:
`src/rust/docs/roadmap/0007-native-world-tools/`.
