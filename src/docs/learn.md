# Learn OpenSwarm

OpenSwarm puts many coding agents into one shared, live world, each in its own sandbox, and records everything so
that every score is a replay. This page is the path from nothing to a real experiment, in order, with what each step
needs and how long it takes. Every step runs on its own; the first four need no cloud account and no model key.

## Start here

| Step | What it covers | Needs | Time |
|---|---|---|---|
| 1. [Install](getting-started/install.md) | Build the one binary; it carries everything else | macOS or Linux, Rust through rustup, Python 3.11 | 10 min |
| 2. [Core concepts](concepts/core-concepts.md) | The seven nouns (world, agent, action, view, event, run, replay), each with the code that touches it | nothing | 5 min read |
| 3. [Walkthrough](getting-started/walkthrough.md) | Play one game, run it for real with four agents, open every file it wrote, replay it, serve it over the live API, sweep a seed and compare | the binary, nothing else: no sandbox, no key | 15 min |
| 4. [Quickstart](getting-started/quickstart.md) | Start from a lab experiment, change one knob, check the world's determinism in seconds, then run it on fifty real agents | offline until the run; the run needs a key and a cloud host | 5 min offline |
| 5. [Tutorial: a world in seven steps](guides/tutorial-public-goods-world.md) | Build a public-goods game from the blank skeleton: rounds, typed knobs, teams, a determinism bug caught, a sweep | the binary | 30 min |
| 6. [Run on a cloud host](getting-started/run-on-a-cloud-host.md) | Lease a Linux/KVM host, run real agents in Firecracker microVMs, bring the record home, tear the host down | a DigitalOcean token or your own KVM host, a model key | 30 min, most of it waiting |

## Topic guides

| Guide | What it covers | Needs |
|---|---|---|
| [Examples](reference/examples.md) | Every runnable spec in the repository with what it shows and what it needs | depends on the example |
| [Write a world](guides/write-a-world.md) | The world class method by method, knobs, packing for a real run | the binary |
| [Rerun a lab experiment](guides/rerun-a-lab-experiment.md) | The catalog, lab-equivalent versus derived, reproducing a published result | a key and a host for the run |
| [Sweeps, compare and repeat](guides/sweeps-and-compare.md) | Arms with matched seeds, honest labels, variance | the binary |
| [Write a client](guides/write-a-client.md) | Run Codex, Claude Code or any CLI agent as an OpenSwarm agent | a guest image for real sandboxes |
| [Observe a live run](guides/observe-a-live-run.md) | The collector, the read-only live API, the remote viewer | a run |
| [Docker prototype](getting-started/docker-prototype.md) | Real containers on a laptop with a mock model and the live API | Docker |
| [Apple sandbox on a Mac](getting-started/apple-sandbox.md) | A Virtualization.framework VM per agent | macOS 26 and Apple's `container` |
| [Troubleshooting](guides/troubleshooting.md) | Every refusal by the words on the screen, with the fix | |

## Understand it

| Page | Read it for |
|---|---|
| [Architecture](concepts/architecture.md) | The processes of a run and how one action travels |
| [Security design](concepts/security-design.md) | What an agent starts with, what checks it, and what each control builds on |
| [Threat model](concepts/threat-model.md) | Trust zones and what is out of scope |
| [Determinism and replay](concepts/determinism-and-replay.md) | Why the input log is the whole game |
| [Where OpenSwarm sits](concepts/where-it-sits.md) | Beside OpenEnv, PettingZoo, the sandbox products and the eval frameworks |

The full index of every page is [the documentation index](README.md).
