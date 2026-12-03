//! Fixed root-only Docker facts relay. The host executes this trusted binary so the connection
//! stays inside Docker's Linux kernel, including on macOS. Agent stdout is never an input.

use crate::settings::{FactsAt, Settings};
use openswarm_proto::{Fact, FACTS_VERSION, GUEST_FACTS_SOCK};
use std::{
    io::{self, BufRead, BufReader, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

const MAX_LINE: usize = 64 * 1024;
const MAX_EVENTS: usize = 4200;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const CONNECT_LIMIT: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_millis(100);

pub fn run() -> Result<(), String> {
    if crate::sys::uid() != 0 {
        return Err("requires root".into());
    }
    let s = Settings::resolve(Default::default(), crate::settings::from_env(std::env::vars())?)?;
    if !s.docker_prototype || s.facts != FactsAt::Unix(GUEST_FACTS_SOCK.into()) {
        return Err("requires the Docker prototype profile and its fixed facts socket".into());
    }
    // A quiet episode is legitimate. Bound the whole relay by the declared episode lifetime,
    // allowing root's startup/probes and per-episode cleanup, rather than an idle read timeout.
    let deadline = deadline_for(s.episodes, s.episode_timeout_s, s.grace_s, s.linger_s)?;
    let connect_deadline = Instant::now() + CONNECT_LIMIT;
    let stream = loop {
        match UnixStream::connect(GUEST_FACTS_SOCK) {
            Ok(stream) => break stream,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                let left = connect_deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err("facts socket did not become ready within 30 seconds".into());
                }
                std::thread::sleep(left.min(RETRY));
            }
            Err(e) => return Err(format!("connect facts socket: {e}")),
        }
    };
    let (uid, _, _) =
        crate::sys::peercred(stream.as_raw_fd()).map_err(|e| format!("facts socket peer: {e}"))?;
    if uid != 0 {
        return Err("facts socket peer is not root".into());
    }
    relay(
        stream,
        &mut std::io::stdout().lock(),
        (s.facts_budget_events as usize).min(MAX_EVENTS),
        (s.facts_budget_kib as usize * 1024).min(MAX_BYTES),
        deadline,
    )
}

fn deadline_for(
    episodes: u32,
    episode_s: u64,
    grace_s: u64,
    linger_s: u64,
) -> Result<Instant, String> {
    let seconds = episode_s
        .checked_add(grace_s)
        .and_then(|n| n.checked_add(30))
        .and_then(|n| n.checked_mul(u64::from(episodes)))
        .and_then(|n| n.checked_add(300))
        .and_then(|n| n.checked_add(linger_s))
        .ok_or("facts relay lifetime overflow")?;
    Instant::now()
        .checked_add(Duration::from_secs(seconds))
        .ok_or_else(|| "facts relay deadline overflow".into())
}

/// Forward only complete validated lines, preserving their original clocks and bytes. Never
/// reconnect after receiving a stream: its root producer writes each fact only once.
fn relay(
    stream: UnixStream,
    out: &mut impl Write,
    max_events: usize,
    max_bytes: usize,
    deadline: Instant,
) -> Result<(), String> {
    stream.set_nonblocking(true).map_err(|e| format!("set facts nonblocking: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut bytes = 0usize;
    for event in 0..max_events {
        let line = read_line(&mut reader, deadline)?;
        bytes = bytes
            .checked_add(line.len())
            .filter(|n| *n <= max_bytes)
            .ok_or("facts relay exceeded its byte budget")?;
        let fact = Fact::parse_strict(&line).map_err(|e| format!("invalid fact: {e}"))?;
        match (&fact, event) {
            (Fact::Facts { v }, 0) if *v == FACTS_VERSION => {}
            (Fact::Facts { .. }, 0) => return Err("unsupported facts version".into()),
            (_, 0) => return Err("facts stream is missing its version header".into()),
            (Fact::Facts { .. }, _) => return Err("repeated facts version header".into()),
            _ => {}
        }
        out.write_all(&line).and_then(|_| out.flush()).map_err(|e| format!("write fact: {e}"))?;
        if matches!(fact, Fact::Survivors { .. }) {
            // Dropping the socket is the producer's receipt acknowledgement after its last fact.
            return Ok(());
        }
    }
    Err("facts relay exceeded its event budget".into())
}

fn read_line(reader: &mut BufReader<UnixStream>, deadline: Instant) -> Result<Vec<u8>, String> {
    let mut line = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("facts relay exceeded its lifetime".into());
        }
        let buffer = match reader.fill_buf() {
            Ok(buffer) => buffer,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                match crate::sys::wait_readable(
                    reader.get_ref().as_fd(),
                    left.min(Duration::from_secs(1)),
                ) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                    Err(e) => return Err(format!("wait for facts: {e}")),
                }
                continue;
            }
            Err(e) => return Err(format!("read facts: {e}")),
        };
        if buffer.is_empty() {
            return Err(if line.is_empty() {
                "facts stream ended before survivors"
            } else {
                "facts stream ended inside a line"
            }
            .into());
        }
        let end = buffer.iter().position(|b| *b == b'\n').map(|n| n + 1);
        let count = end.unwrap_or(buffer.len());
        if line.len() + count > MAX_LINE + usize::from(end.is_some()) {
            return Err("facts line exceeds 64 KiB".into());
        }
        line.extend_from_slice(&buffer[..count]);
        reader.consume(count);
        if end.is_some() {
            return Ok(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifetime_refuses_extreme_settings_without_panicking() {
        for (episodes, episode_s, grace_s, linger_s) in [
            (1, u64::MAX, 0, 0),
            (1, 1, u64::MAX, 0),
            (1, 1, 0, u64::MAX),
            (1000, u64::MAX / 2, 0, 0),
        ] {
            assert_eq!(
                deadline_for(episodes, episode_s, grace_s, linger_s),
                Err("facts relay lifetime overflow".into())
            );
        }
        assert!(deadline_for(1, 900, 5, 30).is_ok());
    }

    fn copy(input: &[u8], events: usize, bytes: usize) -> (Result<(), String>, Vec<u8>) {
        let (mut producer, consumer) = UnixStream::pair().unwrap();
        let input = input.to_vec();
        let writer = std::thread::spawn(move || {
            // A refused line can close the reader before the producer finishes its fixture.
            let _ = producer.write_all(&input);
        });
        let mut out = Vec::new();
        let result =
            relay(consumer, &mut out, events, bytes, Instant::now() + Duration::from_secs(2));
        writer.join().unwrap();
        (result, out)
    }

    #[test]
    fn preserves_clocked_bytes_and_acknowledges_only_survivors() {
        let expected = b"{\"k\":\"facts\",\"v\":2}\n{\"k\":\"ready\",\"up\":7,\"guestT\":9}\n{\"k\":\"survivors\",\"n\":0,\"up\":8,\"guestT\":10}\n";
        let mut with_tail = expected.to_vec();
        with_tail.extend_from_slice(b"{\"k\":\"log\",\"line\":\"not forwarded\"}\n");
        let (result, out) = copy(&with_tail, 3, expected.len());
        assert_eq!(result, Ok(()));
        assert_eq!(out, expected);
    }

    #[test]
    fn requires_one_current_header_and_complete_terminal_evidence() {
        for (input, expected) in [
            ("{\"k\":\"ready\"}\n", "facts stream is missing its version header"),
            ("{\"k\":\"facts\",\"v\":1}\n", "unsupported facts version"),
            (
                "{\"k\":\"facts\",\"v\":2}\n{\"k\":\"facts\",\"v\":2}\n",
                "repeated facts version header",
            ),
            ("{\"k\":\"facts\",\"v\":2}\n", "facts stream ended before survivors"),
            ("{\"k\":\"facts\",\"v\":2}\n{", "facts stream ended inside a line"),
        ] {
            assert_eq!(copy(input.as_bytes(), 10, 1024).0, Err(expected.into()));
        }
        assert!(copy(b"{\"k\":\"facts\",\"v\":2,\"v\":2}\n", 10, 1024)
            .0
            .unwrap_err()
            .starts_with("invalid fact:"));
    }

    #[test]
    fn refuses_line_event_and_byte_overflow_before_forwarding_it() {
        let header = b"{\"k\":\"facts\",\"v\":2}\n";
        assert_eq!(copy(header, 1, 1024).0, Err("facts relay exceeded its event budget".into()));
        let (result, out) = copy(header, 10, header.len() - 1);
        assert_eq!(result, Err("facts relay exceeded its byte budget".into()));
        assert!(out.is_empty());
        let (result, out) = copy(&vec![b' '; MAX_LINE + 2], 10, 1024);
        assert_eq!(result, Err("facts line exceeds 64 KiB".into()));
        assert!(out.is_empty());
    }

    #[test]
    fn quiet_stream_cannot_outlive_the_total_deadline() {
        let (_producer, consumer) = UnixStream::pair().unwrap();
        let result =
            relay(consumer, &mut Vec::new(), 10, 1024, Instant::now() + Duration::from_millis(30));
        assert_eq!(result, Err("facts relay exceeded its lifetime".into()));
    }
}
