//! HTTP plumbing shared by the three listeners: bodies, JSON replies, bounded body reads, queries,
//! the edge tag.

use std::{
    convert::Infallible,
    pin::Pin,
    sync::{atomic::Ordering, Arc},
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use http_body::{Body as _, Frame};
use http_body_util::{combinators::BoxBody, BodyExt, Full, Limited};
use hyper::{
    body::Incoming,
    header::{HeaderMap, HeaderValue, CONTENT_LENGTH, CONTENT_TYPE},
    service::service_fn,
    Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
};

use crate::core::Shared;

/// A reply body: a whole buffer, or a stream (server-sent events).
pub type Body = BoxBody<Bytes, Infallible>;
/// A reply.
pub type Out = Response<Body>;

const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest id the edge writes (agent and request).
const MAX_ID: usize = 128;

/// A JSON reply.
pub fn json_out(status: u16, v: &Value) -> Out {
    let mut body = serde_json::to_vec(v).unwrap_or_default();
    body.push(b'\n');
    bytes_out(status, "application/json", body.into())
}

/// A reply of `ctype`.
pub fn bytes_out(status: u16, ctype: &'static str, body: Bytes) -> Out {
    let mut r = Response::new(Full::new(body).map_err(|e| match e {}).boxed());
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    r.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(ctype));
    r
}

/// `{"ok": false, "error": why}`.
pub fn error(status: u16, why: &str) -> Out {
    json_out(status, &json!({"ok": false, "error": why}))
}

/// A streamed reply fed by a channel; the stream ends when the sender is dropped.
pub fn stream_out(ctype: &'static str, rx: mpsc::Receiver<Bytes>) -> Out {
    let mut r = Response::new(ChanBody { rx }.boxed());
    r.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(ctype));
    r.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    r
}

struct ChanBody {
    rx: mpsc::Receiver<Bytes>,
}

impl http_body::Body for ChanBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.rx.poll_recv(cx).map(|b| b.map(|b| Ok(Frame::data(b))))
    }
}

/// Why a body could not be read.
pub enum BodyError {
    /// Over the cap (413).
    TooLarge,
    /// Broken, or slower than 30 s (400).
    Bad,
}

/// Read a request body of at most `max` bytes (refused from `content-length` before reading when it
/// says more).
pub async fn read_body(req: Request<Incoming>, max: usize) -> Result<Bytes, BodyError> {
    let declared = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max as u64) || req.body().size_hint().lower() > max as u64 {
        return Err(BodyError::TooLarge);
    }
    match tokio::time::timeout(BODY_TIMEOUT, Limited::new(req.into_body(), max).collect()).await {
        Ok(Ok(b)) => Ok(b.to_bytes()),
        Ok(Err(e)) if e.is::<http_body_util::LengthLimitError>() => Err(BodyError::TooLarge),
        _ => Err(BodyError::Bad),
    }
}

/// The reply for a body that could not be read.
pub fn body_error(e: BodyError, max: usize) -> Out {
    match e {
        BodyError::TooLarge => error(413, &format!("the body is larger than {max} bytes")),
        BodyError::Bad => error(400, "the body could not be read"),
    }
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

/// `(agent, request)` from the edge's headers when the tag verifies (SPEC §3.2), else `None`.
pub fn identify(secret: &[u8], h: &HeaderMap) -> Option<(String, String)> {
    let get = |name: &str| {
        let v = h.get(name)?.to_str().ok()?;
        (!v.is_empty() && v.len() <= MAX_ID).then_some(v)
    };
    let id_ok = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-:/".contains(&b));
    let agent = get(openswarm_proto::HDR_AGENT).filter(|a| id_ok(a))?;
    let request = get(openswarm_proto::HDR_REQUEST).filter(|r| id_ok(r))?;
    let tag = get(openswarm_proto::HDR_TAG).filter(|t| t.len() == 64)?;
    openswarm_proto::tag::verify(secret, agent, request, tag)
        .then(|| (agent.to_string(), request.to_string()))
}

/// Serve one connection with `handle`, counting it in `shared.connections` while it is open.
pub fn spawn_conn<S, F, Fut>(shared: Arc<Shared>, stream: S, handle: F)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + Clone + 'static,
    Fut: std::future::Future<Output = Out> + Send + 'static,
{
    shared.connections.fetch_add(1, Ordering::Relaxed);
    tokio::spawn(async move {
        let svc = service_fn(move |req| {
            let h = handle.clone();
            async move { Ok::<_, Infallible>(h(req).await) }
        });
        let conn = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HEADER_TIMEOUT)
            .max_buf_size(32 * 1024)
            .serve_connection(TokioIo::new(stream), svc);
        if let Err(e) = conn.await {
            tracing::debug!(error = %e, "connection ended");
        }
        shared.connections.fetch_sub(1, Ordering::Relaxed);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_decodes_and_keeps_order() {
        let q = query(Some("topics=mine%2Cboard&since=3&channel=team%3Ax&from=&x"));
        assert_eq!(get(&q, "topics"), Some("mine,board"));
        assert_eq!(get(&q, "since"), Some("3"));
        assert_eq!(get(&q, "channel"), Some("team:x"));
        assert_eq!(get(&q, "from"), None);
        assert_eq!(get(&q, "x"), None);
        assert!(query(Some("a=%zz")).is_empty());
        assert!(query(Some("a=%ff")).is_empty());
        assert!(query(None).is_empty());
    }

    #[test]
    fn identify_needs_a_valid_tag() {
        let mut h = HeaderMap::new();
        let tag = openswarm_proto::tag::sign(b"s", "agent-1", "agent-1-1");
        h.insert("x-openswarm-agent", HeaderValue::from_static("agent-1"));
        h.insert("x-openswarm-request", HeaderValue::from_static("agent-1-1"));
        h.insert("x-openswarm-tag", HeaderValue::from_str(&tag).unwrap());
        assert_eq!(identify(b"s", &h), Some(("agent-1".into(), "agent-1-1".into())));
        assert_eq!(identify(b"t", &h), None);
        h.insert("x-openswarm-request", HeaderValue::from_static("agent-1-2"));
        assert_eq!(identify(b"s", &h), None);
        h.remove("x-openswarm-tag");
        assert_eq!(identify(b"s", &h), None);
    }
}
