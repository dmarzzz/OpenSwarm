# Running a swarm

For the common macOS/Linux fast-prototyping path, see the [Docker prototype guide](../../docs/DOCKER_PROTOTYPE.md). The launcher includes the collector and standard data API. Docker runs are explicitly prototyping use only.

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

`openswarm run <spec.toml>` does a whole run: it checks the spec, starts the host processes and every sandbox,
proves each guest's confinement, opens the world, watches it to its close, tears everything down with proof, replays
the record and writes a one-page report. Code: `bin/openswarm/src/run.rs`, `crates/openswarm-record`. SPEC §3.1,
§3.5, §3.8.

```sh
openswarm doctor examples/market-8.toml     # what this spec needs; one FAIL line per thing to fix
openswarm run examples/market-8.toml        # prints the run directory and a one-line summary
openswarm replay runs/<id>                  # again, any time: replay.json, exit 1 on a mismatch
openswarm report runs/<id>                  # report.md again, from the record alone
openswarm play market --agents 8           # a world author's loop: no edge, no sandboxes, a simulated clock
```

## The spec

A TOML file; unknown keys are refused. `examples/` has one per use: `rehearsal-50.toml` (process), `market-8.toml`
(apple), `market-8-linux.toml` (firecracker), `nanocodex-4.toml` (real models through the gateway).

```toml
name = "market-8"              # 1..48 of [A-Za-z0-9._-]; the run id is <name>-<UTC stamp>

[world]
name = "market"                # one of the 16 built-ins (docs/WORLDS.md), or path/to/world.py:Class (relative to the spec)
seed = 7
duration_s = 120
standings_every_s = 10
params = {}                    # the world's parameters over its defaults
budget = {}                    # actions, perSecond, burst
channels = {}                  # topology, public, messageBudget, maxChars, inbox
teams = "2x4"                  # "KxN", "all", or {team = [agents]}

[agents]
count = 8
client = "scripted"            # scripted | nanocodex | command
policy = "greedy"              # scripted: the world's stub policy
model = "gpt-6-luna"           # model clients; the id the pinned nanocodex accepts
command = ["codex", "exec", "{prompt}"]   # client = "command": an argv template, no shell (docs/GUEST.md)
episodes = 12
episode_timeout_s = 86400      # default 24 h: an episode ends at the close, not at this bound
overrides = [{from = 1, to = 2, policy = "hostile"}]   # 1-based, inclusive

[sandbox]
kind = "apple"                 # firecracker | apple | docker | process; required, no fallback
reason = "..."                 # required for docker and process
image = "openswarm-guest:dev"  # a tag or @sha256 reference; resolved to a digest once per run
cpus = 1
memory_mib = 512
start_parallel = 8             # sandboxes starting at once

[gateway]                      # needed by any model client
mode = "mock"                  # mock | openai | anthropic | upstream
key_file = "~/.config/openswarm/keys/openai.key"   # what `openswarm key set openai` writes; 0600; read by the gateway only
rpm = 30
models = []                    # the allowlist (default: agents.model)

[limits]
edge_rps = 20
edge_burst = 40
pids = 256
```

The gateway records raw token usage and request outcomes. It does not calculate
token costs or enforce monetary limits; removed monetary settings are rejected.

Agents are `agent-1 … agent-N` in the world and `local/agent-N` at the edge and the gateway (SPEC §3.2). `stubMoves` is
on when any agent is scripted or the gateway is the mock, so the scripted client and the mock model have a move to
play.

## What `run` does

1. **Check.** The spec parses and passes `check()`; every agent's client is one the guest has; model clients have a
   gateway; the key file (if any) is a private regular file; the world resolves. Running as root is refused (one user
   per host process is not built yet; the manifest records `hostUsers`).
2. **Directories.** The run directory `runs/<name>-<UTC stamp>/`, and a private socket directory (`/tmp/os-<random>`,
   0700, made exclusively; unix socket paths must stay under 104 bytes) holding the sockets and the edge secret (32
   random bytes, hex, 0600). It is removed at the end; the secret never enters the record.
3. **Host processes,** each `openswarm <sub>` in its own process group (Ctrl-C reaches the orchestrator only), stderr
   to `logs/<name>.log`: the gateway (if the spec has one; ready when its socket answers), the world server (ready line
   on stdout; it starts the world program), the edge (ready line; for `process`, the per-agent ports).
4. **Preflight.** The host's probe 9 (an untagged `/v1/models` at the gateway's socket is refused). The provider
   prepares the image once (its digest is recorded), then starts every sandbox, at most `start_parallel` starting at
   once. Every fact goes to `facts.jsonl`, every probe to `probes.jsonl`, start and ready times to `timings.jsonl`. If
   a sandbox does not start, any probe fails, a guest ends before it is ready, or a guest is not ready within
   `--ready-timeout-s` (180), the world is **never opened**: it is closed with reason `preflight failed`, the endgame
   runs, and the run exits 1 with the reason in the manifest and the report.
5. **Open and watch.** `POST /control/open`. The world closes on its time limit; when every agent's runner has ended
   (`done`), the orchestrator closes it with `all agents done`; Ctrl-C or SIGTERM closes it with `interrupted by the
   operator`. A host process that dies stops the run.
6. **Endgame.** The guests see the close and their runners end; the orchestrator waits up to `--endgame-timeout-s`
   (60) for every `done` and `survivors`, stops every sandbox with proof (the provider's read-back), then stops the
   edge, the gateway and the world server (SIGTERM, then SIGKILL after 15 s). For `process`, each agent's client log
   is copied into `logs/` (1 MiB each).
7. **Record.** `replay.json` (below), `manifest.json`, `report.md`. Stdout gets two lines: the run directory and the
   summary, e.g. `ok: 8 agents (8 acted), closed: time limit, replay match, survivors 0, top agent-8`.

The exit status is 0 only when the world opened and closed, replay matched, nothing survived and every stop was
proven.

**Apple cold start is slow, not hung.** With `container` 1.5.0 and 8 guests starting in parallel, each guest takes
about 7–10 s from its start to `ready` (7.5 s p50 on an M1 Max, `docs/BENCHMARKS.md`). Almost all of it is the
`container run` call (7.3 s p50; the host `start` timing); inside that, the guest kernel takes about 4.3 s to reach
`swarm-init`, and `swarm-init` to every probe passed is about 0.26 s. `timings.jsonl` has each part per agent.

## The run directory

| File | What |
|---|---|
| `spec.toml` | the spec as given |
| `config.json` | the engine config (agents, teams, params, budget, channels, `durationS`, `stubMoves`, `policies`) plus `clock.epochMs` |
| `world.json` | how the world program was started: `argv`, `via` (`dev`: `uv run --project <repo>/py/openswarm python -m openswarm.host <world>`; `installed`: `openswarm-world <world>`), and the sha256 of its source |
| `gateway.json`, `edge.json` | the host processes' configs (paths only; never the key or the secret) |
| `inputs.jsonl`, `events.jsonl`, `final.json`, `stats.jsonl` | the world server's record (SPEC §3.8) |
| `spend.jsonl` | raw token usage and request outcomes, one line per model call, derived from `ledger.jsonl` and reconciled into its seal; the filename is retained for compatibility and contains no calculated money |
| `ledger.jsonl`, `ledger.lock`, `ledger.json`, `ledger-detail.json` | the gateway's durable journal, its owner lock, and the sealed summary (docs/GATEWAY.md "Finalization"); the run directory must be on a local filesystem (`ext4`, `xfs`, `btrfs`, `apfs`, `overlay`): `tmpfs` and network filesystems are refused, so keep run directories under `.runs/`, not `/tmp` |
| `access.jsonl` | the edge's: one line per request |
| `facts.jsonl` | every fact from every guest, with `agent` and `atMs` |
| `probes.jsonl` | every probe: `agent` (`host` for probe 9), `name`, `ok`, `detail` |
| `timings.jsonl` | `{agent, source, phase, ms}`: host `start` (the provider's start call), host `ready` (start → ready), and the guest's own `boot`, `ready`, `runner-start`, `runner-exit` |
| `replay.json` | `{match, events, inputs, firstMismatch?, error?, world}` |
| `manifest.json` | versions and git commit, outcome (`ok`, `phase`, `why`, `closeReason`, `opened`), sandbox and image digest, `hostUsers`, the world record, sha256 of the binaries and the world program, stop proofs, and the sha256 of every other file (all but `manifest.json` and `report.md`) |
| `report.md` | one page: what ran, timings (start → ready p50/max, game length), standings (top 10 and teams), refusals by reason, messages, model usage by agent and total, edge 429s, probes, replay, survivors |
| `logs/` | `world.log`, `edge.log`, `gateway.log`, `world-program.log`, `replay-world-program.log`; for `process`, `agent-N.log` and `agent-N.runner.log` |

## Replay

`openswarm replay <run>` starts the world the trusted registry resolves for the name in `world.json` (never the
recorded command; a record from another checkout replays through this checkout's registry or is refused),
feeds `inputs.jsonl` to a fresh engine with `config.json`, and compares every event and
the final state with the record, byte for byte after canonical JSON (SPEC §3.5). A game the inputs leave open is
advanced to its time limit; a game closed before it opened (preflight failed) is closed with its recorded reason.

## Doctor

`openswarm doctor [spec.toml] [--provider P] [--image I] [--runs DIR] [--json]`: with a spec, what that spec needs;
without one, the native provider (`apple` on macOS, `firecracker` on Linux). One line per check, `ok` or `FAIL` with
the fix; exits 1 if anything fails. Checks: OS and architecture; the spec parses and its agents resolve; the
provider's own checks (docs/SANDBOXES.md); the guest image; for `process`, the host `swarm` binary; the world host
(`uv` and Python with the SDK in a checkout, else `openswarm-world` on `PATH`); free disk where runs go (≥ 15 GiB);
the gateway's key file (exists, a regular file, 0600; it is never read or printed).

## Play

`openswarm play [WORLD|SPEC] [--agents N] [--seconds S] [--policy P] [--seed K]` (default: `./openswarm.toml`; the old
name `openswarm world test WORLD` still works) runs the world program against the real engine with native scripted
agents: every 100 simulated ms, each agent whose rate allows plays its view's `stubMove`; an agent with nothing to
play waits for a wake (its id, team or everyone) and otherwise looks again after 1, 2, 4 and then every 8 simulated
seconds. A spec's knobs, teams, budget and channels are played as written, after `openswarm check`'s checks. The
game is played twice, under `PYTHONHASHSEED` 0 and 1, every event and the final state are diffed (the determinism
verdict), and the first game's inputs are replayed through a fresh world (the replay verdict). It prints the
standings, both verdicts and the timings, and exits 1 on a world failure or either verdict failing. The world runs
in a host subprocess from this checkout (`uv`), not in a world guest, and the output says so: built-in and catalog
worlds (this checkout's pinned sources) play this way; any other world file only with `--host-dev`, for your own
code. Playing custom worlds in a world guest is not done yet.

Projects: `openswarm new NAME --from WORLD | --from-lab LAB_ID [--arm ARM] | --blank` (or `openswarm init` in a
directory) writes `openswarm.toml` (this spec format; a catalog world is named by its entry file in this checkout)
and `openswarm.lock` (the world's api 2 bundle digest, the base world, the SDK source digest, the lineage). `openswarm params [WORLD|SPEC]` prints the world's typed
knobs (src/docs/WORLD_UX.md, "World schema").

## Sweep, compare, repeat, build

`openswarm sweep [SPEC] [--vary KEY=JSON_LIST] [--set KEY=JSON] [--seeds JSON_LIST] [--plan | --out DIR | --play]`
expands the spec's `[[sweep]]` tables into arms, validates every arm before anything is written or run, and runs
them one after another with matched seeds; `runs/sweeps/<name>-<t>/sweep.json` records each arm.
`openswarm compare RUNS... [--lab] [--json]` puts runs, play records (`play --record DIR`) or a sweep side by side and
labels each lab-equivalent or derived (from the verified record) and mock, real or scripted.
`openswarm repeat RUN [--plan]` is a new run of the same spec and world resolved by digest from the content store
(`~/.cache/openswarm/cas`, `OPENSWARM_CAS`), never from recorded paths; `replay` is the bit-for-bit verb.
`openswarm build [SPEC]` packs the project's world (a code mod flattened with its base, `new NAME --from WORLD --code`)
into `build/bundle.json`. src/docs/WORLD_UX.md, "Status", has the details.

## Tests only

`OPENSWARM_TEST_FAIL_PROBE=<probe name>` together with `OPENSWARM_TEST_HARNESS=1` makes the `process` provider report
that probe failed (and the run refuses any other provider while it is set), so the preflight path can be proven end to
end. Without the harness flag the variable is ignored (with a note on stderr), so it can never change a real run; with
it, it can only stop a run, never let one start. `OPENSWARM_SWARM_BIN` names the host `swarm` binary for `process`
(default: beside `openswarm`); `OPENSWARM_GUEST_IMAGE` (or `run --image`) overrides `sandbox.image`.

## Journeys

`just e2e` builds `openswarm` and `swarm` in release and runs `tests/e2e/`. Evidence lands under
`$OPENSWARM_EVIDENCE_DIR/e2e/<test>/` (the justfile's default: `.runs/rust-migration/evidence/<stamp>/`): the command, stdout, stderr, `summary.json` and the run directory under `runs/`.

| Journey | Proves |
|---|---|
| `test_rehearsal` | `examples/rehearsal-50.toml` (process): the run completes, replay matches, all 50 agents acted, 0 survivors |
| `test_apple_market8` | `examples/market-8.toml` (apple; skipped without macOS 26 and `container`): 8 × 14 probes ok, replay matches, every agent acted, start → ready recorded. Uses `OPENSWARM_GUEST_IMAGE` or builds one and deletes it |
| `test_preflight_blocks` | a probe failed on purpose: exit 1, no `open` input, no event, `closeReason` `preflight failed`, the probe named in the manifest and the report |
| `test_mock_gateway` | 4 `command` agents (`curl` to `{base_url}/responses`) through the edge to the mock model: one `mock` spend line per agent, probe 9 ok |
