//! The forwarder: `127.0.0.1:4000` inside the guest, one upstream connection to the edge per
//! accepted connection, bytes copied both ways. It reads and parses nothing; identity is the
//! transport itself (SPEC §3.2).

use crate::{settings::Transport, sys};
use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    os::unix::net::UnixStream,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

/// Connections open at once through the forwarder (the edge allows 8 per agent; this only bounds
/// our threads).
const MAX_CONNS: usize = 64;

/// Every connection the forwarder has accepted since it started, refused ones included. During an
/// episode the runner is parked on the control channel, so a count that does not move over an
/// episode means its client never reached the edge: no world call and no model call.
static ACCEPTED: AtomicU64 = AtomicU64::new(0);

/// How many connections the forwarder has accepted so far.
pub fn accepted() -> u64 {
    ACCEPTED.load(Ordering::SeqCst)
}

/// The reply when the edge cannot be reached, so the `swarm` tool can tell "world gone" from a
/// refusal.
pub const EDGE_DOWN: &[u8] =
    b"HTTP/1.1 502 Bad Gateway\r\ncontent-type: application/json\r\ncontent-length: 29\r\n\
connection: close\r\n\r\n{\"error\":\"edge unreachable\"}\n";

fn upstream(t: &Transport) -> io::Result<UnixStream> {
    match t {
        Transport::Unix(p) => UnixStream::connect(p),
        // A vsock stream behaves as any stream socket; UnixStream is only the std wrapper for
        // read/write/shutdown.
        Transport::Vsock => {
            sys::vsock_connect(sys::VMADDR_CID_HOST, openswarm_proto::VSOCK_EDGE_PORT)
                .map(UnixStream::from)
        }
    }
}

/// How long the forwarder keeps draining the edge's reply after the client stops sending, once at
/// least one reply byte has been forwarded on the connection, measured from the later of that EOF
/// and the last reply byte. Silence that long ends the connection: the upstream is closed both
/// ways. Before the first reply byte no drain deadline applies: a half-closed client waiting on a
/// parked world wait or a non-streamed completion keeps the upstream open, bounded only by the
/// edge's own request and idle deadlines.
///
/// The bound exists because the vsock transport does not carry a half-close: Firecracker closes
/// the host side only once the guest shuts both directions, so the edge never sees the client's
/// EOF and holds one of the agent's 8 connection slots until its own idle timeout
/// (`openswarm_edge::config::IDLE_TIMEOUT_MS`, 60 s) for a keep-alive client that has gone. The
/// agent client (nanocodex, a reqwest pool) never half-closes, so on vsock the common client EOF
/// is a full close of each pooled connection at episode end; a short bound returns those slots
/// before a short episode or a restart loop meets the edge's 8-connection refusal (429). 5 s is a
/// twelfth of the edge's idle timeout.
///
/// The opposite cost: a half-closed client whose reply goes silent mid-stream for more than 5 s
/// (an SSE stream between tokens) is cut. That is latent: no current client half-closes.
///
/// Limit, to be measured by the Firecracker vsock repeat against the episode-end rate: a
/// keep-alive client that closes after a complete reply holds its edge slot for up to 5 s, because
/// without parsing HTTP the forwarder cannot tell a finished reply from a pause in one. A client
/// that closes before any reply byte holds the slot until the edge's own deadlines.
const DRAIN: Duration = Duration::from_secs(5);

/// Why one direction of a connection stopped copying.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// `from` reached EOF: a half-close or a full close, indistinguishable from the read side.
    Eof,
    /// Reading `from` failed: its peer reset the connection or the socket was shut down.
    ReadFailed,
    /// Writing `to` failed: the peer on that side is gone.
    WriteFailed,
}

/// Copy `from` into `to` until one side stops, calling `progress` after each chunk delivered.
fn relay(mut from: impl Read, mut to: impl Write, progress: impl Fn()) -> End {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return End::Eof,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return End::ReadFailed,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    return End::WriteFailed;
                }
                progress();
            }
        }
    }
}

/// What the reply relay has done, shared with the request relay's drain wait.
#[derive(Default)]
struct Reply {
    /// When the last reply chunk was forwarded; `None` until the first.
    last: Option<Instant>,
    /// The reply relay has stopped.
    done: bool,
}

/// The reply relay's state and the signal for each change to it.
#[derive(Default)]
struct Progress {
    reply: Mutex<Reply>,
    changed: Condvar,
}

impl Progress {
    fn update(&self, f: impl FnOnce(&mut Reply)) {
        f(&mut self.reply.lock().unwrap_or_else(|e| e.into_inner()));
        self.changed.notify_all();
    }

    /// Wait until the reply relay finishes, or `drain` passes with no reply byte forwarded,
    /// counting from `since` or the last forwarded byte, whichever is later. No deadline runs
    /// until a first reply byte has been forwarded. Returns whether the relay finished.
    fn drained(&self, since: Instant, drain: Duration) -> bool {
        let mut r = self.reply.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if r.done {
                return true;
            }
            r = match r.last {
                None => self.changed.wait(r).unwrap_or_else(|e| e.into_inner()),
                Some(last) => {
                    let left = (last.max(since) + drain).saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    // A byte forwarded meanwhile moves `last`; the loop recomputes the deadline.
                    self.changed.wait_timeout(r, left).unwrap_or_else(|e| e.into_inner()).0
                }
            };
        }
    }
}

/// Marks the reply relay done when its thread ends, a panic included, so the drain wait wakes.
struct DoneOnDrop(Arc<Progress>);

impl Drop for DoneOnDrop {
    fn drop(&mut self) {
        self.0.update(|r| r.done = true);
    }
}

/// Forward one client connection. The reply direction never infers completion from the request
/// direction: a client EOF is passed on as `shutdown(Write)` and the reply keeps flowing until the
/// edge ends it, the client is gone, or, once a reply byte has been forwarded, the edge is silent
/// for `drain`.
fn handle(client: TcpStream, t: &Transport, drain: Duration) -> io::Result<()> {
    let up = match upstream(t) {
        Ok(u) => u,
        Err(_) => {
            let mut client = client;
            let _ = client.write_all(EDGE_DOWN);
            return Ok(());
        }
    };
    let (c2, u2) = (client.try_clone()?, up.try_clone()?);
    let progress = Arc::new(Progress::default());
    let done = DoneOnDrop(progress.clone());
    let back = thread::spawn(move || {
        let forwarded = || done.0.update(|r| r.last = Some(Instant::now()));
        match relay(&u2, &c2, forwarded) {
            // The edge ended its side (or the drain deadline shut it): pass the EOF on.
            End::Eof | End::ReadFailed => {
                let _ = c2.shutdown(Shutdown::Write);
            }
            // The client is gone: no reply byte can arrive, so return the edge's slot now and wake
            // the request relay if it is still reading the client.
            End::WriteFailed => {
                let _ = u2.shutdown(Shutdown::Both);
                let _ = c2.shutdown(Shutdown::Both);
            }
        }
    });
    match relay(&client, &up, || {}) {
        // A reset client receives nothing more.
        End::ReadFailed => {
            let _ = up.shutdown(Shutdown::Both);
        }
        // The client stopped sending, or the edge stopped taking bytes: the edge may still owe a
        // reply. Pass the EOF on (a Unix socket carries it; vsock does not, see DRAIN) and drain.
        End::Eof | End::WriteFailed => {
            let _ = up.shutdown(Shutdown::Write);
            let finished = progress.drained(Instant::now(), drain);
            // Whether the reply ended or the deadline passed, nothing more is forwarded. Shutting
            // the read half also wakes a reply relay blocked on a silent edge.
            let _ = up.shutdown(Shutdown::Both);
            if !finished {
                // At the deadline the reply relay may instead be blocked writing to a client that
                // stopped reading; shutting the client wakes that write too.
                let _ = client.shutdown(Shutdown::Both);
            }
        }
    }
    let _ = back.join();
    Ok(())
}

/// One counted open connection; dropping it returns the count.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Bind the forwarder; the accept loop runs on its own thread.
pub fn start(t: Transport) -> io::Result<()> {
    let l = TcpListener::bind(openswarm_proto::GUEST_EDGE_ADDR)?;
    let open = Arc::new(AtomicUsize::new(0));
    thread::Builder::new().name("forward".into()).spawn(move || {
        for c in l.incoming() {
            let Ok(c) = c else { continue };
            ACCEPTED.fetch_add(1, Ordering::SeqCst);
            if open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNS {
                open.fetch_sub(1, Ordering::SeqCst);
                continue; // dropping `c` closes it
            }
            // The slot is returned when the guard drops: after `handle` returns or panics, or
            // with the closure when the thread cannot be spawned.
            let (t, slot) = (t.clone(), Slot(open.clone()));
            let _ = thread::Builder::new().name("conn".into()).spawn(move || {
                let _slot = slot;
                let _ = handle(c, &t, DRAIN);
            });
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixListener, path::PathBuf, sync::mpsc};

    /// The cap on any single wait in these tests: a forwarder that hangs fails instead of
    /// blocking the suite.
    const WAIT: Duration = Duration::from_secs(10);
    /// A drain deadline short enough to wait out in a test.
    const SHORT: Duration = Duration::from_secs(1);

    /// The edge stand-in: a Unix listener at a path owned by this test, removed on drop so a
    /// failed assertion still cleans up.
    struct Edge {
        path: PathBuf,
        listener: UnixListener,
    }

    impl Edge {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("osw-fwd-{}-{name}.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path).unwrap();
            Self { path, listener }
        }

        fn accept(&self) -> UnixStream {
            let (e, _) = self.listener.accept().unwrap();
            e.set_read_timeout(Some(WAIT)).unwrap();
            e.set_write_timeout(Some(WAIT)).unwrap();
            e
        }
    }

    impl Drop for Edge {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// A client connection through `handle` to `edge`, and a receiver that fires when `handle`
    /// returns (which it does only after shutting the upstream both ways).
    fn through(edge: &Edge, drain: Duration) -> (TcpStream, mpsc::Receiver<()>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        c.set_read_timeout(Some(WAIT)).unwrap();
        c.set_write_timeout(Some(WAIT)).unwrap();
        let (srv, _) = l.accept().unwrap();
        let t = Transport::Unix(edge.path.to_str().unwrap().into());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = handle(srv, &t, drain);
            let _ = tx.send(());
        });
        (c, rx)
    }

    /// Wait (bounded) until a write from the edge side fails: the forwarder closed the upstream.
    fn closed(e: &mut UnixStream) -> bool {
        let until = Instant::now() + WAIT;
        while Instant::now() < until {
            if e.write_all(b"late").is_err() {
                return true;
            }
            thread::yield_now();
        }
        false
    }

    fn read_exactly(c: &mut impl Read, n: usize) -> Vec<u8> {
        let mut b = vec![0u8; n];
        c.read_exact(&mut b).unwrap();
        b
    }

    const REQ: &[u8] = b"GET /world/view HTTP/1.1\r\n\r\n";
    const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";

    const FIXED: &[&[u8]] =
        &[b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\n", b"hello", b" ", b"world"];
    const CHUNKED: &[&[u8]] = &[
        b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
        b"5\r\nhello\r\n",
        b"6\r\n world\r\n",
        b"0\r\n\r\n",
    ];
    const SSE: &[&[u8]] = &[
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n",
        b"data: {\"delta\":\"a\"}\n\n",
        b"data: {\"delta\":\"b\"}\n\n",
        b"data: [DONE]\n\n",
    ];

    /// The edge sends `parts[..at]`; the client reads them and half-closes; the edge sees that
    /// EOF (so the forwarder has acted on it) and only then sends the rest and closes. The client
    /// must receive every byte. `at` 0 is before the headers, 1 after them, 2 mid-body.
    fn half_close_at(name: &str, parts: &[&[u8]], at: usize) {
        let edge = Edge::new(name);
        let (mut c, done) = through(&edge, DRAIN);
        let mut e = edge.accept();
        c.write_all(REQ).unwrap();
        assert_eq!(read_exactly(&mut e, REQ.len()), REQ);
        let head: Vec<u8> = parts[..at].concat();
        e.write_all(&head).unwrap();
        assert_eq!(read_exactly(&mut c, head.len()), head);
        c.shutdown(Shutdown::Write).unwrap();
        assert_eq!(e.read(&mut [0u8; 8]).unwrap(), 0, "the edge sees the half-close");
        for p in &parts[at..] {
            e.write_all(p).unwrap();
        }
        drop(e);
        let mut rest = Vec::new();
        c.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, parts[at..].concat(), "{name}: the reply after the half-close");
        done.recv_timeout(WAIT).unwrap();
    }

    #[test]
    fn a_half_close_keeps_a_fixed_length_reply() {
        for at in 0..3 {
            half_close_at(&format!("fixed{at}"), FIXED, at);
        }
    }

    #[test]
    fn a_half_close_keeps_a_chunked_reply() {
        for at in 0..3 {
            half_close_at(&format!("chunked{at}"), CHUNKED, at);
        }
    }

    #[test]
    fn a_half_close_keeps_an_event_stream() {
        for at in 0..3 {
            half_close_at(&format!("sse{at}"), SSE, at);
        }
    }

    /// An event stream that outlasts the drain deadline after a half-close still arrives whole:
    /// each event restarts the deadline. The pauses pace the stream; they synchronise nothing.
    #[test]
    fn a_stream_that_keeps_sending_outlasts_the_drain_deadline() {
        let edge = Edge::new("paced");
        let (mut c, done) = through(&edge, SHORT);
        let mut e = edge.accept();
        c.write_all(REQ).unwrap();
        read_exactly(&mut e, REQ.len());
        c.shutdown(Shutdown::Write).unwrap();
        assert_eq!(e.read(&mut [0u8; 8]).unwrap(), 0);
        let started = Instant::now();
        let mut want = SSE[0].to_vec();
        e.write_all(SSE[0]).unwrap();
        for _ in 0..10 {
            thread::sleep(SHORT / 4);
            e.write_all(SSE[1]).unwrap();
            want.extend_from_slice(SSE[1]);
        }
        e.write_all(SSE[3]).unwrap();
        want.extend_from_slice(SSE[3]);
        assert!(started.elapsed() > SHORT * 2, "the stream outlasted the deadline");
        drop(e);
        let mut got = Vec::new();
        c.read_to_end(&mut got).unwrap();
        assert_eq!(got, want);
        done.recv_timeout(WAIT).unwrap();
    }

    /// A half-close lands while the edge is mid-way through a reply larger than the socket
    /// buffers: the reply arrives whole.
    #[test]
    fn a_half_close_racing_a_reply_write_loses_no_byte() {
        let edge = Edge::new("race");
        let (mut c, done) = through(&edge, DRAIN);
        let mut e = edge.accept();
        c.write_all(REQ).unwrap();
        read_exactly(&mut e, REQ.len());
        let body: Vec<u8> = (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let sent = body.clone();
        let writer = thread::spawn(move || {
            let r = e.write_all(&sent);
            drop(e);
            r
        });
        let first = read_exactly(&mut c, 1);
        c.shutdown(Shutdown::Write).unwrap();
        let mut got = first;
        c.read_to_end(&mut got).unwrap();
        writer.join().unwrap().unwrap();
        assert!(got == body, "{} of {} bytes, or reordered", got.len(), body.len());
        done.recv_timeout(WAIT).unwrap();
    }

    /// After a complete reply the client goes, fully or by a half-close, and the edge (like the
    /// edge behind vsock, which never sees the EOF) keeps its side open and silent. The forwarder
    /// closes the upstream both ways at the drain deadline, returning the edge's slot.
    #[test]
    fn a_client_gone_after_its_reply_closes_the_upstream_within_the_drain_bound() {
        for full in [true, false] {
            let edge = Edge::new(if full { "after-full" } else { "after-half" });
            let (mut c, done) = through(&edge, SHORT);
            let mut e = edge.accept();
            c.write_all(REQ).unwrap();
            read_exactly(&mut e, REQ.len());
            e.write_all(REPLY).unwrap();
            assert_eq!(read_exactly(&mut c, REPLY.len()), REPLY);
            let gone = Instant::now();
            if full {
                drop(c);
            } else {
                c.shutdown(Shutdown::Write).unwrap();
                let mut rest = Vec::new();
                c.read_to_end(&mut rest).unwrap();
                assert!(rest.is_empty());
            }
            done.recv_timeout(WAIT).unwrap();
            let held = gone.elapsed();
            assert!(held >= SHORT, "closed before the drain deadline: {held:?}");
            assert!(closed(&mut e), "the forwarder shut the upstream both ways");
        }
    }

    /// An edge that starts a reply to a half-closed client and then goes silent is cut at the
    /// drain deadline: the client sees EOF after the bytes it was sent, and the upstream is
    /// closed.
    #[test]
    fn a_silent_edge_mid_reply_after_a_half_close_is_cut_at_the_drain_deadline() {
        let edge = Edge::new("silent");
        let (mut c, done) = through(&edge, SHORT);
        let mut e = edge.accept();
        c.write_all(REQ).unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        let mut req = Vec::new();
        e.read_to_end(&mut req).unwrap();
        assert_eq!(req, REQ);
        e.write_all(SSE[0]).unwrap();
        let sent = Instant::now();
        let mut got = Vec::new();
        c.read_to_end(&mut got).unwrap();
        assert_eq!(got, SSE[0]);
        done.recv_timeout(WAIT).unwrap();
        let held = sent.elapsed();
        assert!(held >= SHORT, "cut before the drain deadline: {held:?}");
        assert!(closed(&mut e));
    }

    /// No drain deadline runs before the first reply byte: a half-closed client whose reply
    /// starts well after the drain time (a parked wait) still receives all of it. The pause is
    /// the edge's think time; it synchronises nothing.
    #[test]
    fn a_reply_that_starts_after_the_drain_time_still_reaches_a_half_closed_client() {
        let edge = Edge::new("parked");
        let (mut c, done) = through(&edge, SHORT);
        let mut e = edge.accept();
        c.write_all(REQ).unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        let mut req = Vec::new();
        e.read_to_end(&mut req).unwrap();
        assert_eq!(req, REQ);
        thread::sleep(SHORT * 3);
        assert!(done.try_recv().is_err(), "the forwarder closed before any reply byte");
        e.write_all(REPLY).unwrap();
        drop(e);
        let mut got = Vec::new();
        c.read_to_end(&mut got).unwrap();
        assert_eq!(got, REPLY);
        done.recv_timeout(WAIT).unwrap();
    }

    /// A half-closed client that stops reading mid-reply cannot pin the connection: at the drain
    /// deadline the forwarder shuts the client too, which wakes a reply write blocked on it. On
    /// Linux (the guest) only that shutdown wakes the write; macOS does not wake a blocked send
    /// on shutdown and completes it later by its zero-window probe, so there the test passes
    /// either way.
    #[test]
    fn a_client_that_stops_reading_is_cut_at_the_drain_deadline() {
        let edge = Edge::new("stalled");
        let (mut c, done) = through(&edge, SHORT);
        let mut e = edge.accept();
        c.write_all(REQ).unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        read_exactly(&mut e, REQ.len());
        // Far more than the socket buffers hold; the edge's write fails once the upstream closes.
        let writer = thread::spawn(move || {
            let chunk = vec![7u8; 1024 * 1024];
            for _ in 0..256 {
                if e.write_all(&chunk).is_err() {
                    return true;
                }
            }
            false
        });
        done.recv_timeout(WAIT).unwrap();
        assert!(writer.join().unwrap(), "the forwarder closed the upstream");
        drop(c);
    }

    /// A client that closes fully mid-reply cannot take the rest: the first failed write to it
    /// closes the upstream at once, long before the (production) drain deadline.
    #[test]
    fn a_client_closed_mid_reply_closes_the_upstream_at_once() {
        let edge = Edge::new("mid");
        let (mut c, done) = through(&edge, Duration::from_secs(3600));
        let mut e = edge.accept();
        c.write_all(REQ).unwrap();
        read_exactly(&mut e, REQ.len());
        e.write_all(SSE[0]).unwrap();
        read_exactly(&mut c, SSE[0].len());
        drop(c);
        assert!(closed(&mut e), "the forwarder closed the upstream");
        done.recv_timeout(WAIT).unwrap();
    }

    /// The relay reports which side stopped it, which is all `handle` decides on.
    #[test]
    fn relay_names_the_side_that_stopped() {
        let mut out = Vec::new();
        assert_eq!(relay(REQ, &mut out, || {}), End::Eof);
        assert_eq!(out, REQ);
        struct Refuses;
        impl Write for Refuses {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert_eq!(relay(REQ, Refuses, || {}), End::WriteFailed);
        struct Resets;
        impl Read for Resets {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::ConnectionReset.into())
            }
        }
        assert_eq!(relay(Resets, Vec::new(), || {}), End::ReadFailed);
    }

    #[test]
    fn edge_down_reply_is_well_formed() {
        let s = std::str::from_utf8(EDGE_DOWN).unwrap();
        let (head, body) = s.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 502 "));
        let len: usize =
            head.lines().find_map(|l| l.strip_prefix("content-length: ")).unwrap().parse().unwrap();
        assert_eq!(body.len(), len);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap()["error"],
            "edge unreachable"
        );
    }
}
