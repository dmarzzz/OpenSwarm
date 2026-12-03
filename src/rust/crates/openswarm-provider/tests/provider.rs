//! The provider over a real collector build: the collector's `--once` pass on its fixture
//! (`openswarm-collector/tests/fixtures/nanocodex-5-60s`) into a fresh runs directory, the
//! provider on an ephemeral loopback port, and every route walked over HTTP/1.1.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty};
use hyper::{body::Incoming, Request, Response};
use hyper_util::rt::TokioIo;
use openswarm_collector::{event::Event, reduce::reduce};
use openswarm_provider::{Config, Provider};
use serde_json::Value;

const RID: &str = "nanocodex-5-60s";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../openswarm-collector/tests/fixtures").join(RID)
}

struct Client {
    addr: std::net::SocketAddr,
}

impl Client {
    async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Response<Incoming> {
        let s = tokio::net::TcpStream::connect(self.addr).await.unwrap();
        let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s)).await.unwrap();
        tokio::spawn(conn);
        let mut b =
            Request::builder().method(method).uri(path).header("host", self.addr.to_string());
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        tx.send_request(b.body(Empty::<Bytes>::new()).unwrap()).await.unwrap()
    }

    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> (u16, hyper::HeaderMap, Bytes) {
        let r = self.send("GET", path, headers).await;
        let (parts, body) = r.into_parts();
        (parts.status.as_u16(), parts.headers, body.collect().await.unwrap().to_bytes())
    }

    async fn json(&self, path: &str) -> Value {
        let (st, _, b) = self.get(path, &[]).await;
        assert_eq!(st, 200, "{path}: {}", String::from_utf8_lossy(&b));
        serde_json::from_slice(&b).unwrap()
    }

    /// SSE messages `(id, event, data)` until `n` or `idle` passes without a frame.
    async fn sse(
        &self,
        path: &str,
        headers: &[(&str, &str)],
        n: usize,
    ) -> Vec<(Option<u64>, String, Value)> {
        let mut r = self.send("GET", path, headers).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["content-type"], "text/event-stream");
        let mut out = Vec::new();
        let mut buf = String::new();
        while out.len() < n {
            let Ok(Some(Ok(f))) =
                tokio::time::timeout(Duration::from_millis(800), r.body_mut().frame()).await
            else {
                break;
            };
            let Ok(d) = f.into_data() else { continue };
            buf.push_str(std::str::from_utf8(&d).unwrap());
            while let Some(i) = buf.find("\n\n") {
                let msg: String = buf.drain(..i + 2).collect();
                let (mut id, mut ev, mut data) = (None, String::new(), Value::Null);
                for l in msg.lines() {
                    if let Some(v) = l.strip_prefix("id: ") {
                        id = v.parse().ok();
                    } else if let Some(v) = l.strip_prefix("event: ") {
                        ev = v.into();
                    } else if let Some(v) = l.strip_prefix("data: ") {
                        data = serde_json::from_str(v).unwrap();
                    }
                }
                if !ev.is_empty() {
                    out.push((id, ev, data));
                }
            }
        }
        out
    }
}

fn ndjson(b: &[u8]) -> Vec<Value> {
    b.split(|&c| c == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_slice(l).unwrap())
        .collect()
}

fn untar(b: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 512 <= b.len() && b[at..at + 512].iter().any(|&x| x != 0) {
        let h = &b[at..at + 512];
        let field = |r: std::ops::Range<usize>| {
            String::from_utf8_lossy(&h[r]).trim_end_matches(['\0', ' ']).to_string()
        };
        let size = usize::from_str_radix(&field(124..135), 8).unwrap();
        let (prefix, name) = (field(345..500), field(0..100));
        let name = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        out.push((name, b[at + 512..at + 512 + size].to_vec()));
        at += 512 + size.div_ceil(512) * 512;
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_over_a_collector_build() {
    let root = std::env::temp_dir().join(format!("osw-provider-it-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let run = root.join(RID);
    fs::create_dir_all(&run).unwrap();
    for e in fs::read_dir(fixture()).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), run.join(e.file_name())).unwrap();
    }
    let seq = openswarm_collector::run(
        &run,
        None,
        true,
        Duration::from_secs(5),
        openswarm_collector::Archive::Off,
    )
    .unwrap()
    .seq;
    assert!(seq > 100, "the collector built {seq} events");

    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let p = Provider::new(Config::new(root.clone()).bound_to(addr));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(openswarm_provider::serve_tcp(p, l, async {
        let _ = stop_rx.await;
    }));
    let c = Client { addr };

    // the host
    let host = c.json("/v1/host").await;
    assert_eq!(host["runs"], 1);
    assert!(host["hostNow"].as_i64().unwrap() > 0);
    let text = host.to_string();
    assert!(
        !text.contains(&addr.port().to_string()) &&
            !text.contains("127.0.0.1") &&
            !text.contains('/'),
        "{text}"
    );

    // the watch: the sealed row, nothing on a live-only watch
    let w = c.sse("/v1/watch?state=sealed,failed", &[], 1).await;
    assert_eq!(w[0].1, "row");
    let row = w[0].2.clone();
    // the fixture was recorded before rids were minted: its rid is imp-<record digest>, its name
    // the directory's (ADR-0006, #8 A1); the directory's name still answers in a URL
    let rid = row["rid"].as_str().unwrap().to_string();
    assert_eq!(
        (rid.as_str(), row["name"].as_str(), row["state"].as_str()),
        (
            format!("imp-{}", row["digest"].as_str().unwrap().strip_prefix("sha256:").unwrap())
                .as_str(),
            Some(RID),
            Some("sealed")
        )
    );
    assert!(row["rev"].as_u64().unwrap() >= 1);
    assert!(c.sse("/v1/watch?state=live", &[], 1).await.is_empty());

    // the events, in one page and in pages of 100
    let (st, h, b) = c.get("/v1/runs/nanocodex-5-60s/events?since=0", &[]).await;
    assert_eq!(st, 200);
    assert_eq!(h["content-type"], "application/x-ndjson");
    assert!(h["cache-control"].to_str().unwrap().contains("immutable"));
    let page = ndjson(&b);
    assert_eq!(
        page[0],
        serde_json::json!({"schema": "openswarm.events/1", "rid": rid, "head": seq})
    );
    let events: Vec<Value> = page[1..].to_vec();
    assert_eq!(events.len() as u64, seq);
    assert!(events.iter().enumerate().all(|(i, e)| e["seq"] == i as u64 + 1));
    let mut paged = Vec::new();
    let mut since = 0;
    loop {
        let (_, _, b) = c.get(&format!("/v1/runs/{RID}/events?since={since}&limit=100"), &[]).await;
        let p = ndjson(&b);
        if p.len() == 1 {
            break;
        }
        since = p.last().unwrap()["seq"].as_u64().unwrap();
        paged.extend(p.into_iter().skip(1));
    }
    assert_eq!(paged, events);
    let on_disk = fs::read(run.join("live/stream.jsonl")).unwrap();
    assert_eq!(ndjson(&on_disk), events);

    // the run: row plus snapshot, and the head hook against the collector's reducer
    let r = c.json(&format!("/v1/runs/{RID}")).await;
    let snap: Value =
        serde_json::from_slice(&fs::read(run.join("live/snapshot.json")).unwrap()).unwrap();
    assert_eq!(r["snapshot"], snap);
    assert_eq!(r["state"], "sealed");
    assert_eq!(
        c.json(&format!("/v1/runs/{rid}")).await,
        r,
        "the rid and the directory's name answer alike"
    );
    assert_eq!(c.get("/v1/runs/01M52HXAJ0BRMJXDQH542GA5Y2", &[]).await.0, 404);
    let parsed: Vec<Event> = events.iter().map(|v| Event::from_json(v).unwrap()).collect();
    let host_name = events[0]["host"].as_str().unwrap();
    for n in [1, 2, 17, seq / 2, seq - 1, seq] {
        let r = c.json(&format!("/v1/runs/{RID}?head={n}")).await;
        assert_eq!(
            r["snapshot"],
            reduce(&rid, host_name, &parsed[..n as usize]).to_json(),
            "head {n}"
        );
    }
    assert_eq!(c.get(&format!("/v1/runs/{RID}?head=0"), &[]).await.0, 400);

    // the plan
    let plan = c.json(&format!("/v1/runs/{RID}/plan")).await;
    assert_eq!(plan, snap["plan"]);
    assert_eq!(events[0]["kind"], "run.plan");

    // the stream: everything from Last-Event-ID 0, then a resume at a cut
    let all = c.sse(&format!("/v1/runs/{RID}/stream"), &[("last-event-id", "0")], usize::MAX).await;
    assert_eq!(all[0].1, "hello");
    assert_eq!(all[0].2["retained"], serde_json::json!({"from": 1, "to": seq}));
    let streamed: Vec<Value> = all[1..].iter().map(|x| x.2.clone()).collect();
    assert_eq!(streamed, events);
    assert!(all[1..]
        .iter()
        .all(|(id, ev, d)| Some(d["seq"].as_u64().unwrap()) == *id && d["kind"] == ev.as_str()));
    let cut = seq / 3;
    let rest = c
        .sse(
            &format!("/v1/runs/{RID}/stream?snapshot=1"),
            &[("last-event-id", &cut.to_string())],
            usize::MAX,
        )
        .await;
    assert!(rest.iter().all(|x| x.1 != "snapshot"), "a retained resume sends no snapshot");
    let resumed: Vec<Value> = rest[1..].iter().map(|x| x.2.clone()).collect();
    assert_eq!(resumed, events[cut as usize..]);
    let snap1 = c.sse(&format!("/v1/runs/{RID}/stream?snapshot=1"), &[], 2).await;
    assert_eq!((snap1[1].0, snap1[1].1.as_str()), (Some(seq), "snapshot"));
    assert_eq!(snap1[1].2, snap);

    // the bundle
    let (st, h, tar) = c.get(&format!("/v1/runs/{RID}/bundle"), &[]).await;
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&tar));
    assert_eq!(h["content-type"], "application/x-tar");
    assert_eq!(h["accept-ranges"], "bytes");
    match row["digest"].as_str() {
        Some(d) => assert_eq!(h["etag"], format!("\"{d}\"").as_str()),
        None => assert!(h.get("etag").is_none(), "no digest on the row, no ETag"),
    }
    let members = untar(&tar);
    let names: Vec<&str> = members.iter().map(|(n, _)| n.as_str()).collect();
    // only collector-built members: no raw records, no producer manifest
    assert_eq!(names, ["plan.json", "stream.jsonl", "row.json", "snapshot.json", "bundle.json"]);
    assert_eq!(ndjson(&members[1].1), events);
    assert_eq!(serde_json::from_slice::<Value>(&members[3].1).unwrap(), snap);
    let table: Value = serde_json::from_slice(&members[4].1).unwrap();
    let records = table["records"].as_array().unwrap();
    assert!(records.iter().any(
        |r| r["name"] == "events.jsonl" && r["sha256"].as_str().unwrap().starts_with("sha256:")
    ));
    for (m, t) in members.iter().zip(table["members"].as_array().unwrap()) {
        assert_eq!(
            (t["name"].as_str().unwrap(), t["size"].as_u64().unwrap()),
            (m.0.as_str(), m.1.len() as u64)
        );
    }
    // nothing secret or local anywhere in the tar
    let text = String::from_utf8_lossy(&tar);
    for bad in [
        "key_file",
        "keyFile",
        "lab-keys",
        "/home/operator",
        ".sock",
        "127.0.0.1",
        "/private/tmp",
        "argv",
        "observer",
        "bytes_in",
        "/v1/responses",
        "sk-",
    ] {
        assert!(!text.contains(bad), "the bundle contains {bad}");
    }
    let (st, h, part) = c.get(&format!("/v1/runs/{RID}/bundle"), &[("range", "bytes=10-19")]).await;
    assert_eq!((st, &part[..]), (206, &tar[10..20]));
    assert_eq!(h["content-range"], format!("bytes 10-19/{}", tar.len()).as_str());
    assert_eq!(
        c.get(&format!("/v1/runs/{RID}/bundle"), &[("range", "bytes=999999999-")]).await.0,
        416
    );

    // the collector's projections: performance samples from live/perf/; no call bodies, as the
    // fixture's gateway does not record them (no live/calls/)
    assert!(run.join("live/perf/samples.jsonl").is_file() && !run.join("live/calls").exists());
    let rows = fs::read_to_string(run.join("live/perf/samples.jsonl")).unwrap().lines().count();
    let summary = c.json("/v1/perf/summary?by=run&component=vm&metric=start_ms").await;
    assert_eq!(summary["metrics"][0]["by"][RID]["n"], 5);
    let samples = c.json("/v1/perf/samples?limit=200000").await;
    assert_eq!(samples["samples"].as_array().unwrap().len(), rows);
    let (st, _, b) = c.get(&format!("/v1/runs/{RID}/calls/1"), &[]).await;
    assert_eq!(
        (st, serde_json::from_slice::<Value>(&b).unwrap()["error"].as_str()),
        (404, Some("not recorded"))
    );

    // errors, methods, the Host check
    let (st, h, b) = c.get("/v1/runs/nope", &[]).await;
    assert_eq!((st, h["content-type"].to_str().unwrap()), (404, "application/problem+json"));
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["status"], 404);
    assert_eq!(c.send("POST", "/v1/host", &[]).await.status(), 405);
    let r = c.send("HEAD", &format!("/v1/runs/{RID}/bundle"), &[]).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-length"], tar.len().to_string().as_str());
    let s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s)).await.unwrap();
    tokio::spawn(conn);
    let req = Request::builder()
        .uri("/v1/host")
        .header("host", "rebind.example")
        .body(Empty::<Bytes>::new())
        .unwrap();
    assert_eq!(tx.send_request(req).await.unwrap().status(), 400);

    stop_tx.send(()).unwrap();
    server.await.unwrap().unwrap();
    fs::remove_dir_all(&root).unwrap();
}

/// With archiving on, `/bundle` serves the collector's `archive/bundle.tar.zst` itself: zstd,
/// `ETag` its sha256 (the same on every request), `Range` slices of the file, `304` on a matching
/// `If-None-Match`, and a `HEAD` with the file's length.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_archived_bundle_file_is_served_with_its_digest_as_etag() {
    use sha2::Digest as _;
    let root = std::env::temp_dir().join(format!("osw-provider-arc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let run = root.join(RID);
    fs::create_dir_all(&run).unwrap();
    for e in fs::read_dir(fixture()).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), run.join(e.file_name())).unwrap();
    }
    let ran = openswarm_collector::run(
        &run,
        None,
        true,
        Duration::from_secs(5),
        openswarm_collector::Archive::On(Default::default()),
    )
    .unwrap();
    let file = fs::read(ran.bundle.expect("a bundle")).unwrap();
    let sha = format!("\"sha256:{}\"", hex::encode(sha2::Sha256::digest(&file)));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let p = Provider::new(Config::new(root.clone()).bound_to(addr));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(openswarm_provider::serve_tcp(p, l, async {
        let _ = stop_rx.await;
    }));
    let c = Client { addr };
    let rid = c.json(&format!("/v1/runs/{RID}")).await["rid"].as_str().unwrap().to_string();
    let (st, h, body) = c.get(&format!("/v1/runs/{rid}/bundle"), &[]).await;
    assert_eq!(st, 200);
    assert_eq!(h["content-type"], "application/zstd");
    assert_eq!(h["etag"], sha.as_str());
    assert_eq!(h["content-length"], file.len().to_string().as_str());
    assert!(h["cache-control"].to_str().unwrap().contains("immutable"));
    assert_eq!(body.to_vec(), file);
    let (_, h2, _) = c.get(&format!("/v1/runs/{RID}/bundle"), &[]).await;
    assert_eq!(h2["etag"], sha.as_str(), "stable, and the directory's name answers too");
    let (st, h, part) = c.get(&format!("/v1/runs/{rid}/bundle"), &[("range", "bytes=10-19")]).await;
    assert_eq!(
        (st, h["content-range"].to_str().unwrap()),
        (206, format!("bytes 10-19/{}", file.len()).as_str())
    );
    assert_eq!(part.to_vec(), file[10..20].to_vec());
    let (st, _, tail) = c.get(&format!("/v1/runs/{rid}/bundle"), &[("range", "bytes=100-")]).await;
    assert_eq!((st, tail.len()), (206, file.len() - 100));
    assert_eq!(
        c.get(&format!("/v1/runs/{rid}/bundle"), &[("range", "bytes=999999999-")]).await.0,
        416
    );
    let (st, h, _) = c.get(&format!("/v1/runs/{rid}/bundle"), &[("if-none-match", &sha)]).await;
    assert_eq!((st, h["etag"].to_str().unwrap()), (304, sha.as_str()));
    let r = c.send("HEAD", &format!("/v1/runs/{rid}/bundle"), &[]).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-length"], file.len().to_string().as_str());
    assert_eq!(r.headers()["etag"], sha.as_str());
    let _ = stop_tx.send(());
    let _ = server.await;
    fs::remove_dir_all(&root).unwrap();
}
