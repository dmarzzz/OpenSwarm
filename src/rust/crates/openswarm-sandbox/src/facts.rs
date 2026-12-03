//! Facts from a guest (SPEC §4.2; docs/RUST_GUEST.md §4, §9): bounded JSON lines from the guest's
//! root facts socket or its trusted Docker exec relay, ending at `survivors`.
//!
//! The **owned** reader ([`read_vsock_owned`]) is the native helper's
//! (docs/RUST_LIFECYCLE.md): it checks the VMM's peer uid before the first byte of the `CONNECT`
//! handshake, never reconnects once the handshake succeeded, bounds every read and allocation by
//! [`Limits`], parses each line strictly on its raw bytes, and ends cleanly only on `survivors`;
//! anything else is a [`FactsError`]. Docker's [`read_child`] owns a local CLI process running a
//! fixed root-only relay inside the container. It validates each line and the helper's exit;
//! truncation or shutdown before terminal evidence is an error, with no reconnect. The **legacy**
//! readers ([`read_unix`], [`read_vsock`]) retain the pre-helper behaviour used by `apple`: the
//! guest buffers facts until the host connects and writes each once, so a host that connects
//! early or loses its connection connects again, and a stop ends the stream cleanly.
//!
//! The stream carries no sandbox handle or role: its provider or native helper binds that
//! identity and owns the consumer task.

use std::{
    fmt, io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{anyhow, bail, Result};
use openswarm_proto::{strict, Fact, GuestClock};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::{mpsc, watch},
    task::JoinHandle,
};

/// The longest fact line accepted (a probe's detail is short; a log line is cut by the guest).
pub const MAX_LINE: usize = 64 * 1024;
/// The most facts accepted from one guest (the guest buffers at most 4096 plus its reserved tail).
const MAX_FACTS: usize = 4200;
/// The most facts bytes accepted from one guest by default; the helper passes the recipe's
/// `facts_budget`.
const MAX_BYTES: usize = 16 * 1024 * 1024;
/// The facts protocol version this reader accepts in a `{"k":"facts","v":N}` declaration
/// (RUST_GUEST.md §4).
pub const FACTS_VERSION: u32 = 2;
/// Pause between connection attempts while the guest is not yet listening.
const RETRY: Duration = Duration::from_millis(100);
/// How long Firecracker may take to answer `CONNECT`.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);
/// The longest answer to `CONNECT` accepted (`OK 1073741824\n` is 14 bytes).
const MAX_HANDSHAKE: usize = 32;
/// Facts buffered between the reader task and the consumer.
const CHANNEL: usize = 256;

/// What the owned reader accepts from one guest, from the recipe's declared facts budget and
/// version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The longest line, without its newline.
    pub max_line: usize,
    /// The most lines (facts and the version declaration) before the budget is exceeded.
    pub max_events: usize,
    /// The most bytes read after the handshake, newlines included.
    pub max_bytes: usize,
    /// The version a `{"k":"facts","v":N}` first line must declare.
    pub version: u32,
    /// Whether the first line must be that declaration. Off until the versioned guest (C6) lands:
    /// a guest that declares nothing is read as today's unversioned layout, with the same
    /// kinds.
    pub require_version: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_line: MAX_LINE,
            max_events: MAX_FACTS,
            max_bytes: MAX_BYTES,
            version: FACTS_VERSION,
            require_version: false,
        }
    }
}

/// Why the owned reader ended without `survivors`, or refused a peer, a line or a connection.
#[derive(Debug)]
pub enum FactsError {
    /// The socket exists and refuses or fails in a way that is not "nobody listens yet".
    Connect { path: PathBuf, source: io::Error },
    /// The kernel would not say who is behind the socket.
    PeerCredentials { path: PathBuf, source: io::Error },
    /// The peer is not the VMM; refused before any `CONNECT` byte was written.
    PeerUid { path: PathBuf, expected: u32, actual: u32 },
    /// The VMM answered `CONNECT` with something other than `OK <n>`, or closed mid-answer.
    Handshake { path: PathBuf, port: u32, answer: String },
    /// A read or write failed during the handshake after the VMM had begun to answer.
    HandshakeIo { path: PathBuf, port: u32, source: io::Error },
    /// A read failed after the handshake (a reset mid-stream); nothing is replayed.
    Read { path: PathBuf, events: usize, source: io::Error },
    /// The guest closed after `events` complete lines without `survivors`.
    Eof { path: PathBuf, events: usize },
    /// The guest closed inside a line.
    PartialLine { path: PathBuf, events: usize, bytes: usize },
    /// A line over [`Limits::max_line`].
    LineTooLong { path: PathBuf, events: usize, limit: usize },
    /// More lines or bytes than [`Limits`] allow.
    Budget { path: PathBuf, events: usize, bytes: usize, max_events: usize, max_bytes: usize },
    /// A line refused by the strict parser.
    Line { path: PathBuf, events: usize, head: String, reason: LineError },
    /// The sandbox was stopped before `survivors`: the facts are missing, not complete.
    MissingOnShutdown { path: PathBuf, events: usize },
    /// The consumer closed the stream before it ended.
    Closed,
    /// The reader task panicked or was aborted before it was awaited.
    Producer { source: tokio::task::JoinError },
}

impl fmt::Display for FactsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect { path, source } => write!(f, "facts socket {}: connect: {source}", path.display()),
            Self::PeerCredentials { path, source } => {
                write!(f, "facts socket {}: peer credentials: {source}", path.display())
            }
            Self::PeerUid { path, expected, actual } => write!(
                f,
                "facts socket {}: peer uid {actual} is not the VMM's {expected}: refused before CONNECT",
                path.display()
            ),
            Self::Handshake { path, port, answer } => {
                write!(f, "facts socket {}: CONNECT {port} answered {answer:?}", path.display())
            }
            Self::HandshakeIo { path, port, source } => {
                write!(f, "facts socket {}: CONNECT {port}: {source}", path.display())
            }
            Self::Read { path, events, source } => {
                write!(f, "facts socket {}: read after {events} facts: {source}", path.display())
            }
            Self::Eof { path, events } => {
                write!(f, "facts socket {}: closed after {events} facts without survivors", path.display())
            }
            Self::PartialLine { path, events, bytes } => write!(
                f,
                "facts socket {}: closed inside a line ({bytes} bytes) after {events} facts",
                path.display()
            ),
            Self::LineTooLong { path, events, limit } => {
                write!(f, "facts socket {}: a line over {limit} bytes after {events} facts", path.display())
            }
            Self::Budget { path, events, bytes, max_events, max_bytes } => write!(
                f,
                "facts socket {}: budget exceeded at {events} facts, {bytes} bytes (at most {max_events} facts, \
                 {max_bytes} bytes)",
                path.display()
            ),
            Self::Line { path, events, head, reason } => write!(
                f,
                "facts socket {}: bad fact line {head:?} after {events} facts: {reason}",
                path.display()
            ),
            Self::MissingOnShutdown { path, events } => write!(
                f,
                "facts socket {}: stopped after {events} facts without survivors (missing on shutdown)",
                path.display()
            ),
            Self::Closed => write!(f, "facts: the stream was closed by its consumer"),
            Self::Producer { source } => write!(f, "facts: the reader task did not finish: {source}"),
        }
    }
}

impl std::error::Error for FactsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Connect { source, .. } |
            Self::PeerCredentials { source, .. } |
            Self::HandshakeIo { source, .. } |
            Self::Read { source, .. } => Some(source),
            Self::Line { reason, .. } => Some(reason),
            Self::Producer { source } => Some(source),
            _ => None,
        }
    }
}

/// Why one line was refused.
#[derive(Debug)]
pub enum LineError {
    /// Refused on the raw bytes by proto's scanner ([`strict::check_tagged`]): not an object, not
    /// UTF-8, trailing data, nesting over its depth, a duplicate key, no `k`, an unknown kind,
    /// or a field the kind does not carry (the kinds and their fields are proto's,
    /// [`Fact::fields`]; C6 owns them).
    Strict(strict::Error),
    /// A field of the wrong type, or a required field missing (serde, after the strict check).
    Value(serde_json::Error),
    /// `{"k":"facts",…}` anywhere but first.
    VersionNotFirst,
    /// The first line is not the required version declaration.
    MissingVersion,
    /// A declared version this reader does not accept.
    UnknownVersion { declared: u32, expected: u32 },
}

impl fmt::Display for LineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Strict(e) => write!(f, "{e}"),
            Self::Value(e) => write!(f, "{e}"),
            Self::VersionNotFirst => write!(f, "a facts version declaration after the first line"),
            Self::MissingVersion => write!(f, "the first line is not a facts version declaration"),
            Self::UnknownVersion { declared, expected } => {
                write!(f, "facts version {declared} (this reader accepts {expected})")
            }
        }
    }
}

impl std::error::Error for LineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Strict(e) => Some(e),
            Self::Value(e) => Some(e),
            _ => None,
        }
    }
}

/// A guest's facts, in order. The owned reader ends with `Ok(None)` only after `survivors`; every
/// other end is an error (a [`FactsError`] behind the `anyhow` the trait carries). The legacy
/// readers also end cleanly when the sandbox is stopped.
pub struct FactStream {
    rx: Option<Rx>,
    /// The reader task, for the native paths; awaited by [`FactStream::close`], aborted on drop.
    producer: Option<JoinHandle<()>>,
    /// The stream's own stop, independent of the sandbox's: raised by [`FactStream::close`].
    close: Option<watch::Sender<bool>>,
    /// The stream delivered its end (clean or an error): `next` keeps answering `Ok(None)`.
    ended: bool,
}

/// A fact with the guest's own clocks as the line carried them (SPEC §4.2, G1).
pub type Clocked = (Fact, GuestClock);

/// Where a stream's facts come from: a feeder of plain facts (no line, so no guest clocks), or one
/// of this module's readers, which keep each line's clocks.
enum Rx {
    Plain(mpsc::Receiver<Result<Fact>>),
    Clocked(mpsc::Receiver<Result<Clocked>>),
}

impl FactStream {
    /// A stream fed by someone else's task (the `RemoteProvider` paging FACTS, the `process` shim).
    /// The feeder owns its task; [`FactStream::close`] only drops the receiver. Its facts carry no
    /// guest clocks.
    pub fn from_receiver(rx: mpsc::Receiver<Result<Fact>>) -> FactStream {
        FactStream { rx: Some(Rx::Plain(rx)), producer: None, close: None, ended: false }
    }

    pub(crate) fn new(rx: mpsc::Receiver<Result<Fact>>) -> FactStream {
        Self::from_receiver(rx)
    }

    fn owned(
        rx: mpsc::Receiver<Result<Clocked>>,
        producer: JoinHandle<()>,
        close: watch::Sender<bool>,
    ) -> FactStream {
        FactStream {
            rx: Some(Rx::Clocked(rx)),
            producer: Some(producer),
            close: Some(close),
            ended: false,
        }
    }

    /// The next fact; `Ok(None)` once the stream has ended; an error for a bad line or a bad end
    /// (the stream then ends). After [`FactStream::close`] on a stream that had not ended:
    /// [`FactsError::Closed`].
    pub async fn next(&mut self) -> Result<Option<Fact>> {
        Ok(self.next_clocked().await?.map(|(f, _)| f))
    }

    /// [`FactStream::next`], with the line's guest clocks (empty when the guest sent none or the
    /// feeder has no lines).
    pub async fn next_clocked(&mut self) -> Result<Option<Clocked>> {
        let Some(rx) = self.rx.as_mut() else {
            return if self.ended { Ok(None) } else { Err(FactsError::Closed.into()) };
        };
        if self.ended {
            return Ok(None);
        }
        let got = match rx {
            Rx::Plain(rx) => rx.recv().await.map(|r| r.map(|f| (f, GuestClock::default()))),
            Rx::Clocked(rx) => rx.recv().await,
        };
        match got {
            Some(Ok(f)) => Ok(Some(f)),
            Some(Err(e)) => {
                self.ended = true;
                Err(e)
            }
            None => {
                self.ended = true;
                Ok(None)
            }
        }
    }

    /// Stop reading: raise the stream's own stop, drop the receiver (so a blocked send returns),
    /// and await the reader task. Never detaches the task; an error only when the task panicked
    /// or was aborted.
    pub async fn close(&mut self) -> Result<()> {
        if let Some(close) = self.close.take() {
            close.send_modify(|raised| *raised = true);
        }
        self.rx = None;
        if let Some(producer) = self.producer.take() {
            producer.await.map_err(|source| FactsError::Producer { source })?;
        }
        Ok(())
    }
}

impl Drop for FactStream {
    fn drop(&mut self) {
        // The fallback for a stream dropped without `close`: the task must not outlive its
        // consumer.
        if let Some(producer) = self.producer.take() {
            producer.abort();
        }
    }
}

// ---- strict lines
// --------------------------------------------------------------------------------------------------

/// One fact line, strictly, by proto's raw-byte scanner: [`strict::check_tagged`] with
/// [`Fact::fields`] (the body of [`Fact::parse_strict`], kept here so the refusal stays typed)
/// refuses anything but one object of a known kind with only its fields, no duplicate key as
/// written, no trailing data, nesting bounded; then serde checks the values. `first`: the line may
/// (or, with [`Limits::require_version`], must) be the version declaration `{"k":"facts","v":N}`,
/// which is forwarded like any other fact.
#[cfg(test)]
pub fn parse_fact(
    line: &[u8],
    limits: &Limits,
    first: bool,
) -> std::result::Result<Fact, LineError> {
    parse_fact_clocked(line, limits, first).map(|(f, _)| f)
}

/// One fact line, strictly, as `parse_fact` describes it, with the line's guest clocks (`up`,
/// `guestT`; each optional, a whole number of ms when present). The readers' parser.
pub fn parse_fact_clocked(
    line: &[u8],
    limits: &Limits,
    first: bool,
) -> std::result::Result<Clocked, LineError> {
    strict::check_tagged(line, "k", Fact::fields).map_err(LineError::Strict)?;
    let fact: Fact = serde_json::from_slice(line).map_err(LineError::Value)?;
    let clock: GuestClock = serde_json::from_slice(line).map_err(LineError::Value)?;
    match fact {
        Fact::Facts { .. } if !first => Err(LineError::VersionNotFirst),
        Fact::Facts { v } if v != limits.version => {
            Err(LineError::UnknownVersion { declared: v, expected: limits.version })
        }
        Fact::Facts { .. } => Ok((fact, clock)),
        _ if first && limits.require_version => Err(LineError::MissingVersion),
        _ => Ok((fact, clock)),
    }
}

/// One fact line, strictly, as the legacy readers take it, not the stream's first (so no version
/// declaration).
#[cfg(test)]
pub fn parse_line(line: &[u8]) -> Result<Fact> {
    parse_line_clocked(line, false).map(|(f, _)| f)
}

/// One fact line, strictly, as the legacy readers take it, with the line's guest clocks. `first`:
/// the line is the first of the whole stream, the only place a `{"k":"facts","v":N}` version
/// declaration may stand (not required: an unversioned guest is read as before).
pub fn parse_line_clocked(line: &[u8], first: bool) -> Result<Clocked> {
    parse_fact_clocked(line, &Limits::default(), first)
        .map_err(|reason| anyhow!("bad fact line {:?}: {reason}", head(line)))
}

/// The start of a line, for an error.
fn head(line: &[u8]) -> String {
    String::from_utf8_lossy(&line[..line.len().min(120)]).into_owned()
}

// ---- the owned reader
// ----------------------------------------------------------------------------------------------

/// Read facts over a Firecracker vsock for the helper: connect to the VM's vsock socket on the
/// host, refuse any peer but `expected_vmm_uid` before writing a byte, ask for the guest's `port`
/// (`CONNECT <port>\n`, answered `OK <host port>\n`), then read strictly until `survivors`. Until
/// the guest listens, Firecracker closes the connection without an answer, which is retried
/// (bounded by `stop`); after the answer nothing is retried. `stop` before `survivors` ends the
/// stream with [`FactsError::MissingOnShutdown`]. Default [`Limits`].
pub fn read_vsock_owned(
    path: PathBuf,
    port: u32,
    expected_vmm_uid: u32,
    stop: watch::Receiver<bool>,
) -> FactStream {
    read_vsock_owned_with(path, port, expected_vmm_uid, Limits::default(), stop)
}

/// [`read_vsock_owned`] with the recipe's declared budget and version.
pub fn read_vsock_owned_with(
    path: PathBuf,
    port: u32,
    expected_vmm_uid: u32,
    limits: Limits,
    stop: watch::Receiver<bool>,
) -> FactStream {
    let (tx, rx) = mpsc::channel(CHANNEL);
    let (close_tx, close_rx) = watch::channel(false);
    let producer = tokio::spawn(async move {
        let mut signals = Signals { stop, close: close_rx };
        let reader = Owned { path, port, uid: expected_vmm_uid, limits };
        if let Err(e) = reader.run(&tx, &mut signals).await &&
            let Err(_unread) = tx.send(Err(e.into())).await
        {
            // The consumer closed the stream first: there is nobody to tell.
        }
    });
    FactStream::owned(rx, producer, close_tx)
}

/// The two ways a reader is told to stop: the sandbox's stop, and the stream's own close.
struct Signals {
    stop: watch::Receiver<bool>,
    close: watch::Receiver<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Stop,
    Close,
}

impl Signals {
    /// Resolves once either flag is raised or its sender is gone (an owner that vanished counts as
    /// a signal).
    async fn wait(&mut self) -> Signal {
        tokio::select! {
            _ = raised(&mut self.stop) => Signal::Stop,
            _ = raised(&mut self.close) => Signal::Close,
        }
    }

    fn any(&self) -> Option<Signal> {
        if *self.stop.borrow() || self.stop.has_changed().is_err() {
            Some(Signal::Stop)
        } else if *self.close.borrow() || self.close.has_changed().is_err() {
            Some(Signal::Close)
        } else {
            None
        }
    }
}

async fn raised(rx: &mut watch::Receiver<bool>) {
    match rx.wait_for(|v| *v).await {
        Ok(_raised) => {}
        Err(_sender_gone) => {}
    }
}

struct Owned {
    path: PathBuf,
    port: u32,
    uid: u32,
    limits: Limits,
}

impl Owned {
    async fn run(
        &self,
        tx: &mpsc::Sender<Result<Clocked>>,
        signals: &mut Signals,
    ) -> std::result::Result<(), FactsError> {
        let stream = self.connect(signals).await?;
        self.pump(stream, tx, signals).await
    }

    fn interrupted(&self, signal: Signal, events: usize) -> FactsError {
        match signal {
            Signal::Stop => FactsError::MissingOnShutdown { path: self.path.clone(), events },
            Signal::Close => FactsError::Closed,
        }
    }

    /// Connect and complete the handshake, retrying only while the guest does not listen yet.
    async fn connect(&self, signals: &mut Signals) -> std::result::Result<UnixStream, FactsError> {
        loop {
            if let Some(signal) = signals.any() {
                return Err(self.interrupted(signal, 0));
            }
            let attempt = tokio::select! {
                attempt = self.attempt() => attempt?,
                signal = signals.wait() => return Err(self.interrupted(signal, 0)),
            };
            if let Some(stream) = attempt {
                return Ok(stream);
            }
            tokio::select! {
                _ = tokio::time::sleep(RETRY) => {}
                signal = signals.wait() => return Err(self.interrupted(signal, 0)),
            }
        }
    }

    /// One connection attempt: `Ok(None)` when nobody listens yet (no socket, refused, or closed
    /// before any answer byte), `Ok(Some)` after `OK <n>`.
    async fn attempt(&self) -> std::result::Result<Option<UnixStream>, FactsError> {
        let path = &self.path;
        let mut s = match UnixStream::connect(path).await {
            Ok(s) => s,
            Err(e) if not_yet(&e) => return Ok(None),
            Err(source) => return Err(FactsError::Connect { path: path.clone(), source }),
        };
        let peer = s
            .peer_cred()
            .map_err(|source| FactsError::PeerCredentials { path: path.clone(), source })?;
        if peer.uid() != self.uid {
            return Err(FactsError::PeerUid {
                path: path.clone(),
                expected: self.uid,
                actual: peer.uid(),
            });
        }
        // Only now the first byte.
        let port = self.port;
        if let Err(e) = s.write_all(format!("CONNECT {port}\n").as_bytes()).await {
            return if not_yet(&e) || e.kind() == io::ErrorKind::BrokenPipe {
                Ok(None)
            } else {
                Err(FactsError::HandshakeIo { path: path.clone(), port, source: e })
            };
        }
        let mut answer = Vec::with_capacity(MAX_HANDSHAKE + 1);
        let complete =
            match tokio::time::timeout(HANDSHAKE_LIMIT, read_answer(&mut s, &mut answer)).await {
                Ok(Ok(complete)) => complete,
                Ok(Err(e)) if answer.is_empty() && not_yet(&e) => return Ok(None),
                Ok(Err(source)) => {
                    return Err(FactsError::HandshakeIo { path: path.clone(), port, source })
                }
                // A silent VMM is a guest that does not listen yet; a VMM that stopped mid-answer
                // is broken.
                Err(_elapsed) if answer.is_empty() => return Ok(None),
                Err(_elapsed) => return Err(self.handshake(&answer)),
            };
        if !complete && answer.is_empty() {
            return Ok(None);
        }
        let ok = complete &&
            answer
                .strip_prefix(b"OK ")
                .is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit));
        if !ok {
            return Err(self.handshake(&answer));
        }
        Ok(Some(s))
    }

    fn handshake(&self, answer: &[u8]) -> FactsError {
        FactsError::Handshake {
            path: self.path.clone(),
            port: self.port,
            answer: String::from_utf8_lossy(answer).into_owned(),
        }
    }

    /// Copy one connection's facts until `survivors`. Every other end is an error.
    async fn pump(
        &self,
        s: UnixStream,
        tx: &mpsc::Sender<Result<Clocked>>,
        signals: &mut Signals,
    ) -> std::result::Result<(), FactsError> {
        let Limits { max_line, max_events, max_bytes, .. } = self.limits;
        let path = &self.path;
        let budget = |events: usize, bytes: usize| FactsError::Budget {
            path: path.clone(),
            events,
            bytes,
            max_events,
            max_bytes,
        };
        let mut r = BufReader::new(s);
        let mut line = Vec::with_capacity(256);
        let mut events = 0usize;
        let mut bytes = 0usize;
        loop {
            // Bound the read before it happens: one byte past whichever limit is nearer tells which
            // one hit.
            let remaining = max_bytes.saturating_sub(bytes);
            if events >= max_events || remaining == 0 {
                return Err(budget(events, bytes));
            }
            let cap = (max_line + 1).min(remaining + 1);
            line.clear();
            let mut bounded = (&mut r).take(cap as u64);
            let read = bounded.read_until(b'\n', &mut line);
            let n = tokio::select! {
                n = read => n,
                signal = signals.wait() => return Err(self.interrupted(signal, events)),
            };
            let n = n.map_err(|source| FactsError::Read { path: path.clone(), events, source })?;
            if n == 0 {
                return Err(FactsError::Eof { path: path.clone(), events });
            }
            bytes += n;
            if line.last() != Some(&b'\n') {
                if line.len() > max_line {
                    return Err(FactsError::LineTooLong {
                        path: path.clone(),
                        events,
                        limit: max_line,
                    });
                }
                if bytes > max_bytes {
                    return Err(budget(events, bytes));
                }
                return Err(FactsError::PartialLine {
                    path: path.clone(),
                    events,
                    bytes: line.len(),
                });
            }
            if bytes > max_bytes {
                return Err(budget(events, bytes));
            }
            let body = &line[..line.len() - 1];
            let fact = parse_fact_clocked(body, &self.limits, events == 0).map_err(|reason| {
                FactsError::Line { path: path.clone(), events, head: head(body), reason }
            })?;
            events += 1;
            let last = matches!(fact.0, Fact::Survivors { .. });
            tokio::select! {
                sent = tx.send(Ok(fact)) => if sent.is_err() { return Err(FactsError::Closed) },
                signal = signals.wait() => return Err(self.interrupted(signal, events)),
            }
            if last {
                // Hang up: init's drain returns before `linger_s` (RUST_GUEST.md §9).
                return Ok(());
            }
        }
    }
}

/// Firecracker's answer line, one byte at a time (whatever follows the newline is already the
/// guest's). `Ok(true)` at the newline (or one byte over [`MAX_HANDSHAKE`], which the caller
/// refuses), `Ok(false)` when the VMM closed.
async fn read_answer(s: &mut UnixStream, answer: &mut Vec<u8>) -> io::Result<bool> {
    let mut b = [0u8; 1];
    loop {
        match s.read(&mut b).await {
            Ok(0) => return Ok(false),
            Ok(_) if b[0] == b'\n' => return Ok(true),
            Ok(_) => {
                answer.push(b[0]);
                if answer.len() > MAX_HANDSHAKE {
                    return Ok(true);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

// ---- the legacy readers
// --------------------------------------------------------------------------------------------

/// Read the fixed Docker root helper's stdout. The pinned daemon/container select its identity;
/// agent stdout never enters this channel. Unlike the reconnecting Unix reader, a truncated exec
/// stream is fatal. Closing the stream kills and reaps the owned local Docker CLI process.
pub(crate) fn read_child(
    mut child: tokio::process::Child,
    stop: watch::Receiver<bool>,
) -> Result<FactStream> {
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("Docker facts helper has no stdout"))?;
    let (tx, rx) = mpsc::channel(CHANNEL);
    let (close_tx, close_rx) = watch::channel(false);
    let producer = tokio::spawn(async move {
        let mut signals = Signals { stop, close: close_rx };
        let mut reader = BufReader::new(stdout);
        let read = async {
            let mut bytes = 0usize;
            for count in 0..MAX_FACTS {
                let mut line = Vec::new();
                let n =
                    (&mut reader).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line).await?;
                bytes += n;
                if n == 0 {
                    bail!("Docker facts helper ended before survivors");
                }
                if n > MAX_LINE + 1 || bytes > MAX_BYTES || line.last() != Some(&b'\n') {
                    bail!("Docker facts helper exceeded its bounds or ended inside a record");
                }
                let fact = parse_line_clocked(&line[..n - 1], count == 0)?;
                if count == 0 && !matches!(fact.0, Fact::Facts { v: FACTS_VERSION }) {
                    bail!("Docker facts helper omitted its version declaration");
                }
                let last = matches!(fact.0, Fact::Survivors { .. });
                if last {
                    let status =
                        tokio::time::timeout(Duration::from_secs(5), child.wait()).await.map_err(
                            |_| anyhow!("Docker facts helper did not exit after survivors"),
                        )??;
                    if !status.success() {
                        bail!("Docker facts helper failed ({status})");
                    }
                    // Publish the terminal proof only after the relay exits. Otherwise the
                    // controller can begin teardown and cancel this still-pending wait.
                    tx.send(Ok(fact)).await.map_err(|_| anyhow!("Docker facts consumer closed"))?;
                    return Ok(());
                }
                tx.send(Ok(fact)).await.map_err(|_| anyhow!("Docker facts consumer closed"))?;
            }
            bail!("Docker facts helper exceeded its event budget");
        };
        let result: Result<()> = tokio::select! {
            result = read => result,
            _ = signals.wait() => Err(anyhow!("Docker facts stream closed before its terminal proof")),
        };
        // start_kill is harmless after wait reaped the child. Never leave a live exec client
        // detached after parser refusal, shutdown or a closed consumer.
        let _ = child.start_kill();
        let reap = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        let result = result.and_then(|()| match reap {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(anyhow!("Docker facts helper reap: {e}")),
            Err(_) => Err(anyhow!("Docker facts helper reap timed out")),
        });
        if let Err(error) = result {
            let _ = tx.send(Err(error)).await;
        }
    });
    Ok(FactStream::owned(rx, producer, close_tx))
}

/// Read facts from the host end of a guest's facts socket until `survivors` or `stop` turns true
/// (legacy semantics: reconnects, a stop ends cleanly).
pub fn read_unix(path: PathBuf, stop: watch::Receiver<bool>) -> FactStream {
    read_with(path, None, stop)
}

/// Read facts over a Firecracker vsock with the legacy semantics of [`read_unix`]: no peer check,
/// reconnects until `survivors`, a stop ends cleanly. [`read_vsock_owned`] is the helper's reader.
#[allow(
    dead_code,
    reason = "retained for compatibility at the helper owner's request; firecracker moved to read_vsock_owned"
)]
pub fn read_vsock(uds: PathBuf, port: u32, stop: watch::Receiver<bool>) -> FactStream {
    read_with(uds, Some(port), stop)
}

fn read_with(path: PathBuf, vsock_port: Option<u32>, stop: watch::Receiver<bool>) -> FactStream {
    let (tx, rx) = mpsc::channel(CHANNEL);
    let (close_tx, close_rx) = watch::channel(false);
    let producer = tokio::spawn(async move {
        let mut signals = Signals { stop, close: close_rx };
        let mut count = 0usize;
        loop {
            if signals.any().is_some() {
                return;
            }
            let conn = match UnixStream::connect(&path).await {
                Ok(s) => match vsock_port {
                    // A VMM that never answers is treated as a guest not listening yet.
                    Some(port) => tokio::time::timeout(HANDSHAKE_LIMIT, vsock_connect(s, port))
                        .await
                        .unwrap_or(Ok(None)),
                    None => Ok(Some(s)),
                },
                Err(e) => Err(e),
            };
            let failed = match conn {
                Ok(None) => None,
                Ok(Some(s)) => match pump(s, &tx, &mut count, &mut signals).await {
                    Ok(true) => return,
                    Ok(false) => None,
                    Err(e) => Some(e),
                },
                Err(e) if not_yet(&e) => None,
                Err(e) => Some(anyhow!("facts socket {}: {e}", path.display())),
            };
            if let Some(e) = failed {
                if let Err(_unread) = tx.send(Err(e)).await {
                    // The consumer closed the stream first.
                }
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(RETRY) => {}
                _ = signals.wait() => {}
            }
        }
    });
    FactStream::owned(rx, producer, close_tx)
}

/// Firecracker's host-initiated vsock handshake. `Ok(None)` when the guest does not listen yet (the
/// connection closes without an answer); an error for an answer that is not `OK <n>`.
async fn vsock_connect(mut s: UnixStream, port: u32) -> io::Result<Option<UnixStream>> {
    s.write_all(format!("CONNECT {port}\n").as_bytes()).await?;
    let mut line = Vec::with_capacity(MAX_HANDSHAKE + 1);
    let complete = match read_answer(&mut s, &mut line).await {
        Ok(complete) => complete,
        Err(e) if not_yet(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    if !complete {
        return Ok(None);
    }
    if line.len() > MAX_HANDSHAKE {
        return Err(io::Error::other("vsock: an answer to CONNECT over 32 bytes"));
    }
    let ok = line
        .strip_prefix(b"OK ")
        .is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit));
    if !ok {
        let head = String::from_utf8_lossy(&line).into_owned();
        return Err(io::Error::other(format!("vsock: CONNECT {port} answered {head:?}")));
    }
    Ok(Some(s))
}

/// The socket is not there yet, or nobody listens behind it yet.
fn not_yet(e: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(e.kind(), NotFound | ConnectionRefused | ConnectionReset | ConnectionAborted)
}

/// Copy one connection's facts (legacy). `Ok(true)` once `survivors` came (the last fact) or a
/// signal was raised.
async fn pump(
    s: UnixStream,
    tx: &mpsc::Sender<Result<Clocked>>,
    count: &mut usize,
    signals: &mut Signals,
) -> Result<bool> {
    let mut r = BufReader::new(s);
    let mut line = Vec::with_capacity(256);
    loop {
        line.clear();
        let mut bounded = (&mut r).take(MAX_LINE as u64 + 1);
        let read = bounded.read_until(b'\n', &mut line);
        let n = tokio::select! {
            n = read => n,
            _ = signals.wait() => return Ok(true),
        };
        let n = match n {
            Ok(n) => n,
            Err(e) if not_yet(&e) => return Ok(false),
            Err(e) => bail!("facts: read: {e}"),
        };
        if n == 0 {
            return Ok(false);
        }
        if line.last() != Some(&b'\n') {
            if line.len() > MAX_LINE {
                bail!("facts: a line over {MAX_LINE} bytes");
            }
            return Ok(false); // the connection ended mid-line: that partial line is dropped
        }
        // the guest writes each fact once, so the stream's first line is the first across
        // reconnects
        let fact = parse_line_clocked(&line[..line.len() - 1], *count == 0)?;
        *count += 1;
        if *count > MAX_FACTS {
            bail!("facts: more than {MAX_FACTS} facts");
        }
        let last = matches!(fact.0, Fact::Survivors { .. });
        if tx.send(Ok(fact)).await.is_err() || last {
            return Ok(true);
        }
    }
}

/// The facts directory a provider hands to a runtime: the parent of `facts.sock`, which must be its
/// only purpose.
pub fn facts_dir(facts: &Path) -> Result<&Path> {
    if facts.file_name().and_then(|n| n.to_str()) != Some("facts.sock") || !facts.is_absolute() {
        bail!("facts path {} must be an absolute <dir>/facts.sock", facts.display());
    }
    // macOS and Linux limit a unix socket path to 104 / 108 bytes.
    if facts.as_os_str().len() > 100 {
        bail!("facts path {} is longer than 100 bytes (unix socket limit)", facts.display());
    }
    facts.parent().ok_or_else(|| anyhow!("facts path {} has no directory", facts.display()))
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use tokio::net::{UnixListener, UnixStream};

    use super::*;

    const WITHIN: Duration = Duration::from_secs(10);

    fn helper(lines: &[&str]) -> tokio::process::Child {
        tokio::process::Command::new("/bin/sh")
            .args(["-c", "printf '%s\\n' \"$@\"", "facts-fixture"])
            .args(lines)
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    #[tokio::test]
    async fn docker_helper_requires_header_terminal_and_preserves_clocks() {
        let (_stop, rx) = watch::channel(false);
        let mut stream = read_child(
            helper(&[r#"{"k":"facts","v":2}"#, r#"{"k":"survivors","n":0,"up":17,"guestT":23}"#]),
            rx,
        )
        .unwrap();
        assert!(matches!(within(stream.next()).await.unwrap(), Some(Fact::Facts { v: 2 })));
        let (fact, clock) = within(stream.next_clocked()).await.unwrap().unwrap();
        assert_eq!(fact, Fact::Survivors { n: 0 });
        assert_eq!(clock.up, Some(17));
        assert_eq!(clock.guest_t, Some(23));
        assert!(within(stream.next()).await.unwrap().is_none());
        within(stream.close()).await.unwrap();

        let (_stop, rx) = watch::channel(false);
        let mut stream = read_child(helper(&[r#"{"k":"survivors","n":0}"#]), rx).unwrap();
        assert_eq!(
            within(stream.next()).await.unwrap_err().to_string(),
            "Docker facts helper omitted its version declaration"
        );
        within(stream.close()).await.unwrap();

        let (_stop, rx) = watch::channel(false);
        let mut stream = read_child(helper(&[r#"{"k":"facts","v":2}"#]), rx).unwrap();
        assert!(within(stream.next()).await.unwrap().is_some());
        assert_eq!(
            within(stream.next()).await.unwrap_err().to_string(),
            "Docker facts helper ended before survivors"
        );
        within(stream.close()).await.unwrap();
    }

    #[tokio::test]
    async fn docker_helper_refuses_oversized_line_and_reaps_on_close() {
        let (_stop, rx) = watch::channel(false);
        let long = "x".repeat(MAX_LINE + 1);
        let mut stream = read_child(helper(&[&long]), rx).unwrap();
        assert!(within(stream.next())
            .await
            .unwrap_err()
            .to_string()
            .contains("exceeded its bounds"));
        within(stream.close()).await.unwrap();

        let child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let (_stop, rx) = watch::channel(false);
        let mut stream = read_child(child, rx).unwrap();
        within(stream.close()).await.unwrap();
        let exists = std::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!exists, "owned facts helper still exists after close");
    }

    #[tokio::test]
    async fn docker_helper_withholds_terminal_proof_until_successful_exit() {
        for (script, failed) in
            [("printf '%s\\n' \"$@\"; exit 7", true), ("printf '%s\\n' \"$@\"; sleep 0.2", false)]
        {
            let child = tokio::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    script,
                    "facts-fixture",
                    r#"{"k":"facts","v":2}"#,
                    r#"{"k":"survivors","n":0}"#,
                ])
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let (_stop, rx) = watch::channel(false);
            let mut stream = read_child(child, rx).unwrap();
            assert!(matches!(within(stream.next()).await.unwrap(), Some(Fact::Facts { .. })));
            if failed {
                assert!(within(stream.next())
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("helper failed"));
            } else {
                assert!(tokio::time::timeout(Duration::from_millis(20), stream.next())
                    .await
                    .is_err());
                assert_eq!(within(stream.next()).await.unwrap(), Some(Fact::Survivors { n: 0 }));
                assert!(within(stream.next()).await.unwrap().is_none());
            }
            within(stream.close()).await.unwrap();
        }
    }

    /// Every wait in these tests has a deadline.
    async fn within<T>(f: impl Future<Output = T>) -> T {
        tokio::time::timeout(WITHIN, f).await.expect("within 10 s")
    }

    /// A short, owned socket directory (unix socket paths are limited to ~100 bytes).
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let dir = std::env::temp_dir().join(format!("osf-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }

        fn sock(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn typed(e: anyhow::Error) -> FactsError {
        e.downcast::<FactsError>().expect("a FactsError")
    }

    fn strict(line: &str) -> std::result::Result<Fact, LineError> {
        parse_fact(line.as_bytes(), &Limits::default(), false)
    }

    #[test]
    fn lines_are_strict() {
        use strict::Error as S;
        assert_eq!(strict(r#"{"k":"survivors","n":0}"#).unwrap(), Fact::Survivors { n: 0 });
        assert_eq!(strict(r#"{"k":"ready"}"#).unwrap(), Fact::Ready);
        assert_eq!(
            strict(r#"{"k":"probe","name":"a","ok":true}"#).unwrap(),
            Fact::Probe { name: "a".into(), ok: true, detail: String::new() }
        );
        assert_eq!(
            strict(r#"{"k":"launches","digest":"x"}"#).unwrap(),
            Fact::Launches { digest: "x".into() }
        );
        assert_eq!(
            strict(r#"{"k":"runner","n":1,"why":"closed","moves":3}"#).unwrap(),
            Fact::Runner { n: 1, why: "closed".into(), moves: 3 }
        );
        // An optional field may be null (proto's allowlist knows it); a foreign field never passes.
        let episode = concat!(
            r#"{"k":"episode","n":1,"launch":"scripted","state":"exited","exit_code":null,"ms":1,"#,
            r#""stdout_bytes":0,"stderr_bytes":0,"truncated":false,"peak_mem_bytes":0,"oom_kills":0,"#,
            r#""pids_max_events":0,"cpu_usec":0,"escaped":0,"cgroup_empty":true,"agent_procs":0}"#
        );
        assert!(matches!(strict(episode), Ok(Fact::Episode { n: 1, exit_code: None, .. })));
        assert!(
            matches!(strict(r#"{"k":"hello"}"#), Err(LineError::Strict(S::Unknown(k))) if k == "hello")
        );
        // New registered kinds do not make arbitrary discriminator names valid.
        assert!(
            matches!(strict(r#"{"k":"unregistered","n":1}"#), Err(LineError::Strict(S::Unknown(k))) if k == "unregistered")
        );
        assert!(
            matches!(strict(r#"{"k":"ready","k":"done"}"#), Err(LineError::Strict(S::Duplicate(k))) if k == "k")
        );
        assert!(matches!(
            strict(r#"{"k":"survivors","n":0,"n":1}"#),
            Err(LineError::Strict(S::Duplicate(k))) if k == "n"
        ));
        assert!(
            matches!(strict(r#"{"k":"ready","x":1}"#), Err(LineError::Strict(S::Unknown(k))) if k == "x")
        );
        assert!(matches!(
            strict(r#"{"k":"survivors","n":0,"m":1}"#),
            Err(LineError::Strict(S::Unknown(k))) if k == "m"
        ));
        assert!(matches!(
            strict(r#"["survivors",{"n":0}]"#),
            Err(LineError::Strict(S::NotAnObject))
        ));
        assert!(matches!(strict(r#""ready""#), Err(LineError::Strict(S::NotAnObject))));
        assert!(matches!(strict(r#"{"k":"ready"} x"#), Err(LineError::Strict(S::Trailing(_)))));
        assert!(matches!(strict(r#"{"k":"ready""#), Err(LineError::Strict(S::Syntax(..)))));
        assert!(matches!(strict(""), Err(LineError::Strict(S::NotAnObject))));
        assert!(matches!(strict(r#"{"k":"survivors","n":"0"}"#), Err(LineError::Value(_))));
        assert!(matches!(strict(r#"{"k":"survivors","n":-1}"#), Err(LineError::Value(_))));
        assert!(matches!(strict(r#"{"k":"survivors"}"#), Err(LineError::Value(_))));
        assert!(matches!(strict(r#"{"n":0}"#), Err(LineError::Strict(S::Missing("k")))));
        assert!(matches!(strict(r#"{"k":1}"#), Err(LineError::Strict(S::Missing("k")))));
        assert!(matches!(
            strict(r#"{"k":"log","line":[[[[[[[[[[1]]]]]]]]]]}"#),
            Err(LineError::Strict(S::TooDeep))
        ));
        assert!(matches!(strict(r#"{"k":"log","line":[[[1]]]}"#), Err(LineError::Value(_))));
    }

    #[test]
    fn version_declarations() {
        use strict::Error as S;
        let limits = Limits::default();
        let first = |l: &str| parse_fact(l.as_bytes(), &limits, true);
        assert_eq!(first(r#"{"k":"facts","v":2}"#).unwrap(), Fact::Facts { v: 2 });
        assert!(matches!(
            first(r#"{"k":"facts","v":3}"#),
            Err(LineError::UnknownVersion { declared: 3, expected: 2 })
        ));
        assert!(matches!(first(r#"{"k":"facts","v":"2"}"#), Err(LineError::Value(_))));
        assert!(matches!(first(r#"{"k":"facts"}"#), Err(LineError::Value(_))));
        assert!(matches!(
            first(r#"{"k":"facts","v":2,"x":1}"#),
            Err(LineError::Strict(S::Unknown(k))) if k == "x"
        ));
        assert!(matches!(
            first(r#"{"k":"facts","v":2,"v":2}"#),
            Err(LineError::Strict(S::Duplicate(k))) if k == "v"
        ));
        assert!(matches!(strict(r#"{"k":"facts","v":2}"#), Err(LineError::VersionNotFirst)));
        assert_eq!(first(r#"{"k":"ready"}"#).unwrap(), Fact::Ready);
        let required = Limits { require_version: true, ..limits };
        assert!(matches!(
            parse_fact(br#"{"k":"ready"}"#, &required, true),
            Err(LineError::MissingVersion)
        ));
        assert_eq!(
            parse_fact(br#"{"k":"facts","v":2}"#, &required, true).unwrap(),
            Fact::Facts { v: 2 }
        );
        assert_eq!(parse_fact(br#"{"k":"ready"}"#, &required, false).unwrap(), Fact::Ready);
    }

    #[test]
    fn legacy_parse_line_messages() {
        assert_eq!(parse_line(br#"{"k":"survivors","n":0}"#).unwrap(), Fact::Survivors { n: 0 });
        let e = parse_line(br#"{"k":"hello"}"#).unwrap_err().to_string();
        assert_eq!(e, "bad fact line \"{\\\"k\\\":\\\"hello\\\"}\": unknown field \"hello\"");
        let e = parse_line(br#"{"k":"ready","k":"ready"}"#).unwrap_err().to_string();
        assert!(e.ends_with("duplicate field \"k\""), "{e}");
        // the version declaration: accepted first, refused anywhere else
        let header = br#"{"k":"facts","v":2,"up":5,"guestT":6}"#;
        let (f, c) = parse_line_clocked(header, true).unwrap();
        assert_eq!((f, c.up), (Fact::Facts { v: 2 }, Some(5)));
        let e = parse_line_clocked(header, false).unwrap_err().to_string();
        assert!(e.ends_with("a facts version declaration after the first line"), "{e}");
        assert!(parse_line_clocked(br#"{"k":"facts","v":3}"#, true).is_err());
        // an unversioned guest still reads from its first line
        assert_eq!(parse_line_clocked(br#"{"k":"ready"}"#, true).unwrap().0, Fact::Ready);
    }

    #[tokio::test]
    async fn legacy_takes_the_version_header_first_across_reconnects_only() {
        let dir = Dir::new("legacy-header");
        let path = dir.sock("facts.sock");
        let (_stop_tx, stop) = watch::channel(false);
        let mut facts = read_unix(path.clone(), stop.clone());
        let l = UnixListener::bind(&path).unwrap();
        // the header and one fact, then the connection is lost; the rest on a second connection
        let (mut c, _) = within(l.accept()).await.unwrap();
        c.write_all(b"{\"k\":\"facts\",\"v\":2}\n{\"k\":\"ready\"}\n").await.unwrap();
        drop(c);
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Facts { v: 2 }));
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        let (mut c, _) = within(l.accept()).await.unwrap();
        c.write_all(b"{\"k\":\"survivors\",\"n\":0}\n").await.unwrap();
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Survivors { n: 0 }));
        assert_eq!(within(facts.next()).await.unwrap(), None);
        within(facts.close()).await.unwrap();

        // a header on a reconnect (not the stream's first line) is refused
        let mut facts = read_unix(path.clone(), stop);
        let (mut c, _) = within(l.accept()).await.unwrap();
        c.write_all(b"{\"k\":\"ready\"}\n").await.unwrap();
        drop(c);
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        let (mut c, _) = within(l.accept()).await.unwrap();
        let _ = c.write_all(b"{\"k\":\"facts\",\"v\":2}\n").await;
        let e = within(facts.next()).await.unwrap_err().to_string();
        assert!(e.contains("a facts version declaration after the first line"), "{e}");
        within(facts.close()).await.unwrap();
    }

    #[test]
    fn facts_paths() {
        assert!(facts_dir(Path::new("/tmp/x/facts.sock")).is_ok());
        assert!(facts_dir(Path::new("/tmp/x/other.sock")).is_err());
        assert!(facts_dir(Path::new("x/facts.sock")).is_err());
    }

    #[tokio::test]
    async fn legacy_reconnects_until_survivors_and_rejects_long_lines() {
        let dir = Dir::new("legacy-unix");
        let path = dir.sock("facts.sock");
        let (_stop_tx, stop) = watch::channel(false);
        let mut facts = read_unix(path.clone(), stop.clone());
        let l = UnixListener::bind(&path).unwrap();
        // First connection: one fact and a half line, then gone. Second: the rest.
        let (mut c, _) = within(l.accept()).await.unwrap();
        c.write_all(b"{\"k\":\"ready\"}\n{\"k\":\"do").await.unwrap();
        drop(c);
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        let (mut c, _) = within(l.accept()).await.unwrap();
        c.write_all(
            b"{\"k\":\"done\",\"why\":\"runner exited 0\"}\n{\"k\":\"survivors\",\"n\":0}\n",
        )
        .await
        .unwrap();
        assert_eq!(
            within(facts.next()).await.unwrap(),
            Some(Fact::Done { why: "runner exited 0".into() })
        );
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Survivors { n: 0 }));
        assert_eq!(within(facts.next()).await.unwrap(), None);
        within(facts.close()).await.unwrap();

        let mut facts = read_unix(path.clone(), stop);
        let (mut c, _) = within(l.accept()).await.unwrap();
        let long = vec![b'x'; MAX_LINE + 10];
        let _ = c.write_all(&long).await;
        assert_eq!(
            within(facts.next()).await.unwrap_err().to_string(),
            format!("facts: a line over {MAX_LINE} bytes")
        );
        assert_eq!(within(facts.next()).await.unwrap(), None);
        within(facts.close()).await.unwrap();
    }

    #[tokio::test]
    async fn readers_keep_the_guest_clocks() {
        let clocked = br#"{"k":"ready","up":1234,"guestT":1760400000123}"#;
        let (f, c) = parse_fact_clocked(clocked, &Limits::default(), false).unwrap();
        assert_eq!((f, c.up, c.guest_t), (Fact::Ready, Some(1234), Some(1760400000123)));
        // an old guest: no clocks, still read
        let (_, c) = parse_line_clocked(br#"{"k":"ready"}"#, false).unwrap();
        assert_eq!(c, GuestClock::default());
        assert!(parse_line_clocked(br#"{"k":"ready","up":-1}"#, false).is_err());

        let dir = Dir::new("legacy-clocked");
        let path = dir.sock("facts.sock");
        let (_stop_tx, stop) = watch::channel(false);
        let mut facts = read_unix(path.clone(), stop);
        let l = UnixListener::bind(&path).unwrap();
        let (mut c, _) = within(l.accept()).await.unwrap();
        c.write_all(b"{\"k\":\"survivors\",\"n\":0,\"up\":9,\"guestT\":10}\n").await.unwrap();
        let (f, c) = within(facts.next_clocked()).await.unwrap().unwrap();
        assert_eq!((f, c.up, c.guest_t), (Fact::Survivors { n: 0 }, Some(9), Some(10)));
        within(facts.close()).await.unwrap();

        // a plain feeder has no lines, so no clocks
        let (tx, rx) = mpsc::channel(1);
        tx.send(Ok(Fact::Ready)).await.unwrap();
        let mut facts = FactStream::from_receiver(rx);
        assert_eq!(
            within(facts.next_clocked()).await.unwrap(),
            Some((Fact::Ready, GuestClock::default()))
        );
    }

    /// Firecracker's side of a host-initiated vsock connection: read `CONNECT <port>\n`, then
    /// either close (nobody listens in the guest yet) or answer `OK <n>\n` followed by the
    /// guest's bytes. Returns the connection.
    async fn vmm(l: &UnixListener, answer: &[u8]) -> UnixStream {
        let (mut c, _) = within(l.accept()).await.unwrap();
        let mut got = [0u8; 13];
        within(c.read_exact(&mut got)).await.unwrap();
        assert_eq!(&got, b"CONNECT 4001\n");
        let _ = c.write_all(answer).await;
        c
    }

    #[tokio::test]
    async fn legacy_vsock_handshake_then_facts() {
        let dir = Dir::new("legacy-vsock");
        let path = dir.sock("v.sock");
        let l = UnixListener::bind(&path).unwrap();
        let (_stop_tx, stop) = watch::channel(false);
        let mut facts = read_vsock(path.clone(), 4001, stop.clone());
        drop(vmm(&l, b"").await); // not listening yet: closed without an answer, retried
        let _c =
            vmm(&l, b"OK 1073741824\n{\"k\":\"ready\"}\n{\"k\":\"survivors\",\"n\":0}\n").await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Survivors { n: 0 }));
        assert_eq!(within(facts.next()).await.unwrap(), None);

        let mut facts = read_vsock(path.clone(), 4001, stop);
        let _c = vmm(&l, b"NO\n").await;
        assert_eq!(
            within(facts.next()).await.unwrap_err().to_string(),
            format!("facts socket {}: vsock: CONNECT 4001 answered \"NO\"", path.display())
        );
    }

    /// An owned reader against a fake VMM, with the stop sender and the listener.
    struct Rig {
        _dir: Dir,
        path: PathBuf,
        l: UnixListener,
        stop_tx: watch::Sender<bool>,
    }

    impl Rig {
        fn new(name: &str) -> Rig {
            let dir = Dir::new(name);
            let path = dir.sock("v.sock");
            let l = UnixListener::bind(&path).unwrap();
            let (stop_tx, _) = watch::channel(false);
            Rig { _dir: dir, path, l, stop_tx }
        }

        fn reader(&self, uid: u32, limits: Limits) -> FactStream {
            read_vsock_owned_with(self.path.clone(), 4001, uid, limits, self.stop_tx.subscribe())
        }

        fn owned(&self) -> FactStream {
            read_vsock_owned(self.path.clone(), 4001, crate::sys::euid(), self.stop_tx.subscribe())
        }

        /// Answer the handshake and write `facts`; keep the connection open.
        async fn guest(&self, facts: &[u8]) -> UnixStream {
            let mut c = vmm(&self.l, b"OK 1073741824\n").await;
            c.write_all(facts).await.unwrap();
            c
        }
    }

    #[tokio::test]
    async fn owned_refuses_wrong_peer_uid_before_any_connect_byte() {
        let rig = Rig::new("owned-uid");
        let mut facts = rig.reader(crate::sys::euid() + 1, Limits::default());
        let (mut c, _) = within(rig.l.accept()).await.unwrap();
        let mut got = Vec::new();
        // The reader must hang up without writing: zero bytes, then EOF.
        assert_eq!(within(c.read_to_end(&mut got)).await.unwrap(), 0);
        assert!(got.is_empty());
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(
            matches!(e, FactsError::PeerUid { expected, actual, .. } if expected == actual + 1),
            "{e}"
        );
        assert_eq!(within(facts.next()).await.unwrap(), None);
        within(facts.close()).await.unwrap();
    }

    #[tokio::test]
    async fn owned_handshake_facts_survivors_clean_end() {
        let rig = Rig::new("owned-clean");
        let mut facts = rig.owned();
        drop(vmm(&rig.l, b"").await); // not listening yet: retried
        let mut c = rig
            .guest(b"{\"k\":\"ready\"}\n{\"k\":\"done\",\"why\":\"runner exited 0\"}\n{\"k\":\"survivors\",\"n\":0}\n")
            .await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        assert_eq!(
            within(facts.next()).await.unwrap(),
            Some(Fact::Done { why: "runner exited 0".into() })
        );
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Survivors { n: 0 }));
        assert_eq!(within(facts.next()).await.unwrap(), None);
        // The reader hung up after survivors.
        let mut rest = Vec::new();
        assert_eq!(within(c.read_to_end(&mut rest)).await.unwrap(), 0);
        within(facts.close()).await.unwrap();
        assert_eq!(within(facts.next()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn owned_version_declaration_first() {
        let rig = Rig::new("owned-version");
        let limits = Limits { require_version: true, ..Limits::default() };
        let mut facts = rig.reader(crate::sys::euid(), limits);
        let _c = rig.guest(b"{\"k\":\"facts\",\"v\":2}\n{\"k\":\"survivors\",\"n\":0}\n").await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Facts { v: 2 }));
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Survivors { n: 0 }));
        assert_eq!(within(facts.next()).await.unwrap(), None);
        within(facts.close()).await.unwrap();

        let mut facts = rig.reader(crate::sys::euid(), limits);
        let _c = rig.guest(b"{\"k\":\"facts\",\"v\":1}\n").await;
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(
            matches!(
                e,
                FactsError::Line { reason: LineError::UnknownVersion { declared: 1, .. }, .. }
            ),
            "{e}"
        );
        within(facts.close()).await.unwrap();

        let mut facts = rig.reader(crate::sys::euid(), limits);
        let _c = rig.guest(b"{\"k\":\"ready\"}\n").await;
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(matches!(e, FactsError::Line { reason: LineError::MissingVersion, .. }), "{e}");
        within(facts.close()).await.unwrap();
    }

    /// The declaration reaches the consumer unchanged and first: the collector, not the stream,
    /// requires it (and the launches digest) before `ready`/`survivors`.
    #[tokio::test]
    async fn owned_forwards_the_version_declaration_first() {
        let rig = Rig::new("owned-forward");
        let mut facts = rig.owned();
        let _c = rig
            .guest(
                concat!(
                    "{\"k\":\"facts\",\"v\":2}\n{\"k\":\"launches\",\"digest\":\"d\"}\n",
                    "{\"k\":\"ready\"}\n{\"k\":\"survivors\",\"n\":0}\n"
                )
                .as_bytes(),
            )
            .await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Facts { v: 2 }));
        assert_eq!(
            within(facts.next()).await.unwrap(),
            Some(Fact::Launches { digest: "d".into() })
        );
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Survivors { n: 0 }));
        assert_eq!(within(facts.next()).await.unwrap(), None);
        within(facts.close()).await.unwrap();
    }

    #[tokio::test]
    async fn owned_eof_before_survivors_is_an_error() {
        let rig = Rig::new("owned-eof");
        let mut facts = rig.owned();
        let c = rig.guest(b"{\"k\":\"ready\"}\n").await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        drop(c);
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(matches!(e, FactsError::Eof { events: 1, .. }), "{e}");
        assert_eq!(within(facts.next()).await.unwrap(), None);
        // No reconnect: the listener gets nothing more.
        assert!(tokio::time::timeout(Duration::from_millis(300), rig.l.accept()).await.is_err());
        within(facts.close()).await.unwrap();
    }

    #[tokio::test]
    async fn owned_partial_line_is_an_error() {
        let rig = Rig::new("owned-partial");
        let mut facts = rig.owned();
        let c = rig.guest(b"{\"k\":\"ready\"}\n{\"k\":\"do").await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        drop(c);
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(matches!(e, FactsError::PartialLine { events: 1, bytes: 8, .. }), "{e}");
        within(facts.close()).await.unwrap();
    }

    #[tokio::test]
    async fn owned_long_line_is_an_error() {
        let rig = Rig::new("owned-long");
        let mut facts = rig.owned();
        let mut c = vmm(&rig.l, b"OK 1\n").await;
        let long = vec![b'x'; MAX_LINE + 10];
        let _ = c.write_all(&long).await;
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(matches!(e, FactsError::LineTooLong { events: 0, limit: MAX_LINE, .. }), "{e}");
        within(facts.close()).await.unwrap();
    }

    #[tokio::test]
    async fn owned_budget_exceeded_is_an_error() {
        let rig = Rig::new("owned-budget");
        let ready = b"{\"k\":\"ready\"}\n"; // 14 bytes
                                            // Bytes: two lines fit, the third crosses the budget.
        let limits = Limits { max_bytes: 30, ..Limits::default() };
        let mut facts = rig.reader(crate::sys::euid(), limits);
        let _c = rig.guest(&[ready.as_slice(), ready, ready, ready].concat()).await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(matches!(e, FactsError::Budget { events: 2, max_bytes: 30, .. }), "{e}");
        within(facts.close()).await.unwrap();
        // Events: one line is allowed, the second is refused before it is read.
        let limits = Limits { max_events: 1, ..Limits::default() };
        let mut facts = rig.reader(crate::sys::euid(), limits);
        let _c = rig.guest(&[ready.as_slice(), ready].concat()).await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(matches!(e, FactsError::Budget { events: 1, max_events: 1, .. }), "{e}");
        within(facts.close()).await.unwrap();
    }

    #[tokio::test]
    async fn owned_duplicate_and_unknown_fields_are_refused() {
        let rig = Rig::new("owned-fields");
        let mut facts = rig.owned();
        let _c = rig.guest(b"{\"k\":\"ready\",\"k\":\"done\"}\n").await;
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(
            matches!(&e, FactsError::Line { reason: LineError::Strict(strict::Error::Duplicate(k)), .. } if k == "k"),
            "{e}"
        );
        within(facts.close()).await.unwrap();

        let mut facts = rig.owned();
        let _c = rig.guest(b"{\"k\":\"ready\"}\n{\"k\":\"survivors\",\"n\":0,\"uid\":0}\n").await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(
            matches!(&e, FactsError::Line { events: 1, reason: LineError::Strict(strict::Error::Unknown(k)), .. } if k == "uid"),
            "{e}"
        );
        within(facts.close()).await.unwrap();

        let mut facts = rig.owned();
        let _c = rig.guest(b"{\"k\":\"unregistered\",\"n\":1}\n").await;
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(
            matches!(&e, FactsError::Line { reason: LineError::Strict(strict::Error::Unknown(k)), .. } if k == "unregistered"),
            "{e}"
        );
        within(facts.close()).await.unwrap();
    }

    #[tokio::test]
    async fn owned_bad_handshake_is_an_error() {
        let rig = Rig::new("owned-handshake");
        let mut facts = rig.owned();
        let _c = vmm(&rig.l, b"NO\n").await;
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(
            matches!(&e, FactsError::Handshake { port: 4001, answer, .. } if answer == "NO"),
            "{e}"
        );
        within(facts.close()).await.unwrap();
        // Closed mid-answer: bytes arrived, so this is not "not listening yet".
        let mut facts = rig.owned();
        drop(vmm(&rig.l, b"OK 10").await);
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(matches!(&e, FactsError::Handshake { answer, .. } if answer == "OK 10"), "{e}");
        within(facts.close()).await.unwrap();
    }

    #[tokio::test]
    async fn owned_stop_before_survivors_is_missing_on_shutdown() {
        let rig = Rig::new("owned-stop");
        let mut facts = rig.owned();
        let _c = rig.guest(b"{\"k\":\"ready\"}\n").await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        rig.stop_tx.send_modify(|v| *v = true);
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(matches!(e, FactsError::MissingOnShutdown { events: 1, .. }), "{e}");
        within(facts.close()).await.unwrap();

        // Stopped while the VMM is still silent: missing with zero facts, not clean.
        let rig = Rig::new("owned-stop-early");
        let mut facts = rig.owned();
        let (_c, _) = within(rig.l.accept()).await.unwrap();
        rig.stop_tx.send_modify(|v| *v = true);
        let e = typed(within(facts.next()).await.unwrap_err());
        assert!(matches!(e, FactsError::MissingOnShutdown { events: 0, .. }), "{e}");
        within(facts.close()).await.unwrap();
    }

    #[tokio::test]
    async fn close_awaits_the_reader_task() {
        let rig = Rig::new("owned-close");
        let mut facts = rig.owned();
        let mut c = rig.guest(b"{\"k\":\"ready\"}\n").await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        assert!(facts.producer.is_some());
        within(facts.close()).await.unwrap();
        assert!(facts.producer.is_none(), "the task was awaited, not detached");
        // The task hung up when it left.
        let mut rest = Vec::new();
        assert_eq!(within(c.read_to_end(&mut rest)).await.unwrap(), 0);
        let e = typed(facts.next().await.unwrap_err());
        assert!(matches!(e, FactsError::Closed), "{e}");
        // Close is idempotent.
        within(facts.close()).await.unwrap();

        // A stream that is dropped instead aborts its task. Observe a fact first so the
        // handshake was consumed: closing with its bytes unread may reset a Linux socket.
        let mut facts = rig.owned();
        let mut c = rig.guest(b"{\"k\":\"ready\"}\n").await;
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        drop(facts);
        let mut rest = Vec::new();
        assert_eq!(within(c.read_to_end(&mut rest)).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn from_receiver_path() {
        let (tx, rx) = mpsc::channel(4);
        let mut facts = FactStream::from_receiver(rx);
        // Pass-through, the declaration included: the feeder's order is the consumer's.
        tx.send(Ok(Fact::Facts { v: 2 })).await.unwrap();
        tx.send(Ok(Fact::Ready)).await.unwrap();
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Facts { v: 2 }));
        assert_eq!(within(facts.next()).await.unwrap(), Some(Fact::Ready));
        tx.send(Err(anyhow!("remote facts cancelled"))).await.unwrap();
        assert_eq!(within(facts.next()).await.unwrap_err().to_string(), "remote facts cancelled");
        assert_eq!(within(facts.next()).await.unwrap(), None);
        within(facts.close()).await.unwrap();
        assert_eq!(within(facts.next()).await.unwrap(), None);

        let (tx, rx) = mpsc::channel(4);
        let mut facts = FactStream::from_receiver(rx);
        within(facts.close()).await.unwrap();
        assert!(matches!(typed(facts.next().await.unwrap_err()), FactsError::Closed));
        assert!(tx.send(Ok(Fact::Ready)).await.is_err(), "the receiver is gone");

        let (tx, rx) = mpsc::channel(4);
        let mut facts = FactStream::from_receiver(rx);
        drop(tx);
        assert_eq!(within(facts.next()).await.unwrap(), None);
    }
}
