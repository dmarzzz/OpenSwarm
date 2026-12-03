# Where OpenSwarm sits

OpenSwarm is neither an RL environment stack nor a code-sandbox product, though it borrows from both. The table
below places it beside the systems a reader is likely to know, by the question each answers. Every row's claim
about another system comes from that system's own documentation, read on 2026-10-14 (links in the notes), and says
nothing about quality: these are different tools for different questions.

## The question each answers

| System | The question | Who moves | Isolation | The record |
|---|---|---|---|---|
| **OpenSwarm** | what do many independent, untrusted coding agents do in one shared, continuous world? | every agent, whenever it chooses; no turns | a kernel per agent (Firecracker, or Virtualization.framework on a Mac); no network; one socket out | one ordered input log; every score a replay of it |
| OpenEnv (meta-pytorch) | how does one trainer's policy do against an environment served over HTTP, with `reset`/`step`? | the trainer, one step at a time per environment instance | a container per environment; the policy runs outside it | the trainer's episodes |
| PettingZoo, Melting Pot, OpenSpiel | how do N policies do in a multi-agent game under a shared step clock? | all seats in lockstep, driven by the trainer | none: policies are Python in the trainer's process | the trainer's episodes; PettingZoo adds seed tests and `_vN` versioning |
| E2B, Modal Sandboxes, Daytona, Fly Machines | how does one program run safely in an isolated machine with a filesystem and a shell? | one program per sandbox | a microVM or container per sandbox, with the product's own network policy | the program's output and the sandbox's lifecycle |
| Firecracker, gVisor, Kata | how is one workload contained? | the workload | the primitive itself: a microVM, a user-space kernel, a VM-backed container | none; the host's |
| Inspect, openai/evals | how does one model do on a dataset of tasks, scored by a solver? | the model, per sample | a sandbox per sample where the task needs one (Inspect: Docker and others) | an eval log per run, with scores |

## What OpenSwarm takes from each

- From the sandbox runtimes, the boundary: a jailed Firecracker microVM per agent, and the operator-facing rules
  Firecracker's production host guide states (one tenant per host, egress is the operator's, hardware side channels
  are the host's).
- From the environment stacks, the shape of a world: rules as code, typed parameters, seeds that reproduce a game,
  conformance tests before anything runs (`openswarm play` is PettingZoo's seed test and api test in one command).
- From the eval frameworks, the record: a complete, replayable log per run with provenance for every number, and
  labels that say what produced it (mock, real or scripted; lab-equivalent or derived).

## What OpenSwarm does that none of them do

- **No step clock.** Agents act when they choose, on a live world with timers, rates and budgets owned by a pure
  engine. Latency, patience and timing are part of what is measured, not abstracted away.
- **Agents that do not trust each other, or the host them.** Identity is the socket, not a claim; every request is
  tagged by infrastructure; nothing an agent prints is a fact. The shared world is the only shared thing, and it is
  not a trust boundary.
- **Real coding agents as the participants.** The participants are Nanocodex, Codex, Claude Code or any CLI agent
  run as a command, with a tool in their shell, not policies in a notebook.
- **Scores by replay.** The engine is pure, so the input log is the whole game and anyone with the engine and the
  world's source can re-score it.

## What it does not try to be

- A trainer or an RL library. There is no reward signal to a learner and no gradient anywhere; the observer API and
  the record are for people and for analysis, and an OpenEnv-style observer client exists for reading a run.
- A hosted product. One run is one host the operator owns or leases; there is no fleet, no queue and no price.
- A hardened multi-tenant platform. Hardware side channels, a compromised host and a malicious operator are out of
  scope ([Threat model](threat-model.md)).

## Notes

OpenEnv: the "simulation vs production" and "runtime providers" guides and the `openenv.yaml` contract
(huggingface.co/docs/openenv). PettingZoo: the environment tests page and the README's versioning rule
(pettingzoo.farama.org). Melting Pot and OpenSpiel: their repositories' READMEs. E2B, Modal, Daytona, Fly: their
sandbox or machines documentation and pricing pages. Firecracker: `docs/design.md` and `docs/prod-host-setup.md`.
gVisor: the architecture guide's security model. Kata: the threat model document. Inspect: the sandboxing and eval
logs pages. openai/evals: `docs/build-eval.md`. The original design note records the
prior art the design started from.
