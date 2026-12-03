# A project's files

A project is a directory that `openswarm new` creates and the project verbs (`params`, `check`, `play`, `run`,
`sweep`, `compare`, `ps`, `down`) read from the current directory. It holds a spec that people edit, a lock that
the tool writes, and optionally a world. Runs land under `runs/`. Nothing a project holds is secret: keys live
under the user's config directory, and host state under the user's state directory, never beside the spec
(a cloned project is untrusted input).

```text
road-trust/
  openswarm.toml           the swarm spec: world, knobs, agents, sandbox, gateway   (people edit this)
  openswarm.lock           digests and lineage                                     (the tool writes this)
  world/                   the world's source: your own (--blank, --code) or a copy of the catalog world (--from, --from-lab)
    world.py               the game: a World subclass
    manifest.json          its typed knobs
  build/bundle.json        openswarm build's packed world (code mods)
  runs/                    one directory per run, play record or sweep
    <run id>/              a run's record (reference/run-record.md)
    <run id>/export/       the sealed copy of a host run
    sweeps/<sweep>/        one record per arm plus sweep.json
```

## `openswarm.toml`

The swarm spec, documented key by key in [the spec reference](spec.md). It is the same format as every example
spec in the repository, not a second project format: `openswarm check path/to/any.toml` and `openswarm run
path/to/any.toml` work on a bare spec too, and the project verbs default to `./openswarm.toml`.

A project made with `new --from-lab` starts with a header comment naming the experiment, the arm and the
catalog spec it came from, with every knob at the lab's value and the lab's model under `gateway.mode =
"openai"`. A project made with `new --from WORLD` starts from the catalog world's defaults. `new --blank`
writes a spec for the skeleton world with four agents.

## `openswarm.lock`

JSON the tool computes from verified bytes, schema `openswarm.lock/1`. `new` and `init` write it; `run --on`
adds the kit and target entries. Editing it by hand changes nothing the tool trusts: `compare` derives
lab-equivalence from the record, and the host re-verifies every digest.

```json
{
  "schema": "openswarm.lock/1",
  "note": "written by openswarm (new, init); edit openswarm.toml, never this file",
  "world": {
    "name": "world/task.py:MapNet",
    "kind": "catalog",
    "knobs": 19,
    "entry": "task:MapNet",
    "api": 2,
    "bundle_sha256": "4b9dd576a5f4ab6a40ff907883e17ce4172dcdcf9aea7f8b5d914122e103ba6d",
    "bundle_bytes": 27628
  },
  "base": {
    "catalog": "mapnet",
    "bundle_sha256": "4b9dd576a5f4ab6a40ff907883e17ce4172dcdcf9aea7f8b5d914122e103ba6d"
  },
  "sdk": {
    "source_sha256": "sha256:d0b15c04cd5b43e015ac5cb37e8583ed36ec717544578a7721fe914d6421a6a4",
    "files": 17
  },
  "lineage": {
    "from": "lab",
    "experiment": "mapnet-topo-stack-m1",
    "arm": "stack",
    "family": "mapnet",
    "catalog_spec": "mapnet/specs/topo-stack.toml",
    "seed": null,
    "lab_bundle": "4ad6bb6233e34d9f4fb8672cfe136d1c7dc0bf2503410d6ad3132ce665f35f06"
  },
  "openswarm": "0.1.0-dev.0 (<commit>)"
}
```

| Key | Meaning |
|---|---|
| `world` | the world the spec names: its kind (`catalog`, `builtin`, `custom`, `mod`), entry, manifest api level, knob count and bundle digest |
| `base` | for a catalog world or a code mod, the catalog world it stands on and that world's pinned digest |
| `sdk` | the digest of the SDK sources the project was made against |
| `lineage` | where the project came from: `lab` (experiment, arm, family, catalog spec, the lab's bundle digest), `catalog` or `blank` |
| `kit` | after `run --on`: the native kit's digest and the commit it was built from |
| `targets` | after `run --on NAME`: the host key fingerprint pinned for that target |
| `openswarm` | the version and commit that wrote the lock |

`openswarm init` in a directory that already holds `openswarm.toml` writes the lock again, for a spec written
by hand or copied from `src/worlds/*/specs/`.

## Where the rest lives

| What | Where | Override |
|---|---|---|
| provider keys (`key set`) | `~/.config/openswarm/keys/<provider>.key`, mode 0600 | `OPENSWARM_CONFIG_DIR` |
| the target plugin allowlist | `~/.config/openswarm/targets.toml` | `OPENSWARM_CONFIG_DIR` |
| host runs and leases of this project | `~/.local/state/openswarm/projects/<name>-<hash>/` | `OPENSWARM_STATE_DIR` |
| the source tree the binary carries | `~/.cache/openswarm/support/<digest>/` | `OPENSWARM_CACHE`, `OPENSWARM_DEV_ROOT` |
| the content store `repeat` resolves from | `~/.cache/openswarm/cas/` | `OPENSWARM_CAS` |

Every variable the binary reads is listed in [Environment](environment.md).
