//! One HTTP/1.1 exchange over a unix socket (`connection: close`): how the orchestrator talks to
//! the world server's control socket and checks the gateway's. Bounded in time and size; only
//! `content-length` bodies.

use std::{path::Path, time::Duration};

use anyhow::{bail, Context, Result};
use openswarm_service_auth::{connect_checked, ExpectedPeer};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::Instant,
};

const MAX_REPLY: u64 = 1 << 20;

/// Development exchange with an explicitly selected same-UID server policy.
pub async fn call(
    sock: &Path,
    method: &str,
    path: &str,
    body: &str,
    limit: Duration,
) -> Result<(u16, Vec<u8>)> {
    call_checked(sock, ExpectedPeer::development_current()?, method, path, body, limit).await
}

/// `(status, body)` after checking the connected server against a trusted deployment's UID.
/// No HTTP headers or body bytes are written before authentication. The deadline covers the
/// connection, request and complete bounded reply; cancellation drops the socket.
pub async fn call_checked(
    sock: &Path,
    expected: ExpectedPeer,
    method: &str,
    path: &str,
    body: &str,
    limit: Duration,
) -> Result<(u16, Vec<u8>)> {
    let deadline = Instant::now() + limit;
    tokio::time::timeout_at(deadline, exchange(sock, expected, method, path, body, deadline))
        .await
        .with_context(|| {
            format!("{method} {path} on {}: no answer within {} s", sock.display(), limit.as_secs())
        })?
}

/// `(status, JSON body)`; a body that is not JSON is an error.
pub async fn json(
    sock: &Path,
    method: &str,
    path: &str,
    body: &str,
    limit: Duration,
) -> Result<(u16, Value)> {
    let (status, b) = call(sock, method, path, body, limit).await?;
    let v = serde_json::from_slice(&b).with_context(|| {
        format!("{method} {path}: not JSON: {:?}", String::from_utf8_lossy(&b[..b.len().min(200)]))
    })?;
    Ok((status, v))
}

async fn exchange(
    sock: &Path,
    expected: ExpectedPeer,
    method: &str,
    path: &str,
    body: &str,
    deadline: Instant,
) -> Result<(u16, Vec<u8>)> {
    let mut s = connect_checked(sock, expected, deadline)
        .await
        .with_context(|| format!("authenticate service {}", sock.display()))?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nhost: openswarm\r\nconnection: close\r\ncontent-type: application/json\r\n\
         content-length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await?;
    s.write_all(body.as_bytes()).await?;
    let mut raw = Vec::new();
    (&mut s).take(MAX_REPLY + 1).read_to_end(&mut raw).await?;
    if raw.len() as u64 > MAX_REPLY {
        bail!("{method} {path}: a reply over {MAX_REPLY} bytes");
    }
    parse(&raw)
}

fn parse(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").context("a reply without a head")?;
    let head = std::str::from_utf8(&raw[..end]).context("a reply head that is not UTF-8")?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.strip_prefix("HTTP/1.1 "))
        .and_then(|l| l.get(..3))
        .and_then(|c| c.parse::<u16>().ok())
        .context("a reply without an HTTP/1.1 status line")?;
    let mut len = None;
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        if k == "transfer-encoding" {
            bail!("a chunked reply (only content-length bodies are read)");
        }
        if k == "content-length" {
            len = Some(v.parse::<usize>().context("a bad content-length")?);
        }
    }
    let body = &raw[end + 4..];
    let body = match len {
        Some(n) if n <= body.len() => &body[..n],
        Some(n) => bail!("a reply body of {} bytes, {n} announced", body.len()),
        None => body,
    };
    Ok((status, body.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::net::UnixListener;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn listener() -> (UnixListener, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "os-peer-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        (UnixListener::bind(&path).unwrap(), path)
    }

    #[tokio::test]
    async fn impostor_receives_no_request_bytes() {
        let (listener, path) = listener();
        let own = ExpectedPeer::development_current().unwrap().uid();
        let wrong = ExpectedPeer::development(own ^ 1).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut bytes))
                .await
                .unwrap()
                .unwrap();
            bytes
        });
        let result = call_checked(
            &path,
            wrong,
            "POST",
            "/control/open",
            "private-body",
            Duration::from_secs(2),
        )
        .await;
        let failure = result.unwrap_err();
        assert!(failure.chain().any(|e| matches!(
            e.downcast_ref::<openswarm_service_auth::AuthError>(),
            Some(openswarm_service_auth::AuthError::PeerUidMismatch { expected, actual })
                if *expected == wrong.uid() && *actual == own
        )));
        assert!(server.await.unwrap().is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn authenticated_server_can_return_a_refusal() {
        let (listener, path) = listener();
        let expected = ExpectedPeer::development_current().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"GET /control/state HTTP/1.1\r\n"));
            stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 2\r\n\r\n{}")
                .await
                .unwrap();
        });
        let response =
            call_checked(&path, expected, "GET", "/control/state", "", Duration::from_secs(2))
                .await
                .unwrap();
        assert_eq!(response, (403, b"{}".to_vec()));
        server.await.unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn replies() {
        let (s, b) = parse(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}junk").unwrap();
        assert_eq!((s, b.as_slice()), (200, b"{}".as_slice()));
        let (s, b) = parse(b"HTTP/1.1 401 Unauthorized\r\n\r\nno").unwrap();
        assert_eq!((s, b.as_slice()), (401, b"no".as_slice()));
        assert!(parse(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n").is_err());
        assert!(parse(b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n{}").is_err());
        assert!(parse(b"garbage").is_err());
    }
}
