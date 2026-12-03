//! `openswarm-witness`: the standalone Witness service. Binds its own socket paths as the Witness
//! UID (no passed descriptors, no socket activation), prints one ready line, serves until SIGTERM
//! or SIGINT, shuts down bounded and exits non-zero unless the run was accepted.
//!
//! The invocation contract is `--help` (every flag has an `OPENSWARM_WITNESS_*` environment
//! fallback; the flag wins). Two profiles, neither upgrading into the other:
//!
//! * `--profile native` (Linux): peers from the registered role map (`--role-uids`); the process
//!   must run as the registered Witness UID; the registration is read through
//!   `openswarm_service_auth::sealed::SealedReader::public_descriptor` (root:root `0444` under
//!   root-owned ancestors); each socket's parent directory is verified with `TrustedDir::native`
//!   for the Witness UID and the socket is bound through its retained descriptor at `0660` with the
//!   role's endpoint group (the replay slot `0600`: root connects regardless); the evidence
//!   directory is verified the same way for root (`0750` or `0710`, group = the registered
//!   `witness_gid`).
//! * `--profile development`: every peer is the current UID, the registration is a plain bounded
//!   file, sockets `0600` at the plain paths, the evidence directory opened as given. Role UIDs and
//!   groups are refused.
//!
//! Exit codes: 0 accepted; 1 shut down before the run was accepted; 2 configuration refused before
//! anything was bound; 3 a listener could not be bound; 4 runtime failure.
// OWNER: serve.

use std::{
    io::Write as _,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use clap::{Parser, ValueEnum};
use openswarm_lifecycle::protocol::RecipeDigest;
use openswarm_record::safe;
use openswarm_service_auth::{
    sealed::{SealedReader, TrustedDir},
    NativeRoleUids, ServiceRole,
};
use openswarm_witness::{
    evidence::ReceiptDir,
    journal::RunJournal,
    serve::{serve_with, ServeOptions, TrustedParents},
    state::Witness,
    Peers, PinnedConfig, Registration, RoleEndpoint, State, WitnessListeners, MAX_CONFIG,
};
use serde::Deserialize;
use serde_json::{Map, Value};

/// The registration document's schema.
const REGISTRATION_SCHEMA: &str = "openswarm.witness-registration.v1";
/// The largest registration document: the pinned config plus a generous envelope.
const MAX_REGISTRATION: usize = MAX_CONFIG + (64 << 10);
/// The ready line's schema.
const READY_SCHEMA: &str = "openswarm.witness-ready.v1";

const EXIT_NOT_ACCEPTED: u8 = 1;
const EXIT_CONFIG: u8 = 2;
const EXIT_BIND: u8 = 3;
const EXIT_RUNTIME: u8 = 4;

const AFTER_HELP: &str = "\
SOCKETS: either --socket-dir D (the four sockets are D/witness-world.sock, D/witness-coordinator.sock,
  D/witness-observer.sock, D/world-replay.sock) or all four of --world-socket, --coordinator-socket,
  --observer-socket, --replay-socket (any path; the role is fixed by the flag, not the name). Giving
  both, or only some of the four, is refused. Beside each socket the Witness creates <name>.lock
  (the instance lock, never unlinked) and on exit unlinks only the socket inode it created.
  Budgets: world 5, coordinator 1 (reserved), observer 1, replay slot 1 connection ever.

PROFILES: native = Linux; peers from --role-uids (world socket: World UID, coordinator socket:
  Coordinator UID, observer socket: Observer UID, replay slot: the root helper relay); the process
  must be the registered Witness UID; --registration is read through the root-sealed public
  descriptor reader (root:root 0444, root-owned ancestors); each socket's parent directory is
  verified (owned by the Witness UID, no group-write/other bits) and bound through its retained
  descriptor at 0660 with the role's group (replay slot 0600); --evidence-dir is verified for root
  (0750 or 0710, group = the registration's witness_gid). development = every peer is the current
  UID, --registration is a plain bounded file, sockets 0600, --role-uids and the groups are refused.

REGISTRATION (JSON object, strict, <= 1 MiB + 64 KiB):
  {\"schema\":\"openswarm.witness-registration.v1\",\"spec_sha256\":<64 hex>,\"engine_config\":{..},
   \"run\":<id>,\"helper_config\":<64 hex>,\"live_recipe\":<64 hex>,\"replay_recipe\":<64 hex>,
   \"agent_recipes\":[<64 hex>,..] (distinct, no world recipe),
   \"world_sha256\":<64 hex>,\"bundle_sha256\":<64 hex>|null,\"sdk_sha256\":<64 hex>,
   \"python_sha256\":<64 hex>,\"witness_gid\":<u32>}
  --run-id must equal its \"run\".

READY LINE (stdout, once every socket is bound):
  {\"schema\":\"openswarm.witness-ready.v1\",\"run\":..,\"profile\":..,\"world\":..,\"coordinator\":..,
   \"observer\":..,\"replay_slot\":..}
  Logs go to stderr (RUST_LOG).

SHUTDOWN: SIGTERM or SIGINT: stop accepting, in-flight requests finish within --shutdown-bound,
  the rest are aborted and joined, sockets unlinked.

EXIT CODES: 0 the run was accepted (verdict published); 1 shut down before acceptance (recording,
  sealed, replaying, replayed, failed or poisoned; the state is logged); 2 configuration refused
  before anything was bound; 3 a listener could not be bound (lock held, live listener, bind error);
  4 runtime failure.";

/// The assurance profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Profile {
    /// Registered Linux service identities.
    Native,
    /// The current UID everywhere; portable contract runs only.
    Development,
}

impl Profile {
    fn name(self) -> &'static str {
        match self {
            Profile::Native => "native",
            Profile::Development => "development",
        }
    }
}

/// The Witness: independent durable history and replay verification of one native world run.
#[derive(Debug, Parser)]
#[command(name = "openswarm-witness", version, after_help = AFTER_HELP)]
struct Args {
    /// The assurance profile.
    #[arg(long, env = "OPENSWARM_WITNESS_PROFILE", value_enum)]
    profile: Profile,
    /// The run id; must equal the registration's `run`.
    #[arg(long, env = "OPENSWARM_WITNESS_RUN_ID")]
    run_id: String,
    /// The run directory the record is written into (absolute, existing, writable by this UID).
    #[arg(long, env = "OPENSWARM_WITNESS_RUN_DIR")]
    run_dir: PathBuf,
    /// The evidence directory holding `receipts/` (absolute; opened here, never inherited).
    #[arg(long, env = "OPENSWARM_WITNESS_EVIDENCE_DIR")]
    evidence_dir: PathBuf,
    /// The registration document (absolute file path).
    #[arg(long, env = "OPENSWARM_WITNESS_REGISTRATION")]
    registration: PathBuf,
    /// One directory for the four default socket names (see SOCKETS).
    #[arg(long, env = "OPENSWARM_WITNESS_SOCKET_DIR")]
    socket_dir: Option<PathBuf>,
    /// The world socket (input/begin/complete/event/checkpoint_complete/seal).
    #[arg(long, env = "OPENSWARM_WITNESS_WORLD_SOCKET", requires_all = ["coordinator_socket", "observer_socket", "replay_socket"])]
    world_socket: Option<PathBuf>,
    /// The coordinator socket (status/verdict).
    #[arg(long, env = "OPENSWARM_WITNESS_COORDINATOR_SOCKET")]
    coordinator_socket: Option<PathBuf>,
    /// The observer socket (head/page).
    #[arg(long, env = "OPENSWARM_WITNESS_OBSERVER_SOCKET")]
    observer_socket: Option<PathBuf>,
    /// The replay slot (the relayed replay guest stream).
    #[arg(long, env = "OPENSWARM_WITNESS_REPLAY_SOCKET")]
    replay_socket: Option<PathBuf>,
    /// The six role UIDs, `coordinator=U,edge=U,world=U,gateway=U,witness=U,observer=U` (native).
    #[arg(long, env = "OPENSWARM_WITNESS_ROLE_UIDS")]
    role_uids: Option<String>,
    /// The world socket's endpoint group (native).
    #[arg(long, env = "OPENSWARM_WITNESS_WORLD_GROUP")]
    world_group: Option<u32>,
    /// The coordinator socket's endpoint group (native).
    #[arg(long, env = "OPENSWARM_WITNESS_COORDINATOR_GROUP")]
    coordinator_group: Option<u32>,
    /// The observer socket's endpoint group (native).
    #[arg(long, env = "OPENSWARM_WITNESS_OBSERVER_GROUP")]
    observer_group: Option<u32>,
    /// How long shutdown waits for in-flight requests, in seconds.
    #[arg(long, env = "OPENSWARM_WITNESS_SHUTDOWN_BOUND_SECS", default_value_t = 10)]
    shutdown_bound: u64,
    /// The run's `public/world/actions.jsonl` (LIVE_API N3), pre-created by registration and
    /// owned by this uid: at the seal, every input of `inputs.jsonl` without its body is written
    /// there for the collector. Absent: nothing is published.
    #[arg(long, env = "OPENSWARM_WITNESS_PUBLIC_ACTIONS")]
    public_actions: Option<PathBuf>,
    /// Log format on stderr.
    #[arg(long, env = "OPENSWARM_WITNESS_LOG", default_value = "text")]
    log: String,
}

/// The registration document as root publishes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistrationDoc {
    schema: String,
    spec_sha256: String,
    engine_config: Map<String, Value>,
    run: String,
    helper_config: RecipeDigest,
    live_recipe: RecipeDigest,
    replay_recipe: RecipeDigest,
    agent_recipes: Vec<RecipeDigest>,
    world_sha256: String,
    bundle_sha256: Option<String>,
    sdk_sha256: String,
    python_sha256: String,
    witness_gid: u32,
}

/// A refusal before serving, with the exit code it maps to.
struct Fail(u8, String);

impl Fail {
    fn config(why: impl Into<String>) -> Self {
        Fail(EXIT_CONFIG, why.into())
    }
}

type Setup = Result<(), Fail>;

fn main() -> ExitCode {
    let args = Args::parse();
    let json = match args.log.as_str() {
        "json" => true,
        "text" => false,
        other => {
            eprintln!("openswarm-witness: --log is text or json, not {other:?}");
            return ExitCode::from(EXIT_CONFIG);
        }
    };
    let filter = tracing_subscriber::EnvFilter::from_default_env();
    let subscriber = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr);
    if json {
        subscriber.json().init();
    } else {
        subscriber.init();
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "cannot build the runtime");
            return ExitCode::from(EXIT_RUNTIME);
        }
    };
    match runtime.block_on(run(args)) {
        Ok(code) => ExitCode::from(code),
        Err(Fail(code, why)) => {
            tracing::error!(exit = code, "{why}");
            ExitCode::from(code)
        }
    }
}

async fn run(args: Args) -> Result<u8, Fail> {
    let listeners = listeners(&args)?;
    let shutdown_bound = Duration::from_secs(args.shutdown_bound);
    let doc = read_registration(&args)?;
    if doc.run != args.run_id {
        return Err(Fail::config(format!(
            "--run-id {:?} is not the registration's run {:?}",
            args.run_id, doc.run
        )));
    }
    let (config, registration) = typed_registration(doc)?;
    let (peers, options, evidence) = match args.profile {
        Profile::Native => native(&args, &listeners, registration.witness_gid)?,
        Profile::Development => development(&args)?,
    };
    let journal = RunJournal::create(&args.run_dir, &config)
        .map_err(|e| Fail::config(format!("run directory {}: {e}", args.run_dir.display())))?
        .with_public_actions(args.public_actions.clone());
    let witness =
        Witness::new(config, registration, Box::new(journal), Box::new(ReceiptDir::new(evidence)));
    let tasks = serve_with(witness, &listeners, peers, options)
        .await
        .map_err(|e| Fail(EXIT_BIND, format!("bind: {e}")))?;
    let shared = tasks.witness();
    ready_line(&args, &listeners)?;
    wait_for_signal().await?;
    tracing::info!("shutting down");
    let started = tokio::time::Instant::now();
    let report = tasks.shutdown(shutdown_bound).await;
    // the final state read is inside the same bound: a Witness still held (a request that
    // outlived its abort) is a shutdown before acceptance, never an unbounded wait
    let remaining = shutdown_bound.saturating_sub(started.elapsed());
    let Some(state) = locked_within(&shared, remaining, |w| w.state().clone()).await else {
        tracing::error!(
            ?report,
            "the Witness was still held when --shutdown-bound elapsed; its state is unknown"
        );
        return Ok(EXIT_NOT_ACCEPTED);
    };
    tracing::info!(?report, state = state.name(), "stopped");
    Ok(if state == State::Accepted { 0 } else { EXIT_NOT_ACCEPTED })
}

/// `read` under `mutex`, or `None` when the lock is not acquired within `bound` (a zero bound
/// still takes an uncontended lock: the lock is tried before the deadline is checked).
async fn locked_within<T, R>(
    mutex: &tokio::sync::Mutex<T>,
    bound: Duration,
    read: impl FnOnce(&T) -> R,
) -> Option<R> {
    let guard = tokio::time::timeout(bound, mutex.lock()).await.ok()?;
    Some(read(&guard))
}

/// The four endpoints from `--socket-dir` or the four explicit flags, never both.
fn listeners(args: &Args) -> Result<WitnessListeners, Fail> {
    let explicit =
        [&args.world_socket, &args.coordinator_socket, &args.observer_socket, &args.replay_socket];
    let given = explicit.iter().filter(|s| s.is_some()).count();
    match (&args.socket_dir, given) {
        (Some(dir), 0) => {
            absolute(dir, "--socket-dir")?;
            Ok(WitnessListeners::in_dir(dir))
        }
        (Some(_), _) => {
            Err(Fail::config("--socket-dir and the explicit --*-socket flags exclude each other"))
        }
        (None, 4) => {
            let defaults = WitnessListeners::in_dir(Path::new("/"));
            let endpoint = |socket: &Option<PathBuf>, flag, budget| -> Result<RoleEndpoint, Fail> {
                let socket = socket.clone().ok_or_else(|| Fail::config(format!("{flag} is required")))?;
                absolute(&socket, flag)?;
                Ok(RoleEndpoint { socket, budget })
            };
            Ok(WitnessListeners {
                world: endpoint(&args.world_socket, "--world-socket", defaults.world.budget)?,
                coordinator: endpoint(
                    &args.coordinator_socket,
                    "--coordinator-socket",
                    defaults.coordinator.budget,
                )?,
                observer: endpoint(&args.observer_socket, "--observer-socket", defaults.observer.budget)?,
                replay_slot: endpoint(&args.replay_socket, "--replay-socket", defaults.replay_slot.budget)?,
            })
        }
        (None, _) => Err(Fail::config(
            "give --socket-dir, or all four of --world-socket, --coordinator-socket, --observer-socket and --replay-socket",
        )),
    }
}

fn absolute(path: &Path, what: &str) -> Setup {
    if !path.is_absolute() {
        return Err(Fail::config(format!("{what} {} is not an absolute path", path.display())));
    }
    Ok(())
}

/// The registration bytes: through the sealed public-descriptor reader natively, a bounded plain
/// file in development.
fn read_registration(args: &Args) -> Result<RegistrationDoc, Fail> {
    absolute(&args.registration, "--registration")?;
    let fail = |e: &dyn std::fmt::Display| {
        Fail::config(format!("registration {}: {e}", args.registration.display()))
    };
    let bytes = match args.profile {
        Profile::Native => {
            let (Some(parent), Some(name)) =
                (args.registration.parent(), args.registration.file_name())
            else {
                return Err(fail(&"no parent directory"));
            };
            let reader = SealedReader::public_descriptor(parent).map_err(|e| fail(&e))?;
            let secret = reader.read(Path::new(name), MAX_REGISTRATION).map_err(|e| fail(&e))?;
            secret.expose().to_vec()
        }
        Profile::Development => {
            let mut budget = safe::Budget::new(MAX_REGISTRATION as u64);
            safe::read(&args.registration, MAX_REGISTRATION as u64, &mut budget)
                .map_err(|e| fail(&e))?
        }
    };
    let object = openswarm_json::object(&bytes).map_err(|e| fail(&e))?;
    let doc: RegistrationDoc =
        serde_json::from_value(Value::Object(object)).map_err(|e| fail(&e))?;
    if doc.schema != REGISTRATION_SCHEMA {
        return Err(fail(&format!("schema {:?} is not {REGISTRATION_SCHEMA}", doc.schema)));
    }
    Ok(doc)
}

fn hex64(value: &str, what: &str) -> Setup {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(Fail::config(format!("registration: {what} is 64 lowercase hex characters")));
    }
    Ok(())
}

fn typed_registration(doc: RegistrationDoc) -> Result<(PinnedConfig, Registration), Fail> {
    let config = PinnedConfig::new(doc.spec_sha256, Value::Object(doc.engine_config))
        .map_err(|e| Fail::config(format!("registration: {e}")))?;
    hex64(&doc.world_sha256, "world_sha256")?;
    hex64(&doc.sdk_sha256, "sdk_sha256")?;
    if let Some(b) = &doc.bundle_sha256 {
        hex64(b, "bundle_sha256")?;
    }
    hex64(&doc.python_sha256, "python_sha256")?;
    if doc.witness_gid == 0 {
        return Err(Fail::config("registration: witness_gid is not root's group"));
    }
    if doc.live_recipe == doc.replay_recipe {
        return Err(Fail::config("registration: live_recipe and replay_recipe are one recipe"));
    }
    let distinct: std::collections::BTreeSet<_> = doc.agent_recipes.iter().collect();
    if distinct.len() != doc.agent_recipes.len() {
        return Err(Fail::config("registration: agent_recipes names one recipe twice"));
    }
    if doc.agent_recipes.iter().any(|r| *r == doc.live_recipe || *r == doc.replay_recipe) {
        return Err(Fail::config("registration: agent_recipes names a world recipe"));
    }
    Ok((
        config,
        Registration {
            run: doc.run,
            helper_config: doc.helper_config,
            live_recipe: doc.live_recipe,
            replay_recipe: doc.replay_recipe,
            agent_recipes: doc.agent_recipes,
            world_sha256: doc.world_sha256,
            bundle_sha256: doc.bundle_sha256,
            sdk_sha256: doc.sdk_sha256,
            python_sha256: doc.python_sha256,
            witness_gid: doc.witness_gid,
        },
    ))
}

/// `coordinator=U,edge=U,world=U,gateway=U,witness=U,observer=U`, every role exactly once.
fn parse_roles(text: &str) -> Result<NativeRoleUids, Fail> {
    let mut found: [Option<u32>; 6] = [None; 6];
    for item in text.split(',') {
        let Some((name, uid)) = item.trim().split_once('=') else {
            return Err(Fail::config(format!("--role-uids: {item:?} is not role=uid")));
        };
        let role = ServiceRole::ALL
            .into_iter()
            .position(|r| format!("{r:?}").eq_ignore_ascii_case(name.trim()))
            .ok_or_else(|| Fail::config(format!("--role-uids: unknown role {name:?}")))?;
        let uid: u32 =
            uid.trim().parse().map_err(|e| Fail::config(format!("--role-uids: {name}: {e}")))?;
        if found[role].replace(uid).is_some() {
            return Err(Fail::config(format!("--role-uids: {name} given twice")));
        }
    }
    let mut entries = [(ServiceRole::Coordinator, 0u32); 6];
    for (i, role) in ServiceRole::ALL.into_iter().enumerate() {
        let uid =
            found[i].ok_or_else(|| Fail::config(format!("--role-uids: {role:?} is missing")))?;
        entries[i] = (role, uid);
    }
    NativeRoleUids::new(entries).map_err(|e| Fail::config(format!("--role-uids: {e}")))
}

/// Native: the role map, the UID self-check, the verified parent of every socket, the groups,
/// the verified evidence directory.
fn native(
    args: &Args,
    listeners: &WitnessListeners,
    witness_gid: u32,
) -> Result<(Peers, ServeOptions, OwnedFd), Fail> {
    let roles = parse_roles(
        args.role_uids
            .as_deref()
            .ok_or_else(|| Fail::config("--role-uids is required natively"))?,
    )?;
    let me = rustix::process::geteuid().as_raw();
    let registered = roles.uid(ServiceRole::Witness);
    if me != registered {
        return Err(Fail::config(format!(
            "this process runs as UID {me}, not the registered Witness UID {registered}"
        )));
    }
    let peers = Peers::native(&roles).map_err(|e| Fail::config(format!("peers: {e}")))?;
    let group = |g: Option<u32>, flag: &str| {
        g.filter(|g| *g != 0)
            .ok_or_else(|| Fail::config(format!("{flag} (a non-root group) is required natively")))
    };
    let parent = |endpoint: &RoleEndpoint, what: &str| -> Result<Arc<TrustedDir>, Fail> {
        let dir =
            endpoint.socket.parent().ok_or_else(|| Fail::config(format!("{what}: no parent")))?;
        TrustedDir::native(dir, me)
            .map(Arc::new)
            .map_err(|e| Fail::config(format!("{what} directory {}: {e}", dir.display())))
    };
    let options = ServeOptions {
        world_group: Some(group(args.world_group, "--world-group")?),
        coordinator_group: Some(group(args.coordinator_group, "--coordinator-group")?),
        observer_group: Some(group(args.observer_group, "--observer-group")?),
        parents: Some(TrustedParents {
            world: parent(&listeners.world, "world socket")?,
            coordinator: parent(&listeners.coordinator, "coordinator socket")?,
            observer: parent(&listeners.observer, "observer socket")?,
            replay_slot: parent(&listeners.replay_slot, "replay slot")?,
        }),
        ..ServeOptions::default()
    };
    absolute(&args.evidence_dir, "--evidence-dir")?;
    let evidence = TrustedDir::native(&args.evidence_dir, 0).map_err(|e| {
        Fail::config(format!("evidence directory {}: {e}", args.evidence_dir.display()))
    })?;
    let stat = rustix::fs::fstat(evidence.as_fd())
        .map_err(|e| Fail::config(format!("evidence directory: fstat: {e}")))?;
    let mode = stat.st_mode & 0o7777;
    if stat.st_gid != witness_gid || !(mode == 0o750 || mode == 0o710) {
        return Err(Fail::config(format!(
            "evidence directory {}: root:{} mode {mode:o}, not root:{witness_gid} 0750 or 0710",
            args.evidence_dir.display(),
            stat.st_gid
        )));
    }
    let fd = evidence
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| Fail::config(format!("evidence directory: dup: {e}")))?;
    Ok((peers, options, fd))
}

/// Development: the current UID everywhere, plain paths, the evidence directory as given.
fn development(args: &Args) -> Result<(Peers, ServeOptions, OwnedFd), Fail> {
    if args.role_uids.is_some() {
        return Err(Fail::config(
            "--role-uids is native only; the development profile has no role map",
        ));
    }
    if args.world_group.is_some() ||
        args.coordinator_group.is_some() ||
        args.observer_group.is_some()
    {
        return Err(Fail::config("the --*-group flags are native only"));
    }
    let peers = Peers::development_current()
        .map_err(|e| Fail::config(format!("development peers: {e}")))?;
    absolute(&args.evidence_dir, "--evidence-dir")?;
    let fd = rustix::fs::open(
        &args.evidence_dir,
        rustix::fs::OFlags::RDONLY |
            rustix::fs::OFlags::DIRECTORY |
            rustix::fs::OFlags::NOFOLLOW |
            rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|e| {
        Fail::config(format!("evidence directory {}: {e}", args.evidence_dir.display()))
    })?;
    Ok((peers, ServeOptions::default(), fd))
}

fn ready_line(args: &Args, listeners: &WitnessListeners) -> Setup {
    let line = serde_json::json!({
        "schema": READY_SCHEMA,
        "run": args.run_id,
        "profile": args.profile.name(),
        "world": listeners.world.socket,
        "coordinator": listeners.coordinator.socket,
        "observer": listeners.observer.socket,
        "replay_slot": listeners.replay_slot.socket,
    });
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .map_err(|e| Fail(EXIT_RUNTIME, format!("ready line: {e}")))
}

async fn wait_for_signal() -> Setup {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())
        .map_err(|e| Fail(EXIT_RUNTIME, format!("SIGTERM handler: {e}")))?;
    let mut int = signal(SignalKind::interrupt())
        .map_err(|e| Fail(EXIT_RUNTIME, format!("SIGINT handler: {e}")))?;
    tokio::select! {
        _ = term.recv() => tracing::info!("SIGTERM"),
        _ = int.recv() => tracing::info!("SIGINT"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> RegistrationDoc {
        RegistrationDoc {
            schema: REGISTRATION_SCHEMA.into(),
            spec_sha256: "1".repeat(64),
            engine_config: serde_json::json!({"task": "echo", "agents": 2, "durationS": 10})
                .as_object()
                .cloned()
                .unwrap(),
            run: "run-1".into(),
            helper_config: RecipeDigest::from_bytes([9; 32]),
            live_recipe: RecipeDigest::from_bytes([1; 32]),
            replay_recipe: RecipeDigest::from_bytes([2; 32]),
            agent_recipes: vec![
                RecipeDigest::from_bytes([4; 32]),
                RecipeDigest::from_bytes([5; 32]),
            ],
            world_sha256: "a".repeat(64),
            bundle_sha256: None,
            sdk_sha256: "b".repeat(64),
            python_sha256: "c".repeat(64),
            witness_gid: 31003,
        }
    }

    fn refusal(doc: RegistrationDoc) -> Option<String> {
        typed_registration(doc).err().map(|Fail(code, why)| {
            assert_eq!(code, EXIT_CONFIG);
            why
        })
    }

    #[test]
    fn python_sha256_is_exactly_64_lowercase_hex_like_every_other_digest() {
        assert_eq!(refusal(doc()), None);
        for bad in [
            "c".repeat(63),
            "c".repeat(65),
            "C".repeat(64),
            format!("{}g", "c".repeat(63)),
            String::new(),
            "ab".into(),
        ] {
            let why = refusal(RegistrationDoc { python_sha256: bad.clone(), ..doc() })
                .unwrap_or_else(|| panic!("python_sha256 {bad:?} was accepted"));
            assert_eq!(why, "registration: python_sha256 is 64 lowercase hex characters");
        }
    }

    #[test]
    fn agent_recipes_are_distinct_and_never_a_world_recipe() {
        let d = RecipeDigest::from_bytes;
        let cases = [
            (vec![d([4; 32]), d([4; 32])], "names one recipe twice"),
            (vec![d([5; 32]), d([4; 32]), d([5; 32])], "names one recipe twice"),
            (vec![d([1; 32])], "names a world recipe"),
            (vec![d([4; 32]), d([2; 32])], "names a world recipe"),
        ];
        for (agent_recipes, needle) in cases {
            let why = refusal(RegistrationDoc { agent_recipes, ..doc() })
                .unwrap_or_else(|| panic!("{needle}: accepted"));
            assert!(why.contains(needle), "{why}");
        }
        assert_eq!(refusal(RegistrationDoc { agent_recipes: vec![], ..doc() }), None);
        // the field is required and strict
        let mut v = serde_json::json!({"schema": REGISTRATION_SCHEMA, "spec_sha256": "1".repeat(64),
            "engine_config": {}, "run": "r", "helper_config": "9".repeat(64),
            "live_recipe": "1".repeat(64), "replay_recipe": "2".repeat(64),
            "agent_recipes": ["5".repeat(64), "4".repeat(64)], "world_sha256": "a".repeat(64),
            "bundle_sha256": null, "sdk_sha256": "b".repeat(64), "python_sha256": "c".repeat(64),
            "witness_gid": 7});
        let parsed: RegistrationDoc = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(parsed.agent_recipes.len(), 2);
        let mut extra = v.clone();
        extra["agents"] = serde_json::json!(2);
        assert!(serde_json::from_value::<RegistrationDoc>(extra).is_err());
        let mut upper = v.clone();
        upper["agent_recipes"] = serde_json::json!(["A".repeat(64)]);
        assert!(serde_json::from_value::<RegistrationDoc>(upper).is_err());
        v.as_object_mut().unwrap().remove("agent_recipes");
        assert!(serde_json::from_value::<RegistrationDoc>(v.clone()).is_err());
        v["agent_recipes"] = serde_json::json!(["4".repeat(63)]);
        assert!(serde_json::from_value::<RegistrationDoc>(v).is_err());
    }

    #[tokio::test]
    async fn the_final_lock_is_bounded_and_an_uncontended_one_is_taken_at_zero() {
        let mutex = tokio::sync::Mutex::new(7u32);
        assert_eq!(locked_within(&mutex, Duration::ZERO, |v| *v).await, Some(7));
        let held = mutex.lock().await;
        let started = std::time::Instant::now();
        assert_eq!(locked_within(&mutex, Duration::from_millis(50), |v| *v).await, None);
        assert!(started.elapsed() < Duration::from_secs(2), "the wait outlived its bound");
        drop(held);
        assert_eq!(locked_within(&mutex, Duration::from_millis(50), |v| *v).await, Some(7));
    }
}
