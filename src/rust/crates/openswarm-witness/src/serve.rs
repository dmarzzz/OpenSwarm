//! The Witness's listeners and tasks: four Unix sockets bound by this process (never passed
//! descriptors, never socket activation), each accepted stream peer-checked before a byte is read,
//! per-role connection budgets with the coordinator's capacity reserved, one request per connection
//! within the deadlines, and a bounded shutdown that joins every task.
//!
//! The listener type is C10's [`GuardedListener`] from `openswarm-world/src/access.rs`: it takes
//! the instance lock beside the socket, refuses to replace a live listener, runs
//! `openswarm_service_auth::authorize` on every accepted stream before anything is read, counts
//! refusals, and on drop unlinks only the socket inode it created. [`ServiceTasks`] mirrors that
//! module's owner of the same name: every accept loop and connection task is retained and
//! [`ServiceTasks::shutdown`] is the only way out.
//!
//! # Order of checks on one connection
//!
//! 1. The role's budget: a permit is taken *before* `accept`, so excess connections wait in the
//!    kernel backlog and no user-space state is held for them. The budgets are per role
//!    ([`WitnessListeners`]: world 5, coordinator 1, observer 1, replay slot 1 = 8), so a stalled
//!    world connection can never take the coordinator's `status`/`verdict` capacity.
//! 2. The kernel peer UID against the socket's [`Peers`] entry; a mismatch drops the stream with no
//!    byte read or written.
//! 3. One frame within the listener's read bound ([`proto::MAX_WORLD_REQUEST`] or
//!    [`proto::MAX_READ_REQUEST`]) before the deadline; an over-bound prefix is refused without
//!    reading the body.
//! 4. The route ACL on the verb alone (the strict object's `verb` member), before the body is
//!    typed: a verb the socket's role may not send is answered `refused` and the state machine is
//!    never asked.
//! 5. `proto::decode_request` (strict typing and the verb's own bound), then [`Witness::handle`]
//!    under the shared lock, off the executor (it fsyncs), then the reply within the deadline and
//!    the connection closes. `status`, `head` and `page` are answered from the published
//!    [`Snapshot`] instead, without the lock, so they answer during a replay; `verdict` falls back
//!    to the snapshot when the lock is not had within the deadline.
//!
//! The replay slot is different: its first authenticated connection becomes the replay guest's
//! stream ([`Witness::run_replay`] over a [`StreamWorld`]); every later connection, authenticated
//! or not, is closed unread and counted.
// OWNER: serve.

use std::{
    io,
    net::Shutdown,
    os::unix::net::UnixStream as StdUnixStream,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::Duration,
};

use openswarm_service_auth::sealed::TrustedDir;
use openswarm_world::access::{AccessError, BindTarget, GuardedListener};
use serde_json::Value;
use tokio::{
    io::AsyncWriteExt as _,
    net::UnixStream,
    sync::{watch, Mutex, OwnedSemaphorePermit, Semaphore},
    task::{JoinHandle, JoinSet},
    time::Instant,
};

use crate::{
    proto::{self, Reply, Request},
    replay::StreamWorld,
    state::{Snapshot, Witness},
    Caller, Peers, RoleEndpoint, WitnessError, WitnessListeners,
};

/// Native socket mode: the owner and the endpoint group, nobody else.
pub const NATIVE_SOCKET_MODE: u32 = 0o660;
/// Development socket mode (and the replay slot's in every profile: root connects regardless).
pub const DEVELOPMENT_SOCKET_MODE: u32 = 0o600;
/// The listener names in logs and errors.
pub const WORLD: &str = "world";
/// See [`WORLD`].
pub const COORDINATOR: &str = "coordinator";
/// See [`WORLD`].
pub const OBSERVER: &str = "observer";
/// See [`WORLD`].
pub const REPLAY_SLOT: &str = "replay-slot";

/// What a bounded shutdown did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShutdownReport {
    /// Accept loops stopped and joined.
    pub listeners: usize,
    /// Connections finished within the bound.
    pub finished: usize,
    /// Connections aborted at the bound.
    pub aborted: usize,
}

/// The verified parent directory of each socket, for the native profile: every socket is bound
/// through its parent's retained descriptor ([`BindTarget::in_dir`]) so a swapped directory cannot
/// receive it. The binary builds these with [`TrustedDir::native`] for the Witness UID.
#[derive(Debug, Clone)]
pub struct TrustedParents {
    /// The world socket's directory.
    pub world: Arc<TrustedDir>,
    /// The coordinator socket's directory.
    pub coordinator: Arc<TrustedDir>,
    /// The observer socket's directory.
    pub observer: Arc<TrustedDir>,
    /// The replay slot's directory.
    pub replay_slot: Arc<TrustedDir>,
}

/// How [`serve_with`] creates the sockets. [`ServeOptions::default`] is the development profile:
/// plain paths, mode `0600`, no groups, the protocol deadline.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// The world socket's group: `Some` makes it `0660` with that group (the process must be a
    /// member), `None` keeps `0600`.
    pub world_group: Option<u32>,
    /// The coordinator socket's group, as [`ServeOptions::world_group`].
    pub coordinator_group: Option<u32>,
    /// The observer socket's group, as [`ServeOptions::world_group`].
    pub observer_group: Option<u32>,
    /// Bind through verified parent directories (native) instead of plain paths.
    pub parents: Option<TrustedParents>,
    /// The initial/read/write deadline of one request. The protocol fixes it at
    /// [`crate::DEADLINE`]; only contract tests shorten it, the binary never does.
    pub deadline: Duration,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            world_group: None,
            coordinator_group: None,
            observer_group: None,
            parents: None,
            deadline: crate::DEADLINE,
        }
    }
}

/// Connection counters of one Witness, from the listeners' own counters and the connection tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// World connections that passed the peer check.
    pub world_accepted: u64,
    /// World connections dropped at the peer check (nothing read, nothing written).
    pub world_peer_refused: u64,
    /// As the world's, for the coordinator socket.
    pub coordinator_accepted: u64,
    /// As the world's, for the coordinator socket.
    pub coordinator_peer_refused: u64,
    /// As the world's, for the observer socket.
    pub observer_accepted: u64,
    /// As the world's, for the observer socket.
    pub observer_peer_refused: u64,
    /// Replay-slot connections that passed the peer check (the first is the replay stream).
    pub replay_accepted: u64,
    /// Replay-slot connections dropped at the peer check.
    pub replay_peer_refused: u64,
    /// Authenticated replay-slot connections after the first, closed unread.
    pub replay_closed_unread: u64,
    /// Whether the replay stream was handed to the state machine (0 or 1).
    pub replay_started: u64,
    /// Requests refused by the route ACL before their body was typed.
    pub route_refused: u64,
    /// Requests refused as frames (bound, deadline, strict JSON, EOF).
    pub frame_refused: u64,
    /// Requests the state machine answered.
    pub handled: u64,
    /// Replies written in full within the deadline.
    pub replies: u64,
    /// Connections closed by the stop signal before a request arrived.
    pub stopped: u64,
}

/// Counters the connection tasks keep (the listeners keep their own).
#[derive(Default)]
struct Stats {
    route_refused: AtomicU64,
    frame_refused: AtomicU64,
    handled: AtomicU64,
    replies: AtomicU64,
    stopped: AtomicU64,
    replay_closed_unread: AtomicU64,
    replay_started: AtomicU64,
}

impl Stats {
    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// What every connection task shares.
struct Shared {
    witness: Arc<Mutex<Witness>>,
    /// The read-verb snapshot, subscribed before any accept loop starts: `status`, `head` and
    /// `page` are answered from it without the Witness lock.
    snapshot: watch::Receiver<Snapshot>,
    stats: Stats,
    deadline: Duration,
    /// A handle on the replay stream, kept only to `shutdown(Both)` it at shutdown so the blocking
    /// replay returns.
    replay_stream: StdMutex<Option<StdUnixStream>>,
}

/// Every accept loop and connection task of one Witness; [`ServiceTasks::shutdown`] is the only
/// way out. Dropping it without `shutdown` aborts the tasks (a safety net; it cannot join them).
pub struct ServiceTasks {
    shared: Arc<Shared>,
    stop: watch::Sender<bool>,
    accept_loops: Vec<JoinHandle<()>>,
    connections: Arc<StdMutex<JoinSet<()>>>,
    world: Arc<GuardedListener>,
    coordinator: Arc<GuardedListener>,
    observer: Arc<GuardedListener>,
    replay_slot: Arc<GuardedListener>,
}

impl ServiceTasks {
    /// The shared Witness.
    pub fn witness(&self) -> Arc<Mutex<Witness>> {
        self.shared.witness.clone()
    }

    /// The counters so far.
    pub fn counters(&self) -> Counters {
        let s = &self.shared.stats;
        Counters {
            world_accepted: self.world.accepted(),
            world_peer_refused: self.world.refused(),
            coordinator_accepted: self.coordinator.accepted(),
            coordinator_peer_refused: self.coordinator.refused(),
            observer_accepted: self.observer.accepted(),
            observer_peer_refused: self.observer.refused(),
            replay_accepted: self.replay_slot.accepted(),
            replay_peer_refused: self.replay_slot.refused(),
            replay_closed_unread: s.replay_closed_unread.load(Ordering::Relaxed),
            replay_started: s.replay_started.load(Ordering::Relaxed),
            route_refused: s.route_refused.load(Ordering::Relaxed),
            frame_refused: s.frame_refused.load(Ordering::Relaxed),
            handled: s.handled.load(Ordering::Relaxed),
            replies: s.replies.load(Ordering::Relaxed),
            stopped: s.stopped.load(Ordering::Relaxed),
        }
    }

    /// Connection tasks still running (finished ones are reaped first).
    pub fn connections(&self) -> usize {
        let mut set = self.connections.lock().unwrap_or_else(|p| p.into_inner());
        while set.try_join_next().is_some() {}
        set.len()
    }

    /// The bound socket paths: `(world, coordinator, observer, replay slot)`.
    pub fn paths(&self) -> [&std::path::Path; 4] {
        [self.world.path(), self.coordinator.path(), self.observer.path(), self.replay_slot.path()]
    }

    /// Stop: abort and join every accept loop (nothing is accepted after that), signal every
    /// connection to finish its reply, shut the replay stream so a running replay returns, wait at
    /// most `bound` for the connection tasks, abort the rest and join them, then unlink the sockets
    /// this process created. Every task this owner spawned has ended when this returns; a blocking
    /// `handle`/`run_replay` call that an aborted task was awaiting finishes on its pool thread
    /// (its stream is shut, its journal write completes) and is not waited for.
    pub async fn shutdown(mut self, bound: Duration) -> ShutdownReport {
        let deadline = Instant::now() + bound;
        let loops = std::mem::take(&mut self.accept_loops);
        let listeners = loops.len();
        for l in loops {
            l.abort();
            let _ = l.await;
        }
        let _ = self.stop.send(true);
        if let Some(s) = self.shared.replay_stream.lock().unwrap_or_else(|p| p.into_inner()).take()
        {
            let _ = s.shutdown(Shutdown::Both);
        }
        let mut set =
            std::mem::take(&mut *self.connections.lock().unwrap_or_else(|p| p.into_inner()));
        let mut finished = 0;
        while !set.is_empty() {
            match tokio::time::timeout_at(deadline, set.join_next()).await {
                Ok(Some(_)) => finished += 1,
                Ok(None) | Err(_) => break,
            }
        }
        let aborted = set.len();
        set.abort_all();
        while set.join_next().await.is_some() {}
        ShutdownReport { listeners, finished, aborted }
        // `self` drops here: the last `Arc<GuardedListener>`s go and unlink their sockets.
    }

    fn spawn_role(
        &mut self,
        listener: Arc<GuardedListener>,
        caller: Caller,
        budget: usize,
        max_request: usize,
    ) {
        let shared = self.shared.clone();
        let connections = self.connections.clone();
        let stop = self.stop.subscribe();
        let budget = Arc::new(Semaphore::new(budget.max(1)));
        self.accept_loops.push(tokio::spawn(async move {
            let mut pause = Backoff::default();
            loop {
                // the permit first: excess connections wait in the kernel backlog
                let Ok(permit) = budget.clone().acquire_owned().await else { return };
                match listener.accept().await {
                    Ok(Some(stream)) => {
                        pause.reset();
                        let conn = connection(
                            shared.clone(),
                            caller,
                            stream,
                            permit,
                            max_request,
                            stop.clone(),
                        );
                        let mut set = connections.lock().unwrap_or_else(|p| p.into_inner());
                        set.spawn(conn);
                        while set.try_join_next().is_some() {}
                    }
                    Ok(None) => pause.reset(),
                    Err(e) => pause.wait(listener.name(), e).await,
                }
            }
        }));
    }

    fn spawn_replay_slot(&mut self, listener: Arc<GuardedListener>) {
        let shared = self.shared.clone();
        let connections = self.connections.clone();
        self.accept_loops.push(tokio::spawn(async move {
            let mut pause = Backoff::default();
            let mut handed = false;
            loop {
                match listener.accept().await {
                    Ok(Some(stream)) => {
                        pause.reset();
                        if handed {
                            Stats::bump(&shared.stats.replay_closed_unread);
                            tracing::warn!(
                                listener = listener.name(),
                                "a second replay-slot connection was closed unread"
                            );
                            drop(stream);
                            continue;
                        }
                        match blocking_stream(stream) {
                            Ok((std, handle)) => {
                                handed = true;
                                *shared.replay_stream.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(handle);
                                Stats::bump(&shared.stats.replay_started);
                                let mut set = connections.lock().unwrap_or_else(|p| p.into_inner());
                                set.spawn(replay(shared.clone(), std));
                                while set.try_join_next().is_some() {}
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "the replay stream could not be taken over; dropped");
                            }
                        }
                    }
                    Ok(None) => pause.reset(),
                    Err(e) => pause.wait(listener.name(), e).await,
                }
            }
        }));
    }
}

impl Drop for ServiceTasks {
    fn drop(&mut self) {
        for l in &self.accept_loops {
            l.abort();
        }
        if let Ok(mut set) = self.connections.lock() {
            set.abort_all();
        }
    }
}

/// Bind the four sockets as this process (checked to be the Witness UID natively) and serve
/// `witness` with the development options: plain paths, mode `0600`, the protocol deadline. Call
/// inside a Tokio runtime.
pub async fn serve(
    witness: Witness,
    listeners: &WitnessListeners,
    peers: Peers,
) -> Result<ServiceTasks, WitnessError> {
    serve_with(witness, listeners, peers, ServeOptions::default()).await
}

/// As [`serve`], with explicit socket options (the native binary's groups and verified parent
/// directories). Nothing stays bound when any bind fails: the listeners bound before the failure
/// drop and unlink their sockets.
pub async fn serve_with(
    witness: Witness,
    listeners: &WitnessListeners,
    peers: Peers,
    options: ServeOptions,
) -> Result<ServiceTasks, WitnessError> {
    let parents = options.parents.as_ref();
    let world =
        bind(&listeners.world, peers.world, WORLD, options.world_group, parents.map(|p| &p.world))?;
    let coordinator = bind(
        &listeners.coordinator,
        peers.coordinator,
        COORDINATOR,
        options.coordinator_group,
        parents.map(|p| &p.coordinator),
    )?;
    let observer = bind(
        &listeners.observer,
        peers.observer,
        OBSERVER,
        options.observer_group,
        parents.map(|p| &p.observer),
    )?;
    let replay_slot = bind(
        &listeners.replay_slot,
        peers.relay,
        REPLAY_SLOT,
        None,
        parents.map(|p| &p.replay_slot),
    )?;
    let snapshot = witness.watch();
    let shared = Arc::new(Shared {
        witness: Arc::new(Mutex::new(witness)),
        snapshot,
        stats: Stats::default(),
        deadline: options.deadline,
        replay_stream: StdMutex::new(None),
    });
    let mut tasks = ServiceTasks {
        shared,
        stop: watch::channel(false).0,
        accept_loops: Vec::with_capacity(4),
        connections: Arc::default(),
        world: Arc::new(world),
        coordinator: Arc::new(coordinator),
        observer: Arc::new(observer),
        replay_slot: Arc::new(replay_slot),
    };
    // the coordinator's capacity exists before any world frame can be read
    tasks.spawn_role(
        tasks.coordinator.clone(),
        Caller::Coordinator,
        listeners.coordinator.budget,
        proto::MAX_READ_REQUEST,
    );
    tasks.spawn_role(
        tasks.observer.clone(),
        Caller::Observer,
        listeners.observer.budget,
        proto::MAX_READ_REQUEST,
    );
    tasks.spawn_role(
        tasks.world.clone(),
        Caller::World,
        listeners.world.budget,
        proto::MAX_WORLD_REQUEST,
    );
    tasks.spawn_replay_slot(tasks.replay_slot.clone());
    Ok(tasks)
}

/// Bind one endpoint: through its verified parent when given (the path's parent must be that
/// directory), else at the plain path; `0660` with a group, `0600` without.
fn bind(
    endpoint: &RoleEndpoint,
    expected: openswarm_service_auth::ExpectedPeer,
    name: &'static str,
    group: Option<u32>,
    parent: Option<&Arc<TrustedDir>>,
) -> Result<GuardedListener, WitnessError> {
    let target = match parent {
        Some(dir) => {
            let file_name =
                endpoint.socket.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
                    WitnessError::refused("listen", format!("{name}: no file name"))
                })?;
            if endpoint.socket.parent() != Some(dir.path()) {
                return Err(WitnessError::refused(
                    "listen",
                    format!(
                        "{name}: {} is not inside the verified directory {}",
                        endpoint.socket.display(),
                        dir.path().display()
                    ),
                ));
            }
            BindTarget::in_dir(dir, file_name).map_err(listen_error)?
        }
        None => BindTarget::path(&endpoint.socket),
    };
    let mode = if group.is_some() { NATIVE_SOCKET_MODE } else { DEVELOPMENT_SOCKET_MODE };
    GuardedListener::bind(target, expected, name, mode, group).map_err(listen_error)
}

/// C10's bind refusals as this crate's errors: a peer-policy fault stays typed, the rest
/// (lock held, live listener, bind/chmod/chown) is a `listen` refusal carrying the message.
// FOLLOW-UP: a `WitnessError::Listen(#[from] AccessError)` variant would keep these typed; the
// variant is proposed to the lead, the binary needs no distinction (any `serve` error is exit 3).
fn listen_error(e: AccessError) -> WitnessError {
    match e {
        AccessError::Auth(a) => WitnessError::Auth(a),
        other => WitnessError::refused("listen", other.to_string()),
    }
}

/// The verbs `caller` may send, as [`Request::allowed`] decides them, by name: the route ACL is
/// applied to the strict object's `verb` before the body is typed.
pub fn allowed_verbs(caller: Caller) -> &'static [&'static str] {
    match caller {
        Caller::World => {
            &["input", "begin", "complete", "event", "events", "checkpoint_complete", "seal"]
        }
        Caller::Coordinator => &["status", "verdict"],
        Caller::Observer => &["head", "page"],
    }
}

/// Why a frame was not dispatched.
enum Undispatched {
    /// The route ACL refused the verb for this socket's role.
    Route(String),
    /// A frame fault (bound, deadline, EOF, strict JSON, not a request).
    Frame(WitnessError),
}

/// Strict object, verb, ACL, then the typed request.
fn route(caller: Caller, raw: &[u8]) -> Result<Request, Undispatched> {
    let doc = openswarm_json::object(raw)
        .map_err(|e| Undispatched::Frame(WitnessError::frame(e.to_string())))?;
    let Some(Value::String(verb)) = doc.get("verb") else {
        return Err(Undispatched::Frame(WitnessError::frame("a request names its verb")));
    };
    if !allowed_verbs(caller).contains(&verb.as_str()) {
        return Err(Undispatched::Route(format!("{caller:?} may not {}", proto::cut(verb, 40))));
    }
    let request = proto::decode_request(raw).map_err(Undispatched::Frame)?;
    debug_assert!(request.allowed(caller), "allowed_verbs and Request::allowed disagree");
    Ok(request)
}

/// Serve one authenticated connection: one frame within `max_request` and the deadline, the
/// route, the state machine, one reply, close. Holds its role permit until it ends.
async fn connection(
    shared: Arc<Shared>,
    caller: Caller,
    mut stream: UnixStream,
    _permit: OwnedSemaphorePermit,
    max_request: usize,
    mut stop: watch::Receiver<bool>,
) {
    let deadline = Instant::now() + shared.deadline;
    let raw = tokio::select! {
        r = proto::read_frame(&mut stream, max_request, deadline) => r,
        () = stopped(&mut stop) => {
            Stats::bump(&shared.stats.stopped);
            let _ = stream.shutdown().await;
            return;
        }
    };
    let reply = match raw.map_err(Undispatched::Frame).and_then(|raw| route(caller, &raw)) {
        Ok(request) => {
            Stats::bump(&shared.stats.handled);
            dispatch(&shared, caller, request, deadline).await
        }
        Err(Undispatched::Route(why)) => {
            Stats::bump(&shared.stats.route_refused);
            tracing::warn!(?caller, why, "route refused before parsing");
            Reply::refused(why)
        }
        Err(Undispatched::Frame(e)) => {
            Stats::bump(&shared.stats.frame_refused);
            tracing::debug!(?caller, error = %e, "frame refused");
            if Instant::now() >= deadline {
                // a silent or slow client: nothing is written after the deadline
                let _ = stream.shutdown().await;
                return;
            }
            Reply::refused(e.to_string())
        }
    };
    let body = proto::encode_reply(&reply);
    match proto::write_frame(&mut stream, &body, deadline).await {
        Ok(()) => Stats::bump(&shared.stats.replies),
        Err(e) => tracing::debug!(?caller, error = %e, "reply not written"),
    }
    let _ = stream.shutdown().await;
}

/// Answer one routed request. `status`, `head` and `page` are answered from the published
/// snapshot without the Witness lock, so the coordinator and the observer can poll through a
/// replay. Every other verb is `Witness::handle` under the shared lock, off the executor (the
/// journal fsyncs), with the lock wait bounded by the connection's deadline: while a replay holds
/// the Witness, a mutating request is answered `refused` rather than left hanging, and `verdict`
/// (which publishes when it can) falls back to the snapshot's `pending`/`verdict`/`refused`.
async fn dispatch(shared: &Shared, caller: Caller, request: Request, deadline: Instant) -> Reply {
    if matches!(request, Request::Status {} | Request::Head {} | Request::Page { .. }) {
        return read_snapshot(shared, request).await;
    }
    let Ok(guard) = tokio::time::timeout_at(deadline, shared.witness.clone().lock_owned()).await
    else {
        if matches!(request, Request::Verdict {}) {
            return read_snapshot(shared, request).await;
        }
        return Reply::refused("the Witness is busy");
    };
    match tokio::task::spawn_blocking(move || {
        let mut witness = guard;
        witness.handle(caller, &request)
    })
    .await
    {
        Ok(reply) => reply,
        Err(e) => Reply::refused(format!("the handler ended: {e}")),
    }
}

/// A read verb from the latest snapshot; `page` reads the committed log, so it runs off the
/// executor. The watch borrow is released before any I/O.
async fn read_snapshot(shared: &Shared, request: Request) -> Reply {
    let snapshot = shared.snapshot.borrow().clone();
    let page = matches!(request, Request::Page { .. });
    let read = move || snapshot.read(&request).unwrap_or_else(|| Reply::refused("not a read verb"));
    if !page {
        return read();
    }
    match tokio::task::spawn_blocking(read).await {
        Ok(reply) => reply,
        Err(e) => Reply::refused(format!("the page read ended: {e}")),
    }
}

/// The replay task: the Witness lock for the whole replay, `run_replay` off the executor.
async fn replay(shared: Arc<Shared>, stream: StdUnixStream) {
    let guard = shared.witness.clone().lock_owned().await;
    let outcome = tokio::task::spawn_blocking(move || {
        let mut witness = guard;
        witness.run_replay(Box::new(StreamWorld::new(stream)))
    })
    .await;
    match outcome {
        Ok(Ok(())) => tracing::info!("replay finished"),
        Ok(Err(e)) => tracing::warn!(error = %e, "replay did not finish"),
        Err(e) => tracing::warn!(error = %e, "replay task ended"),
    }
}

/// The accepted replay stream as a blocking std stream for the world adapter, plus a clone kept
/// for the bounded shutdown.
fn blocking_stream(stream: UnixStream) -> io::Result<(StdUnixStream, StdUnixStream)> {
    let std = stream.into_std()?;
    std.set_nonblocking(false)?;
    let handle = std.try_clone()?;
    Ok((std, handle))
}

/// Resolves when the stop signal is sent; never when the sender is gone.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            return;
        }
        if stop.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// The pause after a failed accept (out of file descriptors, say): logged, then doubled from
/// 10 ms to 1 s, so a persistent error never spins a listener's loop.
// FOLLOW-UP: share with openswarm-world (`access::Backoff` is private there).
struct Backoff(Duration);

impl Default for Backoff {
    fn default() -> Self {
        Backoff(Duration::from_millis(10))
    }
}

impl Backoff {
    fn reset(&mut self) {
        self.0 = Duration::from_millis(10);
    }

    async fn wait(&mut self, what: &str, e: io::Error) {
        tracing::warn!(
            "{what} listener: accept failed: {e}; retrying in {} ms",
            self.0.as_millis()
        );
        tokio::time::sleep(self.0).await;
        self.0 = (self.0 * 2).min(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_verb_table_agrees_with_the_typed_acl() {
        let requests = [
            Request::Input { seq: 1, input: Value::Null, epoch_ms: None },
            Request::Begin {
                call: 1,
                seq: 1,
                op: "hello".into(),
                request_sha256: String::new(),
                request: Value::Null,
            },
            Request::Complete {
                call: 1,
                answer_sha256: String::new(),
                effects_sha256: String::new(),
                effects: 0,
            },
            Request::Event { n: 1, seq: 1, event: Value::Null },
            Request::Events { events: Vec::new() },
            Request::Seal { final_document: Value::Null, close_reason: String::new() },
            Request::Status {},
            Request::Verdict {},
            Request::Head {},
            Request::Page { stream: proto::Stream::Inputs, offset: 0, max_bytes: 1 },
        ];
        for caller in [Caller::World, Caller::Coordinator, Caller::Observer] {
            for r in &requests {
                assert_eq!(
                    allowed_verbs(caller).contains(&r.verb()),
                    r.allowed(caller),
                    "{caller:?} {}",
                    r.verb()
                );
            }
            assert!(
                allowed_verbs(caller).contains(&"checkpoint_complete") == (caller == Caller::World)
            );
        }
    }

    #[test]
    fn the_route_is_decided_on_the_verb_before_the_body_is_typed() {
        // a status frame with a body the typed parser would refuse: the ACL answers first
        let raw = br#"{"protocol":"openswarm.witness.v1","verb":"status","junk":1}"#;
        assert!(
            matches!(route(Caller::World, raw), Err(Undispatched::Route(why)) if why.contains("may not status"))
        );
        assert!(matches!(route(Caller::Coordinator, raw), Err(Undispatched::Frame(_))));
        let ok = br#"{"protocol":"openswarm.witness.v1","verb":"status"}"#;
        assert_eq!(route(Caller::Coordinator, ok).ok(), Some(Request::Status {}));
        assert!(matches!(route(Caller::Observer, b"[1]"), Err(Undispatched::Frame(_))));
        assert!(matches!(
            route(Caller::Observer, br#"{"protocol":"openswarm.witness.v1","verb":"nope"}"#),
            Err(Undispatched::Route(_))
        ));
        assert!(matches!(
            route(Caller::Observer, br#"{"protocol":"openswarm.witness.v1"}"#),
            Err(Undispatched::Frame(_))
        ));
    }
}
