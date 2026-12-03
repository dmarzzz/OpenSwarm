//! The observer API (SPEC §3.9): loopback TCP, read-only, no identity. It shows what the event
//! stream already says (and the standings, which the score events say too), never an agent's view.

use std::{fmt::Write as _, sync::Arc, time::Duration};

use bytes::Bytes;
use hyper::{body::Incoming, Method, Request};
use serde_json::json;
use tokio::sync::mpsc;

use crate::{
    core::{Handle, Shared},
    http::{bytes_out, error, get, json_out, query, stream_out, Out},
};

/// Most events one `GET /events` page carries; page on with `since` = the last `n`.
pub const EVENTS_PAGE: usize = 50_000;
const KEEPALIVE: Duration = Duration::from_secs(15);

/// The observer API.
pub struct Observer {
    /// Into the engine's thread (for `/state`).
    pub handle: Handle,
    /// Shared state.
    pub shared: Arc<Shared>,
}

impl Observer {
    /// Serve one request.
    pub async fn handle(self: Arc<Self>, req: Request<Incoming>) -> Out {
        if req.method() != Method::GET {
            return error(405, "the observer API is read-only");
        }
        let q = query(req.uri().query());
        let since = match get(&q, "since").map(|s| s.parse::<u64>()) {
            None => 0,
            Some(Ok(n)) => n,
            Some(Err(_)) => return error(400, "since must be an event number"),
        };
        let s = &self.shared;
        match req.uri().path() {
            "/health" => json_out(
                200,
                &json!({"ok": true, "task": s.task, "state": s.state(), "events": s.cursor(), "inputs": s.seq()}),
            ),
            "/state" => match self.handle.call(|c| c.observer_state()).await {
                Some(v) => json_out(200, &v),
                None => error(503, "the world server is stopping"),
            },
            "/events" => {
                // the read is file I/O (and, below the retained index, a scan): off the workers
                let feed = s.feed.clone();
                match tokio::task::spawn_blocking(move || feed.since(since, EVENTS_PAGE)).await {
                    Ok(Ok((body, _))) => bytes_out(200, "application/x-ndjson", body),
                    Ok(Err(e)) => error(500, &format!("events.jsonl: {e}")),
                    Err(_) => error(503, "the world server is stopping"),
                }
            }
            "/events/stream" => {
                let last = req
                    .headers()
                    .get("last-event-id")
                    .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
                self.stream(last.unwrap_or(since))
            }
            "/final" => match s.final_json() {
                Some(b) => bytes_out(200, "application/json", b),
                None => error(409, "the game has not closed yet"),
            },
            _ => error(404, "no such route"),
        }
    }

    /// Server-sent events from event `since + 1`: every event as `id: n` / `data: <json>`, live,
    /// until the game has closed and every event is sent.
    fn stream(&self, since: u64) -> Out {
        let (tx, rx) = mpsc::channel::<Bytes>(16);
        let feed = self.shared.feed.clone();
        let mut sub = feed.subscribe();
        tokio::spawn(async move {
            // a cursor past the published events starts at the newest (event numbers are never
            // skipped)
            let mut next = since.min(sub.borrow().0);
            if tx.send(Bytes::from_static(b": openswarm events\n\n")).await.is_err() {
                return;
            }
            loop {
                let (published, done) = *sub.borrow_and_update();
                while next < published {
                    let f = feed.clone();
                    let Ok(Ok((batch, n))) =
                        tokio::task::spawn_blocking(move || f.since(next, 512)).await
                    else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    let mut buf = String::with_capacity(batch.len() + 32 * n as usize);
                    for line in String::from_utf8_lossy(&batch).lines() {
                        next += 1;
                        let _ = write!(buf, "id: {next}\ndata: {line}\n\n");
                    }
                    if tx.send(buf.into()).await.is_err() {
                        return;
                    }
                }
                if done && next >= published {
                    return;
                }
                tokio::select! {
                    r = sub.changed() => if r.is_err() { return },
                    () = tokio::time::sleep(KEEPALIVE) => {
                        if tx.send(Bytes::from_static(b": keep-alive\n\n")).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        stream_out("text/event-stream", rx)
    }
}
