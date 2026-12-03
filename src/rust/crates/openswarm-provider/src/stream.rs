//! The two SSE routes: a run's stream (SPEC §4) and the watch (SPEC §3.3). Each client gets one
//! task that owns its position and ends when the client goes away, when the run is sealed and
//! everything is sent (the stream), or when the provider stops.
//!
//! **Stream.** `hello` first; then, with `snapshot=1` or an unretained `Last-Event-ID`, a
//! `snapshot` (its `id` is the seq it is at) and the events after it; with a retained
//! `Last-Event-ID` the events after that seq. Retained is everything in `stream.jsonl` up to the
//! cursor, `{from: 1, to: head}`. Without either, the stream starts after the head.
//!
//! **Slow clients.** Events already retained when the client connected are sent at the client's
//! pace: they are on disk, so a slow reader of history loses nothing. After that the client is
//! live, and its queue holds at most `queue_events` events not yet taken by the connection. When
//! new events do not fit, the client is behind: nothing more is queued until the queue drains to
//! half, then it gets `gap {fromSeq, toSeq}` and a `snapshot` at `toSeq`, and continues after it.

use std::{
    collections::{HashMap, HashSet},
    sync::{atomic::Ordering, Arc},
    time::Instant,
};

use bytes::Bytes;
use http_body_util::BodyExt as _;
use hyper::{
    header::{HeaderValue, CACHE_CONTROL, CONTENT_TYPE},
    Response,
};
use openswarm_collector::{
    collector::{now_ms, LIVE_DIR, SNAPSHOT},
    reduce::Reducer,
};
use serde_json::{json, Value};

use crate::{
    files,
    http::{problem, Out},
    log::kind_of,
    provider::{blocking, is_final, lock, Provider, EVENTS_SCHEMA},
    sse::{self, Queue, HEARTBEAT},
};

/// The most events read from disk for one queued chunk.
const BATCH: u64 = 1_024;

fn sse_out(body: sse::QueueBody) -> Out {
    let mut r = Response::new(body.boxed());
    let h = r.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    r
}

/// Counts a watcher while it is connected.
struct Watching(Arc<Provider>);

impl Watching {
    fn new(p: &Arc<Provider>) -> Watching {
        p.watchers.fetch_add(1, Ordering::Relaxed);
        Watching(p.clone())
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.0.watchers.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Where a stream starts.
#[derive(Debug, PartialEq, Eq)]
enum Start {
    /// At this seq.
    At(u64),
    /// With a snapshot, then the events after it.
    Snapshot,
}

/// `GET /v1/runs/{rid}/stream`.
pub async fn stream(p: Arc<Provider>, rid: String, last: Option<u64>, snapshot: bool) -> Out {
    let p2 = p.clone();
    let rid2 = rid.clone();
    let v = match blocking(move || p2.view(&rid2)).await.and_then(|r| r) {
        Ok(v) => v,
        Err(e) => return e.out(),
    };
    if v.row["live"] == false && !v.sealed {
        return problem(409, "live-off", "this run is not watched live; it streams once sealed");
    }
    let start = match last {
        Some(l) if l <= v.head => Start::At(l + 1),
        Some(_) => Start::Snapshot,
        None if snapshot => Start::Snapshot,
        None => Start::At(v.head + 1),
    };
    let hello = json!({
        "schema": EVENTS_SCHEMA,
        "rid": v.rid,
        "head": v.head,
        "retained": {"from": u64::from(v.head > 0), "to": v.head},
    });
    let (q, body) = sse::queue();
    let mut first = Vec::new();
    sse::frame(&mut first, None, "hello", hello.to_string().as_bytes());
    if q.push(first.into(), 1).is_err() {
        return sse_out(body);
    }
    tokio::spawn(run_stream(p, v.dir, start, v.head, q));
    sse_out(body)
}

/// The snapshot to send now: the collector's `snapshot.json` when it is at least at `min` and
/// within the log (exactly at the head once the run is sealed), else the log reduced at its
/// head. Returns its seq and body.
fn snapshot_now(p: &Provider, rid: &str, min: u64) -> Result<(u64, Value), String> {
    // `rid` here is the run directory's name; the row says the run's rid
    let row = p.row(rid).ok().flatten();
    let sealed = row.as_ref().is_some_and(is_final);
    let log = p.log(rid);
    let log = lock(&log);
    let head = log.head();
    if let Ok(Some((s, _))) = files::read_json::<Value>(&p.cfg.runs, &[rid, LIVE_DIR, SNAPSHOT]) &&
        let Some(h) = s["head"].as_u64() &&
        h >= min &&
        (!sealed || h == head) &&
        h <= head &&
        (h > 0 || head == 0)
    {
        return Ok((h, s));
    }
    if head == 0 {
        let rid = row.as_ref().and_then(|r| r["rid"].as_str()).unwrap_or(rid);
        return Ok((0, Reducer::new(rid, log.host()).snapshot().to_json()));
    }
    log.snapshot_at(head).map(|s| (head, s)).map_err(|e| e.to_string())
}

async fn run_stream(p: Arc<Provider>, rid: String, start: Start, hello_head: u64, q: Queue) {
    let _w = Watching::new(&p);
    let mut shut = p.shutdown.subscribe();
    let limit = p.cfg.queue_events.max(2);
    let mut next = match start {
        Start::At(n) => n,
        Start::Snapshot => {
            let (p2, r2) = (p.clone(), rid.clone());
            let Ok(Ok((h, s))) = blocking(move || snapshot_now(&p2, &r2, 0)).await else {
                return;
            };
            let mut b = Vec::new();
            sse::frame(&mut b, Some(h), "snapshot", s.to_string().as_bytes());
            if q.push(b.into(), 1).is_err() {
                return;
            }
            h + 1
        }
    };
    let mut live = next > hello_head;
    let mut behind: Option<u64> = None;
    let mut last_push = Instant::now();
    loop {
        if q.is_closed() || *shut.borrow() {
            return;
        }
        let (p2, r2) = (p.clone(), rid.clone());
        let Ok((head, sealed)) = blocking(move || {
            // the row first: the collector commits the last batch and its cursor before it writes
            // the sealed row, so a row read as sealed here means the refresh below sees every event
            let sealed = p2.row(&r2).ok().flatten().is_some_and(|r| is_final(&r));
            #[cfg(test)]
            if let Some(f) = lock(&p2.between).take() {
                f();
            }
            let log = p2.log(&r2);
            let mut log = lock(&log);
            // a cursor that cannot be read now keeps the last good head (one guard throughout)
            let head = match log.refresh() {
                Ok(h) => h,
                Err(_) => log.head(),
            };
            (head, sealed)
        })
        .await
        else {
            return;
        };
        if let Some(from) = behind {
            if q.queued() > limit / 2 {
                q.drained(p.cfg.poll).await;
                continue;
            }
            let (p2, r2) = (p.clone(), rid.clone());
            let min = from - 1;
            let Ok(Ok((h, s))) = blocking(move || snapshot_now(&p2, &r2, min)).await else {
                return;
            };
            let mut b = Vec::new();
            sse::frame(
                &mut b,
                None,
                "gap",
                json!({"fromSeq": from, "toSeq": h}).to_string().as_bytes(),
            );
            sse::frame(&mut b, Some(h), "snapshot", s.to_string().as_bytes());
            if q.push(b.into(), 2).is_err() {
                return;
            }
            next = h + 1;
            behind = None;
            last_push = Instant::now();
            continue;
        }
        if next <= head {
            let want = head.min(next + BATCH - 1);
            let mut to = want;
            if live {
                let room = limit.saturating_sub(q.queued()) as u64;
                if room == 0 {
                    behind = Some(next);
                    continue;
                }
                to = to.min(next + room - 1);
            } else if q.queued() >= limit / 2 {
                q.drained(p.cfg.poll).await;
                continue;
            }
            let (p2, r2) = (p.clone(), rid.clone());
            let Ok(Ok((raw, appended))) = blocking(move || {
                let log = p2.log(&r2);
                let log = lock(&log);
                let appended: Vec<Option<i64>> = (next..=to).map(|s| log.appended_at(s)).collect();
                log.read(next, to).map(|raw| (raw, appended))
            })
            .await
            else {
                return;
            };
            let (buf, n) = frames(&p, &raw, next, live.then_some(&appended[..]));
            if q.push(buf.into(), n).is_err() {
                return;
            }
            last_push = Instant::now();
            next = to + 1;
            if live && to < want {
                // the queue is full: the rest does not fit
                behind = Some(next);
                continue;
            }
            if !live && next > hello_head {
                live = true;
            }
            if next <= head {
                continue;
            }
        }
        if sealed && next > head {
            return;
        }
        if last_push.elapsed() >= p.cfg.heartbeat {
            if q.push(Bytes::from_static(HEARTBEAT), 0).is_err() {
                return;
            }
            last_push = Instant::now();
        }
        tokio::select! {
            () = tokio::time::sleep(p.cfg.poll) => {}
            _ = shut.changed() => return,
        }
    }
}

/// SSE messages for raw stream lines starting at `seq`. When live, `appended` holds the append time
/// of each line's batch (from `seq` on), and each event's lag, delivery − `appendedAt`, is
/// recorded.
fn frames(
    p: &Provider,
    raw: &[u8],
    mut seq: u64,
    appended: Option<&[Option<i64>]>,
) -> (Vec<u8>, usize) {
    let mut buf = Vec::with_capacity(raw.len() + raw.len() / 4);
    let mut n = 0;
    let now = now_ms();
    for line in raw.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let kind = kind_of(line).unwrap_or_else(|| "message".into());
        sse::frame(&mut buf, Some(seq), &kind, line);
        if let Some(at) = appended.and_then(|a| a.get(n).copied().flatten()) {
            p.record_lag(u64::try_from(now - at).unwrap_or(0));
        }
        seq += 1;
        n += 1;
    }
    (buf, n)
}

/// `GET /v1/watch?state=`: every matching row, then each change; `left` when a row stops
/// matching or its run disappears.
pub fn watch(p: Arc<Provider>, states: Vec<String>) -> Out {
    let (q, body) = sse::queue();
    tokio::spawn(run_watch(p, states, q));
    sse_out(body)
}

async fn run_watch(p: Arc<Provider>, states: Vec<String>, q: Queue) {
    let _w = Watching::new(&p);
    let mut shut = p.shutdown.subscribe();
    let mut sent: HashMap<String, u64> = HashMap::new();
    let mut last_push = Instant::now();
    loop {
        if q.is_closed() || *shut.borrow() {
            return;
        }
        let p2 = p.clone();
        let Ok(rows) = blocking(move || p2.rows()).await else { return };
        if q.queued() >= p.cfg.watch_queue.max(1) {
            // backed up: queue nothing and leave `sent` as it is, so the changes coalesce into
            // the rows sent once the client catches up
            tokio::select! {
                () = q.drained(p.cfg.watch_poll) => {}
                _ = shut.changed() => return,
            }
            continue;
        }
        let mut buf = Vec::new();
        let mut updates: Vec<(String, Option<u64>)> = Vec::new();
        let mut present = HashSet::new();
        for (rid, row) in rows {
            present.insert(rid.clone());
            let state = row["state"].as_str().unwrap_or_default();
            let matches = states.is_empty() || states.iter().any(|s| s == state);
            if matches {
                let rev = row["rev"].as_u64().unwrap_or(0);
                if sent.get(&rid).is_none_or(|&r| rev > r) {
                    sse::frame(&mut buf, None, "row", row.to_string().as_bytes());
                    updates.push((rid, Some(rev)));
                }
            } else if sent.contains_key(&rid) {
                let left = json!({"rid": rid, "state": state});
                sse::frame(&mut buf, None, "left", left.to_string().as_bytes());
                updates.push((rid, None));
            }
        }
        for rid in sent.keys().filter(|r| !present.contains(*r)) {
            sse::frame(&mut buf, None, "left", json!({"rid": rid}).to_string().as_bytes());
            updates.push((rid.clone(), None));
        }
        if !updates.is_empty() {
            if q.push(buf.into(), updates.len()).is_err() {
                return;
            }
            for (rid, rev) in updates {
                match rev {
                    Some(r) => sent.insert(rid, r),
                    None => sent.remove(&rid),
                };
            }
            last_push = Instant::now();
        } else if last_push.elapsed() >= p.cfg.heartbeat {
            if q.push(Bytes::from_static(HEARTBEAT), 0).is_err() {
                return;
            }
            last_push = Instant::now();
        }
        tokio::select! {
            () = tokio::time::sleep(p.cfg.watch_poll) => {}
            _ = shut.changed() => return,
        }
    }
}
