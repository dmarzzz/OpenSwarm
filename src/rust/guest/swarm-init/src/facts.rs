//! Facts (SPEC §4.2, `docs/RUST_GUEST.md` §4): JSON lines from root to the host over a socket only
//! root can reach. The host connects in; facts are buffered until it does. Each fact is written
//! once: a connection gets every fact not yet written to an earlier connection, so a reconnecting
//! host loses nothing it had not already received. At the end the guest waits for the host to hang
//! up after the last fact: a write that returned is only in the guest's socket buffer (under vsock,
//! a VM that ends at once can lose it), while the host hangs up only once it has read `survivors`.
//! The buffer is one declared budget (events and bytes) with a reserved tail for the terminal
//! facts; reaching it is fatal for the run (the caller ends it), never a silent drop.

use openswarm_proto::Fact;
use std::{
    io::{Read, Write},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

/// Kept back for the terminal `episode`, `log`, `done` and `survivors` facts.
pub const RESERVED_EVENTS: usize = 16;
pub const RESERVED_BYTES: usize = 16 * 1024;

/// The guest's uptime in ms (`/proc/uptime`, a clock root cannot set back); 0 if unreadable.
pub fn uptime_ms() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .map_or(0, |s| (s * 1000.0) as u64)
}

/// The guest's wall clock in unix ms (seeded at boot, unsynchronised); 0 before the epoch.
pub fn guest_t_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// One JSON line, newline included, stamped with the guest's clocks read now (SPEC §4.2, G1).
/// Every fact line is made here, so none can miss them. The version declaration
/// (`{"k":"facts","v":N}`) is the stream's header, not a fact: it stays byte-identical, unstamped.
pub fn encode(f: &Fact) -> String {
    encode_at(f, uptime_ms(), guest_t_ms())
}

/// [`encode`] at given clocks: the fact's own fields in their order, then `up` and `guestT`; the
/// version declaration as it is.
pub fn encode_at(f: &Fact, up: u64, guest_t: u64) -> String {
    let mut s = serde_json::to_string(f).expect("a Fact always serialises");
    if let Fact::Facts { .. } = f {
        s.push('\n');
        return s;
    }
    // Every Fact serialises as one object (`{"k":…}`), so the clocks go before its closing brace.
    debug_assert!(s.starts_with("{\"k\":") && s.ends_with('}'));
    s.pop();
    s.push_str(&format!(",\"up\":{up},\"guestT\":{guest_t}}}\n"));
    s
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub events: usize,
    pub bytes: usize,
}

impl Default for Budget {
    fn default() -> Budget {
        Budget { events: 4096, bytes: 1024 * 1024 }
    }
}

#[derive(Default)]
struct State {
    lines: Vec<String>,
    bytes: usize,
    /// How many of `lines` a host has received.
    sent: usize,
    /// The budget was reached by an ordinary fact: only reserved facts are taken from now on.
    overflow: bool,
    /// No more facts will come: `serve` returns once everything is written and the host has hung
    /// up.
    closed: bool,
    /// The host hung up after every fact was written to it.
    received: bool,
    /// Bumped by [`Facts::reset_after_drain`]: a connection served under an older epoch (the
    /// template build's reader) ends instead of writing a clone's facts.
    epoch: u64,
}

/// The buffer shared by the init thread (which pushes) and the listener thread (which writes).
#[derive(Clone)]
pub struct Facts(Arc<(Mutex<State>, Condvar, Budget)>);

impl Default for Facts {
    fn default() -> Facts {
        Facts::new(Budget::default())
    }
}

impl Facts {
    pub fn new(b: Budget) -> Facts {
        Facts(Arc::new((Mutex::new(State::default()), Condvar::new(), b)))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0 .0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An ordinary fact. `false` once the budget less the reserved tail is reached: the fact was
    /// not taken, the buffer is in overflow, and the caller must end the run (`done: facts
    /// overflow`).
    #[must_use = "an overflow must end the run"]
    pub fn push(&self, f: Fact) -> bool {
        let line = encode(&f);
        let b = self.0 .2;
        let mut st = self.lock();
        // After `close` nothing ordinary is taken: `survivors` has been pushed and must stay the
        // terminal fact, whatever a late supervisor thread still has to say.
        if st.closed {
            return false;
        }
        let room = st.lines.len() + 1 + RESERVED_EVENTS <= b.events &&
            st.bytes + line.len() + RESERVED_BYTES <= b.bytes;
        if !room || st.overflow {
            st.overflow = true;
            self.0 .1.notify_all();
            return false;
        }
        st.bytes += line.len();
        st.lines.push(line);
        self.0 .1.notify_all();
        true
    }

    /// A terminal fact (the reserved tail). Taken while the whole budget holds; past that, the last
    /// line is replaced by a count of what was lost, so the host always learns that something
    /// is missing.
    pub fn push_reserved(&self, f: Fact) {
        let line = encode(&f);
        let b = self.0 .2;
        let mut st = self.lock();
        if st.lines.len() < b.events && st.bytes + line.len() <= b.bytes {
            st.bytes += line.len();
            st.lines.push(line);
        } else if let Some(last) = st.lines.last_mut() {
            *last =
                encode(&Fact::Log { line: "facts budget exhausted: terminal facts lost".into() });
        }
        self.0 .1.notify_all();
    }

    /// The buffered lines, for tests.
    #[cfg(test)]
    pub fn lines(&self) -> Vec<String> {
        self.lock().lines.clone()
    }

    #[allow(dead_code)]
    pub fn overflowed(&self) -> bool {
        self.lock().overflow
    }

    /// Write facts to one connected host until a write fails. Returns when the peer is gone.
    pub fn serve(&self, mut conn: impl Read + Write) {
        let (m, cv, _) = &*self.0;
        let epoch = self.lock().epoch;
        loop {
            let (line, at) = {
                let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
                while st.sent >= st.lines.len() || st.epoch != epoch {
                    if st.epoch != epoch {
                        return;
                    }
                    if st.closed {
                        drop(st);
                        // Everything is written: wait for the host to hang up (it sends nothing;
                        // any bytes are read and ignored), which it does
                        // once it has read the last fact.
                        let mut b = [0u8; 64];
                        while matches!(conn.read(&mut b), Ok(1..)) {}
                        let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
                        st.received = st.sent == st.lines.len();
                        cv.notify_all();
                        return;
                    }
                    st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                (st.lines[st.sent].clone(), st.sent)
            };
            if conn.write_all(line.as_bytes()).and_then(|_| conn.flush()).is_err() {
                return;
            }
            let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
            if st.sent == at && st.epoch == epoch {
                st.sent += 1;
            }
            cv.notify_all();
        }
    }

    /// The last fact is in: connections end once they have written everything.
    pub fn close(&self) {
        self.lock().closed = true;
        self.0 .1.notify_all();
    }

    /// The template seal (`docs/RUST_SNAPSHOTS.md` §1): wait until the build's reader has been
    /// written every fact (or `limit` passes: false, nothing reset), then drop them all, end the
    /// build's connection and start a fresh stream with `first` (the version declaration), so a
    /// clone's reader sees `facts` first and never a replay of the build's evidence.
    pub fn reset_after_drain(&self, limit: Duration, first: Fact) -> bool {
        let (m, cv, _) = &*self.0;
        let end = Instant::now() + limit;
        let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
        while st.sent < st.lines.len() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            st = cv.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        let line = encode(&first);
        st.epoch += 1;
        st.sent = 0;
        st.overflow = false;
        st.received = false;
        st.bytes = line.len();
        st.lines = vec![line];
        cv.notify_all();
        true
    }

    /// After [`Facts::close`]: wait until a host has been written every fact and has hung up, or
    /// `limit` passes. True when it has.
    pub fn drain(&self, limit: Duration) -> bool {
        let (m, cv, _) = &*self.0;
        let end = Instant::now() + limit;
        let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
        while !(st.received && st.sent == st.lines.len()) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            st = cv.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line without its clocks, for comparing what was buffered.
    fn bare(line: &str) -> String {
        let (fact, clock) = Fact::parse_strict_clocked(line.trim_end().as_bytes()).unwrap();
        match fact {
            Fact::Facts { .. } => assert_eq!(clock, Default::default(), "the header: {line}"),
            _ => assert!(clock.up.is_some() && clock.guest_t.is_some(), "{line}"),
        }
        serde_json::to_string(&fact).unwrap() + "\n"
    }

    fn bare_all(lines: &str) -> String {
        lines.lines().map(bare).collect()
    }

    #[test]
    fn encoding_is_one_json_line_per_fact() {
        let at = |f: &Fact| encode_at(f, 1234, 1760400000123);
        assert_eq!(at(&Fact::Ready), "{\"k\":\"ready\",\"up\":1234,\"guestT\":1760400000123}\n");
        assert_eq!(
            at(&Fact::Probe { name: "root/no-iface".into(), ok: true, detail: "lo".into() }),
            "{\"k\":\"probe\",\"name\":\"root/no-iface\",\"ok\":true,\"detail\":\"lo\",\
             \"up\":1234,\"guestT\":1760400000123}\n"
        );
        assert_eq!(
            at(&Fact::Facts { v: 2 }),
            "{\"k\":\"facts\",\"v\":2}\n",
            "the header is unstamped"
        );
        assert_eq!(
            at(&Fact::Done { why: "runner exited 0".into() }),
            "{\"k\":\"done\",\"why\":\"runner exited 0\",\"up\":1234,\"guestT\":1760400000123}\n"
        );
        assert_eq!(
            at(&Fact::Survivors { n: 0 }),
            "{\"k\":\"survivors\",\"n\":0,\"up\":1234,\"guestT\":1760400000123}\n"
        );
    }

    #[test]
    fn the_first_line_is_exactly_the_header() {
        let header = "{\"k\":\"facts\",\"v\":2}\n";
        assert_eq!(encode(&Fact::Facts { v: openswarm_proto::FACTS_VERSION }), header);
        // as init starts the stream, and as the template seal restarts it
        let f = Facts::default();
        assert!(f.push(Fact::Facts { v: openswarm_proto::FACTS_VERSION }));
        assert!(f.push(Fact::Ready));
        assert_eq!(f.lock().lines[0], header);
        let (a, mut b) = std::os::unix::net::UnixStream::pair().unwrap();
        let g = f.clone();
        std::thread::spawn(move || g.serve(a));
        let mut got = String::new();
        let mut buf = [0u8; 256];
        while got.matches('\n').count() < 2 {
            let n = std::io::Read::read(&mut b, &mut buf).unwrap();
            got.push_str(std::str::from_utf8(&buf[..n]).unwrap());
        }
        assert!(got.starts_with(header), "{got}");
        assert!(f.reset_after_drain(Duration::from_secs(2), Fact::Facts { v: 2 }));
        assert_eq!(f.lock().lines, [header]);
    }

    #[test]
    fn every_line_carries_the_clocks_and_reads_back_strictly() {
        let before = guest_t_ms();
        let line = encode(&Fact::Log { line: "x".into() });
        let (fact, clock) = Fact::parse_strict_clocked(line.trim_end().as_bytes()).unwrap();
        assert_eq!(fact, Fact::Log { line: "x".into() });
        assert!(clock.guest_t.unwrap() >= before, "read at emission");
        assert!(clock.up.is_some(), "0 off Linux, the uptime on it");
        // the buffer and the exhausted-tail note both go through `encode`
        let f = Facts::new(Budget { events: RESERVED_EVENTS + 1, bytes: 1 << 20 });
        assert!(f.push(Fact::Ready));
        for _ in 0..RESERVED_EVENTS {
            f.push_reserved(Fact::Log { line: "x".into() });
        }
        f.push_reserved(Fact::Survivors { n: 0 });
        for l in &f.lock().lines {
            bare(l);
        }
    }

    /// A writer that fails after `ok` writes, standing in for a host that hangs up.
    struct Flaky {
        ok: usize,
        got: Vec<u8>,
    }
    impl Read for Flaky {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Ok(0) // the host hung up
        }
    }
    impl Write for Flaky {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.ok == 0 {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            self.ok -= 1;
            self.got.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn buffered_until_a_host_connects_and_never_written_twice() {
        let f = Facts::default();
        assert!(f.push(Fact::Ready));
        assert!(f.push(Fact::Timing { phase: "boot".into(), ms: 1 }));
        f.push_reserved(Fact::Survivors { n: 0 });
        assert!(!f.drain(Duration::ZERO));
        let mut first = Flaky { ok: 2, got: vec![] };
        f.serve(&mut first);
        assert_eq!(
            bare_all(&String::from_utf8(first.got).unwrap()),
            "{\"k\":\"ready\"}\n{\"k\":\"timing\",\"phase\":\"boot\",\"ms\":1}\n"
        );
        f.close();
        let mut second = Flaky { ok: 5, got: vec![] };
        f.serve(&mut second);
        assert_eq!(
            bare_all(&String::from_utf8(second.got).unwrap()),
            "{\"k\":\"survivors\",\"n\":0}\n"
        );
        assert!(f.drain(Duration::ZERO));
    }

    #[test]
    fn the_budget_keeps_a_reserved_tail_and_overflow_is_reported_not_silent() {
        let f = Facts::new(Budget { events: RESERVED_EVENTS + 3, bytes: 1 << 20 });
        for _ in 0..3 {
            assert!(f.push(Fact::Ready));
        }
        assert!(!f.push(Fact::Ready), "the fourth ordinary fact hits the budget");
        assert!(f.overflowed());
        assert!(!f.push(Fact::Ready), "and stays refused");
        f.push_reserved(Fact::Done { why: "facts overflow".into() });
        f.push_reserved(Fact::Survivors { n: 0 });
        let st = f.lock();
        assert_eq!(st.lines.len(), 5);
        assert!(st.lines[3].contains("facts overflow"));
        drop(st);
        // bytes count too, the clocks included
        let one = encode(&Fact::Ready).len();
        let g = Facts::new(Budget { events: 1000, bytes: RESERVED_BYTES + 2 * one + one / 2 });
        assert!(g.push(Fact::Ready));
        assert!(g.push(Fact::Ready));
        assert!(!g.push(Fact::Ready), "the third would leave less than the reserved bytes");
        assert!(g.overflowed());
    }

    #[test]
    fn nothing_ordinary_lands_after_close_so_survivors_stays_terminal() {
        let f = Facts::default();
        assert!(f.push(Fact::Ready));
        f.push_reserved(Fact::Done { why: "x".into() });
        f.push_reserved(Fact::Survivors { n: 0 });
        f.close();
        assert!(!f.push(Fact::Log { line: "late episode".into() }), "refused after close");
        assert!(!f.overflowed(), "a late push is not an overflow");
        let st = f.lock();
        assert_eq!(st.lines.len(), 3);
        assert!(st.lines.last().unwrap().contains("\"survivors\""));
    }

    #[test]
    fn an_exhausted_tail_says_so() {
        let f = Facts::new(Budget { events: RESERVED_EVENTS + 1, bytes: 1 << 20 });
        assert!(f.push(Fact::Ready));
        for _ in 0..RESERVED_EVENTS {
            f.push_reserved(Fact::Log { line: "x".into() });
        }
        f.push_reserved(Fact::Survivors { n: 0 });
        let st = f.lock();
        assert_eq!(st.lines.len(), RESERVED_EVENTS + 1);
        assert!(st.lines.last().unwrap().contains("terminal facts lost"));
    }

    #[test]
    fn reset_after_drain_ends_the_old_reader_and_restarts_with_the_version() {
        let f = Facts::default();
        assert!(f.push(Fact::Facts { v: 2 }));
        assert!(f.push(Fact::Ready));
        assert!(!f.reset_after_drain(Duration::from_millis(20), Fact::Facts { v: 2 }), "unread");
        let (a, mut b) = std::os::unix::net::UnixStream::pair().unwrap();
        let g = f.clone();
        let old = std::thread::spawn(move || g.serve(a));
        let mut got = [0u8; 64];
        let mut n = 0;
        while n < 30 {
            n += std::io::Read::read(&mut b, &mut got[n..]).unwrap();
        }
        assert!(f.reset_after_drain(Duration::from_secs(2), Fact::Facts { v: 2 }));
        old.join().unwrap();
        assert!(f.push(Fact::Log { line: "after".into() }));
        let (c, mut d) = std::os::unix::net::UnixStream::pair().unwrap();
        let g = f;
        std::thread::spawn(move || g.serve(c));
        let mut fresh = String::new();
        let mut buf = [0u8; 64];
        while !(fresh.contains("after") && fresh.ends_with('\n')) {
            let n = std::io::Read::read(&mut d, &mut buf).unwrap();
            fresh.push_str(std::str::from_utf8(&buf[..n]).unwrap());
        }
        assert!(bare_all(&fresh).starts_with("{\"k\":\"facts\",\"v\":2}\n"), "{fresh}");
        assert!(!fresh.contains("ready"), "the build's facts are never replayed");
    }
}
