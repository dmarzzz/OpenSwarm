//! The little HTTP/1.1 the edge needs: bounded head reads, request parsing, target checks,
//! edge-made replies. Everything that arrives from a guest is hostile; every function here fails
//! closed.

use std::time::Duration;

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::{timeout_at, Instant},
};

/// Headers a request may carry; more is refused as an oversized head.
pub const MAX_HEADERS: usize = 64;

#[derive(Debug, PartialEq)]
pub enum ReadErr {
    /// No `\r\n\r\n` within the head limit.
    TooLarge,
    /// Peer went quiet past the deadline.
    Timeout,
    /// Peer closed mid-head.
    Eof,
    Io,
}

/// Reads until `buf` holds a full head (ending `\r\n\r\n`) and returns its length. `Ok(None)`: the
/// peer closed before sending any byte. Bytes after the head stay in `buf`. Each read waits at most
/// `idle`, and never past `deadline`.
pub async fn read_head<R: AsyncRead + Unpin>(
    r: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
    idle: Duration,
    deadline: Instant,
) -> Result<Option<usize>, ReadErr> {
    let mut scanned: usize = 0;
    loop {
        if let Some(i) = find_end(&buf[scanned.saturating_sub(3)..]) {
            let end = scanned.saturating_sub(3) + i + 4;
            return if end > max { Err(ReadErr::TooLarge) } else { Ok(Some(end)) };
        }
        scanned = buf.len();
        if buf.len() >= max {
            return Err(ReadErr::TooLarge);
        }
        let until = deadline.min(Instant::now() + idle);
        let mut chunk = [0u8; 4096];
        let want = chunk.len().min(max + 4 - buf.len());
        match timeout_at(until, r.read(&mut chunk[..want])).await {
            Err(_) => return Err(ReadErr::Timeout),
            Ok(Err(_)) => return Err(ReadErr::Io),
            Ok(Ok(0)) if buf.is_empty() => return Ok(None),
            Ok(Ok(0)) => return Err(ReadErr::Eof),
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

fn find_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n")
}

/// A parsed request head, owned.
#[derive(Debug)]
pub struct ReqHead {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, PartialEq)]
pub enum ParseErr {
    Malformed,
    TooManyHeaders,
    Version,
}

pub fn parse_request(head: &[u8]) -> Result<ReqHead, ParseErr> {
    let mut hs = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut hs);
    match req.parse(head) {
        Ok(httparse::Status::Complete(n)) if n == head.len() => {}
        Err(httparse::Error::TooManyHeaders) => return Err(ParseErr::TooManyHeaders),
        _ => return Err(ParseErr::Malformed),
    }
    if req.version != Some(1) {
        return Err(ParseErr::Version);
    }
    let (Some(method), Some(target)) = (req.method, req.path) else {
        return Err(ParseErr::Malformed)
    };
    Ok(ReqHead {
        method: method.to_string(),
        target: target.to_string(),
        headers: req
            .headers
            .iter()
            .map(|h| (h.name.to_ascii_lowercase(), h.value.to_vec()))
            .collect(),
    })
}

impl ReqHead {
    pub fn get(&self, name: &str) -> impl Iterator<Item = &[u8]> {
        self.headers.iter().filter(move |(n, _)| n == name).map(|(_, v)| v.as_slice())
    }

    /// Whether any `connection` header lists `token`.
    pub fn connection_has(&self, token: &str) -> bool {
        self.get("connection").any(|v| {
            v.split(|&b| b == b',').any(|t| t.trim_ascii().eq_ignore_ascii_case(token.as_bytes()))
        })
    }

    /// The body length: `Ok(0)` without `content-length`; `Err` on any `transfer-encoding` (we take
    /// only sized bodies, which closes request smuggling) or on a missing,
    /// duplicated-and-different or non-decimal length.
    pub fn content_length(&self) -> Result<u64, BodyErr> {
        if self.get("transfer-encoding").next().is_some() {
            return Err(BodyErr::Chunked);
        }
        let mut len = None;
        for v in self.get("content-length") {
            if v.is_empty() || v.len() > 19 || !v.iter().all(u8::is_ascii_digit) {
                return Err(BodyErr::Bad);
            }
            let n: u64 = std::str::from_utf8(v)
                .map_err(|_| BodyErr::Bad)?
                .parse()
                .map_err(|_| BodyErr::Bad)?;
            if len.is_some_and(|l| l != n) {
                return Err(BodyErr::Bad);
            }
            len = Some(n);
        }
        Ok(len.unwrap_or(0))
    }
}

#[derive(Debug, PartialEq)]
pub enum BodyErr {
    Chunked,
    Bad,
}

/// The path part of an origin-form target, or `None` if the target is anything else or could mean a
/// different path to a more lenient parser upstream (dot segments, empty segments, any percent
/// escape, backslash, fragment). Percent escapes are refused outright: the edge routes on these
/// exact bytes and forwards them unchanged, so an upstream that decodes `/world/%77ait` to
/// `/world/wait` would otherwise see a route the edge did not classify.
pub fn clean_path(target: &str) -> Option<&str> {
    let path = target.split_once('?').map_or(target, |(p, _)| p);
    if !path.starts_with('/') || path.contains('\\') || target.contains('#') {
        return None;
    }
    if path.contains('%') {
        return None;
    }
    if path.len() > 1 && path[1..].split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    Some(path)
}

/// A reply the edge makes itself, JSON body.
pub fn reply(status: u16, body: &str, extra: &[(&str, String)], close: bool) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
        reason(status),
        body.len()
    );
    for (k, v) in extra {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    if close {
        out.push_str("connection: close\r\n");
    }
    out.push_str("\r\n");
    out.push_str(body);
    out.into_bytes()
}

pub fn error_body(msg: &str) -> String {
    serde_json::json!({"ok": false, "error": msg}).to_string()
}

pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Content Too Large",
        417 => "Expectation Failed",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

/// Response framing from the upstream head.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Framing {
    Length(u64),
    /// Chunked: passed through verbatim; the upstream closes after it (we send `connection: close`
    /// upstream).
    Chunked,
    /// No body (1xx/204/304).
    Empty,
    /// Until the upstream closes; the client connection closes after it.
    Close,
}

#[derive(Debug)]
pub struct RespHead {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, Vec<u8>)>,
}

pub fn parse_response(head: &[u8]) -> Option<RespHead> {
    let mut hs = [httparse::EMPTY_HEADER; 128];
    let mut resp = httparse::Response::new(&mut hs);
    match resp.parse(head) {
        Ok(httparse::Status::Complete(n)) if n == head.len() => {}
        _ => return None,
    }
    Some(RespHead {
        status: resp.code?,
        reason: resp.reason.unwrap_or("").to_string(),
        headers: resp
            .headers
            .iter()
            .map(|h| (h.name.to_ascii_lowercase(), h.value.to_vec()))
            .collect(),
    })
}

impl RespHead {
    /// A server-sent-event stream (`content-type: text/event-stream`): no total time cap once it
    /// starts.
    pub fn is_event_stream(&self) -> bool {
        self.headers.iter().any(|(n, v)| {
            n == "content-type" &&
                v.split(|&b| b == b';')
                    .next()
                    .is_some_and(|m| m.trim_ascii().eq_ignore_ascii_case(b"text/event-stream"))
        })
    }

    pub fn framing(&self) -> Option<Framing> {
        if (100..200).contains(&self.status) || self.status == 204 || self.status == 304 {
            return Some(Framing::Empty);
        }
        if let Some((_, te)) = self.headers.iter().find(|(n, _)| n == "transfer-encoding") {
            let last = te.rsplit(|&b| b == b',').next().unwrap_or(&[]).trim_ascii();
            return last.eq_ignore_ascii_case(b"chunked").then_some(Framing::Chunked);
        }
        let mut len = None;
        for (_, v) in self.headers.iter().filter(|(n, _)| n == "content-length") {
            let n: u64 = std::str::from_utf8(v).ok()?.trim().parse().ok()?;
            if len.is_some_and(|l| l != n) {
                return None;
            }
            len = Some(n);
        }
        Some(len.map_or(Framing::Close, Framing::Length))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(clean_path("/world/view?since_msg=3"), Some("/world/view"));
        assert_eq!(clean_path("/mcp"), Some("/mcp"));
        for bad in [
            "world/x",
            "http://evil/world/x",
            "/world/../v1/models",
            "/world/./x",
            "/world//x",
            "/world/%2e%2e/v1",
            "/world/a%2Fb",
            "/world/%77ait",
            "/v1/%6dodels",
            "/world\\x",
            "/world/x#f",
            "/world/",
        ] {
            assert_eq!(clean_path(bad), None, "{bad}");
        }
    }

    #[test]
    fn lengths() {
        let h = |hs: &[(&str, &str)]| ReqHead {
            method: "POST".into(),
            target: "/".into(),
            headers: hs.iter().map(|(k, v)| (k.to_string(), v.as_bytes().to_vec())).collect(),
        };
        assert_eq!(h(&[]).content_length(), Ok(0));
        assert_eq!(h(&[("content-length", "12")]).content_length(), Ok(12));
        assert_eq!(
            h(&[("content-length", "12"), ("content-length", "12")]).content_length(),
            Ok(12)
        );
        assert_eq!(
            h(&[("content-length", "12"), ("content-length", "13")]).content_length(),
            Err(BodyErr::Bad)
        );
        assert_eq!(h(&[("content-length", "+1")]).content_length(), Err(BodyErr::Bad));
        assert_eq!(
            h(&[("content-length", "99999999999999999999")]).content_length(),
            Err(BodyErr::Bad)
        );
        assert_eq!(h(&[("transfer-encoding", "chunked")]).content_length(), Err(BodyErr::Chunked));
    }

    #[test]
    fn requests() {
        assert!(parse_request(b"GET /x HTTP/1.1\r\nHost: a\r\n\r\n").is_ok());
        assert_eq!(parse_request(b"GET /x HTTP/1.0\r\n\r\n").unwrap_err(), ParseErr::Version);
        assert_eq!(
            parse_request(b"GET /x HTTP/1.1\r\nbad header\r\n\r\n").unwrap_err(),
            ParseErr::Malformed
        );
    }
}
