# Making and running worlds

This is the target experience for building a world from a template and running
it, from a laptop to a fifty-agent host. Design v2 (2026-10-14) incorporates an
adversarial review against the code. S3 implements typed parameter validation and resolved plans; slices 1 and 2 add `params`, the one-screen `check`, `new`, `init`, `openswarm.lock` and `play`; slices 6 and 7 add `sweep`, `compare`, `repeat`, code mods and `build`; slices 4 and 5 add `run --on`, `ps`, `logs`, `stop`, `down`, `key set` and target plugins ("Status", at the end); the remaining verbs below are target experience unless marked shipped in PRODUCT_ROADMAP.md; in the verbs table, each verb or flag absent from the binary's clap definition (`src/rust/bin/openswarm/src/main.rs`, checked 2026-10-14) is marked "(target; not shipped)" inline. The build
order at the end lists the slices, each usable on its own, with its acceptance
test.

## The bar

A researcher who has never seen OpenSwarm reruns a lab experiment with one knob
changed, on fifty real agents in Firecracker, in under five minutes. They never
read a digest, a registration file or a kit manifest:

```sh
openswarm new road-trust --from-lab mapnet-topo-stack-m1   # or --from mapnet; or `init` in this dir
cd road-trust
openswarm params                 # every knob: type, range, lab value, current value, meaning
$EDITOR openswarm.toml           # world.params.inventedPenalty = 4
openswarm play                   # seconds: scripted agents, world in a guest, determinism verdict
openswarm run --on do            # 50 real agents; prints the plan, then live progress and raw usage
openswarm compare runs/ --lab    # the result beside the lab's original, labelled as derived
```

`openswarm.toml` is the existing swarm spec (`openswarm check SPEC` already
validates it), not a second format. `openswarm.lock` holds every resolved digest:
kit, world bundle, base world, SDK, and the target's host key. People edit the
toml, and the tool writes the lock.

## Principles

1. **One binary.** Everything is a verb of `openswarm`. `openswarm-host`, `sweep.py`,
   `build-world-drive.sh` and `world test` are folded in or retired (`world test`
   becomes `play`).
2. **Change the least you can.** Parameter changes need no build. Rule changes
   need a drive of a few kilobytes, built in under a second. Neither rebuilds a kit.
3. **Typed knobs, enforced twice.** Each world declares its knobs as data. The host
   validates them, and the SDK in the guest refuses unknown or out-of-range values
   again. Lab defaults reproduce the lab's bytes exactly.
4. **Lineage is computed, not claimed.** The host derives lineage from verified
   bytes and records full digests. `compare` calls a result "lab-equivalent" only
   when the bundle digest equals the catalog pin and the params equal the lab
   declaration. Anything else is "derived".
5. **Determinism is measured.** `play` runs the game twice, under different Python
   hash seeds, and diffs every event. The static lint only offers hints.
6. **Security does not depend on the UX layer.** The world runs only in world
   guests. Identity and digests are bound by root at registration and by the
   Witness. Plugins and project files are untrusted input.
7. **Errors teach.** Every refusal is one screen: what failed, why, and the command
   that fixes it.
8. **No money logic.** Record raw model usage, request outcomes and rate limits.
   Never calculate token prices, monetary totals or monetary caps.

## World schema: manifest api 2

A world declares its knobs as data in its manifest, so the host never imports
world code:

```json
{"name": "mapnet", "entry": "task:MapNet", "api": 2,
 "params": {
   "inventedPenalty": {"type": "int", "default": 1, "min": 0, "max": 100,
                        "doc": "points lost per invented road"},
   "packetAssign":    {"type": "enum", "values": ["mod", "block"], "default": "mod",
                        "doc": "how clue packets are dealt to agents"}},
 "lineage": {"base": null}}
```

The current packer reads the explicit data-only `manifest.json` sidecar, never
imports the world to discover its schema, and binds that declaration into the
bundle. Source declaration extraction is a future authoring convenience, not a
claim made by S3. String knobs have bounded length and a charset,
because their values reach agent-visible rule text. Every numeric knob has bounds
that keep a step inside the 5 s WORLDSTEP deadline. `api: 1` bundles remain readable for historical replay. New checked custom-world
launches require an `api: 2` manifest and a rebuilt kit binding that declaration.

## Kinds of change

| Change | Author does | Built |
| --- | --- | --- |
| Knobs, agents, model, channels, duration, seed | Edit `openswarm.toml` | Nothing |
| Rules on top of a world | `new x --from mapnet --code`: `world.py` with `class X(MapNet)` and the hooks to override | One flattened bundle (base files plus mod files) and its drive, in under 1 s |
| A new world | `new x --blank`: a commented skeleton with a working stub game | Same |
| A lab experiment as it ran | `new x --from-lab ID`: world, knobs, agents and model from the declaration | Nothing if the family is in the catalog. If its bundle is withheld, the message says so and names the owner |

Mods are flattened, not loaded as a library from the image. The catalog stays out
of the SDK wheel, so editing the catalog never changes `sdk_sha256` or forces a
kit rebuild. The flattened bundle has one digest, and the Witness binds it. The
base digest is lineage that the host records at pack time, so no guest
self-check is needed.

## Verbs

| Verb | Does |
| --- | --- |
| `new NAME --from W \| --from-lab ID \| --blank [--code]`, `init` | Create a project, a lock and lineage |
| `worlds` (target; not shipped) | The catalog: name, question, knobs, lab experiments and their results, and which ones are blocked |
| `params` | The typed knob table: lab value, current value, meaning |
| `check` | The existing spec check, extended with knob types and ranges, bundle limits, sweep validity (`world.teams` against `agents.count`), and lint hints |
| `play [--agents N] [--seconds S] [--watch]` (`--watch`: target; not shipped) | A Firecracker world guest (Linux) with scripted agents on a simulated clock. Two hash seeds, events diffed, replay checked. Prints standings and a determinism verdict |
| `run [--on TARGET] [--plan]` | `--plan` prints the host size, memory math, models, sweep arms and the kit to fetch, then stops. Without it, the plan is printed and the run starts |
| `sweep` | Validates every combination before any lease, then runs them |
| `ps`, `logs RUN`, `stop RUN`, `down` | List, follow, stop and tear down. Ctrl-C during `run` tears down too |
| `view [RUN]` (target; not shipped) | The live viewer, local or tunnelled |
| `compare RUNS... [--lab]` | Measures side by side. Each side is labelled lab-equivalent or derived, and mock or real model |
| `repeat RUN` | The same world, kit and spec, resolved by digest from the local content store, never from recorded paths. A new run with real models (not bit for bit; `replay` is the bit-for-bit verb) |
| `replay RUN`, `export RUN --lab` (`export`: target; not shipped) | Existing (`replay`) |
| `key set PROVIDER` | Stores the provider key at mode 0600; never on the command line |
| `cache gc` (target; not shipped), `doctor [--on ...]` (`--on`: target; not shipped) | Housekeeping; what is missing and the command that fixes it |

## Targets

`--on` takes `local` (where the platform supports the profile),
`ssh://root@host` (any Linux/KVM host; registration needs root), or a target
plugin named in the project's or user's config allowlist. Plugins are never
discovered from `PATH`.

A plugin is an executable that speaks JSON over stdio:
- `plan`: the size the spec needs and the host it would create;
- `up`: a host address and its SSH host key, recorded as trust-on-first-use;
- `down`: a readback of what was destroyed;
- `status`, `list`.

A plugin never receives the provider key or the root identity. After `down`,
OpenSwarm checks for itself that the host is gone, and it records the plugin's
readback as the plugin's claim. Leases carry a TTL. OpenSwarm ships no provider
code. the author's own deployment tooling provides `do`, and `examples/deploy/digitalocean`
is the starting point for anyone else's.

## Kits and world drives

A kit is the runtime: binaries, kernel, agent image and world image. Each release
has a prebuilt kit, its digest compiled into the binary, and the run host fetches
it by digest. The laptop never uploads gigabytes, and a first run builds nothing.

World drives get their own registered artifact slot, separate from
`kit_digest`. Root pins the drive at registration and binds the Witness to its
digest, so one kit serves every world. The drive is a raw, length-prefixed
`bundle.json` instead of ext4. swarm-init hashes it and checks the digest before
anything parses it, which removes the guest kernel's ext4 parser from the
untrusted path. Design, threats and refusals: [WORLD_DRIVES.md](WORLD_DRIVES.md)
(slice 3, independently reviewed before code).

## Performance budget

Each stage's time goes into the run record, cold and warm:

| Verb | Target |
| --- | --- |
| `new` | under 200 ms |
| `params` | under 50 ms |
| `check` | under 1 s |
| `play` on Linux, warm | 5 s or less for mapnet (50 scripted agents, 420 game seconds) |
| `run`, warm (host up, kit present) | 30 s or less to the first agent action |
| `run`, cold | 3 min or less to the first agent action |

## Build order

Each slice ships on its own.

1. **Knobs.** Manifest api 2, the SDK refusing bad knobs, `params`, and the
   extended `check`. Also pin `PYTHONHASHSEED` in both world guests; today
   `swarm-init/src/world.rs` starts `python -IB` without it.
   - Accept: a typo prints the nearest knob; an out-of-range value is refused on
     the host and in the guest; all ten lab fixtures still replay exactly.
2. **Projects and play.** `new`, `init`, `openswarm.lock`, and `play` replacing
   `world test` (Linux and Firecracker).
   - Accept: a world that depends on set order fails `play` with a one-screen
     message; mapnet `play` takes 5 s or less warm.
3. **Per-run world drive.** A raw blob that root registers and the Witness binds,
   after its design review.
   - Accept: one kit runs three worlds back to back; a swapped drive is refused by
     the host before attach and by swarm-init.
4. **Run anywhere.** `run --on ssh://root@host` with the release kit fetched by
   digest, plus `--plan`, `ps`, `logs`, `stop`, `down` and teardown on Ctrl-C.
   - Accept: a warm run reaches its first action in 30 s or less; after Ctrl-C the
     host is re-probed and clean.
5. **Target plugins.** The allowlist, the protocol and TTL leases; the `do`
   plugin in `src/examples/deploy/digitalocean/`.
   - Accept: a fake plugin's false `down` is caught by the re-probe; a plugin not
     on the allowlist is refused.
6. **Sweep, compare, repeat.**
   - Accept: invalid sweep arms are refused before any lease; an edited lineage
     shows as derived; `repeat` ignores a tampered recorded path.
7. **Code mods, flattened.**
   - Accept: a mod records its base digest and builds its drive in under 1 s.
8. **Mac `play`.** A world-guest role for the Apple provider.
   - Accept: the same events as Linux `play` for the same seed.

The final acceptance is the timed five-minute journey above, run by someone who
has not seen OpenSwarm, ending in a 50-agent real-model run with zero edge
refusals.

## Status

Slice 3, per-run world drives (2026-10-14, [WORLD_DRIVES.md](WORLD_DRIVES.md)):
a kit carries no world. `openswarm world drive` builds a raw drive (64 KiB
header plus canonical `bundle.json`) in about 10 ms with no root, and the same
sources give the same bytes on macOS and Linux. `kit plan`/`kit prepare
--world-drive` take it per run, registration pins it in the registry and both
world recipes, and the helper stages only that copy and checks the jail copy
against the pin. swarm-init hashes the whole device before decoding. One kit
(`c012eda1…`, built once) ran mapnet, pixels and market (built in) with three
mock agents each on fresh DigitalOcean hosts: all three completed, replay
matched, and export was accepted. Registration accounts use fixed ids, so a
second run on the same host is refused at `groupadd`. The proof therefore used
one host per world, and same-host reuse waits for deregistration (S1b). Two
mapnet attempts failed an agent START in the lifecycle helper (the PIT creation
lock would block, then an ENOENT during start). The kit predated main's 552b730,
which tolerates vanished VMM descriptors, and the third attempt passed.
`build-kit --world` is accepted and ignored for one release, and the Nix
world-drive outputs are gone.

Slices 1 and 2, on top of S3's typed manifests (2026-10-14):

- **Knobs.** Typed declarations are S3's data-only `manifest.json` (custom and
  catalog worlds) and `param_schemas.json` (built-ins), enforced by the shared
  resolver and again by the SDK when the world starts. `openswarm params
  [WORLD|SPEC]` prints knob, type, range, lab value, current value and meaning
  (the declarations' `doc`; the four catalog manifests now carry one per knob).
  `openswarm check [SPEC]` (default `./openswarm.toml`) prints one screen ending
  in a fix, and adds the custom world's bundle limits. Both world guests run
  `python3.12 -sPB` with `PYTHONHASHSEED=0` (`-I` implies `-E`, which ignores it).
- **Projects and play.** `new NAME --from WORLD | --from-lab ID [--arm ARM] |
  --blank`, `init`, `openswarm.lock` (JSON: the world's api 2 bundle digest as
  world-pack makes it, base, SDK source digest, lineage) and `play` (hash seeds 0
  and 1 diffed, the inputs replayed; `world test` is a hidden alias).
  `src/worlds/catalog.toml` maps lab ids to families and arms; a multi-arm
  experiment starts from its first declared arm and says so. `new` keeps the
  lab's model and sets `gateway.mode = "openai"`; there are no money fields.
- **Gaps.** `play` runs built-ins and catalog worlds in a host subprocess,
  labelled "dev", and any other world file in a Docker container (no network,
  read-only, unprivileged; `--host-dev`: a host subprocess). The world-guest
  `play` (Linux/Firecracker) remains. A project names a catalog world by its absolute
  entry path in the checkout, not a portable key. The lock pins the SDK's source
  digest, not the wheel's `sdk_sha256`. `PARAMS` extraction from source stays a
  future convenience. An idle scripted agent in `play` waits for a wake or backs
  off to 8 s, so standings can differ from `world test`'s old every-100 ms
  polling.

Slices 6 and 7 (2026-10-14):

- **Sweep.** `openswarm sweep [SPEC]` expands `[[sweep]]` tables (each a grid whose leaves are
  lists; arms are the union of the grids) or `--vary KEY=JSON_LIST` (`--set KEY=JSON` in every
  arm). Every arm goes through the shared resolver and the bundle limits before anything is
  written, leased or run, and every invalid arm is named on one screen. Seeds are matched by
  default (every arm plays the base's `world.seed`; `--seeds` repeats each arm per seed, the same
  seeds for all). The arms then run one after another through the existing `run` path (target
  selection is slice 4) or, with `--play`, are played with scripted agents; `sweep.json` keeps
  every arm's status, exit, time and record, failed arms included. `--plan` lists, `--out DIR`
  only writes arm specs. `src/worlds/sweep.py` is a shim over `--out`. `run`, `check` and `plan`
  read a sweep spec as its base arm; `run` refuses it.
- **Compare.** `openswarm compare RUNS... [--lab] [--json]` takes run directories, play records
  (`play --record DIR`, sealed by a manifest of file digests), sweep directories or a directory
  of runs. Rows: outcome, close, replay (and determinism for play), seed, agents and how many
  acted, total/mean/top score, actions per agent (min, p50, max), world refusals, edge 429s,
  model calls and refused calls, input/output/cached tokens (raw usage, no prices), `think_ms`,
  `model_rtt_ms` and edge `request_ms` p50/p95 (the collector's extraction), failures; with two
  sides the paired difference. Each side is **lab-equivalent** only when every file verifies
  against its manifest, the world is the catalog's (bundle digest equal to `catalog.toml`'s
  `bundle` pin, or the family's built-in) and the declaration (seed, agents, duration, teams,
  budget, channels, knobs with defaults filled) equals a lab arm's; otherwise **derived**, with
  each difference (`world.params.facts 20 (lab 40)`). `lineage.json` (copied from
  `openswarm.lock` into runs and play records) is printed as a claim and never read for the
  label. Model: `mock`, `real (mode model)`, `scripted` or `scripted (play)`. `--lab` adds the
  lab's measures for the experiment (fixture, cache, or `lab experiment measures ID --json`,
  read-only, 30 s bound, money fields dropped).
- **Repeat.** `openswarm repeat RUN [--plan]` resolves the spec by the manifest's `spec.toml`
  digest and the world by its bundle digest from the content store (`~/.cache/openswarm/cas`, or
  `OPENSWARM_CAS`; `run`, `play --record`, `sweep`, `check`, `build`, `new`/`init` keep what they
  use there; each read is re-hashed). A catalog world whose checkout bytes still hash to the
  digest runs from its catalog entry; any other bundle is unpacked from the store. Nothing the
  record says about paths is read: tampering with the recorded spec or `world.json` changes
  nothing, and a digest the store lacks is refused. The provider key comes from `--key-file` or
  `OPENSWARM_KEY_FILE`, never the recorded spec. **Repeat versus replay:** `replay` feeds the
  recorded inputs through a fresh world and must match every event bit for bit; `repeat` is a
  new run of the same declaration, so real models give a new sample (a play record repeats
  exactly, since scripted agents on a simulated clock are deterministic).
- **Code mods.** `openswarm new NAME --from WORLD --code` writes `world/world.py`
  (`class Name(Base)` with `setup`, `act`, `view`, `scores` and `rules` calling the base) and a
  mod manifest (`"base": {"catalog": "mapnet"}`) whose `params` and `constraints` extend the
  base's; redeclaring a base knob is refused. `params`, `check`, the resolver and the SDK read the
  effective declaration. Packing flattens the base's and the mod's sources into one bundle (one
  digest, within the bundle limits, a name in both refused); the base's digest, computed from
  the catalog's bytes at pack time, is the lock's `base`. `openswarm build` writes the bundle
  (`build/bundle.json`, a drive's payload) and prints its digest, size and time; `play
  --host-dev` loads the flattened bundle the way a world guest does (`openswarm.host --bundle`).
- **Measured** on an aarch64 controller (aarch64, release, warm): `sweep --plan` 7 ms, an invalid arm
  refused in 7 ms, `compare` of two records 27-37 ms, `repeat --plan` 5 ms, `new --code` 21 ms,
  `build` 12 ms (the pack itself 6 ms), `sweep --play` of two mapnet arms (50 agents, 420 s)
  4.4 s, two process-rehearsal arms through `run` 43 s.
- **Gaps.** `repeat` resolves the kit by the spec's image reference and does not yet fetch a kit
  by digest (slice 4). Dev `run` still runs built-in worlds only, so a catalog or mod world reaches
  real agents only through a native deployment; `native kit prepare` does not yet put its bundle
  in the content store (`openswarm build` does). Lab-equivalence for built-in families checks the
  world name and declaration, not a source pin. `compare --lab` shows the lab's scorer measures
  beside the record's own; they are not the same metrics.

Slices 4 and 5 (2026-10-15):

- **Run anywhere.** `openswarm run [SPEC] --on local | ssh://root@HOST | PLUGIN [--plan] [--ttl 3h] [--rekit]`
  from a project directory. `openswarm` hands the verb to the host workflow in the checkout (`src/host`, DEPLOY.md
  "From a project"); nobody types `openswarm-host`. `--plan` resolves the spec with this binary and prints the
  host it needs (vCPU and memory from agents x VM size, the live and replay worlds, the capped services and the
  kernel reserve; disk; a build floor when the kit is built there), the kit, world, models, sweep arms, the
  plugin's own plan (the size it would create) and the key, with no side effects (0.3-0.5 s). Without `--plan`
  it prints the same and goes: host, kit, setup, run with a progress line every 10 s (agents ready and acting,
  actions, model calls, raw tokens as information), export, close. The host stays up for the next run.
  `ps`, `logs RUN [-f]` (the run's service journal and controller log), `stop RUN` and `down [--on T]`; Ctrl-C
  or SIGTERM ends the controller, stops the services, re-probes the host with `cleanup_check.py` and revokes
  the controller key. `key set PROVIDER` takes the key on stdin (hidden on a terminal) into
  `~/.config/openswarm/keys/PROVIDER.key` at 0600.
- **Kit by digest.** `openswarm.lock` pins `kit` (digest, commit, world); `init` keeps it. The host keeps kits
  under `/var/cache/openswarm/kits/<digest>`; a pinned digest found there builds nothing. Otherwise the kit is
  built on the run host from the checkout's HEAD (`build-kit --keep-on-host`), never through the laptop, and
  pinned; a rebuild that misses a pinned digest is refused (`--rekit`). A target plugin can name a prebuilt kit
  for the commit (`need.kit` in `plan`, `kit.prebuilt` in its reply) and a host keeps kits by commit
  (`/var/cache/openswarm/kits/by-commit/`), so a baked image builds nothing (DEPLOY.md "Prebuilt kits");
  there are no published release kits (S7). Kits carry no world (slice 3): `run` builds the run's drive with this binary before
  any lease and refuses it unless its bundle digest equals the lock's, so catalog worlds, files and code mods
  all run with `--on`.
- **Target plugins.** `openswarm-target-NAME` from the user's `$OPENSWARM_CONFIG_DIR/targets.toml` only (a
  project's `openswarm.targets.toml` is shown as a suggestion, never executed; a plugin or any directory above it
  writable by others is refused), JSON over stdio (`openswarm.target/1`: plan, up, down, status, list), a
  scrubbed environment plus named `pass_env` (never provider-key or OpenSwarm variables). A root key per lease,
  only its public half sent; the host key from `up` written to a `known_hosts` in the user's state before the first
  connection, its fingerprint in the lock; `down`'s readback recorded as the plugin's claim, then OpenSwarm's
  own re-probe (gone only when port 22 answers at none of three probes, or a different key answers). The
  plugin's expiry must fall within the TTL asked for and cover the run. Run state lives in the user's
  `~/.local/state/openswarm/projects/`, never in the (untrusted) project; lock values are validated. `examples/deploy/digitalocean` documents writing one (`openswarm-target-example`); dmarz's
  `openswarm-target-do` lives in the deployment tooling and wraps `openswarm-cloud`'s lease, watcher, reap and 404 readback.
- **Accepted** (offline, `src/host/tests/test_targets.py`): a fake plugin's false `down` is caught by the
  re-probe; a plugin not on the allowlist is refused, even on `PATH`.
- **Proof** on fresh DigitalOcean (2026-10-15, an aarch64 controller; `new t --from mapnet`, 5 agents, real
  `gpt-6-luna` through `key set`, `start_parallel = 1`). Before the review: `run --on do` leased a
  g-16vcpu-64gb, built and pinned a kit on it in 400 s and completed in 1,090 s (replay match, export accepted,
  host cleanup clean, 0 edge limit refusals, 100 actions, 304 calls); a warm run found the kit by digest and was
  interrupted with SIGINT (re-probed clean); another was ended by `stop` from a second shell; `down` read back
  404 for droplet, firewall and key and the re-probe found nothing on port 22. The final candidate (after the
  review fixes and slice 3's rebase): the lock's pre-drive kit was replaced by a new one built in 397 s, the
  run's drive matched the lock's bundle, and the run completed in 1,091 s (replay match, 0 edge limit refusals,
  64 actions, 262 calls); a warm rerun reused the kit by digest, registered again on the same host and was
  re-probed clean after SIGINT; `down`: three 404 readbacks, three empty probes. The contract journey
  (`--client local`, 5 agents, `src/e2e/newcomer/results/2026-10-15/contract-5-run-on-do/`) passed 15 steps,
  `key`, `run_plan` and `run` among them (`run` 1,097 s cold, over the 180 s budget, mostly the kit build); its
  `compare` failed (native exports are not readable by `compare` yet) and `install` was skipped (local client).
- **Gaps** (as of slices 4 and 5; the next block closes the checkout, `compare`, `sweep --on` and firewall ones).
  Warm runs reach the first action in about 4 min, not 30 s: every run repeats probe, admission, the
  kit copy and registration, and agents start one at a time until S8. The host workflow is Python from the
  checkout, so `run --on` needs `OPENSWARM_DEV_ROOT`; an installed binary has no host tool yet. A code mod's
  drive is built and checked but no mod ran remotely here. `compare` does
  not read native exports yet. `sweep --on` is not wired. The plugin re-pins its firewall only on `up`, so a
  controller whose address changes mid-lease loses SSH. `--on local` is implemented but was not exercised on a
  Linux root host here.

Installed binary, native compare, `sweep --on` (2026-10-15):

- **No checkout.** The `openswarm` binary carries the host workflow (`src/host`, `src/native*`), the catalog worlds,
  the world SDK (tracked files only) and a git bundle of its own commit. It writes them once, content-addressed,
  under `~/.cache/openswarm/` (`OPENSWARM_CACHE`; directories 0700, owned by the user, every file checked against
  the binary's copy on each use, an added or edited file means the tree is rewritten) and runs the workflow from
  there with `python3 -I -B`; the run host builds the kit from the carried bundle. `play` runs the carried SDK on the
  first Python >= 3.11 on `PATH`. There is no `CARGO_MANIFEST_DIR` fallback any more, so a binary behaves the same
  wherever it was built; `OPENSWARM_DEV_ROOT` still points the catalog and SDK at a working tree. The binary is
  26 MB (the bundle is 12 MB of it).
- **compare reads `run --on`.** A completed run's export is copied into `runs/<run>/export` (only the sealed files,
  each checked against the export's manifest) with the lock's lineage; `compare` reads that layout (witness,
  gateway, edge, the registered spec, the world recipes' bundle digest), verifies it against the export's manifest
  before labelling, and takes a bare run id (`compare r1015-022654 --lab`).
- **sweep --on TARGET.** The arms run one after another through the same `run --on`, each with the project as its
  home: one lease, one kit pin. A later arm the host refuses to register (fixed account ids, S1b) releases the host
  and reruns on a fresh one, and says so (the proof did not need it: the host took every registration). Ctrl-C ends
  the sweep after that arm's teardown; the remaining arms are marked skipped.
- **Firewall.** While a run holds a plugin's host, OpenSwarm calls `status` every two minutes and before `logs` and
  `stop`; the DigitalOcean plugin re-resolves the controller's address on each call and adds a changed /32 to the
  lease's firewall (a failed update is reported as `repin_error`, never a failed call).
- **Lab reference.** The journey's default experiment is `mapnet-topo-stack-m1`, whose lab run ships as the
  catalog's measures fixture, so `compare --lab` prints the lab's numbers (combined score 89.63) beside the run.
- **Proof** (2026-10-15, `src/e2e/newcomer/results/2026-10-15/contract-5-installed-do/`): an aarch64 controller as the
  newcomer's machine with only the installed binary (`--install-from`, built at 520be0f, copied into a fresh prefix;
  no `OPENSWARM_DEV_ROOT`, an empty cache) and the allowlisted `openswarm-target-do`; fresh DigitalOcean, 5 real
  `gpt-6-luna` agents through `key set`, `start_parallel = 1`. All 18 steps PASS, `install`, `run`, `compare` and a
  new `sweep_on` among them. Timings as measured: `install` 0.03 s, `new` 0.03 s, `params` 0.01 s, `check` 0.01 s,
  `play` 1.2 s, `key` 0.01 s, `run_plan` 0.36 s, `run` 1,081 s cold (the kit built on the host from the carried
  bundle in 395 s; completed, replay match, 0 edge limit refusals, 391 model calls), `compare` 0.08 s (derived,
  `real (openai gpt-6-luna)`, beside the lab's measures), `sweep_on` 691 s (two mock arms of 120 s on the same
  lease, kit found by digest, 344 s and 346 s each, both replay match). The verdict stays FAIL on time alone
  (`run` over its 180 s budget, journey 29.6 min against 5). `down`: three 404 readbacks (droplet, firewall, key),
  confirmed by a separate API read, and OpenSwarm's re-probe found nothing on port 22. Fourteen `status` calls
  re-checked the firewall during the run (the address did not change; the plugin's test changes it).
- **Baked kit images (2026-10-15).** With the DigitalOcean plugin booting a baked kit image (the deployment tooling
  `openswarm-cloud bake`; DEPLOY.md "Prebuilt kits") and the kit found on the host by kit source, `openswarm new`
  to `register, egress, execute` on a fresh droplet took 140.5 s and then 101.4 s (8 real agents, pixels, three
  accepted runs; `src/e2e/newcomer/results/2026-10-15/baked-image-journeys/`). The cold `run` bar (3 min to the
  first action) is still open: the first action follows about 3 min of serial guest starts.
- **100 agents (2026-10-15).** The same journey with 100 real agents on a 32-vCPU droplet: deployed in 111 s,
  all acting at 22 min (serial guest starts), completed and accepted; Prometheus on the host and its snapshot in the
  export (`src/e2e/newcomer/results/2026-10-15/scale-runs/`). 300 and 500 wait on a host larger than any
  DigitalOcean size for sale that day (one world runs on one host).
- **Gaps.** Timing: cold `run` is dominated by the kit build (no prebuilt kits until S7) and every run repeats
  probe, admission, transfer and serial starts (S8). The binary's carried bundle makes the kit's commit the binary's
  commit; a binary built without git (Nix) carries none and needs a kit already on the host. Earlier firewall
  addresses stay allowed until the lease ends. `--on local` and a code mod on a run host are still unexercised.

