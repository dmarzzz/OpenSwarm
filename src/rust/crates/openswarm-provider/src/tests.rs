//! The routes against hand-written `live/` directories: resume, gaps, the cursor cap, watch rows,
//! `?head=`, live-off, the `Host` check and methods.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use http_body_util::BodyExt as _;
use hyper::{Method, Request};
use openswarm_collector::{
    event::{Event, Via},
    reduce::reduce,
};
use serde_json::{json, Value};

use crate::{http::Out, Config, Provider};

struct Runs(PathBuf);

impl Drop for Runs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn runs(test: &str) -> Runs {
    let p = std::env::temp_dir().join(format!("osw-provider-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    Runs(p)
}

fn ev(seq: u64, kind: &str) -> Event {
    let mut e = Event::new(kind, 1_000 + seq as i64, Via::Lifecycle);
    e.seq = seq;
    if kind == "run.plan" {
        e = e.with("live", true).with("spec", "t").with("agents", json!([]));
    }
    e
}

fn lines(rid: &str, from: u64, to: u64) -> String {
    (from..=to)
        .map(|s| {
            ev(s, if s == 1 { "run.plan" } else { "probe" }).to_json(rid, "h").to_string() + "\n"
        })
        .collect()
}

/// Write a run: `committed` events in the stream and the cursor, then `extra` uncommitted lines.
fn write_run(root: &Path, rid: &str, committed: u64, extra: u64, row: Value) {
    let live = root.join(rid).join("live");
    fs::create_dir_all(&live).unwrap();
    let body = lines(rid, 1, committed);
    let mut all = body.clone();
    all.push_str(&lines(rid, committed + 1, committed + extra));
    fs::write(live.join("stream.jsonl"), &all).unwrap();
    set_cursor(root, rid, committed, body.len() as u64);
    write_row(root, rid, row);
    let events: Vec<Event> =
        (1..=committed).map(|s| ev(s, if s == 1 { "run.plan" } else { "probe" })).collect();
    let snap = reduce(rid, "h", &events).to_json();
    fs::write(live.join("snapshot.json"), snap.to_string()).unwrap();
}

fn set_cursor(root: &Path, rid: &str, seq: u64, bytes: u64) {
    set_cursor_at(root, rid, seq, bytes, None);
}

/// The cursor, with `appendedAt` when given.
fn set_cursor_at(root: &Path, rid: &str, seq: u64, bytes: u64, at: Option<i64>) {
    let mut c = json!({"schema": "openswarm.collector-cursor/1", "seq": seq, "streamBytes": bytes,
        "host": "h", "rev": 1, "pipeline": {"held": [1, 2, 3]}});
    if let Some(at) = at {
        c["appendedAt"] = at.into();
    }
    let live = root.join(rid).join("live");
    fs::write(live.join(".c.tmp"), c.to_string()).unwrap();
    fs::rename(live.join(".c.tmp"), live.join("cursor.json")).unwrap();
}

fn write_row(root: &Path, rid: &str, row: Value) {
    let live = root.join(rid).join("live");
    fs::write(live.join(".r.tmp"), row.to_string()).unwrap();
    fs::rename(live.join(".r.tmp"), live.join("row.json")).unwrap();
}

fn append(root: &Path, rid: &str, from: u64, to: u64) {
    append_at(root, rid, from, to, None);
}

/// [`append`], the cursor saying the batch was appended `at`.
fn append_at(root: &Path, rid: &str, from: u64, to: u64, at: Option<i64>) {
    use std::io::Write as _;
    let p = root.join(rid).join("live/stream.jsonl");
    let mut f = fs::OpenOptions::new().append(true).open(&p).unwrap();
    f.write_all(lines(rid, from, to).as_bytes()).unwrap();
    let len = fs::metadata(&p).unwrap().len();
    set_cursor_at(root, rid, to, len, at);
}

fn row(rid: &str, state: &str, rev: u64) -> Value {
    json!({"rid": rid, "name": "t", "state": state, "rev": rev, "live": true, "digest": "sha256:ab"})
}

fn cfg(root: &Path) -> Config {
    let mut c = Config::new(root.to_path_buf());
    c.poll = Duration::from_millis(10);
    c.watch_poll = Duration::from_millis(10);
    c
}

async fn get(p: &Arc<Provider>, path: &str, headers: &[(&str, &str)]) -> Out {
    let mut b = Request::builder().method(Method::GET).uri(path);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    p.handle(b.body(()).unwrap()).await
}

async fn body(r: Out) -> Bytes {
    r.into_body().collect().await.unwrap().to_bytes()
}

/// `(id, event, data)` per SSE message, reading until `n` messages or `idle` without any.
async fn sse(r: &mut Out, n: usize, idle: Duration) -> Vec<(Option<u64>, String, Value)> {
    let mut out = Vec::new();
    let mut buf = String::new();
    while out.len() < n {
        let Ok(Some(Ok(f))) = tokio::time::timeout(idle, r.body_mut().frame()).await else { break };
        let Ok(d) = f.into_data() else { continue };
        buf.push_str(std::str::from_utf8(&d).unwrap());
        while let Some(i) = buf.find("\n\n") {
            let msg: String = buf.drain(..i + 2).collect();
            let (mut id, mut event, mut data) = (None, String::new(), None);
            for l in msg.lines() {
                if let Some(v) = l.strip_prefix("id: ") {
                    id = v.parse().ok();
                } else if let Some(v) = l.strip_prefix("event: ") {
                    event = v.into();
                } else if let Some(v) = l.strip_prefix("data: ") {
                    data = serde_json::from_str(v).ok();
                }
            }
            if !event.is_empty() {
                out.push((id, event, data.unwrap_or(Value::Null)));
            }
        }
    }
    out
}

const IDLE: Duration = Duration::from_millis(300);

#[tokio::test]
async fn a_retained_last_event_id_resumes_after_it() {
    let r = runs("resume");
    write_run(&r.0, "a", 5, 0, row("a", "sealed", 3));
    let p = Provider::new(cfg(&r.0));
    let mut out = get(&p, "/v1/runs/a/stream?snapshot=1", &[("last-event-id", "2")]).await;
    assert_eq!(out.status(), 200);
    let m = sse(&mut out, 100, IDLE).await;
    assert_eq!(m[0].1, "hello");
    assert_eq!(
        m[0].2,
        json!({"schema": "openswarm.events/1", "rid": "a", "head": 5,
        "retained": {"from": 1, "to": 5}})
    );
    let ids: Vec<_> =
        m[1..].iter().map(|(id, e, d)| (id.unwrap(), e.as_str(), d["seq"].as_u64())).collect();
    assert_eq!(ids, [(3, "probe", Some(3)), (4, "probe", Some(4)), (5, "probe", Some(5))]);
    // a sealed run's stream ends once everything is sent
    assert!(out.body_mut().frame().await.is_none());
}

#[tokio::test]
async fn an_unretained_last_event_id_gets_a_snapshot_at_head() {
    let r = runs("unretained");
    write_run(&r.0, "a", 5, 0, row("a", "sealed", 3));
    let p = Provider::new(cfg(&r.0));
    let mut out = get(&p, "/v1/runs/a/stream", &[("last-event-id", "99")]).await;
    let m = sse(&mut out, 100, IDLE).await;
    assert_eq!(m.len(), 2, "{m:?}");
    assert_eq!((m[1].0, m[1].1.as_str(), m[1].2["head"].as_u64()), (Some(5), "snapshot", Some(5)));
    // without Last-Event-ID or snapshot=1: hello only
    let mut out = get(&p, "/v1/runs/a/stream", &[]).await;
    let m = sse(&mut out, 100, IDLE).await;
    assert_eq!(m.iter().map(|x| x.1.as_str()).collect::<Vec<_>>(), ["hello"]);
}

#[tokio::test]
async fn a_live_client_behind_its_queue_gets_a_gap_then_a_snapshot() {
    let r = runs("gap");
    write_run(&r.0, "a", 3, 0, row("a", "live", 1));
    let mut c = cfg(&r.0);
    c.queue_events = 4;
    let p = Provider::new(c);
    let mut out = get(&p, "/v1/runs/a/stream", &[]).await;
    // the client reads nothing while 10 events arrive
    tokio::time::sleep(Duration::from_millis(50)).await;
    append(&r.0, "a", 4, 13);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let m = sse(&mut out, 100, IDLE).await;
    assert_eq!(m[0].1, "hello");
    let evs: Vec<u64> = m.iter().filter(|x| x.1 == "probe").map(|x| x.0.unwrap()).collect();
    assert!(!evs.is_empty() && evs.len() < 10, "{evs:?}");
    assert_eq!(evs, (4..4 + evs.len() as u64).collect::<Vec<_>>());
    let gap = m.iter().position(|x| x.1 == "gap").expect("a gap");
    assert_eq!(m[gap].2, json!({"fromSeq": 4 + evs.len() as u64, "toSeq": 13}));
    assert_eq!((m[gap + 1].1.as_str(), m[gap + 1].0), ("snapshot", Some(13)));
    assert_eq!(m[gap + 1].2["head"], 13);
    assert_eq!(m.len(), gap + 2, "nothing after the snapshot: {m:?}");
    // and it is live again after the snapshot
    append(&r.0, "a", 14, 14);
    let m = sse(&mut out, 1, Duration::from_secs(2)).await;
    assert_eq!((m[0].0, m[0].1.as_str()), (Some(14), "probe"));
}

#[tokio::test]
async fn lines_past_the_cursor_are_never_served() {
    let r = runs("cap");
    write_run(&r.0, "a", 3, 4, row("a", "live", 1));
    // and a torn line after them
    let s = r.0.join("a/live/stream.jsonl");
    let mut text = fs::read_to_string(&s).unwrap();
    text.push_str("{\"seq\":8,\"ki");
    fs::write(&s, text).unwrap();
    let p = Provider::new(cfg(&r.0));
    let out = get(&p, "/v1/runs/a/events?since=0", &[]).await;
    assert_eq!(out.headers()["x-head"], "3");
    let b = body(out).await;
    let page: Vec<Value> = b
        .split(|&c| c == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_slice(l).unwrap())
        .collect();
    assert_eq!(page[0], json!({"schema": "openswarm.events/1", "rid": "a", "head": 3}));
    assert_eq!(page[1..].iter().map(|e| e["seq"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3]);
    let mut out = get(&p, "/v1/runs/a/stream", &[("last-event-id", "0")]).await;
    let m = sse(&mut out, 100, IDLE).await;
    assert_eq!(m.iter().filter_map(|x| x.0).collect::<Vec<_>>(), [1, 2, 3]);
    // the snapshot hook refuses a head past the cursor
    assert_eq!(get(&p, "/v1/runs/a?head=5", &[]).await.status(), 400);
    // committing them serves them
    let len = fs::read_to_string(&s).unwrap().rfind('\n').unwrap() as u64 + 1;
    set_cursor(&r.0, "a", 7, len);
    let m = sse(&mut out, 4, Duration::from_secs(2)).await;
    assert_eq!(m.iter().filter_map(|x| x.0).collect::<Vec<_>>(), [4, 5, 6, 7]);
    // not live yet (a live stream from the start is unsealed): a page is not immutable
    let out = get(&p, "/v1/runs/a/events?since=5&limit=1", &[]).await;
    assert_eq!(out.headers()["cache-control"], "no-cache");
    let b = body(out).await;
    assert_eq!(b.split(|&c| c == b'\n').filter(|l| !l.is_empty()).count(), 2);
}

#[tokio::test]
async fn watch_sends_rows_then_changes_then_left() {
    let r = runs("watch");
    write_run(&r.0, "a", 2, 0, row("a", "live", 1));
    write_run(&r.0, "b", 2, 0, row("b", "sealed", 9));
    let p = Provider::new(cfg(&r.0));
    let mut out = get(&p, "/v1/watch?state=live,booting", &[]).await;
    let m = sse(&mut out, 1, IDLE).await;
    assert_eq!((m[0].1.as_str(), &m[0].2), ("row", &row("a", "live", 1)));
    // a rewrite with the same rev is not a change; a higher rev is
    write_row(&r.0, "a", json!({"rid": "a", "state": "live", "rev": 1, "acts": 99}));
    write_row(&r.0, "a", row("a", "live", 2));
    let m = sse(&mut out, 1, IDLE).await;
    assert_eq!(m[0].2["rev"], 2);
    write_row(&r.0, "a", row("a", "sealed", 3));
    let m = sse(&mut out, 1, IDLE).await;
    assert_eq!((m[0].1.as_str(), &m[0].2), ("left", &json!({"rid": "a", "state": "sealed"})));
    assert!(sse(&mut out, 1, IDLE).await.is_empty(), "nothing more");
    // every state: both rows
    let mut out = get(&p, "/v1/watch", &[]).await;
    let m = sse(&mut out, 2, IDLE).await;
    assert_eq!(m.iter().map(|x| x.2["rid"].as_str().unwrap()).collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(p.watchers.load(std::sync::atomic::Ordering::Relaxed), 2);
}

#[tokio::test]
async fn the_head_hook_reduces_the_log() {
    let r = runs("head");
    write_run(&r.0, "a", 6, 0, row("a", "sealed", 2));
    let p = Provider::new(cfg(&r.0));
    let events: Vec<Event> =
        (1..=6).map(|s| ev(s, if s == 1 { "run.plan" } else { "probe" })).collect();
    for n in 1..=6 {
        let b: Value = serde_json::from_slice(
            &body(get(&p, &format!("/v1/runs/a?head={n}"), &[]).await).await,
        )
        .unwrap();
        assert_eq!(b["snapshot"], reduce("a", "h", &events[..n as usize]).to_json(), "head {n}");
        assert_eq!(b["state"], "sealed");
    }
    let out = get(&p, "/v1/runs/a/plan", &[]).await;
    assert_eq!(out.headers()["cache-control"], crate::http::IMMUTABLE);
    let plan: Value = serde_json::from_slice(&body(out).await).unwrap();
    assert_eq!(plan, json!({"live": true, "spec": "t", "agents": []}));
}

#[tokio::test]
async fn a_live_off_run_answers_409_and_no_snapshot() {
    let r = runs("liveoff");
    write_run(&r.0, "a", 2, 0, json!({"rid": "a", "state": "live", "rev": 1, "live": false}));
    let p = Provider::new(cfg(&r.0));
    let out = get(&p, "/v1/runs/a/stream?snapshot=1", &[]).await;
    assert_eq!(out.status(), 409);
    assert_eq!(out.headers()["content-type"], "application/problem+json");
    let b: Value = serde_json::from_slice(&body(out).await).unwrap();
    assert_eq!((b["title"].as_str(), b["status"].as_u64()), (Some("live-off"), Some(409)));
    let b: Value = serde_json::from_slice(&body(get(&p, "/v1/runs/a", &[]).await).await).unwrap();
    assert!(b.get("snapshot").is_none());
    assert_eq!(get(&p, "/v1/runs/a/bundle", &[]).await.status(), 409);
    // once sealed it streams like any run
    write_row(&r.0, "a", json!({"rid": "a", "state": "sealed", "rev": 2, "live": false}));
    assert_eq!(get(&p, "/v1/runs/a/stream", &[]).await.status(), 200);
}

#[tokio::test]
async fn the_host_header_must_name_the_provider() {
    let r = runs("host");
    fs::write(
        r.0.join("host.json"),
        json!({"hostId": "h-1", "name": "dev box", "profile": "dev",
        "secretPath": "/home/x/key", "liveDefault": false, "securityAccepted": false,
        "sandbox": ["process", "apple"]})
        .to_string(),
    )
    .unwrap();
    let p = Provider::new(cfg(&r.0).bound_to(([127, 0, 0, 1], 8790).into()));
    for bad in [&[("host", "evil.example:8790")][..], &[("host", "127.0.0.1:1")], &[]] {
        assert_eq!(get(&p, "/v1/host", bad).await.status(), 400, "{bad:?}");
    }
    let out = get(&p, "/v1/host", &[("host", "localhost:8790")]).await;
    assert_eq!(out.status(), 200);
    assert!(out.headers().get("access-control-allow-origin").is_none());
    let h: Value = serde_json::from_slice(&body(out).await).unwrap();
    assert_eq!((h["hostId"].as_str(), h["profile"].as_str()), (Some("h-1"), Some("dev")));
    assert_eq!(h["liveDefault"], false);
    assert!(h.get("secretPath").is_none());
    assert_eq!(h["securityAccepted"], false);
    assert_eq!(h["sandbox"], json!(["process", "apple"]));
    assert!(h["hostNow"].as_i64().unwrap() > 0 && h["service"]["uptimeMs"].is_u64());
    for k in ["lagP50Ms", "lagP95Ms"] {
        assert_eq!(
            h["service"].get(k),
            Some(&Value::Null),
            "{k}: present, null without deliveries"
        );
    }
    for ms in [10, 20, 30, 40] {
        p.record_lag(ms);
    }
    let h: Value = serde_json::from_slice(
        &body(get(&p, "/v1/host", &[("host", "localhost:8790")]).await).await,
    )
    .unwrap();
    assert_eq!((&h["service"]["lagP50Ms"], &h["service"]["lagP95Ms"]), (&json!(20), &json!(40)));
    // absent, or not in the exact shape: omitted, never inferred
    for file in [
        json!({"hostId": "h-1"}),
        json!({"securityAccepted": "yes", "sandbox": ["apple", "/opt/vm"]}),
        json!({"securityAccepted": null, "sandbox": "apple"}),
    ] {
        fs::write(r.0.join("host.json"), file.to_string()).unwrap();
        let h: Value = serde_json::from_slice(
            &body(get(&p, "/v1/host", &[("host", "localhost:8790")]).await).await,
        )
        .unwrap();
        assert!(h.get("securityAccepted").is_none() && h.get("sandbox").is_none(), "{file}");
    }
}

#[tokio::test]
async fn delivery_lag_counts_from_the_batch_append_never_from_t() {
    let r = runs("lag");
    write_run(&r.0, "a", 3, 0, row("a", "running", 1));
    let p = Provider::new(cfg(&r.0));
    // no head hook and no Last-Event-ID: the stream starts after the head, live
    let mut out = get(&p, "/v1/runs/a/stream", &[]).await;
    assert_eq!(sse(&mut out, 1, IDLE).await[0].1, "hello");
    // the events' t is 1970 (a lag from it would be decades); their batch was appended 2 s ago
    let at = openswarm_collector::collector::now_ms() - 2_000;
    append_at(&r.0, "a", 4, 6, Some(at));
    let m = sse(&mut out, 3, Duration::from_secs(5)).await;
    assert_eq!(m.iter().map(|x| x.0).collect::<Vec<_>>(), [Some(4), Some(5), Some(6)]);
    let h: Value =
        serde_json::from_slice(&body(get(&p, "/v1/host", &[("host", "localhost")]).await).await)
            .unwrap();
    for k in ["lagP50Ms", "lagP95Ms"] {
        let lag = h["service"][k].as_u64().unwrap();
        assert!((2_000..60_000).contains(&lag), "{k} {lag}");
    }
    // the index keeps each batch's time for exactly its seqs; a cursor without one keeps none
    append_at(&r.0, "a", 7, 8, None);
    let log = p.log("a");
    let mut log = crate::provider::lock(&log);
    log.refresh().unwrap();
    let times: Vec<_> = (3..=8).map(|s| log.appended_at(s)).collect();
    assert_eq!(times, [None, Some(at), Some(at), Some(at), None, None]);
}

#[tokio::test]
async fn only_get_and_head() {
    let r = runs("methods");
    write_run(&r.0, "a", 2, 0, row("a", "sealed", 2));
    let p = Provider::new(cfg(&r.0));
    for m in [Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS, Method::PATCH] {
        let out = p
            .handle(Request::builder().method(m.clone()).uri("/v1/runs/a").body(()).unwrap())
            .await;
        assert_eq!(out.status(), 405, "{m}");
        assert_eq!(out.headers()["allow"], "GET, HEAD");
        assert_eq!(out.headers()["content-type"], "application/problem+json");
    }
    let out = p
        .handle(Request::builder().method(Method::HEAD).uri("/v1/runs/a/events").body(()).unwrap())
        .await;
    assert_eq!(out.status(), 200);
    let len: usize = out.headers()["content-length"].to_str().unwrap().parse().unwrap();
    assert!(len > 0);
    assert!(body(out).await.is_empty());
    for path in ["/v1/runs/..%2Fx", "/v1/runs/.a", "/v1/runs/zz", "/v1/nope", "/v1/runs/a/x"] {
        let out = get(&p, path, &[]).await;
        assert_eq!(
            (out.status().as_u16(), out.headers()["content-type"].to_str().unwrap()),
            (404, "application/problem+json"),
            "{path}"
        );
    }
}

async fn answers_within(p: &Arc<Provider>, path: &str) -> u16 {
    tokio::time::timeout(Duration::from_secs(3), get(p, path, &[]))
        .await
        .unwrap_or_else(|_| panic!("{path} did not answer"))
        .status()
        .as_u16()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_cursor_never_wedges_the_run() {
    let r = runs("badcursor");
    write_run(&r.0, "a", 3, 0, row("a", "live", 1));
    let p = Provider::new(cfg(&r.0));
    let mut out = get(&p, "/v1/runs/a/stream", &[]).await;
    assert_eq!(sse(&mut out, 1, IDLE).await[0].1, "hello");
    let live = r.0.join("a/live");
    fs::write(live.join(".c.tmp"), b"{not json").unwrap();
    fs::rename(live.join(".c.tmp"), live.join("cursor.json")).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(answers_within(&p, "/v1/runs/a").await, 500);
    assert_eq!(answers_within(&p, "/v1/runs/a/events").await, 500);
    append(&r.0, "a", 4, 5);
    assert_eq!(answers_within(&p, "/v1/runs/a").await, 200);
    let m = sse(&mut out, 2, Duration::from_secs(2)).await;
    assert_eq!(m.iter().filter_map(|x| x.0).collect::<Vec<_>>(), [4, 5]);
}

#[tokio::test]
async fn a_seal_between_the_row_and_the_log_is_never_missed() {
    let r = runs("sealrace");
    write_run(&r.0, "a", 3, 0, row("a", "live", 1));
    let p = Provider::new(cfg(&r.0));
    let root = r.0.clone();
    // the collector's last step lands after the task reads the row and before it refreshes
    *crate::provider::lock(&p.between) = Some(Box::new(move || {
        append(&root, "a", 4, 6);
        write_row(&root, "a", row("a", "sealed", 2));
    }));
    let mut out = get(&p, "/v1/runs/a/stream", &[]).await;
    let m = sse(&mut out, 100, IDLE).await;
    assert_eq!(m.iter().filter_map(|x| x.0).collect::<Vec<_>>(), [4, 5, 6]);
    assert!(out.body_mut().frame().await.is_none(), "it ends after the last event");
}

#[tokio::test]
async fn a_backed_up_watch_coalesces_rows() {
    let r = runs("watchq");
    write_run(&r.0, "a", 1, 0, row("a", "live", 1));
    let mut c = cfg(&r.0);
    c.watch_queue = 2;
    let p = Provider::new(c);
    let mut out = get(&p, "/v1/watch", &[]).await;
    for rev in 2..=10 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        write_row(&r.0, "a", row("a", "live", rev));
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let m = sse(&mut out, 10, IDLE).await;
    let revs: Vec<u64> = m.iter().map(|x| x.2["rev"].as_u64().unwrap()).collect();
    assert_eq!(revs, [1, 2, 10], "two queued, the rest coalesced into the latest");
}

#[tokio::test]
async fn a_sealed_run_never_serves_a_stale_snapshot() {
    let r = runs("stale");
    write_run(&r.0, "a", 5, 0, row("a", "sealed", 2));
    let events: Vec<Event> =
        (1..=5).map(|s| ev(s, if s == 1 { "run.plan" } else { "probe" })).collect();
    fs::write(
        r.0.join("a/live/snapshot.json"),
        reduce("a", "h", &events[..2]).to_json().to_string(),
    )
    .unwrap();
    let p = Provider::new(cfg(&r.0));
    let b: Value = serde_json::from_slice(&body(get(&p, "/v1/runs/a", &[]).await).await).unwrap();
    assert_eq!(b["snapshot"], reduce("a", "h", &events).to_json());
    let mut out = get(&p, "/v1/runs/a/stream?snapshot=1", &[]).await;
    let m = sse(&mut out, 10, IDLE).await;
    assert_eq!((m[1].0, m[1].1.as_str(), m[1].2["head"].as_u64()), (Some(5), "snapshot", Some(5)));
    assert_eq!(m.len(), 2);
}

#[tokio::test]
async fn reads_come_from_the_indexed_file() {
    let r = runs("heldfile");
    write_run(&r.0, "a", 3, 0, row("a", "sealed", 2));
    let p = Provider::new(cfg(&r.0));
    let before = body(get(&p, "/v1/runs/a/events", &[]).await).await;
    // another file at the path, same length, other bytes
    let live = r.0.join("a/live");
    let other = fs::read_to_string(live.join("stream.jsonl")).unwrap().replace("probe", "PROBE");
    fs::write(live.join(".s.tmp"), other).unwrap();
    fs::rename(live.join(".s.tmp"), live.join("stream.jsonl")).unwrap();
    assert_eq!(body(get(&p, "/v1/runs/a/events", &[]).await).await, before);
}

#[tokio::test]
async fn a_line_over_the_read_chunk_or_cut_by_the_cursor_is_an_error() {
    let r = runs("longline");
    let live = r.0.join("a/live");
    fs::create_dir_all(&live).unwrap();
    let line =
        format!("{{\"seq\":1,\"kind\":\"x\",\"t\":1,\"pad\":\"{}\"}}\n", "a".repeat(5 << 20));
    fs::write(live.join("stream.jsonl"), &line).unwrap();
    set_cursor(&r.0, "a", 1, line.len() as u64);
    write_row(&r.0, "a", row("a", "live", 1));
    let p = Provider::new(cfg(&r.0));
    let out = get(&p, "/v1/runs/a/events", &[]).await;
    assert_eq!(out.status(), 500);
    let b: Value = serde_json::from_slice(&body(out).await).unwrap();
    assert_eq!(b["title"], "corrupt");
    // a commit point inside a line
    write_run(&r.0, "b", 2, 0, row("b", "live", 1));
    let len = fs::metadata(r.0.join("b/live/stream.jsonl")).unwrap().len();
    set_cursor(&r.0, "b", 2, len - 3);
    assert_eq!(get(&p, "/v1/runs/b/events", &[]).await.status(), 500);
}

#[tokio::test]
async fn concurrent_bundle_requests_build_once() {
    let r = runs("flight");
    write_run(&r.0, "a", 4, 0, row("a", "sealed", 2));
    let p = Provider::new(cfg(&r.0));
    let (a, b, c, d) = tokio::join!(
        get(&p, "/v1/runs/a/bundle", &[]),
        get(&p, "/v1/runs/a/bundle", &[]),
        get(&p, "/v1/runs/a/bundle", &[]),
        get(&p, "/v1/runs/a/bundle", &[("range", "bytes=0-9")]),
    );
    assert_eq!(
        [a.status(), b.status(), c.status(), d.status()].map(|s| s.as_u16()),
        [200, 200, 200, 206]
    );
    assert_eq!(p.bundle_builds.load(std::sync::atomic::Ordering::Relaxed), 1);
    let (a, b) = (body(a).await, body(b).await);
    assert_eq!(a, b);
    assert_eq!(body(d).await, a.slice(0..10));
    let text = String::from_utf8_lossy(&a);
    assert!(!text.contains("records/") && !text.contains("manifest.json"), "no raw records");
}

#[tokio::test]
async fn the_plan_is_the_snapshot_plan_else_the_event_body_unprefixed() {
    let r = runs("plan");
    write_run(&r.0, "a", 2, 0, row("a", "sealed", 2));
    let snap = r.0.join("a/live/snapshot.json");
    let mut s: Value = serde_json::from_slice(&fs::read(&snap).unwrap()).unwrap();
    s["plan"] = json!({"schema": "openswarm.plan/1", "host": "h-written", "live": true});
    fs::write(&snap, s.to_string()).unwrap();
    let p = Provider::new(cfg(&r.0));
    let plan: Value =
        serde_json::from_slice(&body(get(&p, "/v1/runs/a/plan", &[]).await).await).unwrap();
    assert_eq!(plan, s["plan"]);
    // no snapshot: the event body, x_ prefixes off
    let live = r.0.join("b/live");
    write_run(&r.0, "b", 1, 0, row("b", "live", 1));
    let mut e = ev(1, "run.plan").with("x_host", "h-written").with("x_other", 1);
    e.seq = 1;
    let line = e.to_json("b", "h").to_string() + "\n";
    fs::write(live.join("stream.jsonl"), &line).unwrap();
    set_cursor(&r.0, "b", 1, line.len() as u64);
    fs::remove_file(live.join("snapshot.json")).unwrap();
    let plan: Value =
        serde_json::from_slice(&body(get(&p, "/v1/runs/b/plan", &[]).await).await).unwrap();
    assert_eq!(plan["host"], "h-written");
    assert_eq!(plan["x_other"], 1);
    assert!(plan.get("x_host").is_none());
}

/// A run whose plan says `recordBodies` (in its snapshot and its `plan.json`), and a
/// `bodies.jsonl` of `text`, projected into `live/calls/` by the collector.
fn bodies_run(root: &Path, rid: &str, state: &str, record: Option<bool>, text: Option<&str>) {
    write_run(root, rid, 2, 0, row(rid, state, 2));
    let snap = root.join(rid).join("live/snapshot.json");
    let mut s: Value = serde_json::from_slice(&fs::read(&snap).unwrap()).unwrap();
    let plan = json!({"schema": "openswarm.plan/1", "live": true, "agents": [],
        "gateway": {"mode": "mock", "recordBodies": record}});
    s["plan"] = plan.clone();
    fs::write(&snap, s.to_string()).unwrap();
    fs::write(root.join(rid).join("plan.json"), plan.to_string()).unwrap();
    if let Some(t) = text {
        fs::write(root.join(rid).join("bodies.jsonl"), t).unwrap();
    }
    project(root, rid, state == "sealed");
}

/// The collector's projection of `rid`'s `bodies.jsonl`, from where it stopped.
fn project(root: &Path, rid: &str, sealed: bool) {
    let dir = root.join(rid);
    openswarm_collector::calls::Calls::default()
        .step(&dir, &dir.join("live"), sealed, true)
        .unwrap();
}

fn body_line(call: u64, reply: &str) -> String {
    json!({"call": call, "request": "r", "agent": "local/agent-1", "model": "m", "route": "/v1/responses",
        "t": 1, "requestBody": {"input": "p"}, "responseBody": reply, "status": 200,
        "truncated": {"request": false, "response": false}})
    .to_string() +
        "\n"
}

/// `(status, error)` of a `/calls/` 404 problem, after checking its shape.
async fn not_found(p: &Arc<Provider>, path: &str) -> (u16, String) {
    let r = get(p, path, &[]).await;
    let st = r.status().as_u16();
    assert_eq!(r.headers()["content-type"], "application/problem+json");
    assert_eq!(r.headers()["cache-control"], "no-store");
    let v: Value = serde_json::from_slice(&body(r).await).unwrap();
    assert_eq!(v["status"], 404);
    assert_eq!(v["title"], v["error"].as_str().unwrap().replace(' ', "-"));
    let why = v["why"].as_str().map(|w| format!(" ({w})")).unwrap_or_default();
    (st, format!("{}{why}", v["error"].as_str().unwrap()))
}

async fn status_json(p: &Arc<Provider>, path: &str) -> (u16, Value) {
    let r = get(p, path, &[]).await;
    let st = r.status().as_u16();
    (st, serde_json::from_slice(&body(r).await).unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_call_body_is_served_by_number_and_found_as_the_record_grows() {
    let r = runs("calls");
    let first = body_line(2, "one") + &body_line(4, "two");
    bodies_run(&r.0, "a", "live", Some(true), Some(&first));
    let p = Provider::new(cfg(&r.0));
    let resp = get(&p, "/v1/runs/a/calls/4", &[]).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["content-type"], "application/json");
    assert_eq!(resp.headers()["cache-control"], "no-cache", "a live run's answer may still change");
    let b = body(resp).await;
    assert_eq!(b, Bytes::from(body_line(4, "two")), "the line as written");
    assert_eq!(status_json(&p, "/v1/runs/a/calls/2").await.1["responseBody"], "one");
    // not in the record yet, then appended and projected
    assert_eq!(not_found(&p, "/v1/runs/a/calls/6").await, (404, "not yet".into()));
    let path = r.0.join("a/bodies.jsonl");
    // a torn last line (no newline) is not served, and is picked up once completed
    let six = body_line(6, &"x".repeat(3 << 20));
    let (head, tail) = six.split_at(100);
    fs::write(&path, first.clone() + head).unwrap();
    project(&r.0, "a", false);
    assert_eq!(not_found(&p, "/v1/runs/a/calls/6").await, (404, "not yet".into()));
    fs::write(&path, first.clone() + head + tail).unwrap();
    project(&r.0, "a", false);
    let (st, v) = status_json(&p, "/v1/runs/a/calls/6").await;
    assert_eq!((st, v["call"].as_u64()), (200, Some(6)));
    assert_eq!(v["responseBody"].as_str().unwrap().len(), 3 << 20, "a line of 3 MiB");
    assert_eq!(status_json(&p, "/v1/runs/a/calls/2").await.0, 200, "earlier calls stay served");
    // a call that is not a number
    let resp = get(&p, "/v1/runs/a/calls/x2", &[]).await;
    assert_eq!(resp.status(), 400);
    assert_eq!(resp.headers()["content-type"], "application/problem+json");
    for bad in ["-1", "+4", "04", "4.0", "1e3"] {
        assert_eq!(get(&p, &format!("/v1/runs/a/calls/{bad}"), &[]).await.status(), 400, "{bad}");
    }
    // a sealed run's answer is immutable
    bodies_run(&r.0, "s", "sealed", Some(true), Some(&first));
    let resp = get(&p, "/v1/runs/s/calls/2", &[]).await;
    assert_eq!(resp.headers()["cache-control"], crate::http::IMMUTABLE);
}

#[tokio::test]
async fn call_bodies_are_not_recorded_unless_the_plan_says_so() {
    let r = runs("calls-off");
    let lines = body_line(2, "one");
    bodies_run(&r.0, "off", "live", Some(false), Some(&lines));
    bodies_run(&r.0, "absent", "live", None, Some(&lines));
    bodies_run(&r.0, "nofile", "live", Some(true), None);
    bodies_run(&r.0, "sealed-nofile", "sealed", Some(true), None);
    let p = Provider::new(cfg(&r.0));
    let not = (404, "not recorded".to_string());
    assert_eq!(not_found(&p, "/v1/runs/off/calls/2").await, not, "the plan says false");
    assert_eq!(not_found(&p, "/v1/runs/absent/calls/2").await, not, "the plan does not say");
    assert_eq!(
        not_found(&p, "/v1/runs/nofile/calls/2").await,
        (404, "not yet".into()),
        "no file yet"
    );
    assert_eq!(not_found(&p, "/v1/runs/sealed-nofile/calls/2").await, not, "sealed without one");
    assert_eq!(status_json(&p, "/v1/runs/nope/calls/2").await.0, 404, "no such run");
}

#[tokio::test]
async fn the_provider_serves_the_projection_never_the_record() {
    let r = runs("calls-projection");
    bodies_run(&r.0, "a", "sealed", Some(true), Some(&body_line(2, "one")));
    let p = Provider::new(cfg(&r.0));
    // the record gone, its projection still answers; a record never projected is not served
    fs::remove_file(r.0.join("a/bodies.jsonl")).unwrap();
    assert_eq!(status_json(&p, "/v1/runs/a/calls/2").await.1["responseBody"], "one");
    fs::write(r.0.join("a/bodies.jsonl"), body_line(2, "one") + &body_line(3, "raw")).unwrap();
    assert_eq!(not_found(&p, "/v1/runs/a/calls/3").await, (404, "not yet".into()));
    // a symlink planted in live/calls/ is refused
    std::os::unix::fs::symlink(r.0.join("a/plan.json"), r.0.join("a/live/calls/5.json")).unwrap();
    assert_ne!(get(&p, "/v1/runs/a/calls/5", &[]).await.status(), 200);
}

#[tokio::test]
async fn a_sealed_runs_bundle_carries_its_call_bodies_when_the_manifest_lists_them() {
    use sha2::Digest as _;
    let r = runs("calls-bundle");
    let lines = body_line(2, "one");
    bodies_run(&r.0, "a", "sealed", Some(true), Some(&lines));
    let sha = format!("sha256:{}", hex::encode(sha2::Sha256::digest(lines.as_bytes())));
    fs::write(r.0.join("a/manifest.json"), json!({"files": {"bodies.jsonl": sha}}).to_string())
        .unwrap();
    // the same files under another manifest digest: not the bytes digested, so missing
    bodies_run(&r.0, "b", "sealed", Some(true), Some(&lines));
    let wrong = format!("sha256:{}", "0".repeat(64));
    fs::write(r.0.join("b/manifest.json"), json!({"files": {"bodies.jsonl": wrong}}).to_string())
        .unwrap();
    let p = Provider::new(cfg(&r.0));
    let a = body(get(&p, "/v1/runs/a/bundle", &[]).await).await;
    let text = String::from_utf8_lossy(&a);
    assert!(text.contains("records/bodies.jsonl") && text.contains(&lines), "the member");
    let b = body(get(&p, "/v1/runs/b/bundle", &[]).await).await;
    let text = String::from_utf8_lossy(&b);
    assert!(!text.contains(&lines), "bytes the manifest did not digest are not copied");
    assert!(
        text.contains(
            r#""missing": [
    "records/bodies.jsonl""#
        ),
        "{text}"
    );
}

#[tokio::test]
async fn a_corrupt_line_is_never_served_and_a_stop_line_names_the_reason() {
    let r = runs("calls-stop");
    // a newline-terminated torn line (a kill, then a later append) between two good ones
    let text = body_line(2, "one") + "{\"call\":3,\"request\":\"to\n" + &body_line(4, "two");
    bodies_run(&r.0, "a", "live", Some(true), Some(&text));
    let p = Provider::new(cfg(&r.0));
    assert_eq!(status_json(&p, "/v1/runs/a/calls/4").await.0, 200);
    assert_eq!(not_found(&p, "/v1/runs/a/calls/3").await, (404, "not yet".into()), "never served");
    let (st, v) = status_json(&p, "/v1/runs/a/calls/2").await;
    assert_eq!((st, v["responseBody"].as_str()), (200, Some("one")));
    // recording stops: calls after it say why
    let stop = json!({"call": null, "stopped": "cap", "t": 9}).to_string() + "\n";
    fs::write(r.0.join("a/bodies.jsonl"), text + &stop).unwrap();
    project(&r.0, "a", false);
    assert_eq!(
        not_found(&p, "/v1/runs/a/calls/6").await,
        (404, "not recorded (stopped: cap)".into())
    );
    assert_eq!(status_json(&p, "/v1/runs/a/calls/4").await.0, 200, "earlier calls stay served");
}

/// A rid resolves to its one directory; a sibling whose row is corrupt is skipped, never a 500
/// for other runs; two directories carrying one rid are a 409, and a directory named like the
/// rid wins outright.
#[tokio::test]
async fn a_rid_resolves_to_one_directory_and_ambiguity_is_refused() {
    let r = runs("ambiguous");
    let ulid = "01M52HXAJ0BRMJXDQH542GA5Y2";
    write_run(&r.0, "a", 2, 0, row(ulid, "sealed", 1));
    write_run(&r.0, "broken", 2, 0, row("x", "sealed", 1));
    fs::write(r.0.join("broken/live/row.json"), b"{not json").unwrap();
    let p = Provider::new(cfg(&r.0));
    let out = get(&p, &format!("/v1/runs/{ulid}"), &[]).await;
    assert_eq!(out.status(), 200, "a corrupt sibling row never refuses another run");
    assert_eq!(get(&p, "/v1/runs/broken", &[]).await.status(), 500, "its own row still does");
    write_run(&r.0, "b", 2, 0, row(ulid, "sealed", 1));
    let out = get(&p, &format!("/v1/runs/{ulid}"), &[]).await;
    assert_eq!(out.status(), 409);
    let v: Value = serde_json::from_slice(&body(out).await).unwrap();
    assert_eq!(v["title"], "ambiguous-rid");
    assert!(v["detail"].as_str().unwrap().contains("a, b"), "{v}");
    // a directory named like the rid answers for itself, whatever other rows say
    write_run(&r.0, ulid, 2, 0, row(ulid, "live", 1));
    let out = get(&p, &format!("/v1/runs/{ulid}"), &[]).await;
    assert_eq!(out.status(), 200);
    let v: Value = serde_json::from_slice(&body(out).await).unwrap();
    assert_eq!(v["state"], "live");
}

/// A world state record line (`world/state.jsonl`): `{n, kind, t, g, state, digest}`.
fn state_line(n: u64, snapshot: bool, state: Value) -> String {
    let mut l = openswarm_collector::world_state::line(n, snapshot, state);
    if l["state"].is_null() {
        l.insert("digest".into(), Value::Null);
        l.insert("skipped".into(), "queue-full".into());
    }
    Value::Object(l).to_string() + "\n"
}

/// A run with a world state record of `lines`, projected into `live/state/` by the collector.
fn state_run(root: &Path, rid: &str, state: &str, lines: &[String]) {
    write_run(root, rid, 2, 0, row(rid, state, 2));
    let dir = root.join(rid);
    fs::create_dir_all(dir.join("world")).unwrap();
    fs::write(dir.join("world/state.jsonl"), lines.concat()).unwrap();
    openswarm_collector::world_state::WorldState::default()
        .step(&dir, &dir.join("live"), state == "sealed", true)
        .unwrap();
}

/// OpenSwarm #8 A12: `/state?at=n` is the last snapshot at or before `n` with the diffs after it;
/// a skipped diff is a gap until the next snapshot; a run with no record is `not recorded`; the
/// body is exactly orchestrator decision 6's.
#[tokio::test]
async fn the_world_state_at_a_move_is_rebuilt_from_the_projection() {
    let r = runs("state");
    let record = [
        state_line(0, true, json!({"rows": {"0": "...", "1": "..."}, "turn": "x"})),
        state_line(1, false, json!({"rows": {"0": "x.."}, "turn": "o"})),
        state_line(2, false, json!({"rows": {"1": ".o."}, "turn": "x"})),
        state_line(3, false, Value::Null),
        state_line(4, true, json!({"rows": {"0": "x.x", "1": ".o."}, "turn": "o"})),
        state_line(5, false, json!({"rows": {"1": "oo."}, "turn": "x"})),
    ];
    state_run(&r.0, "a", "sealed", &record);
    let p = Provider::new(cfg(&r.0));
    // exactly decision 6's body: n the move resolved to, g and t the last line applied's,
    // digest over the state returned
    let board = json!({"rows": {"0": "x..", "1": ".o."}, "turn": "x"});
    let (st, v) = status_json(&p, "/v1/runs/a/state?at=2").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        v,
        json!({
            "schema": "openswarm.state/1", "rid": "a", "n": 2, "g": 2, "t": 1_002,
            "digest": openswarm_proto::state_digest(&board), "state": board,
        })
    );
    let (_, v) = status_json(&p, "/v1/runs/a/state?at=0").await;
    let open = json!({"rows": {"0": "...", "1": "..."}, "turn": "x"});
    assert_eq!(
        v,
        json!({
            "schema": "openswarm.state/1", "rid": "a", "n": 0, "g": 0, "t": 1_000,
            "digest": openswarm_proto::state_digest(&open), "state": open,
        }),
        "a snapshot's digest is computed over the state, never copied from the line"
    );
    assert_eq!(not_found(&p, "/v1/runs/a/state?at=3").await, (404, "gap (queue-full)".into()));
    let (_, v) = status_json(&p, "/v1/runs/a/state?at=4").await;
    assert_eq!(v["state"]["rows"]["0"], "x.x");
    let resp = get(&p, "/v1/runs/a/state", &[]).await;
    assert_eq!(resp.headers()["cache-control"], "public, max-age=31536000, immutable");
    let v: Value = serde_json::from_slice(&body(resp).await).unwrap();
    assert_eq!((v["n"].clone(), v["g"].clone()), (json!(5), json!(5)), "the newest move");
    assert_eq!(v["state"]["rows"]["1"], "oo.");
    for bad in ["x", "01", "-1", "1.0"] {
        let resp = get(&p, &format!("/v1/runs/a/state?at={bad}"), &[]).await;
        assert_eq!(resp.status(), 400, "{bad:?}");
    }
    // a live run's answer is never cached; a run without the record says so
    state_run(&r.0, "live", "live", &record[..2]);
    let resp = get(&p, "/v1/runs/live/state?at=1", &[]).await;
    assert_eq!(resp.headers()["cache-control"], "no-cache");
    write_run(&r.0, "none", 2, 0, row("none", "sealed", 2));
    assert_eq!(not_found(&p, "/v1/runs/none/state").await, (404, "not recorded".into()));
    assert_eq!(status_json(&p, "/v1/runs/nope/state").await.0, 404, "no such run");
}

/// `/v1/host`'s `archiveIdle` (#8 A13): true only when every run it can read archives nothing
/// or has its upload confirmed. A development run with archiving on is pending from its plan
/// until `push.json` says 202 (or 409); a packed bundle whose push failed stays pending; a native
/// run (its plan under `public/`, never read) is pending until its collector says `off` or its
/// push is confirmed; a run that archives nothing never holds it.
#[tokio::test]
async fn archive_idle_turns_true_only_after_the_upload_is_confirmed() {
    let r = runs("archive-idle");
    let idle = |p: &Arc<Provider>| {
        let p = p.clone();
        async move {
            let h: Value = serde_json::from_slice(
                &body(get(&p, "/v1/host", &[("host", "localhost")]).await).await,
            )
            .unwrap();
            h["archiveIdle"].as_bool().expect("always present")
        }
    };
    let p = Provider::new(cfg(&r.0));
    assert!(idle(&p).await, "no runs, nothing pending");
    // a run that archives nothing
    fs::create_dir_all(r.0.join("plain")).unwrap();
    fs::write(r.0.join("plain/plan.json"), json!({"rid": "plain"}).to_string()).unwrap();
    assert!(idle(&p).await);
    // a development run with archiving on: pending from its plan on
    let dev = r.0.join("dev");
    fs::create_dir_all(dev.join("live")).unwrap();
    fs::create_dir_all(dev.join("archive")).unwrap();
    fs::write(dev.join("plan.json"), json!({"archive": {"enabled": true}}).to_string()).unwrap();
    assert!(!idle(&p).await, "playing or not yet packed");
    fs::write(
        dev.join("live/coverage.json"),
        json!({"archive": {"state": "written", "partial": true}}).to_string(),
    )
    .unwrap();
    assert!(!idle(&p).await, "packed, not pushed");
    fs::write(
        dev.join("archive/push.json"),
        json!({"notice": "failed: notice HTTP 503"}).to_string(),
    )
    .unwrap();
    assert!(!idle(&p).await, "a failed push leaves the service's fallback pull pending");
    fs::write(dev.join("archive/push.json"), json!({"notice": 202}).to_string()).unwrap();
    assert!(idle(&p).await, "the upload is confirmed");
    // a native run: pending until its collector or its push says otherwise
    let native = r.0.join("native");
    fs::create_dir_all(native.join("public")).unwrap();
    fs::create_dir_all(native.join("live")).unwrap();
    assert!(!idle(&p).await);
    fs::write(native.join("live/coverage.json"), json!({"archive": {"state": "off"}}).to_string())
        .unwrap();
    assert!(idle(&p).await, "the collector says it archives nothing");
    fs::write(
        native.join("live/coverage.json"),
        json!({"archive": {"state": "failed"}}).to_string(),
    )
    .unwrap();
    assert!(!idle(&p).await, "a bundle that failed to pack is not drained");
    fs::create_dir_all(native.join("archive")).unwrap();
    fs::write(native.join("archive/push.json"), json!({"notice": 409}).to_string()).unwrap();
    assert!(idle(&p).await, "409: the service already holds it");
}
