//! `LineWorld<C>`: a world whose logic speaks the world protocol (SPEC §4.3) as one JSON request
//! line and one answer line per call over a [`Carrier`]. `ProgramWorld` is the child-process
//! carrier ([`ProcessCarrier`], the program's stdio); [`StreamCarrier`] carries the same lines
//! over a connected `UnixStream` (the guest world slot, RUST_WORLD_GUESTS.md §3c).
//!
//! The engine stays synchronous: each call writes one request line and blocks on one answer line,
//! with a timeout (a reader thread feeds a channel; a writer thread keeps a program that stops
//! reading from blocking us). Nothing the program says is trusted: every answer and effect is
//! checked against [`openswarm_proto::world_limits`] and the game's ids, and any violation fails
//! the world: the program is killed and the engine closes with `world failed: <why>`.
//!
//! This transport owns the call clock and I/O; the engine crate itself owns neither.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use openswarm_engine::{
    default_budget,
    py::{json_size, py_float_of, take_chars},
    ActOutcome, Effect, StateAnswer, Wake, World, WorldError, WorldInfo, WorldResult,
};
use openswarm_proto::{world_limits as lim, TOPICS, WORLD_API};
use serde_json::{json, Map, Value};

use crate::observe::{CallTiming, Failure, Outcome, RpcObserver, Stage};

/// Most effects one answer may carry.
pub const MAX_EFFECTS: usize = 1000;
/// Most wake pairs one event may carry.
pub const MAX_WAKE: usize = 64;
/// Largest stub move, in bytes of compact JSON.
pub const MAX_STUB: usize = 2048;
/// Largest diff an `act` answer may carry, in bytes of compact JSON; the SDK skips a larger one.
pub const MAX_DIFF: usize = 64 * 1024;
/// Event kinds only the engine writes.
pub const RESERVED_KINDS: &[&str] =
    &["task.frame", "task.frame.dropped", "task.refused", "task.failed"];

/// How a world program is run.
#[derive(Debug, Clone)]
pub struct ProgramOptions {
    /// How long one call may take, in ms.
    pub call_ms: u64,
    /// How long `hello` may take, in ms (the program starts up).
    pub init_ms: u64,
    /// Where the program's stderr goes (appended); `None` discards it.
    pub stderr: Option<PathBuf>,
}

impl Default for ProgramOptions {
    fn default() -> Self {
        ProgramOptions { call_ms: lim::CALL_MS, init_ms: lim::INIT_MS, stderr: None }
    }
}

/// One answer line as a carrier's reader hands it over.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    /// A line of at most [`lim::MAX_ANSWER`] bytes, without its newline.
    Text(Vec<u8>),
    /// A line over [`lim::MAX_ANSWER`] bytes; reading stopped there.
    TooLong,
    /// The other side closed (or the read failed).
    Eof,
}

/// Why a carrier could not hand a request line over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarrierError {
    /// The world is not reading (closed, exited, or the write failed).
    NotReading,
    /// The write did not finish before the call's deadline.
    Timeout,
}

/// The byte path under a [`LineWorld`]: request lines out, answer lines in. A carrier never
/// interprets a line; [`LineWorld`] owns ids, deadlines and every answer check.
pub trait Carrier: Send {
    /// Hand over one request line (newline included), bounded by `deadline`.
    fn send(&mut self, line: Vec<u8>, deadline: Instant) -> Result<(), CarrierError>;
    /// The next answer line, waiting until `deadline`. A rendezvous: at most one unread line is
    /// held by the reader.
    fn recv(&mut self, deadline: Instant) -> Result<Line, RecvTimeoutError>;
    /// Stop the world: unblock and release the reader and writer. Idempotent.
    fn close(&mut self);
}

/// Hooks around every call of a [`LineWorld`], for a caller that must acknowledge each request
/// and answer elsewhere before it is used (the guest world's Witness round-trip). An `Err` fails
/// the call exactly like a protocol violation: the world is stopped and nothing is returned.
pub trait CallHook: Send {
    /// Before the request line of call `call` (its `id`) is sent; `request` is the whole request.
    fn begin(&mut self, call: u64, op: &str, request: &Value) -> Result<(), String>;
    /// After the answer passed the shape and effect checks, before `(result, effects)` is
    /// returned: `answer` is the line as received, `effects` the validated effects as sent.
    fn complete(&mut self, call: u64, answer: &[u8], effects: &[Value]) -> Result<(), String>;
}

/// One line of at most `max` bytes (without the newline); longer is `TooLong`, and reading stops
/// there.
fn read_line(r: &mut impl BufRead, max: usize) -> Line {
    let mut line = Vec::new();
    loop {
        let buf = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Line::Eof,
        };
        if buf.is_empty() {
            return if line.is_empty() { Line::Eof } else { Line::Text(line) };
        }
        match buf.iter().position(|b| *b == b'\n') {
            Some(i) => {
                line.extend_from_slice(&buf[..i]);
                r.consume(i + 1);
                return if line.len() > max { Line::TooLong } else { Line::Text(line) };
            }
            None => {
                let n = buf.len();
                line.extend_from_slice(buf);
                r.consume(n);
                if line.len() > max {
                    return Line::TooLong;
                }
            }
        }
    }
}

/// Feed `tx` one line at a time. `tx` is a rendezvous channel, so the reader holds at most one line
/// (plus its buffer) until the engine asks for an answer: a program that writes without being asked
/// fills its own pipe and blocks, and what it wrote is read as the next answer (which then has the
/// wrong id).
fn reader(stdout: impl Read, tx: SyncSender<Line>) {
    let mut r = BufReader::new(stdout);
    loop {
        let line = read_line(&mut r, lim::MAX_ANSWER);
        let stop = !matches!(line, Line::Text(_));
        if tx.send(line).is_err() || stop {
            return; // after an oversized line or EOF the world has failed or ended
        }
    }
}

fn is_plain_name(s: &str, limit: usize) -> bool {
    !s.is_empty() &&
        s.len() <= limit &&
        s.bytes().all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
}

fn err<T>(why: impl Into<String>) -> WorldResult<T> {
    Err(WorldError(why.into()))
}

/// The child-process carrier: the program's stdin through a writer thread (so a program that
/// stops reading cannot block the caller), its stdout through a rendezvous reader thread.
pub struct ProcessCarrier {
    child: Child,
    to_child: Option<Sender<Vec<u8>>>,
    from_child: Receiver<Line>,
}

impl Carrier for ProcessCarrier {
    fn send(&mut self, line: Vec<u8>, _deadline: Instant) -> Result<(), CarrierError> {
        match self.to_child.as_ref().is_some_and(|tx| tx.send(line).is_ok()) {
            true => Ok(()),
            false => Err(CarrierError::NotReading),
        }
    }

    fn recv(&mut self, deadline: Instant) -> Result<Line, RecvTimeoutError> {
        self.from_child.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    }

    fn close(&mut self) {
        self.to_child = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The stream carrier: one connected `UnixStream` (the world slot connection, already accepted
/// and peer-checked by the caller). A writer thread writes each request line and reports back;
/// the caller waits for that report only until the call's ABSOLUTE deadline, and past it shuts
/// the socket down (which unblocks the writer) and fails the call. A socket write timeout would
/// not bound this: it applies per write and, on macOS, restarts on every bit of progress, so a
/// peer reading a few bytes at a time could stretch one call without bound. A rendezvous reader
/// thread reads answer lines. `close` shuts the socket down both ways and joins both threads.
pub struct StreamCarrier {
    stream: UnixStream,
    to_world: Option<Sender<Vec<u8>>>,
    written: Option<Receiver<std::io::Result<()>>>,
    from_world: Option<Receiver<Line>>,
    threads: Vec<JoinHandle<()>>,
    call: Duration,
    init: Duration,
}

impl StreamCarrier {
    /// Carry lines over `stream`. `call` and `init` are the per-call and `hello` deadlines the
    /// [`LineWorld`] built by [`LineWorld::over_stream`] uses.
    pub fn new(stream: UnixStream, call: Duration, init: Duration) -> std::io::Result<Self> {
        // Neither thread uses socket timeouts: the deadlines are the caller's. macOS refuses the
        // option (EINVAL) once the peer has closed; the threads then see EOF or EPIPE at once,
        // the same outcome, so that refusal is not an error here.
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(None);
        let read_half = stream.try_clone()?;
        let mut write_half = stream.try_clone()?;
        let (tx, from_world) = mpsc::sync_channel(0);
        let reader = thread::Builder::new()
            .name("world-stream-reader".into())
            .spawn(move || reader(read_half, tx))?;
        let (to_world, lines) = mpsc::channel::<Vec<u8>>();
        let (done, written) = mpsc::channel();
        let writer = thread::Builder::new().name("world-stream-writer".into()).spawn(move || {
            for line in lines {
                let r = write_half.write_all(&line).and_then(|()| write_half.flush());
                let failed = r.is_err();
                if done.send(r).is_err() || failed {
                    return;
                }
            }
        });
        let writer = match writer {
            Ok(w) => w,
            Err(e) => {
                let _ = stream.shutdown(Shutdown::Both);
                // the reader may be handing over EOF through the rendezvous: release it first
                drop(from_world);
                let _ = reader.join();
                return Err(e);
            }
        };
        Ok(StreamCarrier {
            stream,
            to_world: Some(to_world),
            written: Some(written),
            from_world: Some(from_world),
            threads: vec![reader, writer],
            call,
            init,
        })
    }
}

impl Carrier for StreamCarrier {
    fn send(&mut self, line: Vec<u8>, deadline: Instant) -> Result<(), CarrierError> {
        let (Some(tx), Some(written)) = (self.to_world.as_ref(), self.written.as_ref()) else {
            return Err(CarrierError::NotReading);
        };
        if deadline <= Instant::now() {
            return Err(CarrierError::Timeout);
        }
        if tx.send(line).is_err() {
            return Err(CarrierError::NotReading);
        }
        match written.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::TimedOut => Err(CarrierError::Timeout),
            Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => Err(CarrierError::NotReading),
            Err(RecvTimeoutError::Timeout) => {
                // the writer is still inside its write: stop it; the world is failed anyway
                let _ = self.stream.shutdown(Shutdown::Both);
                Err(CarrierError::Timeout)
            }
        }
    }

    fn recv(&mut self, deadline: Instant) -> Result<Line, RecvTimeoutError> {
        match &self.from_world {
            Some(rx) => rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            None => Err(RecvTimeoutError::Disconnected),
        }
    }

    fn close(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        // Dropping the channels first releases a reader blocked handing over an unread line and
        // ends the writer's loop.
        self.to_world = None;
        self.written = None;
        self.from_world = None;
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for StreamCarrier {
    fn drop(&mut self) {
        self.close();
    }
}

/// A world program run as a child process. See the module docs.
pub type ProgramWorld = LineWorld<ProcessCarrier>;

/// A world speaking the line protocol over a carrier `C`. See the module docs.
pub struct LineWorld<C: Carrier> {
    carrier: C,
    hook: Option<Box<dyn CallHook>>,
    observer: Option<RpcObserver>,
    opts: ProgramOptions,
    next_id: u64,
    last_t: i64,
    dead: Option<String>,
    agents: BTreeSet<String>,
    wake_targets: BTreeSet<String>,
    duration_ms: i64,
    /// The last call failed because the world answered `ok: false` (not a transport fault).
    refused: bool,
    /// The diff the last accepted `act` answered, until taken.
    diff: StateAnswer,
}

impl LineWorld<StreamCarrier> {
    /// Observe live stream RPC stages without changing the authoritative hook or world result.
    ///
    /// Disabled by default. The caller owns the bounded receiver and its loss accounting. This
    /// measures process-local durations, not guest E2E latency or an A14 clock domain. Install
    /// before the first call for complete local coverage; this is not a run acceptance check.
    pub fn with_rpc_observer(mut self, observer: RpcObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    /// A world over a connected stream, with `call` and `init` deadlines. The stream must already
    /// be accepted and peer-checked; nothing here authenticates.
    pub fn over_stream(
        stream: UnixStream,
        call: Duration,
        init: Duration,
    ) -> std::io::Result<Self> {
        let carrier = StreamCarrier::new(stream, call, init)?;
        let opts = ProgramOptions {
            call_ms: u64::try_from(carrier.call.as_millis()).unwrap_or(u64::MAX),
            init_ms: u64::try_from(carrier.init.as_millis()).unwrap_or(u64::MAX),
            stderr: None,
        };
        Ok(LineWorld::new(carrier, opts))
    }
}

impl<C: Carrier> LineWorld<C> {
    /// A world over `carrier`; `opts.stderr` is unused by carriers other than the process one.
    pub fn new(carrier: C, opts: ProgramOptions) -> Self {
        LineWorld {
            carrier,
            hook: None,
            observer: None,
            opts,
            next_id: 0,
            last_t: 0,
            dead: None,
            agents: BTreeSet::new(),
            wake_targets: BTreeSet::new(),
            duration_ms: 600_000,
            refused: false,
            diff: StateAnswer::None,
        }
    }

    /// Run `hook` around every call from now on.
    pub fn with_hook(mut self, hook: Box<dyn CallHook>) -> Self {
        self.hook = Some(hook);
        self
    }

    /// Why the world stopped, if it did.
    pub fn stopped(&self) -> Option<&str> {
        self.dead.as_deref()
    }

    /// Stop the world for `why` (the first reason is kept); every later call fails.
    pub fn stop(&mut self, why: &str) {
        self.kill(why);
    }
}

impl LineWorld<ProcessCarrier> {
    /// Start `argv[0]` with the rest as arguments (no shell), stdin and stdout piped.
    pub fn spawn(argv: &[String], opts: ProgramOptions) -> std::io::Result<ProgramWorld> {
        let Some((prog, args)) = argv.split_first() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "an empty world program command",
            ));
        };
        let stderr = match &opts.stderr {
            Some(p) => Stdio::from(std::fs::OpenOptions::new().create(true).append(true).open(p)?),
            None => Stdio::null(),
        };
        let mut child = Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::other("the world program has no stdio"));
        };
        let (to_child, writes) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || {
            for line in writes {
                if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() {
                    return;
                }
            }
        });
        let (tx, from_child) = mpsc::sync_channel(0);
        thread::spawn(move || reader(stdout, tx));
        Ok(LineWorld::new(ProcessCarrier { child, to_child: Some(to_child), from_child }, opts))
    }
}

impl<C: Carrier> LineWorld<C> {
    fn kill(&mut self, why: &str) {
        if self.dead.is_none() {
            self.dead = Some(why.to_string());
        }
        self.carrier.close();
    }

    /// One request and its answer: `(result, effects)`. Any failure kills the program.
    fn call(
        &mut self,
        op: &str,
        t: Option<i64>,
        args: Value,
        read_only: bool,
    ) -> WorldResult<(Value, Vec<Effect>)> {
        self.call_with(op, t, args, read_only, false)
    }

    /// [`LineWorld::call`]; with `soft`, an `ok: false` answer (the world raised) fails the call
    /// without killing the program, after completing it through the hook (a guest world's Witness
    /// must not be left with a call begun and never completed). Every other failure still kills it.
    fn call_with(
        &mut self,
        op: &str,
        t: Option<i64>,
        args: Value,
        read_only: bool,
        soft: bool,
    ) -> WorldResult<(Value, Vec<Effect>)> {
        let mut timing = self.observer.as_ref().map(|o| o.call(op)).unwrap_or_default();
        self.refused = false;
        let r = self.call_inner(op, t, args, read_only, soft, &mut timing);
        if let Err(e) = &r &&
            !(soft && self.refused)
        {
            timing.enter(Stage::Cleanup);
            self.kill(&e.0);
        }
        r
    }

    fn call_inner(
        &mut self,
        op: &str,
        t: Option<i64>,
        args: Value,
        read_only: bool,
        soft: bool,
        timing: &mut CallTiming,
    ) -> WorldResult<(Value, Vec<Effect>)> {
        if let Some(why) = &self.dead {
            timing.outcome(Outcome::Failed(Failure::Stopped));
            return err(format!("the world program is stopped: {why}"));
        }
        if let Some(t) = t {
            self.last_t = t;
        }
        self.next_id += 1;
        let id = self.next_id;
        timing.id(id);
        let mut req = Map::new();
        req.insert("id".into(), id.into());
        req.insert("op".into(), op.into());
        req.insert("t".into(), self.last_t.into());
        if let Value::Object(a) = args {
            req.extend(a);
        }
        let req = Value::Object(req);
        if let Some(hook) = self.hook.as_mut() {
            timing.enter(Stage::Begin);
            timing.outcome(Outcome::Failed(Failure::Begin));
            hook.begin(id, op, &req).map_err(WorldError)?;
        }
        timing.enter(Stage::Encode);
        let mut line = serde_json::to_vec(&req).unwrap_or_default();
        line.push(b'\n');
        let ms = if op == "hello" { self.opts.init_ms } else { self.opts.call_ms };
        let deadline = Instant::now() + Duration::from_millis(ms);
        timing.enter(Stage::Send);
        match self.carrier.send(line, deadline) {
            Ok(()) => {}
            Err(CarrierError::NotReading) => {
                timing.outcome(Outcome::Failed(Failure::SendClosed));
                return err("the world program is not reading");
            }
            Err(CarrierError::Timeout) => {
                timing.outcome(Outcome::Failed(Failure::SendTimeout));
                return err(format!("{op} took longer than {ms} ms"));
            }
        }
        timing.enter(Stage::Receive);
        let answer = match self.carrier.recv(deadline) {
            Ok(Line::Text(l)) => l,
            Ok(Line::TooLong) => {
                timing.outcome(Outcome::Failed(Failure::AnswerTooLarge));
                return err(format!("an answer to {op} is over {} bytes", lim::MAX_ANSWER))
            }
            Ok(Line::Eof) | Err(RecvTimeoutError::Disconnected) => {
                timing.outcome(Outcome::Failed(Failure::ReceiveClosed));
                return err(format!("the world program exited during {op}"));
            }
            Err(RecvTimeoutError::Timeout) => {
                timing.outcome(Outcome::Failed(Failure::ReceiveTimeout));
                return err(format!("{op} took longer than {ms} ms"));
            }
        };
        timing.enter(Stage::Validate);
        timing.outcome(Outcome::Failed(Failure::Envelope));
        let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&answer) else {
            return err(format!("the answer to {op} is not a JSON object"));
        };
        if doc.get("id").and_then(Value::as_u64) != Some(id) {
            timing.outcome(Outcome::Failed(Failure::WrongId));
            return err(format!("the answer to {op} has the wrong id"));
        }
        match doc.get("ok") {
            Some(Value::Bool(true)) => {}
            Some(Value::Bool(false)) => {
                timing.outcome(Outcome::Failed(Failure::RemoteRefusal));
                if soft && let Some(hook) = self.hook.as_mut() {
                    // the world goes on after a soft refusal, so the call it began is completed
                    // (the Witness journals the answer like any other); a hook that refuses that
                    // fails the call like any hook failure
                    timing.enter(Stage::Complete);
                    timing.outcome(Outcome::Failed(Failure::Complete));
                    hook.complete(id, &answer, &[]).map_err(WorldError)?;
                }
                self.refused = true;
                let why = doc.get("error").and_then(Value::as_str).unwrap_or("no reason given");
                return err(format!("the world raised in {op}: {}", take_chars(why, 400)));
            }
            _ => return err(format!("the answer to {op} has no ok")),
        }
        timing.outcome(Outcome::Failed(Failure::Effects));
        let effects = match doc.get("effects") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) if a.len() <= MAX_EFFECTS => a.clone(),
            Some(_) => return err(format!("effects must be a list of at most {MAX_EFFECTS}")),
        };
        if read_only && !effects.is_empty() {
            return err(format!("{op} may not have effects"));
        }
        let checked = effects.iter().map(|e| self.effect(e)).collect::<WorldResult<Vec<_>>>()?;
        if let Some(hook) = self.hook.as_mut() {
            timing.enter(Stage::Complete);
            timing.outcome(Outcome::Failed(Failure::Complete));
            hook.complete(id, &answer, &effects).map_err(WorldError)?;
        }
        timing.enter(Stage::Return);
        timing.outcome(Outcome::Validated);
        Ok((doc.get("result").cloned().unwrap_or(Value::Null), checked))
    }

    fn actor(&self, v: Option<&Value>) -> WorldResult<String> {
        match v.and_then(Value::as_str) {
            Some(a) if a == "arena" || self.agents.contains(a) => Ok(a.to_string()),
            Some(a) => err(format!(
                "actor {} is neither arena nor an agent of the game",
                take_chars(a, 64)
            )),
            None => err("an effect needs an actor"),
        }
    }

    fn wake(&self, v: Option<&Value>) -> WorldResult<Vec<Wake>> {
        let bad = || {
            err(format!("wake is a list of at most {MAX_WAKE} [agent, \"*\" or team, topic] pairs"))
        };
        let list = match v {
            None | Some(Value::Null) => return Ok(Vec::new()),
            Some(Value::Array(a)) if a.len() <= MAX_WAKE => a,
            Some(_) => return bad(),
        };
        let mut out = Vec::with_capacity(list.len());
        for w in list {
            match w.as_array().map(Vec::as_slice) {
                Some([Value::String(who), Value::String(topic)])
                    if self.wake_targets.contains(who) && TOPICS.contains(&topic.as_str()) =>
                {
                    out.push((who.clone(), topic.clone()));
                }
                _ => return bad(),
            }
        }
        Ok(out)
    }

    fn effect(&self, e: &Value) -> WorldResult<Effect> {
        let Some((op, body)) = e.as_object().filter(|m| m.len() == 1).and_then(|m| m.iter().next())
        else {
            return err("an effect is an object with one key");
        };
        let Value::Object(b) = body else {
            return err(format!("the {} effect must be an object", take_chars(op, 20)))
        };
        match op.as_str() {
            "emit" => {
                let actor = self.actor(b.get("actor"))?;
                let kind = b.get("kind").and_then(Value::as_str).unwrap_or_default();
                if !is_plain_name(kind, 40) ||
                    !kind.starts_with("task.") ||
                    RESERVED_KINDS.contains(&kind)
                {
                    return err(format!(
                        "an event kind is a plain name starting \"task.\" (not {}): {}",
                        RESERVED_KINDS.join(", "),
                        take_chars(kind, 40)
                    ));
                }
                let data = match b.get("data") {
                    Some(d @ Value::Object(_)) if json_size(d) <= lim::MAX_DATA => d.clone(),
                    _ => {
                        return err(format!(
                            "event data is an object of at most {} bytes",
                            lim::MAX_DATA
                        ))
                    }
                };
                Ok(Effect::Emit {
                    actor,
                    kind: kind.to_string(),
                    data,
                    wake: self.wake(b.get("wake"))?,
                })
            }
            "post" => {
                let actor = self.actor(b.get("actor"))?;
                let (Some(Value::String(type_)), Some(Value::String(summary))) =
                    (b.get("type"), b.get("summary"))
                else {
                    return err("a post needs type and summary (text)");
                };
                let data = match b.get("data") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(d)) => d.clone(),
                    Some(_) => return err("post data is an object"),
                };
                let mut whole = Map::new();
                whole.insert("type".into(), type_.clone().into());
                whole.insert("move".into(), summary.clone().into());
                whole.extend(data.clone());
                if json_size(&Value::Object(whole)) > lim::MAX_DATA {
                    return err(format!(
                        "event data is an object of at most {} bytes",
                        lim::MAX_DATA
                    ));
                }
                Ok(Effect::Post {
                    actor,
                    type_: type_.clone(),
                    summary: summary.clone(),
                    data,
                    wake: self.wake(b.get("wake"))?,
                })
            }
            "at" => {
                let t = b.get("t").and_then(Value::as_i64);
                let kind = b.get("kind").and_then(Value::as_str).unwrap_or_default();
                let payload = b.get("payload").cloned().unwrap_or(Value::Null);
                match t {
                    Some(t)
                        if (0..=self.duration_ms.saturating_add(60_000)).contains(&t)
                            && is_plain_name(kind, 40)
                            && !kind.starts_with('_')
                            && json_size(&payload) <= lim::MAX_PAYLOAD =>
                    {
                        Ok(Effect::At { t, kind: kind.to_string(), payload })
                    }
                    _ => err(format!(
                        "a timer is {{t: game ms within the game, kind: a plain name not starting with _, payload of at most {} bytes}}",
                        lim::MAX_PAYLOAD
                    )),
                }
            }
            "scoreEvents" => match b.get("who") {
                None | Some(Value::Null) => Ok(Effect::ScoreEvents { who: None }),
                Some(Value::Array(w))
                    if w.iter().all(|a| a.as_str().is_some_and(|a| self.agents.contains(a))) =>
                {
                    Ok(Effect::ScoreEvents {
                        who: Some(w.iter().filter_map(Value::as_str).map(str::to_string).collect()),
                    })
                }
                Some(_) => err("scoreEvents names agents of the game only"),
            },
            "frame" => {
                let actor = match b.get("actor") {
                    None | Some(Value::Null) => "arena".to_string(),
                    a => self.actor(a)?,
                };
                Ok(Effect::Frame { actor, frame: b.get("frame").cloned().unwrap_or(Value::Null) })
            }
            other => err(format!("unknown effect {}", take_chars(other, 20))),
        }
    }

    fn no_effects(&mut self, op: &str, t: i64, args: Value) -> WorldResult<Vec<Effect>> {
        self.call(op, Some(t), args, false).map(|(_, fx)| fx)
    }

    fn fail_with<T>(&mut self, why: String) -> WorldResult<T> {
        self.kill(&why);
        err(why)
    }
}

impl<C: Carrier> Drop for LineWorld<C> {
    fn drop(&mut self) {
        self.carrier.close();
    }
}

impl<C: Carrier> World for LineWorld<C> {
    fn hello(&mut self, config: &Map<String, Value>) -> WorldResult<WorldInfo> {
        self.agents = config
            .get("agents")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        self.wake_targets = self.agents.clone();
        self.wake_targets.insert("*".into());
        if let Some(Value::Object(t)) = config.get("teams") {
            self.wake_targets.extend(t.keys().cloned());
        }
        self.duration_ms =
            (config.get("durationS").and_then(py_float_of).unwrap_or(600.0) * 1000.0) as i64;
        let (doc, _) =
            self.call("hello", Some(0), json!({"api": WORLD_API, "config": config}), true)?;
        let Value::Object(doc) = doc else {
            return self.fail_with("hello must answer an object".into())
        };
        let text = |k: &str, d: &str, n: usize| -> Option<String> {
            match doc.get(k) {
                None | Some(Value::Null) => Some(d.to_string()),
                Some(Value::String(s)) => Some(take_chars(s, n)),
                Some(_) => None,
            }
        };
        let (Some(name), Some(unit), Some(rules)) =
            (text("name", "", 64), text("unit", "points", 40), text("rules", "", 4000))
        else {
            return self.fail_with("hello: name, unit and rules are text".into());
        };
        let scale = match doc.get("scale") {
            None | Some(Value::Null) => 1,
            Some(v) => match v.as_i64() {
                Some(s) if (1..=1_000_000).contains(&s) => s,
                _ => {
                    return self.fail_with("hello: scale is a whole number from 1 to 1000000".into())
                }
            },
        };
        let defaults = match doc.get("defaults") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(d)) => d.clone(),
            Some(_) => return self.fail_with("hello: defaults is an object".into()),
        };
        let channels = match doc.get("channels") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(c)) => c.clone(),
            Some(_) => return self.fail_with("hello: channels is an object".into()),
        };
        let given = match doc.get("budget") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(b)) => b.clone(),
            Some(_) => return self.fail_with("hello: budget is an object".into()),
        };
        let mut budget = Map::new();
        for (k, d) in default_budget() {
            match given.get(&k) {
                None => budget.insert(k, d),
                Some(v @ Value::Number(_)) => budget.insert(k, v.clone()),
                Some(_) => return self.fail_with(format!("hello: budget.{k} is a number")),
            };
        }
        let mut actions = BTreeMap::new();
        match doc.get("actions") {
            None | Some(Value::Null) => {}
            Some(Value::Object(a)) => {
                if a.len() > 24 {
                    return self.fail_with(format!("hello: at most 24 actions, not {}", a.len()));
                }
                for (k, v) in a {
                    let Value::String(desc) = v else {
                        return self.fail_with("hello: actions is {name: description}".into());
                    };
                    if !is_plain_name(k, 24) || k == "say" {
                        return self.fail_with(format!(
                            "hello: {} is not an action name",
                            take_chars(k, 24)
                        ));
                    }
                    actions.insert(k.clone(), take_chars(desc, 300));
                }
            }
            Some(_) => return self.fail_with("hello: actions is {name: description}".into()),
        }
        Ok(WorldInfo { name, unit, scale, defaults, budget, channels, rules, actions })
    }

    fn setup(&mut self) -> WorldResult<Vec<Effect>> {
        self.no_effects("setup", 0, json!({}))
    }

    fn on_open(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        self.no_effects("open", t, json!({}))
    }

    fn act(
        &mut self,
        t: i64,
        agent: &str,
        action: &str,
        body: &Map<String, Value>,
    ) -> WorldResult<(ActOutcome, Vec<Effect>)> {
        self.diff = StateAnswer::None;
        let (mut r, fx) = self.call(
            "act",
            Some(t),
            json!({"agent": agent, "action": action, "body": body}),
            false,
        )?;
        if r.get("accepted") == Some(&Value::Bool(true)) {
            self.diff = diff_of(&mut r);
        }
        let outcome = match (r.get("accepted"), r.get("out")) {
            (Some(Value::Bool(true)), None | Some(Value::Null)) => ActOutcome::Accepted(Map::new()),
            (Some(Value::Bool(true)), Some(o @ Value::Object(m)))
                if json_size(o) <= lim::MAX_DATA =>
            {
                ActOutcome::Accepted(m.clone())
            }
            (Some(Value::Bool(false)), None | Some(Value::Null)) => {
                ActOutcome::Refused("refused".into())
            }
            (Some(Value::Bool(false)), Some(Value::String(why))) => {
                ActOutcome::Refused(take_chars(why, 300))
            }
            _ => {
                return self.fail_with(format!(
                    "act must answer {{accepted: true, out: an object of at most {} bytes}} or {{accepted: false, out: a reason}}",
                    lim::MAX_DATA
                ));
            }
        };
        Ok((outcome, fx))
    }

    fn on_timer(&mut self, t: i64, kind: &str, payload: &Value) -> WorldResult<Vec<Effect>> {
        self.no_effects("timer", t, json!({"kind": kind, "payload": payload}))
    }

    fn view(&mut self, t: i64, agent: &str) -> WorldResult<Map<String, Value>> {
        let (r, _) = self.call("view", Some(t), json!({"agent": agent}), true)?;
        match r {
            Value::Object(m) if json_size(&Value::Object(m.clone())) <= lim::MAX_VIEW => Ok(m),
            _ => self.fail_with(format!(
                "view must answer an object of at most {} bytes",
                lim::MAX_VIEW
            )),
        }
    }

    fn scores(&mut self) -> WorldResult<BTreeMap<String, i64>> {
        let (r, _) = self.call("scores", None, json!({}), true)?;
        let Value::Object(m) = r else {
            return self.fail_with("scores must answer {agent: whole number}".into())
        };
        let mut out = BTreeMap::new();
        for (a, v) in m {
            match v.as_i64() {
                Some(s)
                    if self.agents.contains(&a) &&
                        (-999_999_999_999_999..=999_999_999_999_999).contains(&s) =>
                {
                    out.insert(a, s);
                }
                _ => return self.fail_with("scores must answer {agent: whole number}".into()),
            }
        }
        Ok(out)
    }

    fn settle(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        self.no_effects("settle", t, json!({}))
    }

    fn close(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        self.no_effects("close", t, json!({}))
    }

    fn final_state(&mut self) -> WorldResult<Value> {
        let (r, _) = self.call("final", None, json!({}), true)?;
        match r {
            Value::Object(_) if json_size(&r) <= lim::MAX_FINAL => Ok(r),
            _ => self.fail_with(format!(
                "final must answer an object of at most {} bytes",
                lim::MAX_FINAL
            )),
        }
    }

    fn state(&mut self, max_bytes: usize) -> WorldResult<StateAnswer> {
        let (r, _) = self.call_with("state", None, json!({"max": max_bytes}), true, true)?;
        match state_of(&r) {
            Ok(a) => Ok(a),
            Err(why) => self.fail_with(why),
        }
    }

    fn take_diff(&mut self) -> StateAnswer {
        std::mem::replace(&mut self.diff, StateAnswer::None)
    }

    fn stub(
        &mut self,
        t: i64,
        agent: &str,
        view: &Map<String, Value>,
        policy: &str,
    ) -> WorldResult<Option<Value>> {
        let (r, _) = self.call(
            "stub",
            Some(t),
            json!({"agent": agent, "view": view, "policy": policy}),
            true,
        )?;
        match r {
            Value::Null => Ok(None),
            Value::Object(_) if json_size(&r) <= MAX_STUB => Ok(Some(r)),
            _ => self.fail_with(format!(
                "stub must answer an action body of at most {MAX_STUB} bytes, or null"
            )),
        }
    }
}

/// The answer to `state` (SPEC §4.3): `null` (the world keeps no state), `{"state": {...}}`, or
/// `{"skipped": "<why>", "bytes": n}`. Anything else is out of shape and fails the world, as any
/// malformed answer does. The size cap is the record writer's to apply, off the engine's thread
/// (`openswarm-world`'s `state` module); the answer line is already bounded by
/// [`lim::MAX_ANSWER`].
pub fn state_of(r: &Value) -> Result<StateAnswer, String> {
    match r {
        Value::Null => Ok(StateAnswer::None),
        Value::Object(m) => match (m.get("state"), m.get("skipped")) {
            (Some(s @ Value::Object(_)), None) => Ok(StateAnswer::Value(s.clone())),
            (None, Some(Value::String(why))) => Ok(StateAnswer::Skipped {
                why: take_chars(why, 64),
                bytes: m.get("bytes").and_then(Value::as_u64),
            }),
            _ => Err(SHAPE.into()),
        },
        _ => Err(SHAPE.into()),
    }
}

const SHAPE: &str =
    "state must answer null, {state: an object} or {skipped: a reason, bytes: a whole number}";

/// The diff an accepted `act` answer carries: `diff`, an object (a merge patch; the SDK keeps it
/// under [`MAX_DIFF`] bytes and the record writer skips a larger one), or `diffSkipped`, the reason
/// the SDK left it out. A diff out of shape is recorded as skipped, never trusted and never a
/// failure: the game does not depend on it.
pub fn diff_of(r: &mut Value) -> StateAnswer {
    let Some(m) = r.as_object_mut() else { return StateAnswer::None };
    match (m.remove("diff"), m.remove("diffSkipped")) {
        (None | Some(Value::Null), None | Some(Value::Null)) => StateAnswer::None,
        (Some(d @ Value::Object(_)), None | Some(Value::Null)) => StateAnswer::Value(d),
        (None | Some(Value::Null), Some(Value::String(why))) => {
            StateAnswer::Skipped { why: take_chars(&why, 64), bytes: None }
        }
        _ => StateAnswer::Skipped { why: "out of shape".into(), bytes: None },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    /// Endless short lines, counting the bytes read and saying once (on `over`) when they pass
    /// `limit`.
    struct Spam {
        read: Arc<AtomicUsize>,
        limit: usize,
        over: Sender<()>,
    }

    impl Read for Spam {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let line = b"{\"id\":0,\"ok\":true}\n";
            let n = buf.len().min(line.len());
            buf[..n].copy_from_slice(&line[..n]);
            let before = self.read.fetch_add(n, Ordering::SeqCst);
            if before <= self.limit && before + n > self.limit {
                let _ = self.over.send(());
            }
            Ok(n)
        }
    }

    #[test]
    fn a_program_that_spams_stdout_is_not_buffered_without_bound() {
        let read = Arc::new(AtomicUsize::new(0));
        // one line in hand plus the reader's buffer; an unbounded channel races far past this
        let limit = 8 * 1024 + 2 * lim::MAX_ANSWER;
        let (over_tx, over) = mpsc::channel();
        let (tx, rx) = mpsc::sync_channel(0);
        let spam = Spam { read: read.clone(), limit, over: over_tx };
        thread::spawn(move || reader(spam, tx));
        assert!(matches!(rx.recv(), Ok(Line::Text(l)) if l == b"{\"id\":0,\"ok\":true}"));
        assert_eq!(over.recv_timeout(Duration::from_millis(500)), Err(RecvTimeoutError::Timeout));
        assert!(read.load(Ordering::SeqCst) <= limit);
    }
}
