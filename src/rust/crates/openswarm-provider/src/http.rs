//! HTTP plumbing: reply bodies, `application/problem+json`, queries and byte ranges.

use std::convert::Infallible;

use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt as _, Full};
use hyper::{
    header::{HeaderValue, CACHE_CONTROL, CONTENT_TYPE},
    Response, StatusCode,
};
use serde_json::{json, Value};

/// A reply body: a whole buffer or a stream.
pub type Body = BoxBody<Bytes, Infallible>;
/// A reply.
pub type Out = Response<Body>;

/// `Cache-Control` on every read under a sealed run (SPEC §3.6).
pub const IMMUTABLE: &str = "public, max-age=31536000, immutable";
/// `Cache-Control` on everything else.
pub const NO_CACHE: &str = "no-cache";

/// A whole reply of `ctype`.
pub fn bytes_out(status: u16, ctype: &'static str, body: Bytes) -> Out {
    let mut r = Response::new(Full::new(body).map_err(|e| match e {}).boxed());
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    r.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(ctype));
    r
}

/// A JSON reply.
pub fn json_out(status: u16, v: &Value) -> Out {
    let mut body = serde_json::to_vec(v).unwrap_or_default();
    body.push(b'\n');
    bytes_out(status, "application/json", body.into())
}

/// An `application/problem+json` error (RFC 9457). `code` is a short stable name such as
/// `live-off`; it is the `title` and the tail of the `type`.
pub fn problem(status: u16, code: &str, detail: &str) -> Out {
    let v = json!({
        "type": format!("urn:openswarm:live:{code}"),
        "title": code,
        "status": status,
        "detail": detail,
    });
    let mut body = serde_json::to_vec(&v).unwrap_or_default();
    body.push(b'\n');
    let mut r = bytes_out(status, "application/problem+json", body.into());
    r.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// A refusal on its way to becoming a [`problem`] reply: small, so `Result`s stay cheap.
#[derive(Debug)]
pub struct Refusal {
    /// The HTTP status.
    pub status: u16,
    /// The problem's short name.
    pub code: &'static str,
    /// What went wrong, for a person; never a path, an address or a secret.
    pub detail: String,
}

impl Refusal {
    /// A refusal.
    pub fn new(status: u16, code: &'static str, detail: impl Into<String>) -> Refusal {
        Refusal { status, code, detail: detail.into() }
    }

    /// The reply.
    pub fn out(self) -> Out {
        problem(self.status, self.code, &self.detail)
    }
}

/// Set `Cache-Control`: immutable when `sealed`, else `no-cache`.
pub fn cache(mut r: Out, sealed: bool) -> Out {
    let v = if sealed { IMMUTABLE } else { NO_CACHE };
    r.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static(v));
    r
}

/// The query's `key=value` pairs, percent-decoded (`+` is a space). Pairs that do not decode to
/// UTF-8 are dropped.
pub fn query(q: Option<&str>) -> Vec<(String, String)> {
    q.unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            Some((decode(k)?, decode(v)?))
        })
        .collect()
}

/// The first value of `key`, if any and not empty.
pub fn get<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
    q.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
}

fn decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = b.get(i + 1..i + 3)?;
                out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// A `Range` header against a body of `len` bytes.
#[derive(Debug, PartialEq, Eq)]
pub enum Range {
    /// No range, or one this server does not honour (several ranges, another unit): the whole
    /// body.
    Whole,
    /// The inclusive byte range `start..=end`.
    Part(u64, u64),
    /// A range outside the body: `416`.
    Unsatisfiable,
}

/// Parse a single `bytes=` range (RFC 9110 §14.1.2): `a-b`, `a-` or `-n`.
pub fn range(header: Option<&str>, len: u64) -> Range {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return Range::Whole;
    };
    if spec.contains(',') {
        return Range::Whole;
    }
    let Some((a, b)) = spec.trim().split_once('-') else { return Range::Whole };
    let (a, b) = (a.trim(), b.trim());
    let parsed = match (a.is_empty(), b.is_empty()) {
        (true, true) => return Range::Whole,
        (true, false) => match b.parse::<u64>() {
            Ok(0) => return Range::Unsatisfiable,
            Ok(n) => Some((len.saturating_sub(n), len.saturating_sub(1))),
            Err(_) => return Range::Whole,
        },
        (false, _) => {
            let Ok(start) = a.parse::<u64>() else { return Range::Whole };
            let end = if b.is_empty() {
                len.saturating_sub(1)
            } else {
                match b.parse::<u64>() {
                    Ok(e) if e >= start => e.min(len.saturating_sub(1)),
                    _ => return Range::Whole,
                }
            };
            Some((start, end))
        }
    };
    match parsed {
        Some((s, e)) if len > 0 && s < len && s <= e => Range::Part(s, e),
        _ => Range::Unsatisfiable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(range(None, 100), Range::Whole);
        assert_eq!(range(Some("bytes=10-19"), 100), Range::Part(10, 19));
        assert_eq!(range(Some("bytes=90-"), 100), Range::Part(90, 99));
        assert_eq!(range(Some("bytes=-5"), 100), Range::Part(95, 99));
        assert_eq!(range(Some("bytes=50-500"), 100), Range::Part(50, 99));
        assert_eq!(range(Some("bytes=100-"), 100), Range::Unsatisfiable);
        assert_eq!(range(Some("bytes=0-1,5-6"), 100), Range::Whole);
        assert_eq!(range(Some("items=0-1"), 100), Range::Whole);
    }

    #[test]
    fn queries_decode() {
        let q = query(Some("state=live%2Cbooting&since=3&x"));
        assert_eq!(get(&q, "state"), Some("live,booting"));
        assert_eq!(get(&q, "since"), Some("3"));
        assert_eq!(get(&q, "x"), None);
    }
}
