//! The control channel's wire format (`docs/RUST_GUEST.md` §2), shared by `swarm-init` (the server)
//! and `swarm run` (the client) through `#[path]`. A frame is a 4-byte big-endian length and UTF-8
//! JSON; the JSON is checked on its raw bytes ([`openswarm_proto::strict`]) before serde reads it,
//! then bounded field by field. Pure but for the two read/write helpers over `std::io`.
#![allow(dead_code)] // shared wire module: swarm-init uses the server half, swarm the client half

use openswarm_proto::{strict, EpisodeState};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    time::Duration,
};

/// The encoded request at most (the runner caps the prompt by its escaped size so this always
/// holds).
pub const MAX_REQUEST: usize = 64 * 1024;
pub const MAX_REPLY: usize = 16 * 1024;
/// The prompt's raw bytes at most.
pub const MAX_PROMPT: usize = 32 * 1024;
pub const MAX_WOKE: usize = 8;
pub const MAX_WHY: usize = 256;
/// The output tail a `status` reply carries, escaped to ASCII.
pub const TAIL: usize = 8 * 1024;
/// Read and write timeouts on the channel; a frame not complete in this time ends the run (`control
/// blocked`).
pub const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Runner → init.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "kebab-case")]
pub enum Request {
    StartEpisode {
        launch: String,
        episode: u32,
        prompt: String,
        #[serde(default)]
        woke: Vec<String>,
    },
    Status {
        episode: u32,
    },
    Cancel {
        episode: u32,
    },
    EpisodeResult {
        episode: u32,
        why: String,
        moves: u64,
    },
}

/// Init → runner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "kebab-case")]
pub enum Reply {
    Started {
        episode: u32,
    },
    Refused {
        why: String,
    },
    State {
        episode: u32,
        state: EpisodeState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        /// The last [`TAIL`] bytes of stdout+stderr, lossy-escaped to printable ASCII (agent bytes
        /// never travel raw).
        output_tail: String,
        truncated: bool,
    },
    Cancelled {
        episode: u32,
    },
    Recorded {
        episode: u32,
    },
}

fn request_fields(k: &str) -> Option<&'static [&'static str]> {
    Some(match k {
        "start-episode" => &["launch", "episode", "prompt", "woke"],
        "status" | "cancel" => &["episode"],
        "episode-result" => &["episode", "why", "moves"],
        _ => return None,
    })
}

#[allow(dead_code)]
fn reply_fields(k: &str) -> Option<&'static [&'static str]> {
    Some(match k {
        "started" | "cancelled" | "recorded" => &["episode"],
        "refused" => &["why"],
        "state" => &["episode", "state", "exit_code", "signal", "output_tail", "truncated"],
        _ => return None,
    })
}

fn plain(s: &str, max: usize) -> bool {
    !s.is_empty() &&
        s.len() <= max &&
        s.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

/// One request: strict shape, known kind, bounded fields.
pub fn parse_request(bytes: &[u8]) -> Result<Request, String> {
    if bytes.len() > MAX_REQUEST {
        return Err(format!("request of {} bytes is over {MAX_REQUEST}", bytes.len()));
    }
    strict::check_tagged(bytes, "k", request_fields).map_err(|e| e.to_string())?;
    let r: Request = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    match &r {
        Request::StartEpisode { launch, prompt, woke, .. } => {
            if !plain(launch, 32) {
                return Err(format!("launch {launch:?} is not a plain name"));
            }
            if prompt.len() > MAX_PROMPT {
                return Err(format!("prompt of {} bytes is over {MAX_PROMPT}", prompt.len()));
            }
            if woke.len() > MAX_WOKE {
                return Err(format!("{} woke topics is over {MAX_WOKE}", woke.len()));
            }
            if let Some(t) = woke.iter().find(|t| !openswarm_proto::TOPICS.contains(&t.as_str())) {
                return Err(format!("unknown woke topic {t:?}"));
            }
        }
        Request::EpisodeResult { why, .. } => {
            if why.len() > MAX_WHY || why.bytes().any(|c| c < 0x20) {
                return Err("why must be at most 256 bytes without control characters".into());
            }
        }
        Request::Status { .. } | Request::Cancel { .. } => {}
    }
    Ok(r)
}

/// One reply, checked the same way (the runner trusts init, but a bounded parser costs nothing).
#[allow(dead_code)]
pub fn parse_reply(bytes: &[u8]) -> Result<Reply, String> {
    if bytes.len() > MAX_REPLY {
        return Err(format!("reply of {} bytes is over {MAX_REPLY}", bytes.len()));
    }
    strict::check_tagged(bytes, "k", reply_fields).map_err(|e| e.to_string())?;
    let r: Reply = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if let Reply::State { output_tail, .. } = &r &&
        (output_tail.len() > TAIL || !output_tail.bytes().all(|c| (0x20..0x7f).contains(&c)))
    {
        return Err("output_tail is not bounded printable ASCII".into());
    }
    Ok(r)
}

/// Agent bytes as printable ASCII: printable characters as they are, everything else as `\xNN`.
/// Bounded by `budget` **escaped** characters, taken from the end, so the reply that carries the
/// tail stays framed whatever the bytes are (a raw-byte bound would let non-ASCII output grow four
/// times, past [`MAX_REPLY`], and an agent could end the run with a burst of such output).
pub fn escape_tail(raw: &[u8], budget: usize) -> String {
    let mut pieces: Vec<String> = Vec::new();
    let mut used = 0;
    for &b in raw.iter().rev() {
        let piece = match b {
            0x20..=0x7e if b != b'\\' => (b as char).to_string(),
            b'\n' => "\\n".to_string(),
            _ => format!("\\x{b:02x}"),
        };
        if used + piece.len() > budget {
            break;
        }
        used += piece.len();
        pieces.push(piece);
    }
    pieces.iter().rev().map(String::as_str).collect()
}

/// A frame: 4 bytes big-endian length, then the bytes. Refused above `max`.
pub fn encode(body: &[u8], max: usize) -> Result<Vec<u8>, String> {
    if body.len() > max {
        return Err(format!("frame of {} bytes is over {max}", body.len()));
    }
    let mut v = Vec::with_capacity(4 + body.len());
    v.extend_from_slice(&(body.len() as u32).to_be_bytes());
    v.extend_from_slice(body);
    Ok(v)
}

/// Read one frame of at most `max` bytes. `Ok(None)` on a clean end of stream before any byte; a
/// timeout before any byte is idle (propagated as it is). Once a byte has been consumed, any
/// failure, a timeout included, is an `UnexpectedEof` "partial frame": the stream can no longer be
/// trusted to be in sync, and the server ends the run with `control blocked`.
pub fn read_frame(r: &mut impl Read, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    if r.read(&mut len[..1])? == 0 {
        return Ok(None);
    }
    let partial =
        |e: io::Error| io::Error::new(io::ErrorKind::UnexpectedEof, format!("partial frame: {e}"));
    r.read_exact(&mut len[1..]).map_err(partial)?;
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 || n > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {n} (max {max})"),
        ));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body).map_err(partial)?;
    Ok(Some(body))
}

pub fn write_frame(w: &mut impl Write, body: &[u8], max: usize) -> io::Result<()> {
    let f = encode(body, max).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    w.write_all(&f)?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_parse_and_are_bounded() {
        let r = parse_request(br#"{"k":"start-episode","launch":"nanocodex","episode":1,"prompt":"p","woke":["mine"]}"#)
            .unwrap();
        assert_eq!(
            r,
            Request::StartEpisode {
                launch: "nanocodex".into(),
                episode: 1,
                prompt: "p".into(),
                woke: vec!["mine".into()]
            }
        );
        assert_eq!(
            parse_request(br#"{"k":"status","episode":3}"#).unwrap(),
            Request::Status { episode: 3 }
        );
        let big = format!(
            r#"{{"k":"start-episode","launch":"x","episode":1,"prompt":"{}"}}"#,
            "p".repeat(MAX_PROMPT + 1)
        );
        assert!(parse_request(big.as_bytes()).unwrap_err().contains("over 32768"));
        assert!(parse_request(
            br#"{"k":"start-episode","launch":"/bin/sh","episode":1,"prompt":""}"#
        )
        .unwrap_err()
        .contains("plain name"));
        assert!(parse_request(
            br#"{"k":"start-episode","launch":"x","episode":1,"prompt":"","woke":["secrets"]}"#
        )
        .unwrap_err()
        .contains("unknown woke"));
        assert!(parse_request(br#"{"k":"episode-result","episode":1,"why":"a\u0007b","moves":0}"#)
            .unwrap_err()
            .contains("control"));
    }

    #[test]
    fn strict_shapes_refuse() {
        assert!(parse_request(br#"[{"k":"status","episode":1}]"#)
            .unwrap_err()
            .contains("not a JSON object"));
        assert!(parse_request(br#"{"k":"status","episode":1,"path":"/x"}"#)
            .unwrap_err()
            .contains("unknown field"));
        assert!(parse_request(br#"{"k":"status","episode":1,"episode":2}"#)
            .unwrap_err()
            .contains("duplicate"));
        assert!(
            parse_request(br#"{"k":"status","episode":1} "#).is_ok(),
            "trailing whitespace is fine"
        );
        assert!(parse_request(br#"{"k":"status","episode":1}{}"#).unwrap_err().contains("after"));
        assert!(parse_request(br#"{"k":"launch","argv":["/bin/sh"]}"#)
            .unwrap_err()
            .contains("unknown field \"launch\""));
        assert!(parse_reply(br#"{"k":"started","episode":1,"extra":1}"#)
            .unwrap_err()
            .contains("unknown field"));
        let non_ascii = "{\"k\":\"state\",\"episode\":1,\"state\":\"running\",\"output_tail\":\"\u{e9}\",\"truncated\":false}";
        assert!(parse_reply(non_ascii.as_bytes()).is_err());
    }

    #[test]
    fn replies_round_trip() {
        let s = Reply::State {
            episode: 2,
            state: EpisodeState::Deadline,
            exit_code: None,
            signal: Some(9),
            output_tail: escape_tail(b"ok\n\xffbudget_exhausted", TAIL),
            truncated: true,
        };
        let bytes = serde_json::to_vec(&s).unwrap();
        assert_eq!(parse_reply(&bytes).unwrap(), s);
        assert_eq!(escape_tail(b"a\\b\n\x01", 100), "a\\x5cb\\n\\x01");
        assert_eq!(escape_tail(b"0123456789", 4), "6789");
    }

    #[test]
    fn frames_are_length_prefixed_and_bounded() {
        let f = encode(b"{}", 16).unwrap();
        assert_eq!(f, [0, 0, 0, 2, b'{', b'}']);
        assert!(encode(&[0u8; 17], 16).is_err());
        let mut cur = io::Cursor::new(f.clone());
        assert_eq!(read_frame(&mut cur, 16).unwrap(), Some(b"{}".to_vec()));
        assert_eq!(read_frame(&mut cur, 16).unwrap(), None, "clean end");
        let mut partial = io::Cursor::new(vec![0, 0, 0, 5, b'{']);
        assert_eq!(read_frame(&mut partial, 16).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        let mut huge = io::Cursor::new(vec![0, 1, 0, 0]);
        assert_eq!(read_frame(&mut huge, 16).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let mut zero = io::Cursor::new(vec![0, 0, 0, 0]);
        assert_eq!(read_frame(&mut zero, 16).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let mut out = Vec::new();
        write_frame(&mut out, b"{}", 16).unwrap();
        assert_eq!(out, f);
    }

    /// A reader that yields `give` bytes, then times out, as a socket with a read timeout does.
    struct Stalls {
        give: Vec<u8>,
    }
    impl Read for Stalls {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.give.is_empty() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "read timed out"));
            }
            let n = buf.len().min(self.give.len());
            buf[..n].copy_from_slice(&self.give[..n]);
            self.give.drain(..n);
            Ok(n)
        }
    }

    #[test]
    fn a_timeout_after_the_first_byte_is_a_partial_frame_not_idle() {
        let mut idle = Stalls { give: vec![] };
        assert_eq!(read_frame(&mut idle, 16).unwrap_err().kind(), io::ErrorKind::TimedOut, "idle");
        let mut mid = Stalls { give: vec![0, 0] };
        let e = read_frame(&mut mid, 16).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "{e}");
        assert!(e.to_string().contains("partial frame"));
        let mut mid_body = Stalls { give: vec![0, 0, 0, 5, b'{'] };
        assert_eq!(read_frame(&mut mid_body, 16).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn the_worst_case_output_tail_still_frames_under_the_reply_bound() {
        // every byte non-printable: each escapes to four characters, and the backslashes double
        // again under JSON; the budget is on the escaped form, so the reply always fits
        for worst in [vec![0xffu8; 3 * TAIL], vec![b'\\'; 3 * TAIL], vec![0x1bu8; TAIL + 1]] {
            let tail = escape_tail(&worst, TAIL);
            assert!(tail.len() <= TAIL, "{}", tail.len());
            let r = Reply::State {
                episode: u32::MAX,
                state: EpisodeState::ProofFailed,
                exit_code: Some(i32::MIN),
                signal: Some(i32::MAX),
                output_tail: tail,
                truncated: true,
            };
            let bytes = serde_json::to_vec(&r).unwrap();
            assert!(bytes.len() + 4 <= MAX_REPLY, "{} bytes", bytes.len());
            assert!(encode(&bytes, MAX_REPLY).is_ok());
            assert_eq!(parse_reply(&bytes).unwrap(), r);
        }
        assert_eq!(escape_tail(b"abc", 2), "bc", "the last characters are kept");
        assert_eq!(escape_tail(b"a\xff", 4), "\\xff", "a piece that does not fit is dropped whole");
        assert_eq!(escape_tail(b"a\xff", 5), "a\\xff");
    }
}
