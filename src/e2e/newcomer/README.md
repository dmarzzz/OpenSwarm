# Newcomer end-to-end test

The final acceptance in [WORLD_UX.md](../../docs/WORLD_UX.md) is a timed five-minute journey, run by someone
who has never seen OpenSwarm, that ends in a 50-agent real-model run with zero edge refusals. This directory
measures that journey in two ways. A scripted journey asserts each step against the contract, and a simulated
newcomer (an LLM agent) shows where a real first-time user gets stuck.

Both layers start from a clean machine: a fresh DigitalOcean droplet leased through `openswarm-cloud up
--no-setup` (`openswarm-cloud` is the author's own deployment tooling and is not published; pass its path with
`--cloud`, or adapt the lease steps to the copyable plugin in `src/examples/deploy/digitalocean/`), with nothing on it but Ubuntu 24.04. Every droplet goes down through `openswarm-cloud down`, with
the provider's 404 readback, even when a step fails. The provider key goes over SSH stdin or as a file path,
never on a command line, and every output is scanned for its bytes before it is kept.

## Layer 1: the scripted journey (`journey.py`)

```sh
# the target: WORLD_UX's verbs as written (expected mostly red today)
python3 -I src/e2e/newcomer/journey.py --mode contract --out OUT --ssh-cidr IP/32

# today's commands mapped onto the same journey (the run is a real N-agent firecracker run)
python3 -I src/e2e/newcomer/journey.py --mode baseline-current --out OUT --ssh-cidr IP/32 --agents 50 \
  --openswarm ~/clone-of-the-commit-under-test [--kit KIT --kit-digest HEX]
```

`--mode contract --client local --install-from BINARY` is the newcomer with only a prebuilt `openswarm`: the
`install` step copies BINARY into `OUT/newcomer/bin`, and every later step runs with that first on `PATH`,
`OPENSWARM_DEV_ROOT` unset and an empty `OPENSWARM_CACHE`, so the binary works from the tree it carries (host
workflow, catalog, SDK, kit source) and never from a checkout. `--sweep-on` adds a `sweep_on` step after `compare`:
two mock arms through `sweep --on TARGET` on the run's lease.

`--mode contract --client local --no-cloud --openswarm CHECKOUT` runs only the steps that need no provider key or
run host on this machine, with the `openswarm` on `PATH` and the caller's environment (`OPENSWARM_DEV_ROOT`, `uv`);
the cloud steps are recorded as SKIPPED. Without `--no-cloud`, `--client local` also runs `key set`, `run --on
TARGET --plan` and `run --on TARGET` (`--target`, default `do`, must be allowlisted on this machine, with its own
credential in the environment). Whatever happens, the journey ends with `openswarm down --on TARGET` and records
the plugin's claim and OpenSwarm's re-probe under `teardown`. The contract edit also sets `world.teams = "1xN"`
and keeps the spec's `sandbox.start_parallel` (eight concurrent cold starts since 2026-10-16).

`--openswarm` must be a committed checkout. Its `--ref` (default `HEAD`) is the newcomer's "fresh clone",
and in baseline mode it is also what `openswarm-cloud world` builds the kit from. The script prints a
scorecard and writes `OUT/scorecard.json`. Each step's log, bounded to 64 KiB and redacted, goes to
`OUT/steps/`.

| Step | Contract command | Baseline today | Budget (WORLD_UX) | Slice |
| --- | --- | --- | --- | --- |
| install | prebuilt binary (`--install-from` with `--client local`) | README Quickstart: rustup, uv, `just`, `uv sync`, `cargo build --release` | 120 s (assumed: "a first run builds nothing") | release |
| new | `openswarm new road-trust --from-lab mapnet-topo-stack-m1` (a lab experiment with a lab run, so `compare --lab` shows the lab's measures) | find the arm in `src/worlds/mapnet/specs/` and copy it | 0.2 s | 2 |
| params | `openswarm params` lists the knob with type, lab value, current value | read `world/task.py`'s docstring and defaults | 0.05 s | 1 |
| edit | set `world.params.inventedPenalty = 4`, `agents.count = N` in `openswarm.toml` | `sweep.py --set` | none | 1 |
| check | `openswarm check` | `openswarm check SPEC` | 1 s | 1 |
| check_typo | `inventedPenalt` is refused and names `inventedPenalty` | same, against today's `check` | 1 s | 1 (accept) |
| check_range | `inventedPenalty = 100000` is refused | same | 1 s | 1 (accept) |
| play | `openswarm play` prints standings, replay and a determinism verdict (timed warm) | `openswarm world test` twice under two `PYTHONHASHSEED`s, outputs diffed | 5 s | 2 |
| key | `openswarm key set openai` with the key on stdin | the key file path given to `openswarm-cloud` | 1 s | verbs |
| run_plan | `openswarm run --on do --plan` | none | 1 s | 4 |
| run | `openswarm run --on do`: completed, replay matched, 0 refusals | `openswarm-cloud world mapnet SPEC` from the operator's machine: build host, kit, run host, setup, run, export | 180 s cold | 4, 5 |
| compare | `openswarm compare runs/ --lab` labels each side derived or lab-equivalent | by hand: the spec header's lab score next to `task_final.combinedPct` | 1 s | 6 |
| sweep | `openswarm sweep --play --vary 'world.params.inventedPenalty=[1, 4]'`: matched seeds, both arms ok | contract only | none | 6 |
| sweep_invalid | an arm with `agents.count` off its teams is refused before anything is written | contract only | 1 s | 6 (accept) |
| compare_play | `openswarm compare runs/sweeps/* --lab` on the played arms | contract only | 1 s | 6 |
| repeat | `openswarm repeat <arm record> --plan` resolves by digest and says repeat is not replay | contract only | none | 6 |
| mod | `openswarm new road-mod --from mapnet --code`, `build`, `play --host-dev` | contract only | none | 7 |

Statuses:
- `PASS`: the contract holds.
- `NOT_IMPLEMENTED`: the binary does not know the verb (clap's "unrecognized subcommand"). The test goes on.
- `FAIL`: the verb exists but its exit code, output or evidence is wrong.
- `MANUAL`: baseline only. The step was done today, but with a workaround and no verb. It never counts as a
  contract pass.
- `SKIPPED`: a step this one needs failed.

In contract mode every verb is probed on its own. When `new` is missing, the test seeds `road-trust/` from
the catalog spec and records that in `facts.seeded_project`.

A baseline run passes its evidence checks when all of these hold:
- the export's `acceptance.json` has `export_acceptance_passed`;
- `world_replay_match` is true;
- the gateway's `spend.jsonl` and any edge `access*.jsonl` have no 4xx/5xx or `refused` lines.

It also records the first agent action (`witness/final.json` `firstActionMs`) and the call count.
The harness does not calculate or aggregate monetary costs. Historical scorecards retain their original fields.
The journey verdict is PASS only when every step is `PASS` and the timed steps add up to 300 s or less.

`missing_slices` in the scorecard lists the WORLD_UX build-order slices whose verbs are `NOT_IMPLEMENTED`.
Steps that exist but fail are in `steps[]` with their notes.

## Layer 2: the simulated newcomer (`persona/`)

```sh
python3 -I src/e2e/newcomer/persona/persona.py --out OUT --ssh-cidr IP/32 --openswarm ~/clone [--minutes 100]
```

The newcomer is Codex CLI (`codex exec --json`, model `gpt-6.1-sol`, its own empty `CODEX_HOME`). The
script reads its key from the key file into the child's environment, never onto argv. The agent gets only
these:
- a fresh 32 vCPU / 128 GB droplet with a fresh clone at `/root/OpenSwarm`;
- the provider key at `/root/.config/openswarm/openai.key` (0600);
- a local workspace holding only `README.md`, `./ds` and `./note`;
- the goal: "rerun the lab's mapnet experiment with inventedPenalty=4 on 50 real agents and compare it with
  the lab's result".

`./ds 'CMD'` ([ds.py](persona/ds.py)) is its only terminal to the droplet: a persistent working directory
and environment, with bounded, redacted output. It refuses any command that reads a file under `src/`
unless README.md links that file or it is a `.toml` spec, and it logs the refusal. Listing, running and
`--help` are allowed. `./note milestone|confusion 'text'` logs the agent's own milestones and points of
confusion.

The script then writes these files to OUT:
- `transcript.jsonl` (each command output trimmed to 2 KB);
- `commands.jsonl` (every droplet command with its exit code and time);
- `notes.jsonl`;
- `friction.md`, the report the agent writes itself;
- `persona.json`, which holds:
  - milestone times, from the log and from the agent's notes;
  - refused reads;
  - local commands that bypassed `ds`;
  - failed commands;
  - the teardown readback.

## Results

Each day's scorecards (`baseline/`, `contract/`) and the persona's `friction.md`, `persona.json` and
trimmed transcript are kept under `results/<date>/`. 2026-10-14 is the first measurement.

The four scripted scorecards checked in for 2026-10-14 pin source
`5a6a0ef568c91fe15e4545530a2595a28dbbd5a9`. Their native baseline runs use
Firecracker, Nanocodex and a real provider; they do not exercise the later Docker
prototype candidate `bff66df`. The contract mode also measures proposed WORLD_UX
commands that are not implemented. These results identify failures on that older
candidate, not acceptance or rejection of current main. The persona report names
its source and distinguishes runtime failures from harness/transport failures.

Preserve these original results when rerunning a newer candidate. In the archived
scorecards, missing exports can leave call counters at zero; those counters do
not establish that no provider requests occurred.
