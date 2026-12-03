//! A tiny HTTP/1.1 client for the edge at `127.0.0.1:4000`: one request per connection
//! (`connection: close`), no TLS, bounded reads, `content-length`, chunked or read-to-close bodies.
//! Shared by `swarm` and `swarm-init`'s probes.

use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

/// Response head limit.
const MAX_HEAD: usize = 16 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct Resp {
    pub status: u16,
    pub body: Vec<u8>,
    /// The edge's authenticated request id for this exchange (`openswarm-request-id`, the one
    /// spelling every host record uses), so a guest-side observation joins the edge's, the
    /// gateway's and the world's records. `None` when the reply carried none: a request that was
    /// never sent or never answered has no id, and nothing invents one.
    pub req: Option<String>,
}

/// One request. `timeout` bounds the connect and every read; `max_body` bounds the body.
pub fn request(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
    max_body: usize,
) -> io::Result<Resp> {
    request_observed(addr, method, target, headers, body, timeout, max_body, None)
}

/// One exchange with optional call-local timing. No callback, clock-domain I/O or extra body copy.
/// The unobserved path keeps the ordinary socket/read-to-close operations. Timeouts are still
/// per operation, not an absolute request deadline. Instrumentation never changes parser policy.
#[allow(clippy::too_many_arguments)]
pub fn request_observed(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
    max_body: usize,
    mut progress: Option<&mut Progress>,
) -> io::Result<Resp> {
    let result = (|| {
        if let Some(p) = progress.as_deref_mut() {
            p.phase = Phase::Connect;
            p.mark(Mark::ConnectBegin);
        }
        let mut s = TcpStream::connect_timeout(&addr, timeout)?;
        if let Some(p) = progress.as_deref_mut() {
            p.mark(Mark::Connected);
            p.phase = Phase::Configure;
        }
        s.set_read_timeout(Some(timeout))?;
        s.set_write_timeout(Some(timeout))?;
        let mut req =
        format!("{method} {target} HTTP/1.1\r\nhost: {addr}\r\nconnection: close\r\naccept: application/json\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(b) = body {
            req.push_str(&format!(
                "content-type: application/json\r\ncontent-length: {}\r\n",
                b.len()
            ));
        }
        req.push_str("\r\n");
        let mut raw = Vec::new();
        let cap = (MAX_HEAD + max_body + 64 * 1024) as u64;
        if let Some(p) = progress.as_deref_mut() {
            p.phase = Phase::Write;
            p.mark(Mark::WriteBegin);
            let mut stream = Tracked { inner: s, progress: p };
            stream.write_all(req.as_bytes())?;
            if let Some(b) = body {
                stream.write_all(b)?;
            }
            stream.progress.mark(Mark::Written);
            stream.progress.phase = Phase::Read;
            stream.take(cap + 1).read_to_end(&mut raw)?;
        } else {
            s.write_all(req.as_bytes())?;
            if let Some(b) = body {
                s.write_all(b)?;
            }
            s.take(cap + 1).read_to_end(&mut raw)?;
        }
        if raw.len() as u64 > cap {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "response too large"));
        }
        if let Some(p) = progress.as_deref_mut() {
            p.phase = Phase::Parse;
        }
        let response = parse_response(&raw, max_body)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if let Some(p) = progress.as_deref_mut() {
            p.mark(Mark::Parsed);
        }
        Ok(response)
    })();
    if let Some(p) = progress {
        if let Err(e) = &result {
            p.record.failure = Some((p.phase, e.kind()));
        }
        p.mark(Mark::Returned);
    }
    result
}

/// Offsets from one caller's private `Instant`. These are not host/guest absolute timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Mark {
    ConnectBegin,
    Connected,
    /// Before the first socket write; no claim that a byte has reached the peer.
    WriteBegin,
    /// Return of the first write that accepted positive bytes locally.
    FirstWrite,
    /// Return of the last positive write, including before a later write error.
    LastWrite,
    /// All request bytes accepted by the local socket.
    Written,
    /// Return of the first read that delivered positive bytes to this caller.
    FirstRead,
    /// Return of the last positive read, not framing-proven body completion.
    LastRead,
    /// Actual socket EOF, not the byte cap making `Take` stop.
    Eof,
    /// Whole-response HTTP parsing succeeded after the read-to-close operation.
    Parsed,
    /// Result available to the HTTP caller, including transport or parse errors.
    Returned,
}

/// Operation in which an HTTP error was returned. Error text and response bytes are not retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Connect,
    Configure,
    Write,
    Read,
    Parse,
}

/// Fixed-size progress, including bytes read/written before a later failure.
/// Counts are application socket bytes including HTTP framing, not NIC counters. All fields are
/// absent/zero before the corresponding operation; zero bytes never implies successful completion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Timing {
    marks: [Option<Duration>; 11],
    pub written_bytes: u64,
    pub read_bytes: u64,
    pub counter_overflow: bool,
    pub failure: Option<(Phase, io::ErrorKind)>,
}

impl Timing {
    pub fn at(&self, mark: Mark) -> Option<Duration> {
        self.marks[mark as usize]
    }
}

/// On-stack timing state. The caller owns its origin and decides when semantic validation ends.
pub struct Progress {
    started: Instant,
    phase: Phase,
    pub record: Timing,
}

impl Progress {
    #[allow(
        dead_code,
        reason = "Shared with swarm-init, whose ordinary probes leave observation disabled."
    )]
    pub fn new(started: Instant) -> Self {
        Self { started, phase: Phase::Connect, record: Timing::default() }
    }

    fn mark(&mut self, mark: Mark) {
        self.record.marks[mark as usize] = Some(self.started.elapsed());
    }
}

struct Tracked<'a, T> {
    inner: T,
    progress: &'a mut Progress,
}

fn count(value: &mut u64, bytes: usize, overflow: &mut bool) {
    if let Some(next) = value.checked_add(bytes as u64) {
        *value = next;
    } else {
        *value = u64::MAX;
        *overflow = true;
    }
}

impl<T: Read> Read for Tracked<'_, T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(bytes)?;
        if n > 0 {
            if self.progress.record.at(Mark::FirstRead).is_none() {
                self.progress.mark(Mark::FirstRead);
            }
            self.progress.mark(Mark::LastRead);
            count(
                &mut self.progress.record.read_bytes,
                n,
                &mut self.progress.record.counter_overflow,
            );
        } else if !bytes.is_empty() {
            self.progress.mark(Mark::Eof);
        }
        Ok(n)
    }
}

impl<T: Write> Write for Tracked<'_, T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(bytes)?;
        if n > 0 {
            if self.progress.record.at(Mark::FirstWrite).is_none() {
                self.progress.mark(Mark::FirstWrite);
            }
            self.progress.mark(Mark::LastWrite);
        }
        count(
            &mut self.progress.record.written_bytes,
            n,
            &mut self.progress.record.counter_overflow,
        );
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn find(h: &[u8], needle: &[u8]) -> Option<usize> {
    h.windows(needle.len()).position(|w| w == needle)
}

/// Parse a whole response read to connection close.
pub fn parse_response(raw: &[u8], max_body: usize) -> Result<Resp, String> {
    let end = find(&raw[..raw.len().min(MAX_HEAD)], b"\r\n\r\n").ok_or("no response head")?;
    let head = std::str::from_utf8(&raw[..end]).map_err(|_| "response head is not UTF-8")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let (ver, code) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    if !ver.starts_with("HTTP/1.") || code.len() != 3 {
        return Err(format!("bad status line {status_line:?}"));
    }
    let status: u16 = code.parse().map_err(|_| format!("bad status {code:?}"))?;
    let (mut length, mut chunked, mut req) = (None, false, None);
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { return Err(format!("bad header line {l:?}")) };
        let v = v.trim();
        if k.eq_ignore_ascii_case("openswarm-request-id") {
            req = Some(v.to_string()).filter(|r| !r.is_empty());
        } else if k.eq_ignore_ascii_case("content-length") {
            length = Some(v.parse::<usize>().map_err(|_| format!("bad content-length {v:?}"))?);
        } else if k.eq_ignore_ascii_case("transfer-encoding") && v.eq_ignore_ascii_case("chunked") {
            chunked = true;
        }
    }
    let rest = &raw[end + 4..];
    let body = if chunked {
        dechunk(rest, max_body)?
    } else if let Some(n) = length {
        if n > max_body {
            return Err(format!("body of {n} bytes is over the {max_body} byte limit"));
        }
        rest.get(..n).ok_or("body shorter than content-length")?.to_vec()
    } else {
        rest.to_vec()
    };
    if body.len() > max_body {
        return Err(format!("body is over the {max_body} byte limit"));
    }
    Ok(Resp { status, body, req })
}

fn dechunk(mut b: &[u8], max_body: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let eol = find(b, b"\r\n").ok_or("truncated chunk size")?;
        let size_s = std::str::from_utf8(&b[..eol]).map_err(|_| "bad chunk size")?;
        let size_s = size_s.split(';').next().unwrap_or_default().trim();
        let size =
            usize::from_str_radix(size_s, 16).map_err(|_| format!("bad chunk size {size_s:?}"))?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if out.len() + size > max_body {
            return Err(format!("body is over the {max_body} byte limit"));
        }
        out.extend_from_slice(b.get(..size).ok_or("truncated chunk")?);
        b = b.get(size + 2..).ok_or("truncated chunk")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{net::TcpListener, sync::mpsc, thread};

    fn socket_fixture<T>(
        serve: impl FnOnce(TcpStream) + Send,
        run: impl FnOnce(SocketAddr) -> T,
    ) -> T {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        thread::scope(|scope| {
            let server = scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock &&
                                Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(e) => panic!("fixture accept: {e}"),
                    }
                };
                // On macOS an accepted socket inherits the listener's O_NONBLOCK; without this
                // a slow client turns `read_exact` into WouldBlock instead of a timed wait.
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    assert!(request.len() < MAX_HEAD);
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                serve(stream);
            });
            let result = run(addr);
            server.join().unwrap();
            result
        })
    }

    #[test]
    fn observed_socket_keeps_last_byte_distinct_from_eof_and_parse() {
        let (sent, body_sent) = mpsc::sync_channel(1);
        let (release, eof_allowed) = mpsc::sync_channel(1);
        let response = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}";
        let progress = socket_fixture(
            move |mut stream| {
                stream.write_all(response).unwrap();
                sent.send(()).unwrap();
                // A finite receive also releases this owned stream if the client test panics.
                let _ = eof_allowed.recv_timeout(Duration::from_secs(2));
            },
            |addr| {
                thread::scope(|scope| {
                    let (done, result) = mpsc::sync_channel(1);
                    let client = scope.spawn(move || {
                        let mut progress = Progress::new(Instant::now());
                        let response = request_observed(
                            addr,
                            "GET",
                            "/",
                            &[],
                            None,
                            Duration::from_secs(1),
                            10,
                            Some(&mut progress),
                        );
                        done.send(response).unwrap();
                        progress
                    });
                    body_sent.recv_timeout(Duration::from_secs(2)).unwrap();
                    assert!(
                        matches!(result.try_recv(), Err(mpsc::TryRecvError::Empty)),
                        "content-length does not change the existing read-to-close behavior"
                    );
                    release.send(()).unwrap();
                    assert_eq!(
                        result.recv_timeout(Duration::from_secs(2)).unwrap().unwrap().body,
                        b"{}"
                    );
                    client.join().unwrap()
                })
            },
        );
        assert_eq!(progress.record.read_bytes, response.len() as u64);
        assert!(progress.record.written_bytes > 0);
        let marks = [
            Mark::ConnectBegin,
            Mark::Connected,
            Mark::WriteBegin,
            Mark::FirstWrite,
            Mark::LastWrite,
            Mark::Written,
            Mark::FirstRead,
            Mark::LastRead,
            Mark::Eof,
            Mark::Parsed,
        ]
        .map(|m| progress.record.at(m).unwrap());
        assert!(marks.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(progress.record.failure, None);
    }

    #[test]
    fn actual_socket_parser_and_failure_results_match_unobserved_path() {
        for raw in [
            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}".as_slice(),
            b"HTTP/1.1 429 No\r\ntransfer-encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n{}",
            b"malformed\r\n\r\n",
        ] {
            let mut progress = Progress::new(Instant::now());
            let observed = socket_fixture(
                |mut s| s.write_all(raw).unwrap(),
                |addr| {
                    request_observed(
                        addr,
                        "GET",
                        "/",
                        &[],
                        None,
                        Duration::from_secs(1),
                        10,
                        Some(&mut progress),
                    )
                },
            );
            let ordinary = socket_fixture(
                |mut s| s.write_all(raw).unwrap(),
                |addr| request(addr, "GET", "/", &[], None, Duration::from_secs(1), 10),
            );
            let normalize = |r: io::Result<Resp>| r.map_err(|e| (e.kind(), e.to_string()));
            assert_eq!(normalize(observed), normalize(ordinary));
            assert_eq!(progress.record.read_bytes, raw.len() as u64);
            assert!(progress.record.at(Mark::Eof).is_some());
            if progress.record.failure.is_some() {
                assert_eq!(
                    progress.record.failure,
                    Some((Phase::Parse, io::ErrorKind::InvalidData))
                );
                assert_eq!(progress.record.at(Mark::Parsed), None);
            }
        }
    }

    #[test]
    fn timeout_after_partial_actual_socket_data_preserves_bytes_without_eof() {
        let (release, held) = mpsc::sync_channel(1);
        let mut progress = Progress::new(Instant::now());
        let raw = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{";
        let result = socket_fixture(
            move |mut stream| {
                stream.write_all(raw).unwrap();
                let _ = held.recv_timeout(Duration::from_secs(2));
            },
            |addr| {
                let result = request_observed(
                    addr,
                    "GET",
                    "/",
                    &[],
                    None,
                    Duration::from_millis(60),
                    10,
                    Some(&mut progress),
                );
                let _ = release.send(());
                result
            },
        );
        let error = result.unwrap_err();
        assert!(matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut));
        assert_eq!(progress.record.read_bytes, raw.len() as u64);
        assert!(progress.record.at(Mark::FirstRead).is_some());
        assert_eq!(progress.record.at(Mark::Eof), None);
        assert_eq!(progress.record.at(Mark::Parsed), None);
        assert_eq!(progress.record.failure, Some((Phase::Read, error.kind())));
    }

    struct PartialIo(bool);
    impl Read for PartialIo {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.0 {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            self.0 = true;
            out[..2].copy_from_slice(b"hi");
            Ok(2)
        }
    }
    impl Write for PartialIo {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            if self.0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.0 = true;
            Ok(2)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn partial_io_errors_and_synthetic_take_eof_keep_truthful_progress() {
        let mut progress = Progress::new(Instant::now());
        let mut raw = Vec::new();
        assert_eq!(
            Tracked { inner: PartialIo(false), progress: &mut progress }
                .read_to_end(&mut raw)
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionReset
        );
        assert_eq!(progress.record.read_bytes, 2);
        assert_eq!(progress.record.at(Mark::Eof), None);
        assert_eq!(
            Tracked { inner: PartialIo(false), progress: &mut progress }
                .write_all(b"hello")
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(progress.record.written_bytes, 2);
        assert!(progress.record.at(Mark::FirstWrite).is_some());
        assert!(progress.record.at(Mark::LastWrite).is_some());
        assert_eq!(progress.record.at(Mark::Written), None);
        let mut progress = Progress::new(Instant::now());
        Tracked { inner: b"abc".as_slice(), progress: &mut progress }
            .take(2)
            .read_to_end(&mut Vec::new())
            .unwrap();
        assert_eq!(progress.record.read_bytes, 2);
        assert_eq!(progress.record.at(Mark::Eof), None);
        let mut tracked = Tracked { inner: b"".as_slice(), progress: &mut progress };
        tracked.read_exact(&mut []).unwrap();
        assert_eq!(tracked.progress.record.at(Mark::Eof), None);
        let mut value = u64::MAX;
        count(&mut value, 1, &mut tracked.progress.record.counter_overflow);
        assert_eq!(value, u64::MAX);
        assert!(tracked.progress.record.counter_overflow);
    }

    #[test]
    fn content_length_body() {
        let r = parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}", 10).unwrap();
        assert_eq!(r, Resp { status: 200, body: b"{}".to_vec(), req: None });
    }

    #[test]
    fn the_edges_request_id_is_kept_and_an_absent_one_is_none() {
        let r = parse_response(
            b"HTTP/1.1 200 OK\r\nOpenSwarm-Request-Id: agent-3-7\r\nContent-Length: 2\r\n\r\n{}",
            10,
        )
        .unwrap();
        assert_eq!(r.req.as_deref(), Some("agent-3-7"));
        let r = parse_response(
            b"HTTP/1.1 200 OK\r\nopenswarm-request-id: \r\nContent-Length: 2\r\n\r\n{}",
            10,
        )
        .unwrap();
        assert_eq!(r.req, None, "an empty echo is no id");
    }

    #[test]
    fn chunked_body() {
        let raw = b"HTTP/1.1 429 Too Many Requests\r\ntransfer-encoding: chunked\r\n\r\n3\r\n{\"a\r\n4;x=y\r\n\":1}\r\n0\r\n\r\n";
        assert_eq!(
            parse_response(raw, 100).unwrap(),
            Resp { status: 429, body: b"{\"a\":1}".to_vec(), req: None }
        );
    }

    #[test]
    fn read_to_close_body() {
        assert_eq!(parse_response(b"HTTP/1.0 502 Bad\r\n\r\nxyz", 10).unwrap().body, b"xyz");
    }

    #[test]
    fn limits_and_garbage() {
        assert_eq!(
            parse_response(b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\nhello world", 10)
                .unwrap_err(),
            "body of 11 bytes is over the 10 byte limit"
        );
        assert_eq!(
            parse_response(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nb\r\nhello world\r\n0\r\n\r\n", 10)
                .unwrap_err(),
            "body is over the 10 byte limit"
        );
        assert_eq!(
            parse_response(b"SSH-2.0-OpenSSH\r\n\r\n", 10).unwrap_err(),
            "bad status line \"SSH-2.0-OpenSSH\""
        );
        assert_eq!(parse_response(b"HTTP/1.1 200 OK", 10).unwrap_err(), "no response head");
        assert_eq!(
            parse_response(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nab", 10).unwrap_err(),
            "body shorter than content-length"
        );
    }
}
