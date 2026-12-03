//! openswarm-world: the world server, the live process around the engine (SPEC §3.1, §3.5, §3.9,
//! §4.1; `docs/WORLD-SERVER.md`).
//!
//! `openswarm world` is one of the four host processes. It owns the clock and the order of inputs,
//! parks and wakes waits, serves the agent API and MCP to the edge, the control API to the
//! orchestrator and the read-only observer API, and writes the engine's half of the run record.
//! It calls `openswarm-engine` for the game, `openswarm-world-transport` for a world program,
//! `openswarm-world-guest` for a world in a guest and `openswarm-service-auth` for every peer
//! check; `openswarm run` starts it, and on the native profile the Witness (`openswarm-witness`)
//! journals for it.
//!
//! ```text
//!   edge ──/world/*, /mcp──► agent.sock ──► AgentApi ──► Core (one thread, owns the Engine)
//!   orchestrator ──open, close, state──► control.sock ──► Control ──► Core
//!   local reader ──GET /state, /events──► observer (loopback TCP or observer.sock) ◄── event log
//!   Core ──► inputs.jsonl (fsync, then apply) ──► Engine ──► events.jsonl, final.json, stats.jsonl
//! ```
//!
//! [`run`] is the development profile ([`Args`]: same-UID peers, a local [`FileInputLog`], a
//! loopback observer); [`run_native`] the registered one ([`NativeWorld`]: a fixed peer UID per
//! socket, the Witness journal behind [`InputLog`], an observer unix socket). [`WorldSource`]
//! names the world: a native one, a program, or a [`GuestSlot`]. The sequencer is [`core::Core`]
//! with its [`Handle`] and [`Clock`]; the three endpoints are [`agent`], [`control`] and
//! [`observer`], with [`mcp`] mapping the MCP tools onto the same operations; [`log`] holds the
//! durability contract ([`Durability`], [`Ack`]) and the observer's bounded [`log::Feed`];
//! [`http`] is the plumbing the three share.
//!
//! Trust and invariants. The agent socket expects the edge (on the native profile, the edge's UID
//! alone) and every request on it must carry a valid edge tag (`openswarm_proto::tag`); an agent's
//! claims never reach the engine. Every unix listener is an [`access::GuardedListener`] that checks
//! the kernel peer UID before reading a byte; socket modes narrow access but never replace that
//! check. The observer shows what the event stream already says and never an agent's view. An
//! input is written and fsynced before the engine applies it and before any reply acknowledges it
//! (on the native profile, acknowledged by the Witness instead). The engine runs on one OS thread
//! and sees only game time stamped from this process's monotonic clock. An early `act` is held up
//! to [`core::HOLD_MS`] rather than refused; at most [`core::MAX_WAITS`] parked waits per agent,
//! each at most [`core::MAX_WAIT_MS`]; a request body is at most [`agent::MAX_BODY`] bytes and an
//! action [`agent::MAX_ACT`]. A stop signal closes the game ([`STOPPED`]) and writes `final.json`
//! before the process ends.
#![warn(missing_docs)]

pub mod access;
pub mod agent;
pub mod control;
pub mod core;
pub mod http;
pub mod log;
pub mod mcp;
pub mod observer;
mod startup_profile;
pub mod state;

use std::{
    collections::BTreeSet,
    io::{Read as _, Write as _},
    net::SocketAddr,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{atomic::AtomicU64, Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{bail, Context as _};
use openswarm_engine::{EchoWorld, Engine, Sinks, World};
use openswarm_service_auth::ExpectedPeer;
use openswarm_world_guest::{
    GuestDeadlines, GuestError, GuestFault, GuestWorld, SharedExchange, ShutdownHandle,
};
use openswarm_world_transport::{ProgramOptions, ProgramWorld};
use serde_json::{json, Value};
use tokio::{net::UnixListener, sync::oneshot};

pub use crate::{
    access::NativeWorld,
    core::{Clock, Core, Handle},
    log::{Ack, Backing, Durability, DurabilityError, FileInputLog, InputLog, DURABILITY},
};

use crate::{
    access::{DevelopmentAccess, NativeAccess, ObserverEndpoint, ServiceTasks, WitnessJournal},
    agent::AgentApi,
    control::Control,
    core::{CoreParts, Shared},
    log::{create_log, write_atomic, EventLog, Fatal},
    observer::Observer,
    startup_profile::{Mark, Profile},
};

/// The largest `world.json` accepted.
const MAX_CONFIG: u64 = 1 << 20;
/// The close reason on SIGTERM or SIGINT.
pub const STOPPED: &str = "the world server was stopped";

/// Where the world's logic comes from.
#[derive(Debug, Clone)]
pub enum WorldSource {
    /// A native world by name (`echo`).
    Native(String),
    /// A world program: argv, no shell. Development only.
    Program(Vec<String>),
    /// A world in a guest microVM, reached through the registered world slot (native only).
    Guest(GuestSlot),
}

/// The registered `world-live` slot of a guest world (RUST_WORLD_GUESTS.md §3e(iii)) and the
/// Witness exchange its calls, events and seal go through. Built by the native composition from
/// the root deployment descriptor; the exchange is the Witness client as a trait object.
#[derive(Clone)]
pub struct GuestSlot {
    /// The slot socket path the world server UID owns; bound by the world server.
    pub socket: PathBuf,
    /// The relaying root helper, the only peer accepted on the slot.
    pub helper: ExpectedPeer,
    /// How long to wait for the relayed connection once the slot is bound (boot 20 s + margin).
    pub accept_deadline: Duration,
    /// The Witness exchange, shared with the event sink and the seal. Its own client: the
    /// journal's `WitnessInputLog` is a separate one.
    pub exchange: SharedExchange,
    /// The acknowledged input `seq` the world's `begin`s name: set by the input sink from the
    /// journal's checked ack before the engine applies the input (`hello` and setup: 0).
    pub seq: Arc<AtomicU64>,
}

impl GuestSlot {
    /// A slot description. `exchange` is typically
    /// `SharedExchange::new(Box::new(witness_client))`.
    pub fn new(
        socket: PathBuf,
        helper: ExpectedPeer,
        accept_deadline: Duration,
        exchange: SharedExchange,
    ) -> Self {
        GuestSlot { socket, helper, accept_deadline, exchange, seq: Arc::default() }
    }
}

impl std::fmt::Debug for GuestSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestSlot")
            .field("socket", &self.socket)
            .field("helper", &self.helper)
            .field("accept_deadline", &self.accept_deadline)
            .finish_non_exhaustive()
    }
}

impl WorldSource {
    /// `--program` as given: a JSON array of strings, or words split on whitespace (no quoting).
    pub fn program(cmd: &str) -> anyhow::Result<WorldSource> {
        let argv: Vec<String> = if cmd.trim_start().starts_with('[') {
            serde_json::from_str(cmd).context("--program: a JSON array of strings")?
        } else {
            cmd.split_whitespace().map(str::to_string).collect()
        };
        if argv.is_empty() || argv[0].is_empty() {
            bail!("--program: an empty command");
        }
        Ok(WorldSource::Program(argv))
    }
}

/// `openswarm world`'s arguments.
#[derive(Debug, Clone)]
pub struct Args {
    /// `world.json`: the engine config the orchestrator resolved (SPEC §3.4).
    pub config: PathBuf,
    /// The agent socket (the edge connects here).
    pub socket: PathBuf,
    /// The control socket (the orchestrator connects here).
    pub control: PathBuf,
    /// The observer's loopback address (port 0 picks one; the ready line says which).
    pub observer: SocketAddr,
    /// The run directory.
    pub out: PathBuf,
    /// The run's edge secret.
    pub edge_secret_file: PathBuf,
    /// The world.
    pub world: WorldSource,
}

/// Run a development world server until SIGTERM or SIGINT (which close the game and write
/// `final.json` first): same-UID peers ([`access::DevelopmentAccess`]), the local `inputs.jsonl`
/// journal, a loopback observer. Prints one ready line on stdout once every listener is bound:
/// `{"ok":true,"socket":…,"control":…,"observer":"127.0.0.1:port","profile":"development"}`.
pub fn run(args: Args) -> anyhow::Result<()> {
    run_with_log(args, None)
}

/// [`run`] with the input log given: `None` is the development profile (`inputs.jsonl`, fsynced per
/// input, [`FileInputLog`]). Test adapters may inject failures here; native composition uses
/// [`run_native`].
pub fn run_with_log(args: Args, input_log: Option<Box<dyn InputLog>>) -> anyhow::Result<()> {
    if !args.observer.ip().is_loopback() {
        bail!("--observer must be a loopback address, not {}", args.observer);
    }
    if matches!(args.world, WorldSource::Guest(_)) {
        bail!("guest worlds run only in the native profile");
    }
    let secret =
        openswarm_proto::tag::read_secret(&args.edge_secret_file).map_err(anyhow::Error::msg)?;
    let config = read_config(&args.config)?;
    let access = DevelopmentAccess {
        agent: args.socket.clone(),
        control: args.control.clone(),
        observer: ObserverEndpoint::Loopback(args.observer),
    };
    // Each listener unlinks only the socket inode it created.
    run_profile(
        Launch::Development { access, input_log },
        config,
        secret,
        &args.out,
        &args.out,
        &args.world,
    )
}

/// Run a registered native world server ([`access::NativeWorld`]): fixed peer UIDs per socket, the
/// Witness journal, an observer unix socket. The ready line's `profile` is `native`. The journal is
/// the Witness's: no `inputs.jsonl` is written.
pub fn run_native(world: NativeWorld) -> anyhow::Result<()> {
    let NativeWorld { access, config, secret, witness, out, public, world } = world;
    if matches!(world, WorldSource::Program(_)) {
        bail!("native world services require registered guest transport; host programs are development only");
    }
    let launch = Launch::Native { access, journal: WitnessJournal::new(witness) };
    run_profile(launch, config.into_config(), secret.expose().to_vec(), &out, &public, &world)
}

/// Which profile [`run_profile`] serves. The native profile carries its own journal; the
/// development profile makes the local one, so a native world can never be given a
/// [`FileInputLog`].
enum Launch {
    Development { access: DevelopmentAccess, input_log: Option<Box<dyn InputLog>> },
    Native { access: NativeAccess, journal: WitnessJournal },
}

/// A profile's listeners, once its journal has gone to the sinks.
enum Access {
    Development(DevelopmentAccess),
    Native(NativeAccess),
}

impl Access {
    async fn bind(&self) -> Result<access::Listeners, access::AccessError> {
        match self {
            Access::Development(a) => a.bind().await,
            Access::Native(a) => a.bind().await,
        }
    }
}

/// `out` holds `config.json` and `logs/`; `record` holds `events.jsonl`, `stats.jsonl` and
/// `final.json`: the same directory on development, the run's `public/world/` on native (N3).
fn run_profile(
    launch: Launch,
    config: serde_json::Map<String, Value>,
    secret: Vec<u8>,
    out: &Path,
    record: &Path,
    world_source: &WorldSource,
) -> anyhow::Result<()> {
    let mut startup = Profile::when_enabled(
        matches!(launch, Launch::Native { .. }) && matches!(world_source, WorldSource::Guest(_)),
        std::env::var_os("OPENSWARM_WORLD_STARTUP_PROFILE").as_deref(),
    );
    let result = run_profile_inner(launch, config, secret, out, record, world_source, &mut startup);
    retain_partial_startup(startup, out, result)
}

fn retain_partial_startup(
    startup: Option<Profile>,
    out: &Path,
    result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    // If startup ended before the API accept tasks were spawned, retain the partial profile
    // after the runtime has stopped. A diagnostic failure cannot replace the first world error.
    if let Some(mut startup) = startup &&
        startup.retain(out, result.is_err()).is_err()
    {
        tracing::warn!("native world startup profile was not durably retained");
    }
    result
}

fn run_profile_inner(
    launch: Launch,
    config: serde_json::Map<String, Value>,
    secret: Vec<u8>,
    out: &Path,
    record: &Path,
    world_source: &WorldSource,
    startup: &mut Option<Profile>,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(out.join("logs")).context("create the run directory")?;
    log::sync_dir(out).context("the run directory")?;
    if record != out {
        std::fs::create_dir_all(record).context("create the record directory")?;
        log::sync_dir(record).context("the record directory")?;
    }

    // the record: the inputs are written before they are applied, the events as they are emitted
    let clock = Clock::start();
    let config =
        engine_config(config, matches!(launch, Launch::Development { .. }), clock.epoch_ms());
    let guest = match world_source {
        WorldSource::Guest(slot) => Some(slot.clone()),
        _ => None,
    };
    let pinned = match &guest {
        Some(_) => Some(
            openswarm_engine::expand(&Value::Object(config.clone()))
                .map_err(|e| anyhow::anyhow!("{e}"))?,
        ),
        None => None,
    };
    let config = Value::Object(config);
    let (access, inputs): (Access, Box<dyn InputLog>) = match launch {
        Launch::Development { access, input_log } => {
            let log = match input_log {
                Some(log) => log,
                None => Box::new(
                    FileInputLog::create(&out.join("inputs.jsonl")).context("inputs.jsonl")?,
                ),
            };
            (Access::Development(access), log)
        }
        Launch::Native { access, journal } => (Access::Native(access), Box::new(journal)),
    };
    let (events, feed) = EventLog::create(&record.join("events.jsonl")).context("events.jsonl")?;
    let events = Arc::new(Mutex::new(events));
    let stats = create_log(&record.join("stats.jsonl")).context("stats.jsonl")?;
    let mut text = serde_json::to_vec(&config)?;
    text.push(b'\n');
    write_atomic(&out.join("config.json"), &text).context("config.json")?;

    let fatal: Fatal = Arc::default();
    // the engine's sinks are made before the engine, which names the agents: the score events reach
    // the shared standings through this slot once it is filled
    let shared_slot: Arc<std::sync::OnceLock<Arc<Shared>>> = Arc::default();
    let sinks = {
        let (fatal, events, slot) = (fatal.clone(), events.clone(), shared_slot.clone());
        let witness = guest.as_ref().map(|g| g.exchange.clone());
        let cursor = guest.as_ref().map(|g| g.seq.clone());
        Sinks {
            // durable before applied: an append that fails answers Err, and the engine applies
            // nothing for it
            on_input: input_sink(inputs, fatal.clone(), cursor),
            on_event: event_sink(witness, fatal, events, slot),
        }
    };
    // the guest world's live carrier, set once the relayed connection is accepted: the seal is the
    // last world exchange, so it ends the carrier (the guest then sees EOF)
    let carrier: Arc<std::sync::OnceLock<ShutdownHandle>> = Arc::default();
    let seal = guest.as_ref().map(|g| {
        let (w, carrier) = (g.exchange.clone(), carrier.clone());
        Box::new(move |fin: &Value, reason: &str| {
            w.seal_and_end(fin, reason, carrier.get())
                .map(|_| ())
                .map_err(|e| format!("witness seal: {e}"))
        }) as core::SealSink
    });
    let out_dir = record.to_path_buf();
    // the world state record, when the config asks for one (`state`): `world/state.jsonl` in a
    // development run directory, `state.jsonl` beside the other world projections on native
    let state_path = state::StateRecord::path(out, record);
    // builds the engine (which says `hello`) over `world`; the guest profile calls it only once the
    // relayed connection is accepted
    let build = move |world: Box<dyn World>| -> anyhow::Result<(CoreParts, Arc<Shared>)> {
        let eng = Engine::new(&config, world, sinks).map_err(|e| anyhow::anyhow!("{e}"))?;
        let state = state::Options::from_config(eng.config())
            .map(|o| state::StateRecord::new(state_path, o));
        let shared = Shared::new(
            eng.info().name.clone(),
            eng.agents().iter().cloned().collect::<BTreeSet<_>>(),
            feed,
        );
        let _ = shared_slot.set(shared.clone());
        let parts = CoreParts {
            eng,
            clock,
            shared: shared.clone(),
            events,
            fatal,
            out: out_dir,
            stats,
            seal,
            state,
        };
        Ok((parts, shared))
    };
    let start = match world_source {
        WorldSource::Native(name) if name == "echo" => {
            let (parts, shared) = build(Box::new(EchoWorld::new()))?;
            Start::Built(Box::new(parts), shared)
        }
        WorldSource::Native(name) => bail!("no native world {name:?} (native worlds: echo)"),
        WorldSource::Program(argv) => {
            let opts = ProgramOptions {
                stderr: Some(out.join("logs/world-program.log")),
                ..Default::default()
            };
            let world = ProgramWorld::spawn(argv, opts)
                .with_context(|| format!("start the world program {argv:?}"))?;
            let (parts, shared) = build(Box::new(world))?;
            Start::Built(Box::new(parts), shared)
        }
        WorldSource::Guest(slot) => Start::Guest {
            slot: slot.clone(),
            pinned: pinned.unwrap_or_default(),
            build: Box::new(build),
            carrier,
        },
    };

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let r = rt.block_on(serve(&access, start, secret, startup, out));
    rt.shutdown_timeout(Duration::from_millis(100));
    r
}

fn read_config(path: &Path) -> anyhow::Result<serde_json::Map<String, Value>> {
    let f =
        std::fs::File::open(path).with_context(|| format!("world config {}", path.display()))?;
    let mut raw = Vec::new();
    f.take(MAX_CONFIG + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_CONFIG {
        bail!("world config {}: larger than {MAX_CONFIG} bytes", path.display());
    }
    match serde_json::from_slice(&raw)
        .with_context(|| format!("world config {}", path.display()))?
    {
        Value::Object(m) => Ok(m),
        _ => bail!("world config {}: not a JSON object", path.display()),
    }
}

/// Bind a private unix socket: a stale socket at the path is replaced, anything else there is an
/// error. Mode 0600.
pub fn bind_unix(path: &Path) -> anyhow::Result<UnixListener> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            bail!("{} exists and is not a socket", path.display());
        }
        std::fs::remove_file(path).context("remove stale socket")?;
    }
    let l = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .context("chmod socket")?;
    Ok(l)
}

/// The engine config the profile runs with. Development adds `clock.epochMs`; the native config
/// is the pinned one, byte for byte (§3d): the epoch travels in the Witness's first input
/// envelope, never in the engine config.
fn engine_config(
    mut config: serde_json::Map<String, Value>,
    development: bool,
    epoch_ms: i64,
) -> serde_json::Map<String, Value> {
    if development {
        config.insert("clock".into(), json!({"epochMs": epoch_ms}));
    }
    config
}

/// The event sink. With `witness` (the guest profile) each event is acknowledged by the Witness
/// before anything else sees it (a slice of several, one score pass, in one `events` request),
/// and the first failed or mismatching ack latches: those events and every later one (the rest of
/// the same apply included) go nowhere, not to the Witness, the
/// observer feed or `events.jsonl`, so the record has no gap; the pending reply becomes a refusal
/// and no `final.json` is written. Without `witness` the sink is the development one, unchanged.
fn event_sink(
    witness: Option<SharedExchange>,
    fatal: Fatal,
    events: Arc<Mutex<EventLog>>,
    slot: Arc<std::sync::OnceLock<Arc<Shared>>>,
) -> openswarm_engine::EventSink {
    Box::new(move |es| {
        if let Some(w) = &witness {
            // latched: checked on the way in, before the Witness call or any write (the lock is
            // not held across the call; this sink runs on the engine's thread only)
            if fatal.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
                return;
            }
            if let Err(why) = witness_events(w, es) {
                fatal.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(why);
                return;
            }
        }
        for e in es {
            if let Some(s) = slot.get() {
                s.note_event(e);
            }
            events.lock().unwrap_or_else(|p| p.into_inner()).event(e)
        }
    })
}

/// The input sink: durable before applied. An append that fails answers Err, and the engine
/// applies nothing for it. With `cursor` (the guest profile) the checked ack's `seq` is stored
/// before the engine applies the input, so the world calls it causes `begin` under that seq.
fn input_sink(
    mut inputs: Box<dyn InputLog>,
    fatal: Fatal,
    cursor: Option<Arc<AtomicU64>>,
) -> openswarm_engine::InputSink {
    Box::new(move |i| match inputs.append(i) {
        Ok(ack) => {
            tracing::trace!(seq = ack.seq, digest = %ack.digest, "input durable");
            if let Some(c) = &cursor {
                c.store(ack.seq, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(())
        }
        Err(e) => {
            fatal.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(e.to_string());
            Err(openswarm_engine::SinkError::from_error(e))
        }
    })
}

/// The `Ack` the Witness gave events must name the last of them: same `n`, and the digest the
/// Witness computed over exactly the lines it fsynced (the client checks that digest; `n` is
/// checked here). One event goes as `event`, several as `events`.
fn witness_events(w: &SharedExchange, es: &[openswarm_proto::Event]) -> Result<(), String> {
    let Some(last) = es.last() else { return Ok(()) };
    let ack = if es.len() == 1 { w.event(last) } else { w.events(es) };
    match ack {
        Ok(ack) if ack.n == last.n => Ok(()),
        Ok(ack) => Err(format!("witness event {} acknowledged as {}", last.n, ack.n)),
        Err(err) => Err(format!("witness event {}: {err}", last.n)),
    }
}

/// What [`serve`] starts: an engine already built, or a guest world whose engine is built once
/// the relayed connection is accepted.
enum Start {
    Built(Box<CoreParts>, Arc<Shared>),
    Guest {
        slot: GuestSlot,
        pinned: serde_json::Map<String, Value>,
        build: BuildEngine,
        carrier: Arc<std::sync::OnceLock<ShutdownHandle>>,
    },
}

/// Builds the engine over a world (its `hello` runs here) and the core's parts.
type BuildEngine =
    Box<dyn FnOnce(Box<dyn World>) -> anyhow::Result<(CoreParts, Arc<Shared>)> + Send>;

async fn serve(
    access: &Access,
    start: Start,
    secret: Vec<u8>,
    startup: &mut Option<Profile>,
    out: &Path,
) -> anyhow::Result<()> {
    // the peers are fixed and the sockets bound before the engine's thread starts; a refused peer
    // is dropped unread
    let listeners = access.bind().await?;
    if let Some(startup) = startup {
        startup.mark(Mark::ListenersBound);
    }
    let profile = match listeners.profile {
        openswarm_service_auth::PeerProfile::DevelopmentUnix => "development",
        openswarm_service_auth::PeerProfile::NativeLinux => "native",
    };
    let ready = json!({
        "ok": true,
        "socket": listeners.agent.path(),
        "control": listeners.control.path(),
        "observer": listeners.observer.describe(),
        "profile": profile,
    });
    let (world_l, control_l) = (Arc::new(listeners.agent), Arc::new(listeners.control));
    let obs_l = Arc::new(listeners.observer);
    // A guest world: bind the slot, say ready (the coordinator then STARTs the VM and waits for
    // its Ready fact), and only then accept the one relayed connection and build the engine, whose
    // `hello` is call 1. Connections to the other sockets wait in their backlogs meanwhile.
    let mut watch_task = None;
    let (parts, shared, said_ready) = match start {
        Start::Built(parts, shared) => (*parts, shared, false),
        Start::Guest { slot, pinned, build, carrier } => {
            // `_slot_guard` drops at the end of this arm: once the engine is built the slot path
            // is unlinked (intended; the listener lives on in the SlotWatch, reachable by no path)
            let (slot_l, _slot_guard) = access::bind_native_slot(&slot.socket)?;
            if let Some(startup) = startup {
                startup.mark(Mark::GuestSlotBound);
            }
            say(&ready)?;
            let deadline = tokio::time::Instant::now() + slot.accept_deadline;
            let (conn, watch) =
                openswarm_world_guest::GuestSlot::accept(slot_l, slot.helper, deadline).await?;
            if let Some(startup) = startup {
                startup.mark(Mark::GuestStreamAccepted);
            }
            let mut world = GuestWorld::accept_with_cursor(
                conn,
                slot.exchange.clone(),
                GuestDeadlines::default(),
                slot.seq.clone(),
            )?
            .pinned_config(&pinned);
            if let Some(observer) = startup.as_mut().and_then(Profile::take_observer) {
                world = world.with_rpc_observer(observer);
            }
            let poisoner = world.poisoner();
            let _ = carrier.set(world.shutdown_handle());
            let task = tokio::spawn(async move {
                if let GuestError::SecondConnection = watch.second().await {
                    tracing::error!("a second authenticated connection on the guest world slot");
                    poisoner.poison(GuestFault::Second);
                }
            });
            let profile_build = startup.is_some();
            let built = match tokio::task::spawn_blocking(move || {
                let started = profile_build.then(Instant::now);
                let result = build(Box::new(world));
                (result, started, profile_build.then(Instant::now))
            })
            .await
            {
                Ok((result, started, ended)) => {
                    if let (Some(startup), Some(started), Some(ended)) =
                        (startup.as_mut(), started, ended)
                    {
                        startup.mark_at(Mark::EngineBuildStart, started);
                        startup.mark_at(Mark::EngineBuildEnd, ended);
                        startup.finish_build();
                    }
                    result
                }
                Err(e) => Err(anyhow::Error::from(e)),
            };
            match built {
                Ok((parts, shared)) => {
                    watch_task = Some(task);
                    (parts, shared, true)
                }
                Err(e) => {
                    task.abort();
                    let _ = task.await;
                    return Err(e);
                }
            }
        }
    };

    let (core, handle, rx) = Core::new(parts);
    let (done_tx, mut done_rx) = oneshot::channel();
    std::thread::Builder::new().name("openswarm-engine".into()).spawn(move || {
        let _ = done_tx.send(core.run(rx));
    })?;

    let agent = Arc::new(AgentApi { handle: handle.clone(), shared: shared.clone(), secret });
    let control = Arc::new(Control { handle: handle.clone() });
    let observer = Arc::new(Observer { handle: handle.clone(), shared: shared.clone() });
    // every accept loop and connection task is owned here and ended by the bounded shutdown below
    let mut tasks = ServiceTasks::new();
    tasks.serve_guarded(world_l.clone(), shared.clone(), move |req| agent.clone().handle(req));
    tasks.serve_guarded(control_l.clone(), shared.clone(), move |req| control.clone().handle(req));
    tasks.serve_observer(obs_l.clone(), shared.clone(), move |req| observer.clone().handle(req));
    if let Some(startup) = startup {
        // Tasks are spawned, not proof that a first request was accepted or answered.
        startup.mark(Mark::ApiAcceptTasksSpawned);
    }

    if !said_ready {
        say(&ready)?;
    }

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    // /control/close leaves the service available until SIGTERM. Publish now so diagnostics
    // are available before export stops the service. The writer is owned and joined below;
    // no diagnostic I/O runs on the async executor or the engine/request thread.
    let profile_writer = startup.take().map(|mut startup| {
        let out = out.to_path_buf();
        tokio::task::spawn_blocking(move || startup.retain(&out, false))
    });
    let result = tokio::select! {
        r = &mut done_rx => r,
        _ = term.recv() => stop(&handle, &mut done_rx).await,
        _ = int.recv() => stop(&handle, &mut done_rx).await,
    };
    // stop accepting, then let the last replies (the close woke every wait) reach their callers,
    // within a bound
    let report = tasks.shutdown(Duration::from_secs(2)).await;
    if report.aborted > 0 {
        tracing::warn!(
            aborted = report.aborted,
            finished = report.finished,
            "connections aborted at shutdown"
        );
    }
    if let Some(t) = watch_task {
        t.abort();
        let _ = t.await;
    }
    if let Some(writer) = profile_writer &&
        !matches!(writer.await, Ok(Ok(())))
    {
        tracing::warn!("native world startup profile was not durably retained");
    }
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => bail!("the world server stopped: {e}"),
        Err(_) => bail!("the engine's thread ended without a word"),
    }
}

/// The one ready line on stdout.
fn say(ready: &Value) -> anyhow::Result<()> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{ready}")?;
    stdout.flush()?;
    Ok(())
}

async fn stop(
    handle: &Handle,
    done: &mut oneshot::Receiver<Result<(), String>>,
) -> Result<Result<(), String>, oneshot::error::RecvError> {
    let _ = handle.call(|c| c.stop(STOPPED)).await;
    done.await
}

#[cfg(test)]
mod guest_tests {
    use std::os::unix::fs::MetadataExt as _;

    use openswarm_world_guest::{EventAck, ExchangeError, Sealed, WitnessExchange};

    use super::*;

    struct Acks(Option<u64>);

    impl WitnessExchange for Acks {
        fn begin(&mut self, _: u64, _: u64, _: &str, _: &Value) -> Result<String, ExchangeError> {
            Err(ExchangeError::Timeout)
        }

        fn complete(&mut self, _: u64, _: &str, _: &str, _: u64) -> Result<(), ExchangeError> {
            Err(ExchangeError::Timeout)
        }

        fn event(&mut self, e: &openswarm_proto::Event) -> Result<EventAck, ExchangeError> {
            match self.0 {
                Some(n) => Ok(EventAck { n: n.max(e.n), event_sha256: String::new() }),
                None => Err(ExchangeError::Refused { verb: "event", why: "poisoned".into() }),
            }
        }

        fn seal(&mut self, _: &Value, _: &str) -> Result<Sealed, ExchangeError> {
            Err(ExchangeError::Timeout)
        }
    }

    fn event(n: u64) -> openswarm_proto::Event {
        openswarm_proto::Event {
            n,
            seq: 1,
            t: 0,
            actor: "arena".into(),
            kind: "task.x".into(),
            data: json!({}),
            reason: None,
        }
    }

    #[test]
    fn an_event_needs_the_witness_ack_naming_it() {
        let ok = SharedExchange::new(Box::new(Acks(Some(0))));
        assert_eq!(witness_events(&ok, &[event(3)]), Ok(()));
        let wrong = SharedExchange::new(Box::new(Acks(Some(9))));
        assert_eq!(
            witness_events(&wrong, &[event(3)]),
            Err("witness event 3 acknowledged as 9".into())
        );
        let refused = SharedExchange::new(Box::new(Acks(None)));
        assert_eq!(
            witness_events(&refused, &[event(3)]),
            Err("witness event 3: the Witness refused event: poisoned".into())
        );
        // several: the ack must name the last
        assert_eq!(witness_events(&ok, &[event(3), event(4), event(5)]), Ok(()));
        assert_eq!(
            witness_events(&wrong, &[event(3), event(4)]),
            Err("witness event 4 acknowledged as 9".into())
        );
        assert_eq!(witness_events(&ok, &[]), Ok(()));
    }

    struct Durable;

    impl InputLog for Durable {
        fn append(&mut self, input: &openswarm_proto::Input) -> Result<Ack, log::DurabilityError> {
            Ok(Ack { seq: input.seq, digest: String::new() })
        }
    }

    #[test]
    fn the_input_sink_sets_the_cursor_from_the_checked_ack_before_apply() {
        let cursor = Arc::new(AtomicU64::new(0));
        let mut sink = input_sink(Box::new(Durable), Fatal::default(), Some(cursor.clone()));
        let input: openswarm_proto::Input = serde_json::from_value(
            json!({"seq": 7, "t": 5, "k": "act", "agent": "a", "body": {"a": "ping"}}),
        )
        .expect("input");
        sink(&input).expect("durable");
        assert_eq!(cursor.load(std::sync::atomic::Ordering::SeqCst), 7);
    }

    #[test]
    fn an_existing_slot_path_is_refused_and_left_untouched() {
        let dir = std::env::temp_dir().join(format!("osw-slot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("world-live.sock");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
        rt.block_on(async {
            // a stale socket (nobody listening) and a plain file: both refused, neither touched
            let stale = std::os::unix::net::UnixListener::bind(&path).expect("stale");
            drop(stale);
            let before = std::fs::symlink_metadata(&path).expect("meta");
            let e = access::bind_slot(access::BindTarget::path(&path)).expect_err("exists");
            assert!(matches!(e, access::AccessError::SlotExists { .. }), "{e}");
            let after = std::fs::symlink_metadata(&path).expect("still there");
            assert_eq!((before.ino(), before.dev()), (after.ino(), after.dev()));
            std::fs::remove_file(&path).expect("rm");
            std::fs::write(&path, b"x").expect("file");
            let e = access::bind_slot(access::BindTarget::path(&path)).expect_err("exists");
            assert!(matches!(e, access::AccessError::SlotExists { .. }), "{e}");
            assert_eq!(std::fs::read(&path).expect("untouched"), b"x");
            std::fs::remove_file(&path).expect("rm");
            // a fresh path binds 0600, and the guard removes only what it created
            let (l, guard) = access::bind_slot(access::BindTarget::path(&path)).expect("bind");
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            drop(l);
            drop(guard);
            assert!(std::fs::symlink_metadata(&path).is_err());
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Witness for the full-path tests: once `armed`, the next event gets an ack naming another
    /// `n`; `seal_ok` decides the seal. `seen` records every event `n` it was asked to ack.
    #[derive(Clone, Default)]
    struct Witness {
        armed: Arc<std::sync::atomic::AtomicBool>,
        seal_ok: bool,
        seen: Arc<Mutex<Vec<u64>>>,
        seals: Arc<Mutex<u32>>,
    }

    impl WitnessExchange for Witness {
        fn begin(&mut self, _: u64, _: u64, _: &str, _: &Value) -> Result<String, ExchangeError> {
            Err(ExchangeError::Timeout)
        }

        fn complete(&mut self, _: u64, _: &str, _: &str, _: u64) -> Result<(), ExchangeError> {
            Err(ExchangeError::Timeout)
        }

        fn event(&mut self, e: &openswarm_proto::Event) -> Result<EventAck, ExchangeError> {
            self.seen.lock().expect("seen").push(e.n);
            let n = if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                e.n + 100
            } else {
                e.n
            };
            Ok(EventAck { n, event_sha256: String::new() })
        }

        fn seal(&mut self, _: &Value, _: &str) -> Result<Sealed, ExchangeError> {
            *self.seals.lock().expect("seals") += 1;
            if self.seal_ok {
                Ok(Sealed {
                    inputs: 0,
                    events: 0,
                    calls: 0,
                    inputs_sha256: String::new(),
                    events_sha256: String::new(),
                    final_sha256: String::new(),
                })
            } else {
                Err(ExchangeError::Refused { verb: "seal", why: "no".into() })
            }
        }
    }

    fn out_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("osw-guest-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("dir");
        d
    }

    /// A core over the echo world wired exactly as the guest profile wires it: the guest event
    /// sink and the Witness seal.
    fn guest_core(out: &Path, witness: Witness) -> (core::Core, Fatal) {
        let config = json!({"agents": ["agent-1", "agent-2"], "durationS": 60, "seed": 1});
        let (events, feed) = EventLog::create(&out.join("events.jsonl")).expect("events");
        let events = Arc::new(Mutex::new(events));
        let fatal: Fatal = Arc::default();
        let slot: Arc<std::sync::OnceLock<Arc<Shared>>> = Arc::default();
        let exchange = SharedExchange::new(Box::new(witness));
        let sinks = Sinks {
            on_input: input_sink(Box::new(Durable), fatal.clone(), None),
            on_event: event_sink(
                Some(exchange.clone()),
                fatal.clone(),
                events.clone(),
                slot.clone(),
            ),
        };
        let eng = Engine::new(&config, Box::new(EchoWorld::new()), sinks).expect("engine");
        let shared =
            Shared::new("echo".into(), eng.agents().iter().cloned().collect::<BTreeSet<_>>(), feed);
        let _ = slot.set(shared.clone());
        let seal: core::SealSink = Box::new(move |fin: &Value, reason: &str| {
            exchange.seal(fin, reason).map(|_| ()).map_err(|e| format!("witness seal: {e}"))
        });
        let parts = CoreParts {
            eng,
            clock: Clock::start(),
            shared,
            events,
            fatal: fatal.clone(),
            out: out.to_path_buf(),
            stats: log::create_log(&out.join("stats.jsonl")).expect("stats"),
            seal: Some(seal),
            state: None,
        };
        let (core, _handle, _rx) = core::Core::new(parts);
        (core, fatal)
    }

    fn act(core: &mut core::Core, agent: &str) -> (u16, Value) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        core.act(agent, json!({"a": "ping", "x": 1}), std::time::Instant::now(), None, tx);
        rx.blocking_recv().expect("a reply")
    }

    fn event_lines(out: &Path) -> usize {
        std::fs::read_to_string(out.join("events.jsonl")).unwrap_or_default().lines().count()
    }

    /// After the close, a view never reaches the world program (its call would meet a sealed
    /// Witness).
    #[test]
    fn a_view_after_the_close_does_not_call_the_world_program() {
        let out = out_dir("closed-view");
        let witness = Witness { seal_ok: true, ..Witness::default() };
        let (mut core, _fatal) = guest_core(&out, witness);
        assert_eq!(core.open()["ok"], true);
        assert!(
            core.view("agent-1", None).get("count").is_some(),
            "an open game's view carries the world's own"
        );
        let _ = core.close("test");
        let v = core.view("agent-1", None);
        assert_eq!(v["state"], "closed", "{v}");
        assert!(v.get("count").is_none(), "no world-program view after the close: {v}");
    }

    #[test]
    fn a_mismatched_event_ack_latches_and_no_later_event_leaves() {
        let out = out_dir("latch");
        let witness = Witness { seal_ok: true, ..Witness::default() };
        let (mut core, fatal) = guest_core(&out, witness.clone());
        assert_eq!(core.open()["ok"], true);
        let (status, _) = act(&mut core, "agent-1");
        assert_eq!(status, 200);
        let ok_events = core.control_state()["events"].as_u64().expect("events");
        let seen_before = witness.seen.lock().expect("seen").len();
        // the next act emits a post and score events in one apply: the first is acknowledged
        // incorrectly
        witness.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, reply) = act(&mut core, "agent-2");
        assert_ne!(status, 200, "{reply}");
        assert_eq!(reply["ok"], false, "{reply}");
        assert!(fatal
            .lock()
            .expect("fatal")
            .as_deref()
            .is_some_and(|w| w.contains("acknowledged as")));
        // only the incorrectly acknowledged event reached the Witness; no event from that apply was
        // written or noted, so the record has no gap
        assert_eq!(witness.seen.lock().expect("seen").len(), seen_before + 1);
        core.control_state();
        let _ = core.close("test");
        let (_tx, rx) = std::sync::mpsc::channel();
        assert!(core.run(rx).is_err());
        assert_eq!(
            event_lines(&out) as u64,
            ok_events,
            "events.jsonl holds no event of the failed apply"
        );
        assert!(!out.join("final.json").exists());
        assert_eq!(*witness.seals.lock().expect("seals"), 0, "a fatal record is never sealed");
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn a_refused_seal_is_fatal_and_writes_no_final() {
        let out = out_dir("seal");
        let witness = Witness { seal_ok: false, ..Witness::default() };
        let (mut core, fatal) = guest_core(&out, witness.clone());
        assert_eq!(core.open()["ok"], true);
        assert_eq!(act(&mut core, "agent-1").0, 200);
        let _ = core.close("test");
        assert_eq!(*witness.seals.lock().expect("seals"), 1);
        assert!(fatal
            .lock()
            .expect("fatal")
            .as_deref()
            .is_some_and(|w| w.starts_with("witness seal: ")));
        let (_tx, rx) = std::sync::mpsc::channel();
        assert!(core.run(rx).is_err());
        assert!(!out.join("final.json").exists());
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn a_good_seal_publishes_the_final_once_and_a_second_is_refused() {
        let out = out_dir("sealok");
        let witness = Witness { seal_ok: true, ..Witness::default() };
        let (mut core, fatal) = guest_core(&out, witness.clone());
        assert_eq!(core.open()["ok"], true);
        let _ = core.close("test");
        assert!(out.join("final.json").exists());
        assert!(fatal.lock().expect("fatal").is_none());
        assert_eq!(*witness.seals.lock().expect("seals"), 1);
        // the record changed after the seal: the second final state is refused, not re-sealed
        let mut calls = 0;
        let mut seal: core::SealSink = Box::new(move |_: &Value, _: &str| {
            calls += 1;
            assert_eq!(calls, 1, "sealed twice");
            Ok(())
        });
        let mut sealed = false;
        assert_eq!(core::seal_once(&mut seal, &mut sealed, &json!({}), "done"), Ok(()));
        assert_eq!(
            core::seal_once(&mut seal, &mut sealed, &json!({"changed": true}), "done"),
            Err("the record changed after the Witness sealed it".into())
        );
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn the_native_engine_config_carries_no_clock() {
        let pinned = json!({"agents": ["a"], "durationS": 10}).as_object().cloned().expect("map");
        let native = engine_config(pinned.clone(), false, 1234);
        assert_eq!(native, pinned, "byte for byte the pinned config");
        assert!(!native.contains_key("clock"));
        let dev = engine_config(pinned, true, 1234);
        assert_eq!(dev["clock"], json!({"epochMs": 1234}));
    }

    #[test]
    fn the_development_profile_never_runs_a_guest_world() {
        let slot = GuestSlot::new(
            "/nonexistent/slot.sock".into(),
            ExpectedPeer::development(0).expect("peer"),
            Duration::from_millis(1),
            SharedExchange::new(Box::new(Acks(None))),
        );
        let args = Args {
            config: "/nonexistent/world.json".into(),
            socket: "/nonexistent/a.sock".into(),
            control: "/nonexistent/c.sock".into(),
            observer: "127.0.0.1:0".parse().expect("addr"),
            out: "/nonexistent/out".into(),
            edge_secret_file: "/nonexistent/secret".into(),
            world: WorldSource::Guest(slot),
        };
        let e = run(args).expect_err("refused");
        assert_eq!(e.to_string(), "guest worlds run only in the native profile");
    }

    #[test]
    fn failed_profile_publication_preserves_the_original_startup_error() {
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let out = Owned(out_dir("profile-first-failure"));
        // Fail before runtime construction, and separately make diagnostic publication fail.
        std::fs::write(out.0.join("logs"), b"not a directory").expect("startup fault");
        std::fs::write(out.0.join("startup-profile.json"), b"first attempt").expect("prior record");
        let slot = GuestSlot::new(
            out.0.join("unused.sock"),
            ExpectedPeer::development(0).expect("peer"),
            Duration::from_millis(1),
            SharedExchange::new(Box::new(Acks(None))),
        );
        let access = DevelopmentAccess {
            agent: out.0.join("unused-agent.sock"),
            control: out.0.join("unused-control.sock"),
            observer: ObserverEndpoint::Loopback("127.0.0.1:0".parse().expect("address")),
        };
        let mut startup = Some(Profile::new());
        let result = run_profile_inner(
            Launch::Development { access, input_log: None },
            serde_json::Map::new(),
            Vec::new(),
            &out.0,
            &out.0,
            &WorldSource::Guest(slot),
            &mut startup,
        );
        let error = retain_partial_startup(startup, &out.0, result).expect_err("startup refused");
        assert_eq!(error.to_string(), "create the run directory");
        assert_eq!(
            std::fs::read(out.0.join("startup-profile.json")).expect("first attempt"),
            b"first attempt"
        );
    }
}
