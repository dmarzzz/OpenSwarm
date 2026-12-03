//! `openswarm`: the one host binary. Every host process is a subcommand (SPEC §3.1), and so is
//! every verb a researcher types; the crates under `crates/` hold the behaviour, this crate the
//! clap surface and the compositions that start processes.
//!
//! The clap doc comments below are the documentation: `just docs` regenerates
//! `src/docs/reference/cli.md` from `--help`, and that page is never edited by hand.
//!
//! ```text
//!   the project      new, init, check, params, build, plan, play, sweep, compare, repeat
//!   the run          run (the orchestrator, `run.rs`), replay, report, doctor, bench
//!   host processes   edge, gateway, world, collector, provider        (one crate each)
//!   another host     run --on, ps, logs, stop, down, key set           (`host.rs`, Python)
//!   native profile   native register | plan | accounts, run --deployment   (`native/`)
//! ```
//!
//! Modules. `run` is `openswarm run <spec.toml>`, the orchestrator: check the spec, make the run
//! directory and a private socket directory, start the gateway, the world server and the edge as
//! separate processes, prepare the image, start every sandbox, open the world only when every guest
//! is ready and no probe failed, watch to the close, then the endgame (the last facts, every
//! sandbox stopped with proof, the host processes stopped, replay, `manifest.json`, `report.md`).
//! `native` is the root registration and the non-root controller of a native run. `host` hands
//! `run --on`, `sweep --on`, `ps`, `logs`, `stop`, `down` and `key set` to the host workflow this
//! binary carries (`support`: `src/host`, the catalog, the SDK and a git bundle of the build
//! commit, written once under the user's cache and checked by digest on every use). `project`,
//! `catalog`, `knobs`, `mods` and `resolved` are the researcher path: a project is `openswarm.toml`
//! plus the lock the tool writes, and resolution reads bounded declarative data and never starts a
//! world or a provider. `cas` is the local content store, so `repeat` resolves by digest and never
//! by a recorded path or argv. `play` is the world author's loop on a simulated clock. `uds` is one
//! bounded HTTP/1.1 exchange over a unix socket, how the orchestrator talks to the control sockets.
//!
//! Invariants the binary keeps: on the development profiles it refuses to run as root and starts
//! the three services as the invoking user, each in its own process group; the provider key enters
//! only through `key set` on stdin and a key file the gateway alone reads; `docker` and `process`
//! run only with a recorded `sandbox.reason`; `run` exits 0 only when the run completed, the replay
//! matched and nothing survived.

use std::{path::PathBuf, time::Duration};

use clap::{Args, Parser, Subcommand};

mod archive;
mod backfill;
mod bench;
mod cas;
mod catalog;
mod check;
mod compare;
mod doctor;
mod guest;
mod host;
mod knobs;
mod local;
mod mods;
mod native;
mod play;
mod project;
mod repeat;
mod resolved;
mod run;
mod support;
mod sweep;
mod uds;
mod worldbox;

const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("OPENSWARM_COMMIT"), ")");

#[derive(Parser)]
#[command(name = "openswarm", version = VERSION, about = "Shared, real-time worlds for agent swarms.")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Measure the SPEC §6 targets on this machine and write bench.json (docs/BENCHMARKS.md).
    Bench {
        /// Shorter measurement windows: under 2 minutes in all.
        #[arg(long)]
        quick: bool,
        /// Where to write the JSON.
        #[arg(long, default_value = "bench.json")]
        out: PathBuf,
        /// Only these measurements, comma-separated: edge, world, python, gateway, apple,
        /// firecracker, image.
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// The guest image for the apple run and the image size.
        #[arg(long, env = "OPENSWARM_GUEST_IMAGE", default_value = run::DEFAULT_IMAGE)]
        image: String,
    },
    /// Check a swarm spec without running it (default ./openswarm.toml): the shared resolver
    /// (knob types and ranges, the nearest knob for a typo, teams against agents.count) and the
    /// world bundle's limits. A refusal is one screen ending in the fix.
    Check {
        spec: Option<PathBuf>,
        #[arg(long)]
        profile: Option<resolved::Profile>,
        /// A typed world manifest (or bundle document) for a native custom world.
        #[arg(long)]
        world_manifest: Option<PathBuf>,
        /// Verify the experiment against this native kit's bounded metadata.
        #[arg(long, requires = "kit_digest")]
        kit_manifest: Option<PathBuf>,
        /// Expected sha256 of the kit manifest (required with --kit-manifest).
        #[arg(long, requires = "kit_manifest")]
        kit_digest: Option<String>,
    },
    /// A world's typed knobs: type, range, lab value, current value (from a spec) and meaning.
    /// WORLD is a built-in, a catalog world (mapnet) or path/world.py:Class; default:
    /// ./openswarm.toml.
    Params {
        #[arg(value_name = "WORLD|SPEC")]
        target: Option<String>,
    },
    /// Start a project in ./NAME: openswarm.toml (the spec) and openswarm.lock (digests, lineage).
    New {
        name: String,
        #[command(flatten)]
        from: FromArgs,
        /// With --from-lab: which arm (default: the first the lab declared).
        #[arg(long, requires = "from_lab")]
        arm: Option<String>,
        /// With --from WORLD: a code mod, world/world.py with class NAME(Base) and its hooks.
        #[arg(long, requires = "from")]
        code: bool,
    },
    /// Pack the project's world into its bundle (a code mod: base and mod flattened into one) and
    /// write it to build/bundle.json; prints the digest, size, base lineage and time.
    Build {
        spec: Option<PathBuf>,
        /// Where to write the bundle document (default: build/bundle.json beside the spec).
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Expand the spec's [[sweep]] tables (or --vary) into arms, validate every arm before
    /// anything is written or run, then run the arms one after another (matched seeds by
    /// default).
    Sweep {
        spec: Option<PathBuf>,
        /// KEY=JSON_LIST: one axis (all --vary axes form one grid, replacing the spec's tables).
        #[arg(long, value_name = "KEY=JSON_LIST")]
        vary: Vec<String>,
        /// KEY=JSON: set in every arm.
        #[arg(long = "set", value_name = "KEY=JSON")]
        set: Vec<String>,
        /// A JSON list: repeat every arm once per seed (the same seeds for every arm).
        #[arg(long, value_name = "JSON_LIST")]
        seeds: Option<String>,
        /// Validate and list the arms, then stop.
        #[arg(long)]
        plan: bool,
        /// Only write the arm specs into this new directory (what src/worlds/sweep.py did).
        #[arg(long, conflicts_with = "play")]
        out: Option<PathBuf>,
        /// Play each arm with scripted agents (no provider, no sandbox) instead of running it.
        #[arg(long)]
        play: bool,
        /// With --play: a world file that is neither built-in nor in the catalog (your own code).
        #[arg(long, requires = "play")]
        host_dev: bool,
        /// Run directories (and sweeps/) go under it.
        #[arg(long, default_value = "runs")]
        runs: PathBuf,
        #[arg(long)]
        profile: Option<resolved::Profile>,
        /// Run every arm with `run --on TARGET` (local, ssh://root@HOST or a target plugin), one
        /// after another on one lease.
        #[arg(long, value_name = "TARGET", conflicts_with_all = ["play", "out"])]
        on: Option<String>,
        /// With --on and a plugin: the lease's time to live (15m..6h; default 3h).
        #[arg(long, requires = "on")]
        ttl: Option<String>,
    },
    /// Records side by side: outcome, scores, actions, refusals, latency, raw token usage; each
    /// labelled lab-equivalent or derived (from verified record bytes) and mock, real or scripted.
    Compare {
        /// Run directories, play records, sweep directories or directories of runs (default
        /// runs/).
        runs: Vec<PathBuf>,
        /// Add the lab's own measures for each side's experiment (read-only; cached).
        #[arg(long)]
        lab: bool,
        #[arg(long)]
        json: bool,
    },
    /// A new run of the same world, kit and spec, resolved by digest from the local content
    /// store, never from recorded paths. Not bit for bit: `replay` is that verb.
    Repeat {
        run: PathBuf,
        /// Resolve and write the repeat's spec, then stop.
        #[arg(long)]
        plan: bool,
        #[arg(long, default_value = "runs")]
        runs: PathBuf,
        /// The provider key file for this repeat (default: OPENSWARM_KEY_FILE, else the
        /// gateway's).
        #[arg(long)]
        key_file: Option<PathBuf>,
        /// Repeating a play record of a world file of your own (it runs on this host).
        #[arg(long)]
        host_dev: bool,
    },
    /// Start a project in this directory (--from, --from-lab, --blank); with none of them and an
    /// openswarm.toml here, write its openswarm.lock again. A re-lock keeps the targets' host keys
    /// and the kit pin, except a kit pin from other kit sources than this openswarm's (or one
    /// without a kit source): it is dropped, and the next `run --on` resolves the kit (a prebuilt
    /// one on the host, else a build) and pins it.
    Init {
        #[command(flatten)]
        from: InitFrom,
        /// With --from-lab: which arm (default: the first the lab declared).
        #[arg(long, requires = "from_lab")]
        arm: Option<String>,
    },
    /// Play the project's world (or WORLD|SPEC) with scripted agents on a simulated clock, twice
    /// under different Python hash seeds, diff every event, replay the inputs, print standings.
    Play {
        #[arg(value_name = "WORLD|SPEC")]
        target: Option<String>,
        #[command(flatten)]
        play: PlayArgs,
    },
    /// Validate and show every resolved setting without starting services or guests.
    Plan {
        spec: PathBuf,
        #[arg(long)]
        profile: Option<resolved::Profile>,
        #[arg(long, conflicts_with = "world_drive")]
        world_manifest: Option<PathBuf>,
        /// A custom world's per-run drive: its manifest resolves the spec
        /// (src/docs/WORLD_DRIVES.md).
        #[arg(long)]
        world_drive: Option<PathBuf>,
        /// Verify the experiment against this native kit's bounded metadata.
        #[arg(long, requires = "kit_digest")]
        kit_manifest: Option<PathBuf>,
        /// Expected sha256 of the kit manifest (required with --kit-manifest).
        #[arg(long, requires = "kit_manifest")]
        kit_digest: Option<String>,
        /// Print the versioned resolved plan as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The live API's collector for one run (openswarm.events/1): follows the run directory's
    /// records and writes the ordered event stream, the run row and the snapshot under
    /// `<run>/live/`, until the run is sealed. Resumes after a restart with every seq kept.
    Collector {
        /// The run directory.
        run: PathBuf,
        /// The host's name in every event (default: the plan's, else `local`).
        #[arg(long)]
        host: Option<String>,
        /// Poll once and exit instead of following until the seal.
        #[arg(long)]
        once: bool,
        /// The run has ended (its controller exited, was refused or was killed): poll once and,
        /// when no seal came and archiving is on, pack the archive bundle of what was recorded,
        /// labelled partial with its first failure. Otherwise exactly `--once`. The native host
        /// starts its collector with this after every run, completed or not.
        #[arg(long = "final", conflicts_with = "once")]
        ended: bool,
        /// Give up on a run whose records have not grown for this many seconds without a seal.
        #[arg(long, default_value_t = 3_600)]
        idle_timeout: u64,
        /// Write the archive bundle `<run>/archive/bundle.tar.zst` at the seal whatever the plan
        /// says (by default only a plan with `archive.enabled` true gets one). The bundle is the
        /// live data, the call bodies, the performance projections, the verifiers' results and
        /// the screened record, as one deterministic zstd tar (ADR-0006).
        #[arg(long)]
        archive: bool,
        /// Create `live/` group-readable (files 0640, directories 0750) for a provider running as
        /// another user of the collector's group: the native host's collector (LIVE_API N5).
        #[arg(long)]
        group_readable: bool,
    },
    /// The live API's provider (openswarm.events/1): serves the runs under `--runs` from what
    /// their collectors wrote under `<run>/live/`, read-only, on loopback TCP (default
    /// 127.0.0.1:8790) or a unix socket. Prints one ready line, then serves until SIGINT/SIGTERM.
    Provider {
        /// The runs directory (one directory per run; an optional `host.json` names the host).
        #[arg(long)]
        runs: PathBuf,
        /// A loopback address to bind (port 0 picks one; the ready line says which).
        #[arg(long, conflicts_with = "socket")]
        bind: Option<std::net::SocketAddr>,
        /// A unix socket to bind instead (0600; an existing socket file is replaced).
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// The edge: one listener per agent, identity tags, limits, routing (docs/EDGE.md).
    Edge {
        /// edge.json: agents and listeners, world and gateway sockets, secret file, limits.
        #[arg(long)]
        config: PathBuf,
        /// access.jsonl, appended: one line per request.
        #[arg(long)]
        access: PathBuf,
        /// A native host's `public/access.jsonl` (LIVE_API N4): every access line is appended
        /// there too, for the collector; a pre-created file owned by the edge. Best effort: a
        /// copy that fails is logged and the edge goes on.
        #[arg(long)]
        public: Option<PathBuf>,
    },
    /// The model proxy: the only holder of the provider key; per-agent request and token
    /// limits, usage log, mock model (docs/GATEWAY.md).
    Gateway {
        /// The private unix socket to serve (the edge connects here).
        #[arg(long)]
        socket: PathBuf,
        /// gateway.json
        #[arg(long)]
        config: PathBuf,
        /// spend.jsonl, appended one line per call; its directory is the run directory
        /// (ledger.jsonl, ledger.json).
        #[arg(long)]
        spend: PathBuf,
        /// The run's edge secret (verifies `x-openswarm-tag`).
        #[arg(long)]
        edge_secret_file: PathBuf,
        /// The admin socket (status, stop-admission; the coordinator and the Witness). Default:
        /// the model socket's path with `-admin` before its extension.
        #[arg(long)]
        admin_socket: Option<PathBuf>,
        /// The run id the ledger is bound to. Default: the run directory's name.
        #[arg(long)]
        run: Option<String>,
    },
    /// What this machine has and what a run needs: OS, provider, guest image, uv + Python for
    /// world programs, free disk, the gateway's key file, and the viewer `view` runs. One line
    /// per check; exits 1 if the spec (or the provider) cannot run, or OPENSWARM_VIZ names no
    /// file.
    Doctor {
        /// Check exactly what this spec needs.
        spec: Option<PathBuf>,
        /// Without a spec: `apple | docker | firecracker | process`; default: the native one for
        /// this OS.
        #[arg(long)]
        provider: Option<String>,
        /// Without a spec: the guest image to look for (default openswarm-guest:dev).
        #[arg(long)]
        image: Option<String>,
        /// Where runs are written (free disk is checked there).
        #[arg(long, default_value = "runs")]
        runs: PathBuf,
        /// One JSON object per check instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Run a swarm: preflight, open, watch, endgame, replay, manifest, report (docs/RUNNING.md).
    /// Prints the run directory and a one-line summary; exits 1 unless the run completed,
    /// replay matched and nothing survived.
    ///
    /// With `--on TARGET` (`local`, `ssh://root@HOST` or an allowlisted target plugin such as
    /// `do`) the run goes to a Linux/KVM host: the plan (host size, kit, world, models), then
    /// the host (leased or reused), the kit by digest, setup, run with a live progress line,
    /// export. Ctrl-C tears the run down and re-probes the host. `--plan` prints the plan and
    /// stops (no side effects).
    Run {
        /// The spec (default ./openswarm.toml).
        spec: Option<PathBuf>,
        /// Show the validated plan and exit before creating a run.
        #[arg(long)]
        plan: bool,
        /// Where to run: docker (this machine, Docker containers, prototyping only), local,
        /// ssh://root@HOST, or an allowlisted target plugin name.
        #[arg(long, value_name = "TARGET")]
        on: Option<String>,
        /// With --on and a plugin: the lease's time to live (15m..6h; default 3h).
        #[arg(long, requires = "on")]
        ttl: Option<String>,
        /// With --on: ignore openswarm.lock's kit pin and pin this openswarm's kit instead. A kit
        /// the host already keeps for this openswarm's kit sources (a baked image's, verified
        /// against its digest) is adopted; only without one is the kit built on the host. Without
        /// --rekit the same adoption happens for a pin from the same kit sources.
        #[arg(long, requires = "on")]
        rekit: bool,
        /// With --on docker: the mock model instead of the provider the spec names.
        #[arg(long, requires = "on")]
        mock: bool,
        /// With --on: a fault plan (JSON: `slow_start`, `slow_start_ms`, `stall_facts`,
        /// `fail_stop`, each naming agents such as `local/agent-3`) the host's lifecycle helper
        /// injects, for lifecycle campaigns; refused outside a development admission.
        #[arg(long, requires = "on", value_name = "FILE")]
        faults: Option<PathBuf>,
        /// Run directories go under it.
        #[arg(long, default_value = "runs")]
        runs: PathBuf,
        /// Seconds every guest has, from its start, to be ready with no probe failed.
        #[arg(long, default_value_t = 180)]
        ready_timeout_s: u64,
        /// Seconds after the close for the guests to report done and survivors before they are
        /// stopped.
        #[arg(long, default_value_t = 60)]
        endgame_timeout_s: u64,
        /// The guest image instead of the spec's `sandbox.image` (default openswarm-guest:dev).
        #[arg(long, env = "OPENSWARM_GUEST_IMAGE")]
        image: Option<String>,
        /// A root-registered deployment descriptor: the nonroot native controller attaches to its
        /// prestarted services instead of starting anything (docs/RUST_NATIVE_CONTROLLER.md).
        #[arg(long)]
        deployment: Option<PathBuf>,
        /// Where the native controller writes its evidence.
        #[arg(long, default_value = ".runs/rust-migration/native")]
        evidence: PathBuf,
        /// With `--deployment`: the run's rid (the ULID `openswarm run --on` minted at the plan),
        /// written into the run's `public/plan.json` and `public/seal.json` (LIVE_API N2).
        /// Default: `<deployment>/config.json`'s `rid`, else none.
        #[arg(long, requires = "deployment")]
        rid: Option<String>,
        /// Opt this run out of the spec's `[archive]`: it is announced to the archive service as
        /// not archived and never bundled, pushed or gated (src/docs/specs/ARCHIVE_CONTRACT.md).
        #[arg(long)]
        no_archive: bool,
    },
    /// This project's runs on hosts (`run --on`) and the targets it holds: state, lease time left,
    /// kits.
    Ps {
        #[arg(long)]
        json: bool,
    },
    /// A host run's controller log; -f follows it while the run is live.
    Logs {
        run: String,
        #[arg(short, long)]
        follow: bool,
    },
    /// Stop a host run: end its controller, stop its services, re-probe the host for survivors. A
    /// run whose process died before execute is recovered instead and recorded `recovered` or
    /// `failed` (src/docs/DEPLOY.md, "Recovery before execute ended").
    Stop { run: String },
    /// Watch a host run live in the 3D viewer (the newest run by default): its record mirrored
    /// from the host every 2 s, the stage replaying it about 4.5 s behind. Start it before or
    /// during the run. The viewer is the copy this binary carries, pinned to one
    /// openswarm-viewer commit (`doctor` names it); OPENSWARM_VIZ names another tap.
    View {
        run: Option<String>,
        /// The viewer's local port.
        #[arg(long, default_value_t = 8788)]
        port: u16,
        /// A further name the page may be reached by, for an SSH forward on another port or
        /// another hostname: NAME at --port, or NAME:PORT as given (`ssh -L
        /// 9000:127.0.0.1:8788` needs `localhost:9000`). 127.0.0.1, localhost and `[::1]` at
        /// --port are always allowed; any other Host header gets 421. Repeatable; NAME is
        /// a host name, an IPv4 address or `[IPV6]`.
        #[arg(long = "allow-host", value_name = "NAME[:PORT]", value_parser = host::allow_host)]
        allow_host: Vec<String>,
    },
    /// Tear down this project's targets (or one, --on): stop live runs, then the plugin's `down`
    /// (recorded as its claim) and OpenSwarm's own re-probe that the host is gone.
    Down {
        #[arg(long, value_name = "TARGET")]
        on: Option<String>,
        /// Destroy the host even when the archive gate reports runs not yet stored; every run
        /// discarded is printed and recorded (src/docs/specs/ARCHIVE_CONTRACT.md §5.4).
        #[arg(long)]
        discard_unarchived: bool,
        /// Seconds to keep asking the archive gate while its missing list still shrinks before
        /// refusing (default 600).
        #[arg(long, value_name = "SECONDS")]
        archive_wait: Option<u64>,
    },
    /// The archive contract's host side (src/docs/specs/ARCHIVE_CONTRACT.md).
    Archive {
        #[command(subcommand)]
        sub: ArchiveCmd,
    },
    /// Provider keys: `key set openai` reads the key from stdin and stores it at mode 0600.
    Key {
        #[command(subcommand)]
        sub: KeyCmd,
    },
    /// The agents' guest image for `run --on docker`, built with Docker alone.
    Guest {
        #[command(subcommand)]
        sub: GuestCmd,
    },
    /// Root registration and inspection of native deployments (docs/RUST_NATIVE_CONTROLLER.md).
    Native {
        #[command(subcommand)]
        sub: native::NativeCmd,
    },
    /// Replay a run's inputs through a fresh engine and the trusted registry's world (never a
    /// command from the recording); writes replay.json, exits 1 on a mismatch or a refusal
    /// (docs/RUST_RECORDING.md).
    Replay {
        run: PathBuf,
        /// A trusted directory of yours for the verdict (replay.json) and the world program's log;
        /// a refused record is never written into, and without this the verdict is only
        /// printed.
        #[arg(long)]
        evidence: Option<PathBuf>,
    },
    /// Write a run's report.md again from its record, and print it.
    Report { run: PathBuf },
    /// The world server: the engine, the sequencer, waits, the agent API and MCP, control,
    /// observer, logs (docs/WORLD-SERVER.md). `openswarm play` plays a world locally instead.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    World {
        #[command(subcommand)]
        sub: Option<WorldCmd>,
        #[command(flatten)]
        server: WorldServer,
    },
}

#[derive(Subcommand)]
enum WorldCmd {
    /// Serve a root-registered native world: the descriptor, pinned config and sealed secret come
    /// from the registry; the Witness is the journal (docs/RUST_NATIVE_CONTROLLER.md).
    Registered {
        /// The registry directory (`/etc/openswarm/deployments/<run>`).
        #[arg(long)]
        deployment: PathBuf,
    },
    /// Build a custom world's per-run drive (src/docs/WORLD_DRIVES.md) from a world directory or
    /// a spec naming one: deterministic, no root, nothing imported. Prints its digests as JSON.
    Drive {
        /// A world directory (flat .py files and manifest.json) or a spec / openswarm.toml.
        src: PathBuf,
        /// The drive file to create (refuses an existing file).
        #[arg(long)]
        out: PathBuf,
    },
    /// The old name of `openswarm play WORLD` (kept as an alias).
    #[command(hide = true)]
    Test {
        /// A built-in or catalog world (any other file needs --host-dev).
        world: String,
        #[command(flatten)]
        play: PlayArgs,
    },
}

/// Where `new` starts a project from: exactly one.
#[derive(Args)]
#[group(required = true, multiple = false)]
struct FromArgs {
    /// A catalog world (mapnet, allocator, spinup, pixels) or a built-in with a catalog family
    /// (recall, market), every knob at the lab's value.
    #[arg(long, value_name = "WORLD")]
    from: Option<String>,
    /// A lab experiment as it ran (mapnet-v4-m1-r1): world, knobs, agents and model.
    #[arg(long, value_name = "LAB_EXPERIMENT_ID")]
    from_lab: Option<String>,
    /// A new world: a commented skeleton with a working stub game and its typed manifest.
    #[arg(long)]
    blank: bool,
}

/// `init`: at most one source.
#[derive(Args)]
#[group(required = false, multiple = false)]
struct InitFrom {
    #[arg(long, value_name = "WORLD")]
    from: Option<String>,
    #[arg(long, value_name = "LAB_EXPERIMENT_ID")]
    from_lab: Option<String>,
    #[arg(long)]
    blank: bool,
}

#[derive(Subcommand)]
enum ArchiveCmd {
    /// Push a sealed run's `archive/bundle.tar.zst` with the grant file the controller wrote
    /// (`archive.json`: the service's upload grant and the run it is for), send the sealed notice
    /// with the grant's credential, and write `archive/push.json`; prints it. A development run
    /// does this itself; the host workflow runs it on the host after the export.
    Push {
        /// The run directory.
        run: PathBuf,
        /// The grant file.
        #[arg(long)]
        grant: PathBuf,
    },
    /// Ask the teardown gate whether every archived run of a host is stored
    /// (`GET {url}/archive/has`), with the controller token from the environment; prints the
    /// reply. Exit 0 when it says ok.
    Has {
        /// The service's base URL (the spec's `archive.url`).
        #[arg(long)]
        url: String,
        /// The host key's target.
        #[arg(long)]
        target: String,
        /// The host key's lease.
        #[arg(long)]
        lease: String,
        /// The environment variable holding the controller token.
        #[arg(long, default_value = "OPENSWARM_ARCHIVE_TOKEN")]
        token_env: String,
    },
    /// Archive runs recorded before the archive existed (RM-0006 AR-11). Run it when nothing is
    /// in flight. Per run directory: find the record (a target run's `run.json` and
    /// `export/tree/var/lib/openswarm/<id>/`, on its own `target/lease` host key; any other
    /// directory is the record itself, on this machine's `dev` host key); refuse a target run
    /// whose `run.json` state is not an end state or whose lease is the project's current `up`
    /// lease; copy the record to a staging directory without `live/` and `archive/`, rebuild
    /// `live/` and the bundle there with the collector's `--once` pass, and take the bundle's rid
    /// (the plan's ULID, or `imp-<digest>` for a run recorded before rids; refused when it is not
    /// the one `run.json` names). Then ask the gate, register the host without an address, ask a
    /// grant, push, and send the sealed notice with `backfill: {source, host}` (`source` as
    /// `<project>/runs/<id>`, `host` the machine name the controller registers); retire a target
    /// host only when OpenSwarm's own teardown readback for its lease is in the project's
    /// `target.json`; and write `archive/backfill.json` in the run directory, the only file
    /// written outside the staging directory. Skipped without a request: a run that opted out,
    /// and one whose push or backfill the service already accepted (unless `--recheck`); skipped
    /// by the gate: a rid it knows in any state but `dead`. A record the collector cannot seal is
    /// reported as impossible. Prints `rid  state  bytes  source` per run; exit 1 when a push or
    /// a retirement failed.
    Backfill {
        /// The run directories.
        #[arg(required = true)]
        runs: Vec<PathBuf>,
        /// Build every bundle and print what would be pushed, with no network call.
        #[arg(long)]
        plan: bool,
        /// Ignore the local receipts (`push.json`, `run.json`'s push, `backfill.json`) and let the
        /// gate decide: a rid it knows in any state but `dead` is skipped.
        #[arg(long)]
        recheck: bool,
        /// The service's base URL (the spec's `archive.url`); required without `--plan`.
        #[arg(long)]
        url: Option<String>,
        /// The environment variable holding the controller token.
        #[arg(long, default_value = "OPENSWARM_ARCHIVE_TOKEN")]
        token_env: String,
        /// The staging directory (default: a fresh one under the system temporary directory,
        /// removed at the end); each run's copy is removed after its line.
        #[arg(long)]
        work: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum KeyCmd {
    /// Store PROVIDER's key (for gateway.mode = PROVIDER) from stdin, mode 0600; never on argv.
    Set { provider: String },
}

#[derive(Subcommand, Debug)]
enum GuestCmd {
    /// Build the guest image for this machine's architecture: the guest binaries compile in a
    /// pinned Rust container from the source this binary carries; no Rust or Zig on this machine.
    Build {
        /// The image tag.
        #[arg(long, default_value = run::DEFAULT_IMAGE)]
        tag: String,
        /// The pinned aarch64 nanocodex (default: the repository's release, through `gh`).
        #[arg(long)]
        nanocodex: Option<PathBuf>,
    },
}

fn source(
    from: Option<String>,
    from_lab: Option<String>,
    blank: bool,
    arm: Option<String>,
) -> Option<project::From> {
    match (from, from_lab, blank) {
        (Some(w), _, _) => Some(project::From::World(w)),
        (_, Some(id), _) => Some(project::From::Lab { id, arm }),
        (_, _, true) => Some(project::From::Blank),
        _ => None,
    }
}

/// What `play` (and the `world test` alias) take.
#[derive(Args, Clone)]
struct PlayArgs {
    /// Agents (default: the spec's count; 8 for a bare world).
    #[arg(long)]
    agents: Option<u32>,
    /// Simulated seconds (default: the spec's duration; 60 for a bare world).
    #[arg(long)]
    seconds: Option<f64>,
    /// The scripted policy every agent plays (world-specific: greedy, random, cooperate, hostile).
    #[arg(long)]
    policy: Option<String>,
    /// The game seed (default: the spec's; 1 for a bare world).
    #[arg(long)]
    seed: Option<i64>,
    /// Simulated milliseconds between agent turns.
    #[arg(long, default_value_t = 100)]
    step_ms: i64,
    /// Import a world file that is neither built-in nor in the catalog into a host subprocess
    /// (your own code only) instead of the Docker container play runs it in.
    #[arg(long)]
    host_dev: bool,
    /// Write the game's record into this new directory (for `compare` and `repeat`).
    #[arg(long, value_name = "DIR")]
    record: Option<PathBuf>,
}

impl PlayArgs {
    fn opts(self, target: Option<String>) -> play::Opts {
        play::Opts {
            target,
            agents: self.agents,
            seconds: self.seconds,
            policy: self.policy,
            seed: self.seed,
            step_ms: self.step_ms,
            host_dev: self.host_dev,
            record: self.record,
        }
    }
}

#[derive(Args)]
struct WorldServer {
    /// world.json: the engine config the orchestrator resolved (SPEC §3.4).
    #[arg(long, required = true)]
    config: Option<PathBuf>,
    /// The agent socket (only the edge connects here).
    #[arg(long, required = true)]
    socket: Option<PathBuf>,
    /// The control socket (only the orchestrator connects here).
    #[arg(long, required = true)]
    control: Option<PathBuf>,
    /// The observer API's loopback address, e.g. 127.0.0.1:0.
    #[arg(long, required = true)]
    observer: Option<std::net::SocketAddr>,
    /// The run directory: config.json, inputs.jsonl, events.jsonl, stats.jsonl, final.json.
    #[arg(long, required = true)]
    out: Option<PathBuf>,
    /// The run's edge secret (verifies `x-openswarm-tag`).
    #[arg(long, required = true)]
    edge_secret_file: Option<PathBuf>,
    /// The world program: a JSON array of argv, or words split on whitespace (no shell).
    #[arg(long, conflicts_with = "native")]
    program: Option<String>,
    /// A native world instead of a program (`echo`).
    #[arg(long)]
    native: Option<String>,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Bench { quick, out, only, image } => {
            bench::run(&bench::Opts { quick, out, only, image })?
        }
        Cmd::Check { spec, profile, world_manifest, kit_manifest, kit_digest } => {
            let kit = kit_manifest.as_deref().zip(kit_digest.as_deref());
            std::process::exit(check::run(spec, profile, world_manifest.as_deref(), kit)?);
        }
        Cmd::Params { target } => params(target)?,
        Cmd::New { name, from, arm, code } => {
            let FromArgs { from, from_lab, blank } = from;
            if code {
                let w = from.unwrap_or_default();
                std::process::exit(project::new(&name, &project::From::Mod(w))?);
            }
            let Some(src) = source(from, from_lab, blank, arm) else {
                anyhow::bail!(
                    "say where the project starts: --from WORLD, --from-lab ID or --blank"
                );
            };
            std::process::exit(project::new(&name, &src)?);
        }
        Cmd::Init { from, arm } => {
            let InitFrom { from, from_lab, blank } = from;
            std::process::exit(project::init(source(from, from_lab, blank, arm).as_ref())?);
        }
        Cmd::Play { target, play } => std::process::exit(play::run(&play.opts(target))?),
        Cmd::Build { spec, out } => std::process::exit(mods::build(spec, out)?),
        Cmd::Sweep {
            spec,
            vary,
            set,
            seeds,
            plan,
            out,
            play,
            host_dev,
            runs,
            profile,
            on,
            ttl,
        } => {
            let o = sweep::Opts {
                spec,
                vary,
                set,
                seeds,
                plan,
                out,
                play,
                host_dev,
                runs,
                profile,
                on,
                ttl,
            };
            std::process::exit(sweep::run(&o)?);
        }
        Cmd::Compare { runs, lab, json } => {
            std::process::exit(compare::run(&compare::Opts { runs, lab, json })?)
        }
        Cmd::Repeat { run, plan, runs, key_file, host_dev } => {
            let o = repeat::Opts { run, plan, runs, key_file, host_dev };
            std::process::exit(repeat::run(&o)?);
        }
        Cmd::Plan {
            spec,
            profile,
            world_manifest,
            world_drive,
            kit_manifest,
            kit_digest,
            json,
        } => {
            let drive = world_drive.as_deref().map(|d| native::kit::run_drive(d, d)).transpose()?;
            let p = match &drive {
                Some(d) => {
                    let text = resolved::read_spec(&spec)?;
                    let s = openswarm_proto::spec::SwarmSpec::from_toml(&text)
                        .map_err(anyhow::Error::msg)?;
                    let profile = profile.unwrap_or_else(|| resolved::Profile::for_spec(&s));
                    resolved::resolve_with_schema(&s, profile, &d.manifest)?
                }
                None => resolved::load(&spec, profile, world_manifest.as_deref())?,
            };
            if let (Some(manifest), Some(digest)) = (kit_manifest.as_deref(), kit_digest.as_deref())
            {
                let world = match (&drive, &world_manifest) {
                    (Some(d), _) => Some(d.manifest.clone()),
                    (None, Some(path)) => Some(resolved::read_manifest(path)?),
                    (None, None) => None,
                };
                native::kit::check_plan(&p, manifest, digest, world.as_ref())?;
            }
            if json {
                println!("{}", serde_json::to_string(&p)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&p)?);
            }
        }
        Cmd::Collector { run, host, once, ended, idle_timeout, archive, group_readable } => {
            let idle = Duration::from_secs(idle_timeout);
            openswarm_collector::collector::set_group_readable(group_readable);
            let policy = if archive {
                openswarm_collector::Archive::On(Default::default())
            } else {
                openswarm_collector::Archive::Plan
            };
            let r = if ended {
                openswarm_collector::finish(&run, host, policy)?
            } else {
                openswarm_collector::run(&run, host, once, idle, policy)?
            };
            let end = r.end.map(openswarm_collector::End::as_str);
            let ok = r.end.is_none_or(|e| e == openswarm_collector::End::Sealed);
            println!(
                "{}",
                serde_json::json!({"ok": ok, "end": end, "seq": r.seq, "bundle": r.bundle})
            );
            if !ok {
                std::process::exit(1);
            }
        }
        Cmd::Provider { runs, bind, socket } => provider(runs, bind, socket)?,
        Cmd::Edge { config, access, public } => {
            tokio::runtime::Runtime::new()?.block_on(openswarm_edge::run(
                &config,
                &access,
                public.as_deref(),
            ))?;
        }
        Cmd::Gateway { socket, config, spend, edge_secret_file, admin_socket, run } => {
            init_logs();
            tokio::runtime::Runtime::new()?.block_on(openswarm_gateway::run(
                openswarm_gateway::RunArgs {
                    socket,
                    admin_socket,
                    config,
                    spend,
                    run,
                    edge_secret_file,
                },
            ))?;
        }
        Cmd::Doctor { spec, provider, image, runs, json } => {
            let lines = tokio::runtime::Runtime::new()?.block_on(doctor::checks(
                spec.as_deref(),
                provider,
                image,
                &runs,
            ));
            if !doctor::print(&lines, json) {
                std::process::exit(1);
            }
        }
        Cmd::Ps { json } => {
            let args = if json { vec!["--json".into()] } else { vec![] };
            std::process::exit(host::exec("ps", args)?);
        }
        Cmd::Logs { run, follow } => {
            let mut args: Vec<std::ffi::OsString> = vec![run.into()];
            if follow {
                args.push("-f".into());
            }
            std::process::exit(host::exec("logs", args)?);
        }
        Cmd::Stop { run } => std::process::exit(host::exec("stop", vec![run.into()])?),
        Cmd::View { run, port, allow_host } => {
            std::process::exit(host::exec("deploy-view", host::view_args(run, port, &allow_host))?);
        }
        Cmd::Down { on, discard_unarchived, archive_wait } => {
            let mut args: Vec<std::ffi::OsString> =
                on.map(|t| vec!["--on".into(), t.into()]).unwrap_or_default();
            if discard_unarchived {
                args.push("--discard-unarchived".into());
            }
            if let Some(s) = archive_wait {
                args.extend(["--archive-wait".into(), s.to_string().into()]);
            }
            std::process::exit(host::exec("down", args)?);
        }
        Cmd::Archive { sub: ArchiveCmd::Push { run, grant } } => {
            let code = tokio::runtime::Runtime::new()?.block_on(archive::push_cli(&run, &grant))?;
            std::process::exit(code);
        }
        Cmd::Archive { sub: ArchiveCmd::Has { url, target, lease, token_env } } => {
            let code = tokio::runtime::Runtime::new()?
                .block_on(archive::has_cli(&url, &target, &lease, &token_env))?;
            std::process::exit(code);
        }
        Cmd::Archive {
            sub: ArchiveCmd::Backfill { runs, plan, recheck, url, token_env, work },
        } => {
            let o = backfill::Opts { runs, url, token_env, plan, recheck, work };
            let code = tokio::runtime::Runtime::new()?.block_on(backfill::cli(o))?;
            std::process::exit(code);
        }
        Cmd::Key { sub: KeyCmd::Set { provider } } => std::process::exit(host::key_set(&provider)?),
        Cmd::Guest { sub: GuestCmd::Build { tag, nanocodex } } => {
            std::process::exit(guest::build(&guest::Opts { tag, nanocodex })?)
        }
        Cmd::Run {
            on: Some(target),
            spec,
            plan,
            mock,
            runs,
            image,
            ready_timeout_s,
            endgame_timeout_s,
            ..
        } if target == "docker" => {
            let o = local::Opts {
                spec: spec.unwrap_or_else(|| PathBuf::from(check::PROJECT)),
                runs,
                mock,
                image,
                plan,
                ready_timeout: Duration::from_secs(ready_timeout_s),
                endgame_timeout: Duration::from_secs(endgame_timeout_s),
            };
            let code = tokio::runtime::Runtime::new()?.block_on(local::run(o))?;
            std::process::exit(code);
        }
        Cmd::Run { on: Some(target), spec, plan, ttl, rekit, mock, faults, no_archive, .. } => {
            if mock {
                anyhow::bail!(
                    "--mock is for --on docker; a cloud run's model is the spec's gateway.mode"
                );
            }
            let mut args: Vec<std::ffi::OsString> = vec!["--on".into(), target.into()];
            if let Some(spec) = spec {
                args.insert(0, spec.into());
            }
            if plan {
                args.push("--plan".into());
            }
            if let Some(ttl) = ttl {
                args.extend(["--ttl".into(), ttl.into()]);
            }
            if rekit {
                args.push("--rekit".into());
            }
            if let Some(faults) = faults {
                args.extend(["--faults".into(), std::path::absolute(faults)?.into()]);
            }
            if no_archive {
                args.push("--no-archive".into());
            }
            std::process::exit(host::exec("deploy-run", args)?);
        }
        Cmd::Run {
            spec,
            plan,
            runs,
            ready_timeout_s,
            endgame_timeout_s,
            image,
            deployment,
            evidence,
            rid,
            no_archive,
            ..
        } => {
            let spec = spec.unwrap_or_else(|| PathBuf::from(check::PROJECT));
            if sweep::declared(&spec) {
                anyhow::bail!(
                    "{} declares [[sweep]] arms: `openswarm sweep {}` validates and runs every arm \
                     (run would run only the base)",
                    spec.display(),
                    spec.display()
                );
            }
            if plan {
                let mut p = resolved::load(
                    &spec,
                    deployment.as_ref().map(|_| resolved::Profile::Native),
                    None,
                )?;
                if let Some(image) = &image {
                    p.spec.sandbox.image = Some(image.clone());
                    p = resolved::resolve(
                        &p.spec,
                        spec.parent().unwrap_or(std::path::Path::new(".")),
                        p.profile,
                    )?;
                }
                println!("{}", serde_json::to_string_pretty(&p)?);
                return Ok(());
            }
            let opts = run::Opts {
                spec,
                runs,
                image,
                ready_timeout: Duration::from_secs(ready_timeout_s),
                endgame_timeout: Duration::from_secs(endgame_timeout_s),
                deployment,
                evidence,
                rid,
                no_archive,
            };
            let code = tokio::runtime::Runtime::new()?.block_on(run::run(opts))?;
            std::process::exit(code);
        }
        Cmd::Native { sub } => {
            let code = native::run(sub)?;
            std::process::exit(code);
        }
        Cmd::Replay { run, evidence } => {
            let hosts = knobs::world_hosts();
            if let Some(e) = &evidence {
                std::fs::create_dir_all(e)?;
            }
            let v = openswarm_record::replay::replay_run(&run, &hosts, evidence.as_deref())?;
            println!("{}", serde_json::to_string(&v)?);
            if !v.matched {
                std::process::exit(1);
            }
        }
        Cmd::Report { run } => {
            print!("{}", openswarm_record::report::write(&run)?);
        }
        Cmd::World { sub: Some(WorldCmd::Registered { deployment }), .. } => {
            init_logs();
            native::world::run_registered(&deployment)?;
        }
        Cmd::World { sub: Some(WorldCmd::Drive { src, out }), .. } => {
            println!("{}", project::world_drive(&src, &out)?);
        }
        Cmd::World { sub: Some(WorldCmd::Test { world, play }), .. } => {
            std::process::exit(play::run(&play.opts(Some(world)))?)
        }
        Cmd::World { sub: None, server } => {
            init_logs();
            let WorldServer {
                config,
                socket,
                control,
                observer,
                out,
                edge_secret_file,
                program,
                native,
            } = server;
            let need = |what: &str| anyhow::anyhow!("openswarm world needs --{what}");
            let world = match (program, native) {
                (Some(cmd), _) => openswarm_world::WorldSource::program(&cmd)?,
                (None, Some(name)) => openswarm_world::WorldSource::Native(name),
                (None, None) => anyhow::bail!("name a world: --program or --native"),
            };
            openswarm_world::run(openswarm_world::Args {
                config: config.ok_or_else(|| need("config"))?,
                socket: socket.ok_or_else(|| need("socket"))?,
                control: control.ok_or_else(|| need("control"))?,
                observer: observer.ok_or_else(|| need("observer"))?,
                out: out.ok_or_else(|| need("out"))?,
                edge_secret_file: edge_secret_file.ok_or_else(|| need("edge-secret-file"))?,
                world,
            })?;
        }
    }
    Ok(())
}

/// `openswarm params [WORLD|SPEC]`: the knob table; a spec adds its current values.
fn params(target: Option<String>) -> anyhow::Result<()> {
    let target = match target {
        Some(t) => t,
        None => check::spec_path(None)?.display().to_string(),
    };
    let catalog = knobs::catalog()?;
    if target.ends_with(".toml") {
        let path = std::path::Path::new(&target);
        let text = resolved::read_spec(path)?;
        let spec = openswarm_proto::spec::SwarmSpec::from_toml(&text)
            .map_err(|e| anyhow::anyhow!("{target}: {e}\nfix: openswarm check {target}"))?;
        let w = knobs::resolve(&spec.world.name, &check::base_of(path), catalog.as_ref())?;
        let current = serde_json::Map::from_iter(spec.world.params);
        print!("{}", knobs::table(&w, Some(&current), &target));
    } else {
        let w = knobs::resolve(&target, std::path::Path::new("."), catalog.as_ref())?;
        print!("{}", knobs::table(&w, None, &target));
    }
    Ok(())
}

/// `openswarm provider`: bind, print the ready line, serve until a signal.
fn provider(
    runs: PathBuf,
    bind: Option<std::net::SocketAddr>,
    socket: Option<PathBuf>,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use tokio::signal::unix::{signal, SignalKind};
    init_logs();
    anyhow::ensure!(runs.is_dir(), "--runs {} is not a directory", runs.display());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        let stop = async move {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        };
        let cfg = openswarm_provider::Config::new(runs);
        if let Some(path) = socket {
            if let Ok(m) = std::fs::symlink_metadata(&path) {
                use std::os::unix::fs::FileTypeExt as _;
                anyhow::ensure!(
                    m.file_type().is_socket(),
                    "{} exists and is not a socket",
                    path.display()
                );
                std::fs::remove_file(&path)?;
            }
            let l = bind_private_socket(&path)?;
            println!("{}", serde_json::json!({"ok": true, "provider": path.display().to_string()}));
            let p = openswarm_provider::Provider::new(cfg);
            openswarm_provider::serve_unix(p, l, stop).await?;
        } else {
            let addr = bind.unwrap_or_else(|| ([127, 0, 0, 1], 8790).into());
            anyhow::ensure!(addr.ip().is_loopback(), "--bind must be a loopback address");
            let l = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("bind {addr}"))?;
            let addr = l.local_addr()?;
            println!("{}", serde_json::json!({"ok": true, "provider": addr.to_string()}));
            let p = openswarm_provider::Provider::new(cfg.bound_to(addr));
            openswarm_provider::serve_tcp(p, l, stop).await?;
        }
        anyhow::Ok(())
    })
}

/// Bind a unix socket that is never reachable at a wider mode than 0600, without touching the
/// process umask (which needs `unsafe`): bind inside a fresh 0700 directory beside `path`, set
/// 0600, then rename the socket into place. A bound listener survives the rename.
fn bind_private_socket(path: &std::path::Path) -> anyhow::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

    use anyhow::Context as _;
    let parent =
        path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    // short: the socket path inside it must still fit in sun_path
    let dir = parent.join(format!(".p{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("create {}", dir.display()))?;
    let inner = dir.join("s");
    let bound = (|| {
        let l = tokio::net::UnixListener::bind(&inner)
            .with_context(|| format!("bind {}", inner.display()))?;
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&inner, path).with_context(|| format!("rename to {}", path.display()))?;
        anyhow::Ok(l)
    })();
    let _ = std::fs::remove_file(&inner);
    let _ = std::fs::remove_dir(&dir);
    bound
}

/// Logs to stderr; `RUST_LOG` overrides the default (`info` for our crates, `warn` for the rest).
fn init_logs() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new("warn,openswarm_gateway=info,openswarm_world=info")
    });
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stderr());
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(ansi)
        .with_env_filter(filter)
        .init();
}
