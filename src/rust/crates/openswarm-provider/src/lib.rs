//! openswarm-provider: the provider of the live API `openswarm.events/1`
//! (`src/docs/specs/LIVE_API.md`), the read-only HTTP face of a host's runs.
//!
//! `openswarm provider` serves what the collector (`openswarm-collector`) wrote under
//! `<runs>/<rid>/live/` to a viewer: the stream up to the committed cursor, the row, the snapshot,
//! the call bodies and the performance samples. It depends on `openswarm-collector` for the file
//! layout and the shared projections and on nothing else in the workspace; the collector and the
//! orchestrator never depend on it.
//!
//! ```text
//!   viewer ──GET /v1/runs/{rid}/stream──► provider ──► live/stream.jsonl up to cursor.json ──► SSE
//!          ──GET /v1/runs/{rid}, /plan, /events, /bundle, /calls/{call}, /state──► live/
//!          ──GET /v1/host, /v1/watch, /v1/perf/*──► across every run        nothing flows back
//! ```
//!
//! A [`Provider`] with its [`Config`] handles one request; [`serve_tcp`] binds loopback TCP and
//! refuses any other address, [`serve_unix`] a unix socket (the native profile). [`provider`]
//! lists every file it opens; [`stream`] and [`sse`] page and stream the events; [`calls`],
//! [`state`] and [`perf`] serve the projections; [`bundle`] builds the sealed run's tarball in
//! memory, up to [`bundle::MAX_BYTES`]; [`files`], [`http`] and [`log`] are the file, HTTP and
//! logging plumbing.
//!
//! Routes: `/v1/host`, `/v1/watch?state=`, `/v1/runs/{rid}` (`?head=N`), `/v1/runs/{rid}/plan`,
//! `/v1/runs/{rid}/events?since=&limit=`, `/v1/runs/{rid}/stream?snapshot=1`,
//! `/v1/runs/{rid}/bundle`, `/v1/runs/{rid}/calls/{call}`, `/v1/runs/{rid}/state?at=`, and across
//! every run
//! `/v1/perf/samples`, `/v1/perf/summary` and `/v1/perf/metrics` (over the rows of
//! `scripts/perf/extract.py` the collector wrote). Errors are `application/problem+json`; the 404s
//! of `/calls/{call}` and `/state` also carry `error` (`not recorded`, `not yet`, `gap`).
//!
//! Boundaries. Routes are `GET` or `HEAD` and the provider holds no replay state. The only
//! producer records it opens are a sealed run's `manifest.json` (the bundle's digest table) and
//! its `bodies.jsonl` when the manifest lists it, copied into the bundle; never the raw manifest
//! or full agent logs. Loopback TCP carries a `Host` check against DNS rebinding and no CORS
//! headers; a remote watcher uses `ssh -L`. At most [`provider::MAX_CONNECTIONS`] connections, a
//! header read timeout of 30 s and a page of [`provider::PAGE`] events bound each request. No
//! gzip or brotli: the workspace has no compression crate.

pub mod bundle;
pub mod calls;
pub mod files;
pub mod http;
pub mod log;
pub mod perf;
pub mod provider;
pub mod sse;
pub mod state;
pub mod stream;

use std::{convert::Infallible, future::Future, io, sync::Arc, time::Duration};

use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, UnixListener},
    task::JoinSet,
};

pub use provider::{archive_idle, Config, Provider};

const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// Serve `p` on a loopback TCP listener until `shutdown` resolves. Refuses a listener that is
/// not on a loopback address.
pub async fn serve_tcp(
    p: Arc<Provider>,
    l: TcpListener,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let addr = l.local_addr()?;
    if !addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the provider binds loopback only; reach it with ssh -L",
        ));
    }
    serve(p, shutdown, || async { l.accept().await.map(|(s, _)| s) }).await
}

/// Serve `p` on a unix socket listener until `shutdown` resolves.
pub async fn serve_unix(
    p: Arc<Provider>,
    l: UnixListener,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    serve(p, shutdown, || async { l.accept().await.map(|(s, _)| s) }).await
}

async fn serve<S, A, F>(
    p: Arc<Provider>,
    shutdown: impl Future<Output = ()>,
    accept: A,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    A: Fn() -> F,
    F: Future<Output = io::Result<S>>,
{
    let mut conns = JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => break,
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
            r = accept() => match r {
                Ok(s) if conns.len() < provider::MAX_CONNECTIONS => {
                    conns.spawn(connection(p.clone(), s));
                }
                Ok(s) => drop(s),
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
        }
    }
    p.stop();
    conns.abort_all();
    while conns.join_next().await.is_some() {}
    Ok(())
}

async fn connection<S>(p: Arc<Provider>, s: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let svc = service_fn(move |req| {
        let p = p.clone();
        async move { Ok::<_, Infallible>(p.handle(req).await) }
    });
    let conn = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        // some clients look headers up case-sensitively (`Content-Type`)
        .title_case_headers(true)
        .max_buf_size(32 * 1024)
        .serve_connection(TokioIo::new(s), svc);
    if let Err(e) = conn.await {
        tracing::debug!(error = %e, "connection ended");
    }
}

#[cfg(test)]
mod tests;
